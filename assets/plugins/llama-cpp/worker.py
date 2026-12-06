#!/usr/bin/env python3
"""Bundled llama.cpp GGUF deployment worker (executes ONLY on the Colab VM).

Reads `PLUGIN_INPUT_*` and optional `PLUGIN_HF_TOKEN`, downloads prebuilt
llama.cpp CUDA binaries + the best-fitting GGUF quantisation (plus optional
vision projector `mmproj`), preserves `/usr/lib64-nvidia` on `LD_LIBRARY_PATH`
to prevent silent CPU fallback, supports speculative decoding (MTP), custom
`llama_tag`, and validated `extra_args`, warms up CUDA kernels and writes
atomic status. Downloads and inference update the VM watchdog heartbeat when
they make progress.
"""

import hashlib
import json
import os
import pathlib
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request

E = os.environ.get
RUN_DIR = E("PLUGIN_RUN_DIR", "/root/.colab-mcp/runs/manual")
STATUS_FILE = E("PLUGIN_STATUS_FILE", os.path.join(RUN_DIR, "status.json"))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "/root/.colab-mcp/heartbeat")
REPO = E("PLUGIN_INPUT_REPO", "").strip()
QUANT = (E("PLUGIN_INPUT_QUANT", "auto") or "auto").strip()
CTX = int(float(E("PLUGIN_INPUT_CTX", "0") or 0))
PORT = int(float(E("PLUGIN_INPUT_PORT", "8000") or 8000))
ALIAS = E("PLUGIN_INPUT_ALIAS", "").strip()
KV = (E("PLUGIN_INPUT_KV", "auto") or "auto").strip()
MMPROJ = (E("PLUGIN_INPUT_MMPROJ", "auto") or "auto").strip()
MTP = (E("PLUGIN_INPUT_MTP", "auto") or "auto").strip()
LLAMA_TAG_INPUT = (E("PLUGIN_INPUT_LLAMA_TAG", "pinned") or "pinned").strip()
API_KEY = E("PLUGIN_INPUT_API_KEY", "")
EXTRA_ARGS = E("PLUGIN_INPUT_EXTRA_ARGS", "")
HF_TOKEN = E("PLUGIN_HF_TOKEN", "")
NVIDIA_LIB = "/usr/lib64-nvidia"
BIN_DIR = "/content/llama-bin"
MODEL_DIR = "/content/models"

_server_proc = None

# Fitting constants shared with src/quant.rs
RESERVE_MIB = 1024.0
COMPUTE_MIB = 512.0
COMPUTE_FRACTION = 0.05
BUDGET_FRACTION = 0.97
FALLBACK_KV_BYTES_PER_TOKEN = 128 * 1024
FALLBACK_CTX = 32768
MIN_AUTO_CTX = 8192
KV_FACTOR = {"f16": 1.0, "q8_0": 34.0 / 64.0, "q4_0": 18.0 / 64.0}
FULL_PRECISION = ("F16", "BF16", "F32")
LOW_BIT_PREFIXES = ("Q3", "Q2", "Q1", "IQ3", "IQ2", "IQ1", "TQ")
FORBIDDEN_EXTRA_FLAGS = frozenset(
    {"--host", "--port", "--api-key", "--api-key-file", "--ssl-key-file", "--ssl-cert-file"}
)


def touch_heartbeat():
    if not HEARTBEAT:
        return
    try:
        os.makedirs(os.path.dirname(HEARTBEAT), exist_ok=True)
        with open(HEARTBEAT, "a"):
            os.utime(HEARTBEAT, None)
    except OSError:
        pass


def public_text(message):
    for secret in (API_KEY, HF_TOKEN):
        if secret:
            message = message.replace(secret, "***")
    return re.sub(r"(?i)bearer [^\s]+|hf_[A-Za-z0-9]{12,}", "***", message)


def write_status(state, stage, progress=None, message="", outputs=None):
    if state == "running":
        touch_heartbeat()
    payload = {
        "state": state,
        "stage": stage,
        "progress": progress,
        "message": public_text(message),
        "outputs": outputs or {},
        "updated_at": time.time(),
    }
    tmp = STATUS_FILE + ".tmp"
    os.makedirs(os.path.dirname(STATUS_FILE), exist_ok=True)
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(payload, fh)
    os.replace(tmp, STATUS_FILE)


def handle_term(*_):
    raise SystemExit(0)


def detect_gpu():
    out = subprocess.check_output(
        ["nvidia-smi", "--query-gpu=name,memory.total", "--format=csv,noheader,nounits"],
        text=True,
        timeout=15,
    ).strip()
    parts = [p.strip() for p in out.splitlines()[0].split(",")]
    return parts[0], int(float(parts[1]))


def gpu_used_mib():
    try:
        out = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
            text=True,
            timeout=10,
        ).strip()
        if out:
            return int(float(out.splitlines()[0].strip()))
    except Exception:
        pass
    return None


# ------------------------------------------------------------- GGUF header & fit

GGUF_SCALARS = {
    0: "<B",
    1: "<b",
    2: "<H",
    3: "<h",
    4: "<I",
    5: "<i",
    6: "<f",
    7: "<?",
    10: "<Q",
    11: "<q",
    12: "<d",
}


class _Truncated(Exception):
    pass


def parse_gguf_metadata(data):
    """Parse as many GGUF key/value entries as `data` holds (partial header is fine)."""
    pos = [0]

    def take(n):
        if pos[0] + n > len(data):
            raise _Truncated()
        b = data[pos[0] : pos[0] + n]
        pos[0] += n
        return b

    def unpack(fmt):
        return struct.unpack(fmt, take(struct.calcsize(fmt)))[0]

    def string():
        return take(unpack("<Q")).decode("utf-8", "replace")

    def value(t):
        if t in GGUF_SCALARS:
            return unpack(GGUF_SCALARS[t])
        if t == 8:
            return string()
        if t == 9:
            et, n = unpack("<I"), unpack("<Q")
            if et == 8:
                for _ in range(n):
                    string()
                return None
            if et in GGUF_SCALARS and n <= 4096:
                return [value(et) for _ in range(n)]
            take(n * struct.calcsize(GGUF_SCALARS.get(et, "<B")))
            return None
        raise _Truncated()

    meta = {}
    try:
        if take(4) != b"GGUF" or unpack("<I") < 2:
            return meta
        unpack("<Q")
        count = unpack("<Q")
        for _ in range(count):
            key = string()
            meta[key] = value(unpack("<I"))
    except _Truncated:
        pass
    return meta


def kv_params(meta):
    """Return `(kv_bytes_per_token_at_f16, model_context_len, has_mtp_layers)`."""
    arch = meta.get("general.architecture")
    has_mtp = any("nextn_predict_layers" in k or "mtp_num_hidden_layers" in k for k in meta)
    if not isinstance(arch, str):
        return None, None, has_mtp

    def g(name):
        return meta.get(f"{arch}.{name}")

    ctx = g("context_length")
    blocks = g("block_count")
    heads = g("attention.head_count")
    kv_heads = g("attention.head_count_kv")
    embd = g("embedding_length")
    if isinstance(heads, list):
        heads = max(heads) if heads else None
    key_len = g("attention.key_length") or (embd // heads if embd and heads else None)
    val_len = g("attention.value_length") or key_len
    if not blocks or not key_len:
        return None, ctx, has_mtp
    if isinstance(kv_heads, list):
        per_layer = sum(int(h) for h in kv_heads) * (key_len + val_len)
        return per_layer * 2, ctx, has_mtp
    kv_heads = kv_heads or heads
    if not kv_heads:
        return None, ctx, has_mtp
    interval = g("full_attention_interval")
    layers = blocks // interval if isinstance(interval, int) and interval > 0 else blocks
    return layers * kv_heads * (key_len + val_len) * 2, ctx, has_mtp


def read_gguf_header(repo, path, nbytes=16 * 1024 * 1024):
    quoted = urllib.parse.quote(path, safe="/")
    url = f"https://huggingface.co/{repo}/resolve/main/{quoted}"
    try:
        with open_https(
            url,
            hf_host,
            hf_token=HF_TOKEN,
            extra_headers={"Range": f"bytes=0-{nbytes - 1}"},
        ) as resp:
            return parse_gguf_metadata(resp.read(nbytes))
    except Exception:
        return {}


def pick_mmproj(mmproj_files, requested=None):
    req = (MMPROJ if requested is None else requested).strip()
    if req.lower() == "none":
        return None
    if not mmproj_files:
        if req.lower() != "auto":
            raise RuntimeError(f"No vision projector (mmproj) matches {req!r}")
        return None
    cands = list(mmproj_files)
    if req.lower() != "auto":
        cands = [item for item in cands if req.lower() in item[0].lower()]
        if not cands:
            raise RuntimeError(f"No vision projector (mmproj) matches {req!r}")
    cands.sort(
        key=lambda item: (
            0
            if re.search(r"[-_]f16", item[0].lower())
            else 1
            if "bf16" in item[0].lower()
            else 2,
            item[0],
        )
    )
    return cands[0]


def parse_extra_args(raw):
    text = (raw or "").strip()
    if not text:
        return []
    if any(ord(c) < 32 and c not in ("\t",) for c in text):
        raise RuntimeError("extra_args cannot contain control characters")
    try:
        tokens = shlex.split(text)
    except ValueError as exc:
        raise RuntimeError(f"Invalid extra_args syntax: {exc}") from None
    for tok in tokens:
        flag = tok.split("=", 1)[0]
        if flag.startswith("--"):
            flag = flag.replace("_", "-")
        if flag in FORBIDDEN_EXTRA_FLAGS:
            raise RuntimeError(f"extra_args cannot override {flag}")
    return tokens


def estimate_mib(weights, mmproj_bytes, kv_bytes_per_token, ctx, kv):
    mib = 1024.0 * 1024.0
    w = weights / mib
    return (
        w
        + mmproj_bytes / mib
        + kv_bytes_per_token * KV_FACTOR.get(kv, 1.0) * ctx / mib
        + RESERVE_MIB
        + COMPUTE_MIB
        + COMPUTE_FRACTION * w
    )


def pick_gguf_files(repo, vram_mib, requested_quant):
    tree = hf_get_json(f"https://huggingface.co/api/models/{repo}/tree/main?recursive=true")
    by_q = {}
    mmproj_files = []
    for item in tree:
        if item.get("type") != "file":
            continue
        path = item.get("path", "")
        if not path.lower().endswith(".gguf"):
            continue
        size = int((item.get("lfs") or {}).get("size") or item.get("size") or 0)
        if "mmproj" in os.path.basename(path).lower():
            mmproj_files.append((path, size))
            continue
        stem = re.sub(r"-\d{5}-of-\d{5}$", "", os.path.basename(path)[:-5])
        toks = re.split(r"[-.]", stem)
        q = None
        for idx in range(len(toks) - 1, -1, -1):
            t = toks[idx]
            if re.match(r"^(IQ|TQ|Q)\d|^(F16|BF16|F32)$|^MXFP4", t, re.I):
                q = ("UD-" + t.upper()) if idx > 0 and toks[idx - 1].lower() == "ud" else t.upper()
                break
        if not q:
            continue
        entry = by_q.setdefault(q, {"quant": q, "files": [], "size": 0})
        entry["files"].append((path, size))
        entry["size"] += size
    variants = sorted(by_q.values(), key=lambda v: (-v["size"], v["quant"]))
    for v in variants:
        v["files"].sort()
    if not variants:
        return None

    mm_choice = pick_mmproj(mmproj_files)
    mm_size = mm_choice[1] if mm_choice else 0
    kv_candidates = [KV] if KV in ("f16", "q8_0", "q4_0") else ["f16", "q8_0"]
    budget_mib = vram_mib * BUDGET_FRACTION
    header_cache = {}

    def variant_meta(v):
        first_shard = v["files"][0][0]
        if first_shard not in header_cache:
            touch_heartbeat()
            hdr = read_gguf_header(repo, first_shard)
            v_kvb, v_model_ctx, v_has_mtp = kv_params(hdr)
            v_kvb = v_kvb or FALLBACK_KV_BYTES_PER_TOKEN
            if CTX > 0:
                v_ladder = [CTX]
            else:
                mx = int(v_model_ctx) if isinstance(v_model_ctx, int) and v_model_ctx > 0 else FALLBACK_CTX
                v_ladder, c = [mx], mx
                while c // 2 >= MIN_AUTO_CTX:
                    c //= 2
                    v_ladder.append(c)
            header_cache[first_shard] = (v_kvb, v_ladder, v_has_mtp)
        return header_cache[first_shard]

    def try_fit(v, ctx):
        v_kvb, v_ladder, v_has_mtp = variant_meta(v)
        if ctx not in v_ladder:
            return None
        for kv in kv_candidates:
            est = estimate_mib(v["size"], mm_size, v_kvb, ctx, kv)
            if est <= budget_mib:
                return {
                    **v,
                    "kv": kv,
                    "ctx": ctx,
                    "mmproj": mm_choice,
                    "has_mtp": v_has_mtp,
                    "estimate_mib": int(est + 0.999),
                    "budget_mib": int(budget_mib),
                }
        return None

    if requested_quant.lower() != "auto":
        for v in variants:
            if v["quant"].lower() == requested_quant.lower():
                _, v_ladder, v_has_mtp = variant_meta(v)
                for ctx in v_ladder:
                    fitted = try_fit(v, ctx)
                    if fitted:
                        return fitted
                return {**v, "kv": kv_candidates[-1], "ctx": v_ladder[-1], "mmproj": mm_choice, "has_mtp": v_has_mtp}
        return None

    quantised = [v for v in variants if v["quant"] not in FULL_PRECISION] or variants
    normal = [
        v
        for v in quantised
        if not (v["quant"][3:] if v["quant"].startswith("UD-") else v["quant"]).startswith(LOW_BIT_PREFIXES)
    ]
    for tier in (normal, quantised):
        viable = [v for v in tier if estimate_mib(v["size"], mm_size, 0, 0, kv_candidates[-1]) <= budget_mib]
        ctx_levels = sorted({c for v in viable for c in variant_meta(v)[1]}, reverse=True)
        for ctx in ctx_levels:
            for v in viable:
                fitted = try_fit(v, ctx)
                if fitted:
                    return fitted
    fallback = quantised[-1]
    _, fb_ladder, fb_has_mtp = variant_meta(fallback)
    return {
        **fallback,
        "kv": kv_candidates[-1],
        "ctx": fb_ladder[-1],
        "mmproj": mm_choice,
        "has_mtp": fb_has_mtp,
    }


# ------------------------------------------------------------- hardened HTTP & archive


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
LLAMA_TAG = "b12224"
# Published SHA-256 digests from ggml-org/llama.cpp build attestation 65373769.
RELEASES = {
    f"llama-{LLAMA_TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz": (
        "45bd81d4a46eb25c1d4ea9bbf755c0ff609632e3b9606814770fc2460d9738da"
    ),
    f"cudart-llama-{LLAMA_TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz": (
        "c1dfe6426e0548c9d15a8e99917a8ff9654d6729ece6006503cce75aa747565f"
    ),
}
MAX_ARCHIVE = 2 * 1024**3
MAX_EXPANDED = 4 * 1024**3
MAX_MEMBERS = 1024
STATUS_LIMIT = 8 * 1024**2
CHUNK = 1024**2
DOWNLOAD_LIMIT = 45 * 60


def release_host(host):
    return host in ("github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com")


def hf_host(host):
    return host == "huggingface.co" or host.endswith(".hf.co")


def open_https(url, allowed_host, *, accept=None, hf_token=None, extra_headers=None):
    for _ in range(6):
        target = urllib.parse.urlsplit(url)
        if (
            target.scheme != "https"
            or not target.hostname
            or not allowed_host(target.hostname)
            or target.username is not None
            or target.password is not None
            or target.port not in (None, 443)
            or any(c.isspace() or ord(c) < 32 or c == "\\" for c in url)
        ):
            raise RuntimeError("Rejected download endpoint")
        headers = {"User-Agent": "colab-mcp"}
        if extra_headers:
            headers.update(extra_headers)
        if accept:
            headers["Accept"] = accept
        if hf_token and target.hostname == "huggingface.co":
            headers["Authorization"] = f"Bearer {hf_token}"
        try:
            return HTTP.open(urllib.request.Request(url, headers=headers), timeout=30)
        except urllib.error.HTTPError as exc:
            with exc:
                location = exc.headers.get("Location")
                if exc.code not in (301, 302, 303, 307, 308) or not location:
                    raise RuntimeError(f"Download failed with HTTP {exc.code}") from None
            url = urllib.parse.urljoin(url, location)
    raise RuntimeError("Too many download redirects")


def download(url, target, allowed_host, max_bytes, *, token=None):
    deadline = time.monotonic() + DOWNLOAD_LIMIT
    total = 0
    with open_https(url, allowed_host, hf_token=token) as response, open(target, "xb") as output:
        next_update = time.monotonic()
        while chunk := response.read(CHUNK):
            total += len(chunk)
            now = time.monotonic()
            if total > max_bytes or now >= deadline:
                raise RuntimeError("Download exceeded its size or time limit")
            output.write(chunk)
            if now >= next_update:
                touch_heartbeat()
                next_update = now + 25
    return total


def hf_get_json(url):
    with open_https(url, hf_host, accept="application/json", hf_token=HF_TOKEN) as resp:
        data = resp.read(STATUS_LIMIT + 1)
    if len(data) > STATUS_LIMIT:
        raise RuntimeError("Hugging Face metadata exceeded its size limit")
    return json.loads(data)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for data in iter(lambda: source.read(CHUNK), b""):
            digest.update(data)
    return digest.hexdigest()


def archive_files(archive, target):
    """Extract verified executable and libraries without creating archive links."""
    links = {}
    seen = set()
    total = 0
    with tarfile.open(archive, "r|gz") as tf:
        for count, member in enumerate(tf, 1):
            total += member.size
            if count > MAX_MEMBERS or total > MAX_EXPANDED or member.size < 0:
                raise RuntimeError("llama.cpp archive exceeded extraction limits")
            path = pathlib.PurePosixPath(member.name)
            if path.is_absolute() or ".." in path.parts or "\\" in member.name:
                raise RuntimeError("Unsafe llama.cpp archive path")
            if member.isdir():
                continue
            if not (member.isfile() or member.issym() or member.islnk()):
                raise RuntimeError("Unsupported llama.cpp archive member")
            name = path.name
            if name != "llama-server" and not re.fullmatch(
                r"lib[A-Za-z0-9_.+-]+[.]so(?:[.][0-9]+)*", name
            ):
                continue
            if name in seen:
                raise RuntimeError("Duplicate binary or library in llama.cpp archive")
            seen.add(name)
            if member.issym() or member.islnk():
                link = pathlib.PurePosixPath(member.linkname)
                if link.is_absolute() or ".." in link.parts or not link.name or name == "llama-server":
                    raise RuntimeError("Unsafe llama.cpp archive link")
                links[name] = link.name
                continue
            with tf.extractfile(member) as source, (target / name).open("xb") as output:
                shutil.copyfileobj(source, output, CHUNK)
            (target / name).chmod(0o700 if name == "llama-server" else 0o600)
    while links:
        resolved = {
            name: source
            for name, source in links.items()
            if source in seen and source not in links and (target / source).is_file()
        }
        if not resolved:
            raise RuntimeError("Unresolved llama.cpp library alias")
        for name, source in resolved.items():
            os.link(target / source, target / name)
            del links[name]


def resolve_llama_tags(requested):
    req = (requested or "pinned").strip()
    if req in ("pinned", "", LLAMA_TAG):
        return [LLAMA_TAG]
    if req != "latest":
        if not re.fullmatch(r"b[0-9]{4,7}", req):
            raise RuntimeError("llama_tag must be 'pinned', 'latest', or a tag like b12430")
        return [req]
    tags = []
    try:
        out = subprocess.run(
            ["git", "ls-remote", "--tags", "--refs", "https://github.com/ggml-org/llama.cpp", "b*"],
            capture_output=True,
            text=True,
            timeout=45,
            check=False,
        ).stdout
        nums = sorted({int(m.group(1)) for m in re.finditer(r"refs/tags/b(\d+)$", out, re.M)}, reverse=True)
        tags = [f"b{n}" for n in nums[:4]]
    except Exception:
        pass
    if LLAMA_TAG not in tags:
        tags.append(LLAMA_TAG)
    return tags


def ensure_llama_server(target):
    cache = pathlib.Path(BIN_DIR)
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    last_err = None
    for tag in resolve_llama_tags(LLAMA_TAG_INPUT):
        assets = [
            f"llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz",
            f"cudart-llama-{tag}-bin-ubuntu-cuda-12.8-x64.tar.gz",
        ]
        stage_extract = pathlib.Path(tempfile.mkdtemp(dir=RUN_DIR, prefix="extract-"))
        try:
            for asset in assets:
                expected = RELEASES.get(asset)
                cached = cache / asset
                with tempfile.TemporaryDirectory(dir=RUN_DIR, prefix="archive-") as staging:
                    archive = pathlib.Path(staging) / asset
                    cached_ok = (
                        expected is not None
                        and cached.is_file()
                        and not cached.is_symlink()
                        and cached.stat().st_size <= MAX_ARCHIVE
                    )
                    if cached_ok:
                        shutil.copyfile(cached, archive)
                        cached_ok = sha256(archive) == expected
                    if not cached_ok:
                        archive.unlink(missing_ok=True)
                        url = f"https://github.com/ggml-org/llama.cpp/releases/download/{tag}/{asset}"
                        download(url, archive, release_host, MAX_ARCHIVE)
                        if expected is not None and sha256(archive) != expected:
                            raise RuntimeError("llama.cpp archive SHA-256 mismatch")
                        if expected is not None:
                            with tempfile.NamedTemporaryFile(dir=cache, delete=False) as entry:
                                staged = pathlib.Path(entry.name)
                                try:
                                    with archive.open("rb") as source:
                                        shutil.copyfileobj(source, entry, CHUNK)
                                    entry.flush()
                                    os.replace(staged, cached)
                                finally:
                                    staged.unlink(missing_ok=True)
                    archive_files(archive, stage_extract)
            binary = stage_extract / "llama-server"
            if not binary.is_file():
                raise RuntimeError("Verified release did not contain llama-server")
            for item in stage_extract.iterdir():
                os.replace(item, target / item.name)
            return str(target / "llama-server")
        except Exception as exc:
            last_err = exc
        finally:
            shutil.rmtree(stage_extract, ignore_errors=True)
    raise RuntimeError(f"Could not install llama-server: {last_err}")


def download_model(repo, files):
    target = pathlib.Path(MODEL_DIR) / repo.replace("/", "__")
    target.mkdir(mode=0o700, parents=True, exist_ok=True)
    local_paths = []
    for idx, (name, size) in enumerate(files, 1):
        rel = pathlib.PurePosixPath(name)
        if (
            rel.is_absolute()
            or ".." in rel.parts
            or "\\" in name
            or not rel.name
            or not isinstance(size, int)
            or not 0 < size <= 128 * 1024**3
        ):
            raise RuntimeError("Invalid model file path or size")
        path = target.joinpath(*rel.parts)
        if not path.resolve().is_relative_to(target.resolve()):
            raise RuntimeError("Model path escapes the model cache")
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        write_status("running", "download", idx / (len(files) + 1), f"Downloading {rel.name}")
        if path.is_symlink() or not path.is_file() or path.stat().st_size != size:
            quoted = urllib.parse.quote(name, safe="/")
            with tempfile.TemporaryDirectory(dir=path.parent, prefix="download-") as work:
                staged = pathlib.Path(work) / "gguf"
                got = download(
                    f"https://huggingface.co/{repo}/resolve/main/{quoted}",
                    staged,
                    hf_host,
                    size,
                    token=HF_TOKEN,
                )
                if got != size:
                    raise RuntimeError("Model download size differs from repository metadata")
                os.replace(staged, path)
        local_paths.append(str(path))
    return local_paths[0]


def stop_server():
    if _server_proc is None or _server_proc.poll() is not None:
        return
    _server_proc.terminate()
    try:
        _server_proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        _server_proc.kill()
        _server_proc.wait(timeout=5)


def serve_until_exit():
    previous = None
    while _server_proc.poll() is None:
        try:
            headers = {"Authorization": f"Bearer {API_KEY}"} if API_KEY else {}
            req = urllib.request.Request(f"http://127.0.0.1:{PORT}/metrics", headers=headers)
            with HTTP.open(req, timeout=3) as response:
                metric = response.read(65536).decode()
            counters = tuple(
                line
                for line in metric.splitlines()
                if line.startswith(("llamacpp:tokens_predicted_total ", "llamacpp:prompt_tokens_total "))
            )
            if previous is not None and counters and counters != previous:
                touch_heartbeat()
            previous = counters or previous
        except (OSError, ValueError):
            pass
        time.sleep(10)
    raise RuntimeError("llama-server exited; inspect server.log")


def main():
    global _server_proc
    signal.signal(signal.SIGTERM, handle_term)
    signal.signal(signal.SIGINT, handle_term)
    if not REPO:
        write_status("failed", "detect", 0.0, "Missing PLUGIN_INPUT_REPO")
        return 1
    if PORT == 8080 or not 1 <= PORT <= 65535:
        write_status("failed", "detect", 0.0, "Expected port 1–65535, excluding Colab port 8080")
        return 1
    if API_KEY.startswith("#") or any(c.isspace() or unicodedata.category(c) == "Cc" for c in API_KEY):
        write_status(
            "failed",
            "detect",
            0.0,
            "Server API key cannot start with # or contain whitespace or control characters",
        )
        return 1
    try:
        extra_tokens = parse_extra_args(EXTRA_ARGS)
    except RuntimeError as exc:
        write_status("failed", "detect", 0.0, str(exc))
        return 1

    os.umask(0o077)
    binary_dir = tempfile.TemporaryDirectory(dir=RUN_DIR, prefix="llama-bin-")
    try:
        write_status("running", "detect", 0.1, "Checking GPU")
        gpu_name, vram_mib = detect_gpu()

        write_status("running", "plan", 0.2, f"Picking a quantization ({gpu_name}, {vram_mib} MiB)")
        chosen = pick_gguf_files(REPO, vram_mib, QUANT)
        if not chosen:
            raise RuntimeError(f"No GGUF files found in {REPO}")

        write_status("running", "download", 0.35, f"Downloading model ({chosen['quant']})")
        server_bin = ensure_llama_server(pathlib.Path(binary_dir.name))
        model_path = download_model(REPO, chosen["files"])
        mmproj_path = None
        mm_entry = chosen.get("mmproj")
        if mm_entry:
            mmproj_path = download_model(REPO, [mm_entry])

        write_status("running", "server", 0.75, f"Starting server on port {PORT}")
        with socket.socket() as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", PORT))
        env = {
            "PATH": os.defpath + ":/usr/local/bin",
            "HOME": RUN_DIR,
            "LANG": "C.UTF-8",
            "PLUGIN_RUN_ID": E("PLUGIN_RUN_ID", "manual"),
            "LD_LIBRARY_PATH": f"{os.path.dirname(server_bin)}:{NVIDIA_LIB}",
        }
        model_id = ALIAS or REPO.split("/")[-1]
        chosen_ctx = CTX if CTX > 0 else int(chosen.get("ctx") or 0)
        chosen_kv = KV if KV in ("f16", "q8_0", "q4_0") else chosen.get("kv")
        kv_attempts = [chosen_kv] + (["q8_0"] if KV == "auto" and chosen_kv == "f16" else [])
        has_mtp = bool(chosen.get("has_mtp"))
        mtp_attempts = ([True, False] if has_mtp else [False]) if MTP == "auto" else [MTP == "on"]

        key_file = None
        if API_KEY:
            key_file = pathlib.Path(binary_dir.name) / "api-key"
            with key_file.open("x") as key:
                key.write(API_KEY + "\n")

        healthy = False
        active_kv = chosen_kv
        active_mtp = False
        for mtp_on in mtp_attempts:
            for kv_mode in kv_attempts:
                active_kv = kv_mode
                active_mtp = mtp_on
                cmd = [
                    server_bin,
                    "-m",
                    model_path,
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(PORT),
                    "--alias",
                    model_id,
                    "-ngl",
                    "999",
                    "-fa",
                    "on",
                    "--jinja",
                    "--metrics",
                    "-np",
                    "1",
                ]
                if chosen_ctx > 0:
                    cmd.extend(["-c", str(chosen_ctx)])
                if kv_mode in ("f16", "q8_0", "q4_0"):
                    cmd.extend(["-ctk", kv_mode, "-ctv", kv_mode])
                if mmproj_path:
                    cmd.extend(["--mmproj", mmproj_path])
                if mtp_on:
                    cmd.extend(["--spec-type", "draft-mtp"])
                if key_file is not None:
                    cmd.extend(["--api-key-file", str(key_file)])
                cmd.extend(extra_tokens)

                with open(os.path.join(RUN_DIR, "server.log"), "ab") as log:
                    _server_proc = subprocess.Popen(cmd, env=env, stdout=log, stderr=subprocess.STDOUT)

                for _ in range(90):
                    if _server_proc.poll() is not None:
                        break
                    try:
                        with HTTP.open(f"http://127.0.0.1:{PORT}/health", timeout=2) as r:
                            if r.status == 200:
                                healthy = True
                                break
                    except Exception:
                        time.sleep(2)
                if healthy:
                    break
                stop_server()
            if healthy:
                break

        if not healthy:
            raise RuntimeError("llama-server exited prematurely or health endpoint timed out; inspect server.log")

        if key_file is not None and key_file.exists():
            key_file.unlink()

        used = gpu_used_mib()
        model_mib = int(chosen.get("size", 0) / (1024 * 1024))
        min_vram_guard = min(512, max(64, model_mib // 2)) if model_mib > 0 else 512
        if gpu_name and used is not None and used < min_vram_guard:
            raise RuntimeError(
                f"llama-server started but uses only {used} MiB VRAM; refusing silent CPU fallback"
            )

        write_status("running", "warmup", 0.9, "Warming up")
        body = json.dumps(
            {"model": model_id, "messages": [{"role": "user", "content": "hi"}], "max_tokens": 4}
        ).encode()
        req_headers = {"Content-Type": "application/json"}
        if API_KEY:
            req_headers["Authorization"] = f"Bearer {API_KEY}"
        try:
            req = urllib.request.Request(
                f"http://127.0.0.1:{PORT}/v1/chat/completions", data=body, headers=req_headers
            )
            with HTTP.open(req, timeout=60) as response:
                result = json.loads(response.read(65536))
                if response.status != 200 or not isinstance(result, dict) or not result.get("choices"):
                    raise RuntimeError("llama-server did not return a completion")
        except urllib.error.HTTPError as exc:
            write_status("failed", "warmup", 0.9, f"CUDA warmup returned HTTP {exc.code}")
            return 1
        except Exception as exc:
            write_status("failed", "warmup", 0.9, f"CUDA warmup failed: {type(exc).__name__}: {exc}")
            return 1

        write_status(
            "ready",
            "warmup",
            1.0,
            f"Serving {model_id} ({chosen['quant']})",
            outputs={
                "model_id": model_id,
                "quant": chosen["quant"],
                "gpu": gpu_name,
                "port": PORT,
                "kv": active_kv,
                "mtp": active_mtp,
                "mmproj": mm_entry[0] if mm_entry else None,
            },
        )
        serve_until_exit()
        return 0
    except Exception as exc:
        write_status("failed", "server", 0.0, str(exc))
        return 1
    finally:
        stop_server()
        binary_dir.cleanup()


if __name__ == "__main__":
    sys.exit(main())
