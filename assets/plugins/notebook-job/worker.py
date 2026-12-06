#!/usr/bin/env python3
"""Bundled notebook-job worker for Colab Deck (executes ONLY on the Colab VM).

Downloads an .ipynb notebook over HTTPS, applies optional JSON parameters
(replacing matching `# @param` Colab form fields and injecting remaining keys
papermill-style), executes every code cell in a fresh Jupyter kernel inside an
isolated per-run directory `/content/outputs/<run-id>/` while streaming logs
and checkpointing `<name>.executed.ipynb`, exports an HTML copy if nbconvert is
installed, and serves only that run's directory strictly on `127.0.0.1` with
sandboxed CSP headers.

Heartbeats are coupled strictly to real forward progress (download chunks,
kernel startup, cell start/completion, rate-limited kernel iopub activity, and
non-health result downloads); silent stalls and `/health` probes do NOT touch
the heartbeat so idle-only watchdogs can stop deadlocked or abandoned runs.
"""

import ast
import functools
import http.server
import io
import json
import keyword
import math
import os
import re
import signal
import sys
import time
import tokenize
import urllib.parse
import urllib.request

E = os.environ.get
RUN_DIR = E("PLUGIN_RUN_DIR", "/root/.colab-mcp/runs/manual")
RUN_ID = E("PLUGIN_RUN_ID", "")
STATUS_FILE = E("PLUGIN_STATUS_FILE", os.path.join(RUN_DIR, "status.json"))
HEARTBEAT = E("PLUGIN_HEARTBEAT", "/root/.colab-mcp/heartbeat")
HEARTBEAT_MIN_INTERVAL = 15.0
OUTPUTS = "/content/outputs"
MAX_NOTEBOOK_BYTES = 100 * 1024 * 1024


def run_output_slug(run_id="", run_dir=""):
    """Derive a confined single-component output directory slug for this run."""
    for raw in (run_id, os.path.basename((run_dir or "").rstrip("/\\"))):
        slug = re.sub(r"[^A-Za-z0-9._-]+", "", (raw or "").strip())
        if slug and slug not in (".", ".."):
            return slug[:128]
    return "manual"


RUN_SLUG = run_output_slug(RUN_ID, RUN_DIR)
RUN_OUTPUTS = os.path.join(OUTPUTS, RUN_SLUG)

NOTEBOOK = E("PLUGIN_INPUT_NOTEBOOK", "").strip()
PARAMETERS = E("PLUGIN_INPUT_PARAMETERS", "").strip()
PORT = int(float(E("PLUGIN_INPUT_PORT", "8001") or 8001))
HF_TOKEN = E("PLUGIN_INPUT_HF_TOKEN", "")
SECRETS = [s for s in (HF_TOKEN,) if s]
_current_stage = ["fetch"]
_client = [None]
_last_heartbeat = [None]


def redact(text):
    for s in SECRETS:
        if len(s) >= 4:
            text = text.replace(s, "***")
    return re.sub(r"(?i)bearer [^\s]+|hf_[A-Za-z0-9]{12,}", "***", text)


def shorten(text, limit):
    """Redact secrets before slicing so a truncated secret can never leak."""
    return redact(text)[:limit]


def status(state, stage=None, message="", progress=None, outputs=None):
    if stage:
        _current_stage[0] = stage
    doc = {
        "state": state,
        "stage": _current_stage[0],
        "message": redact(message),
        "updated_at": time.time(),
    }
    if progress is not None:
        doc["progress"] = max(0.0, min(1.0, float(progress)))
    if outputs is not None:
        doc["outputs"] = outputs
    print(
        "[%s] %s/%s: %s" % (time.strftime("%H:%M:%S"), state, doc["stage"], doc["message"]),
        flush=True,
    )
    os.makedirs(os.path.dirname(STATUS_FILE), exist_ok=True)
    tmp = STATUS_FILE + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(doc, fh)
    os.replace(tmp, STATUS_FILE)


def fail(message):
    status("failed", message=message)
    sys.exit(1)


def touch_heartbeat(now=None, min_interval=0.0):
    if not HEARTBEAT:
        return False
    now = time.monotonic() if now is None else now
    last = _last_heartbeat[0]
    if min_interval > 0 and last is not None and now - last < min_interval:
        return False
    try:
        hb_dir = os.path.dirname(HEARTBEAT)
        if hb_dir:
            os.makedirs(hb_dir, exist_ok=True)
        with open(HEARTBEAT, "a"):
            pass
        os.utime(HEARTBEAT, None)
        _last_heartbeat[0] = now
        return True
    except OSError:
        return False


def write_atomic(path, data):
    tmp = path + ".tmp"
    with open(tmp, "wb") as fh:
        fh.write(data)
    os.replace(tmp, path)


def duration(seconds):
    seconds = int(seconds)
    if seconds >= 3600:
        return "%dh %02dm" % (seconds // 3600, seconds % 3600 // 60)
    if seconds >= 60:
        return "%dm %02ds" % (seconds // 60, seconds % 60)
    return "%ds" % seconds


# ------------------------------------------------------------- notebook URLs


def notebook_url(link):
    """Rewrite GitHub, Hugging Face, Google Drive, and Colab page URLs to raw .ipynb URLs."""
    if any(c.isspace() or ord(c) < 32 or c == "\\" for c in link):
        raise ValueError("the notebook link contains invalid characters")
    parts = urllib.parse.urlsplit(link)
    host = (parts.hostname or "").lower()
    if parts.scheme.lower() != "https" or not host:
        raise ValueError("the notebook link must start with https://")
    segs = [s for s in parts.path.split("/") if s]

    def raw_github(owner, repo, rest):
        return "https://raw.githubusercontent.com/%s/%s/%s" % (owner, repo, "/".join(rest))

    def drive(file_id):
        return "https://drive.google.com/uc?export=download&id=" + urllib.parse.quote(file_id, safe="")

    if host == "colab.research.google.com":
        if len(segs) >= 6 and segs[0] == "github" and segs[3] == "blob":
            return raw_github(segs[1], segs[2], segs[4:])
        if len(segs) >= 2 and segs[0] == "drive":
            return drive(segs[1])
        raise ValueError("this Colab link names no notebook on GitHub or Google Drive")
    if host == "github.com" and len(segs) >= 5 and segs[2] in ("blob", "raw"):
        return raw_github(segs[0], segs[1], segs[3:])
    if host == "huggingface.co":
        first = 1 if segs[:1] in (["datasets"], ["spaces"]) else 0
        for at in (first + 2, first + 1):
            if len(segs) > at + 2 and segs[at] in ("blob", "resolve", "raw"):
                if segs[at] == "blob":
                    segs[at] = "resolve"
                    return urllib.parse.urlunsplit(
                        ("https", host, "/" + "/".join(segs), parts.query, "")
                    )
                break
    if host == "drive.google.com":
        if len(segs) >= 3 and segs[:2] == ["file", "d"]:
            return drive(segs[2])
        file_id = urllib.parse.parse_qs(parts.query).get("id", [""])[0]
        if segs == ["open"] and file_id:
            return drive(file_id)
    return urllib.parse.urlunsplit(("https", parts.netloc, parts.path, parts.query, ""))


class Redirects(urllib.request.HTTPRedirectHandler):
    """Allow HTTPS-only redirects and scope Hugging Face Authorization strictly to huggingface.co."""

    def __init__(self, token=""):
        self.token = token

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        target = urllib.parse.urlsplit(newurl)
        if target.scheme.lower() != "https" or not target.hostname:
            raise ValueError("the link redirected to a non-https address: %s" % shown_url(newurl))
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None and self.token and target.hostname.lower() == "huggingface.co":
            new.add_unredirected_header("Authorization", "Bearer " + self.token)
        return new


def shown_url(url):
    parts = urllib.parse.urlsplit(url)
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc.rsplit("@", 1)[-1], parts.path, "", ""))


def download(url):
    req = urllib.request.Request(url, headers={"User-Agent": "colab-mcp-notebook-job"})
    if HF_TOKEN and (urllib.parse.urlsplit(url).hostname or "").lower() == "huggingface.co":
        req.add_unredirected_header("Authorization", "Bearer " + HF_TOKEN)
    chunks = []
    total = 0
    touch_heartbeat()
    with urllib.request.build_opener(Redirects(HF_TOKEN)).open(req, timeout=60) as r:
        read1 = getattr(r, "read1", None)
        read_chunk = (lambda: read1(256 * 1024)) if callable(read1) else (lambda: r.read(65536))
        while True:
            chunk = read_chunk()
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_NOTEBOOK_BYTES:
                raise ValueError(
                    "the notebook is larger than %d MB" % (MAX_NOTEBOOK_BYTES // 2**20)
                )
            chunks.append(chunk)
            touch_heartbeat(min_interval=HEARTBEAT_MIN_INTERVAL)
    return b"".join(chunks)


def parse_notebook(data):
    import nbformat

    try:
        nb = nbformat.reads(data.decode("utf-8-sig"), as_version=4)
    except Exception:
        if data.lstrip()[:15].lower().startswith((b"<!doctype", b"<html")):
            raise ValueError(
                'the link returned a web page, not a notebook: link directly to the .ipynb file, '
                'and share Google Drive notebooks with "Anyone with the link"'
            ) from None
        raise ValueError("the link did not return a valid .ipynb notebook") from None
    return nbformat.v4.upgrade(nb)


def notebook_name(url, metadata):
    name = urllib.parse.unquote(urllib.parse.urlsplit(url).path.rsplit("/", 1)[-1])
    if not name.lower().endswith(".ipynb"):
        name = str((metadata.get("colab") or {}).get("name") or "")
    stem = name[:-6] if name.lower().endswith(".ipynb") else name
    stem = re.sub(r"[^\w.-]+", "_", stem).strip("._")
    return (stem or "notebook") + ".ipynb"


# ------------------------------------------------------------- parameters

FORM_ASSIGN = re.compile(
    r"^(?P<indent>[ \t]*)(?P<name>[^\W\d]\w*)[ \t]*=[ \t]*(?P<value>.+)$"
)
PARAM_COMMENT = re.compile(r"^#[ \t]*@param\b")


def _param_comment_columns(src, lines):
    cols = {}
    last_line = 0
    try:
        for tok in tokenize.generate_tokens(io.StringIO(src).readline):
            last_line = max(last_line, tok.start[0])
            if tok.type == tokenize.COMMENT and PARAM_COMMENT.match(tok.string):
                cols.setdefault(tok.start[0], tok.start[1])
    except (tokenize.TokenError, IndentationError):
        for lineno in range(max(1, last_line), len(lines) + 1):
            if lineno in cols:
                continue
            try:
                for tok in tokenize.generate_tokens(io.StringIO(lines[lineno - 1]).readline):
                    if tok.type == tokenize.COMMENT and PARAM_COMMENT.match(tok.string):
                        cols.setdefault(lineno, tok.start[1])
                        break
            except (tokenize.TokenError, IndentationError):
                pass
    return cols


def parse_parameters(text):
    if not text:
        return {}
    try:
        value = json.loads(text)
    except ValueError as exc:
        raise ValueError("parameters are not valid JSON (%s)" % getattr(exc, "msg", exc)) from None
    if not isinstance(value, dict):
        raise ValueError('parameters must be a JSON object, such as {"epochs": 3}')
    bad = [k for k in value if not isinstance(k, str) or not k.isidentifier() or keyword.iskeyword(k)]
    if bad:
        raise ValueError("not a Python variable name: %s" % ", ".join(map(str, bad)))
    odd = [k for k, v in value.items() if not finite(v)]
    if odd:
        raise ValueError("NaN, Infinity, and out-of-range floats are not allowed: %s" % ", ".join(odd))
    return value


def finite(value):
    todo = [value]
    while todo:
        v = todo.pop()
        if isinstance(v, float) and not math.isfinite(v):
            return False
        if isinstance(v, dict):
            todo.extend(v.values())
        elif isinstance(v, list):
            todo.extend(v)
    return True


def cell_source(cell):
    src = cell.get("source", "")
    return "".join(src) if isinstance(src, list) else src


def cell_tags(cell):
    return (cell.get("metadata") or {}).get("tags") or []


def set_parameters(cells, params, new_cell):
    in_form = set()
    for cell in cells:
        if cell.get("cell_type") != "code":
            continue
        src = cell_source(cell)
        lines = src.split("\n")
        param_cols = _param_comment_columns(src, lines)
        if not param_cols:
            continue
        changed = False
        for i, line in enumerate(lines):
            col = param_cols.get(i + 1)
            if col is None:
                continue
            lhs_rhs = line[:col].rstrip(" \t")
            comment = line[col:]
            m = FORM_ASSIGN.match(lhs_rhs)
            if m and m.group("name") in params:
                name = m.group("name")
                try:
                    ast.parse(m.group("value"), mode="eval")
                except SyntaxError:
                    raise ValueError(
                        "form field %s spans multiple lines and cannot be safely replaced" % name
                    ) from None
                lines[i] = "%s%s = %r  %s" % (
                    m.group("indent"),
                    name,
                    params[name],
                    comment,
                )
                in_form.add(name)
                changed = True
        if changed:
            cell["source"] = "\n".join(lines)
    rest = [k for k in params if k not in in_form]
    cells[:] = [c for c in cells if "injected-parameters" not in cell_tags(c)]
    if rest:
        param_cells = [i for i, c in enumerate(cells) if "parameters" in cell_tags(c)]
        if len(param_cells) > 1:
            raise ValueError(
                "notebook has multiple cells tagged 'parameters'; keep at most one parameters cell"
            )
        at = param_cells[0] + 1 if param_cells else 0
        cells.insert(
            at,
            new_cell("# Parameters\n" + "\n".join("%s = %r" % (k, params[k]) for k in rest)),
        )
    return sorted(in_form), rest


# ------------------------------------------------------------- run log

ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


class Echo:
    """Rate-limits carriage-return progress bars while streaming normal lines immediately."""

    def __init__(self, emit, every=10.0):
        self.emit, self.every = emit, every
        self.line = ""
        self.redrawn = False
        self.restart = False
        self.shown = None
        self.at = None

    def write(self, text, now):
        *done, rest = ANSI.sub("", text).split("\n")
        for part in done:
            line = self._apply(part)
            if line != self.shown:
                self.emit(line)
            self.line, self.redrawn, self.restart, self.shown = "", False, False, None
        self.line = self._apply(rest)
        if (
            self.redrawn
            and self.line
            and self.line != self.shown
            and (self.at is None or now - self.at >= self.every)
        ):
            self.emit(self.line)
            self.shown, self.at = self.line, now

    def flush(self):
        if self.line and self.line != self.shown:
            self.emit(self.line)
        self.line, self.redrawn, self.restart, self.shown = "", False, False, None

    def _apply(self, part):
        line = self.line
        for i, piece in enumerate(part.split("\r")):
            if i:
                self.redrawn = self.restart = True
            if piece:
                line = piece if self.restart else line + piece
                self.restart = False
        return line


def log_line(text):
    print(redact(text), flush=True)


ECHO = {"stdout": Echo(log_line), "stderr": Echo(log_line)}


def flush_echo():
    for echo in ECHO.values():
        echo.flush()


def show(msg):
    kind, content = msg.get("msg_type"), msg.get("content") or {}
    if kind == "stream":
        ECHO.get(content.get("name"), ECHO["stdout"]).write(
            content.get("text", ""), time.monotonic()
        )
    elif kind == "error":
        flush_echo()
        log_line(
            ANSI.sub("", "\n".join(content.get("traceback") or []))
            or "%s: %s" % (content.get("ename"), content.get("evalue"))
        )
    elif kind == "execute_result":
        text = (content.get("data") or {}).get("text/plain")
        if text:
            flush_echo()
            log_line(text if isinstance(text, str) else "".join(text))


# ------------------------------------------------------------- execution


def kernel_for(nb):
    from jupyter_client.kernelspec import KernelSpecManager

    wanted = (nb.metadata.get("kernelspec") or {}).get("name") or "python3"
    if wanted in KernelSpecManager().find_kernel_specs():
        return wanted
    print("requested kernel %r unavailable; falling back to python3" % wanted, flush=True)
    return "python3"


def kill_kernel():
    km = getattr(_client[0], "km", None)
    proc = getattr(getattr(km, "provisioner", None), "process", None) or getattr(km, "kernel", None)
    pid = getattr(proc, "pid", None)
    if pid:
        try:
            os.killpg(pid, signal.SIGKILL)
        except OSError:
            pass


def on_sigterm(*_):
    kill_kernel()
    try:
        status("failed", message="stopped")
    except OSError:
        pass
    os._exit(143)


def save(nb, path):
    import nbformat

    write_atomic(path, redact(nbformat.writes(nb)).encode("utf-8"))


def save_html(nb, path):
    try:
        from nbconvert import HTMLExporter

        body, _ = HTMLExporter().from_notebook_node(nb)
        write_atomic(path, redact(body).encode("utf-8"))
        return True
    except Exception as exc:
        print("HTML export skipped: %s: %s" % (type(exc).__name__, exc), flush=True)
        for stale in (path, path + ".tmp"):
            try:
                os.unlink(stale)
            except OSError:
                pass
        return False


def run_cells(nb, ipynb_path):
    from nbclient import NotebookClient
    from nbclient.exceptions import CellExecutionError, DeadKernelError

    class Client(NotebookClient):
        def process_message(self, msg, cell, cell_index):
            show(msg)
            touch_heartbeat(min_interval=HEARTBEAT_MIN_INTERVAL)
            return super().process_message(msg, cell, cell_index)

    code = [i for i, c in enumerate(nb.cells) if c.cell_type == "code" and cell_source(c).strip()]
    if not code:
        fail("the notebook has no code cells")
    total = len(code)
    os.makedirs(RUN_OUTPUTS, exist_ok=True)
    status("running", "run", "starting the kernel", progress=0.0)
    touch_heartbeat()
    client = Client(
        nb,
        timeout=None,
        startup_timeout=180,
        kernel_name=kernel_for(nb),
        resources={"metadata": {"path": RUN_OUTPUTS}},
    )
    _client[0] = client
    with client.setup_kernel():
        touch_heartbeat()
        for n, index in enumerate(code, 1):
            first = cell_source(nb.cells[index]).strip().split("\n", 1)[0]
            status("running", "run", "cell %d of %d" % (n, total), progress=(n - 1) / total)
            log_line("--- cell %d of %d: %s" % (n, total, shorten(first, 100)))
            touch_heartbeat()
            try:
                client.execute_cell(nb.cells[index], index)
            except CellExecutionError as exc:
                flush_echo()
                save(nb, ipynb_path)
                fail(
                    "cell %d of %d raised %s: %s"
                    % (n, total, exc.ename, shorten(str(exc.evalue), 300))
                )
            except DeadKernelError:
                save(nb, ipynb_path)
                fail(
                    "the kernel stopped in cell %d of %d (OOM or kernel exit)" % (n, total)
                )
            flush_echo()
            save(nb, ipynb_path)
            touch_heartbeat()
        client.set_widgets_metadata()
        try:
            info = client.wait_for_reply(client.kc.kernel_info())
            nb.metadata["language_info"] = info["content"]["language_info"]
        except Exception:
            pass
    _client[0] = None
    save(nb, ipynb_path)
    touch_heartbeat()
    return total


# ------------------------------------------------------------- results server


def _confined_open(root_dir, target_path):
    """Open a regular file or verify a directory strictly within root_dir without following symlinks."""
    root_real = os.path.realpath(root_dir)
    rel = os.path.relpath(os.path.abspath(target_path), os.path.abspath(root_dir))
    if rel == ".." or rel.startswith(".." + os.sep):
        raise PermissionError("path escapes outputs root")
    dir_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    file_flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    dir_fd = os.open(root_real, dir_flags)
    try:
        if rel == ".":
            return ("dir", root_real, None)
        parts = [p for p in rel.split(os.sep) if p and p != "."]
        cur_real = root_real
        for part in parts[:-1]:
            if part == "..":
                raise PermissionError("path traversal rejected")
            next_fd = os.open(part, dir_flags, dir_fd=dir_fd)
            os.close(dir_fd)
            dir_fd = next_fd
            cur_real = os.path.join(cur_real, part)
        leaf = parts[-1]
        if leaf == "..":
            raise PermissionError("path traversal rejected")
        leaf_path = os.path.join(cur_real, leaf)
        st = os.lstat(leaf_path)
        import stat as _stat

        if _stat.S_ISLNK(st.st_mode):
            raise PermissionError("symlinks are not served")
        if _stat.S_ISDIR(st.st_mode):
            # Confirm via O_NOFOLLOW + O_DIRECTORY open
            sub_fd = os.open(leaf, dir_flags, dir_fd=dir_fd)
            os.close(sub_fd)
            return ("dir", leaf_path, None)
        if not _stat.S_ISREG(st.st_mode):
            raise PermissionError("only regular files are served")
        fd = os.open(leaf, file_flags, dir_fd=dir_fd)
        fst = os.fstat(fd)
        if not _stat.S_ISREG(fst.st_mode):
            os.close(fd)
            raise PermissionError("not a regular file")
        return ("file", leaf_path, os.fdopen(fd, "rb"))
    finally:
        os.close(dir_fd)


class ResultsHandler(http.server.SimpleHTTPRequestHandler):
    """Serves only this run's isolated outputs directory on 127.0.0.1 with strict sandbox CSP and symlink confinement."""

    def end_headers(self):
        self.send_header(
            "Content-Security-Policy",
            "sandbox allow-scripts allow-popups allow-downloads",
        )
        self.send_header("X-Content-Type-Options", "nosniff")
        super().end_headers()

    def list_directory(self, path):
        import html as _html
        import io as _io

        try:
            root_real = os.path.realpath(self.directory)
            dir_real = os.path.realpath(path)
            if dir_real != root_real and not dir_real.startswith(root_real + os.sep):
                self.send_error(403, "Forbidden")
                return None
            entries = sorted(os.listdir(dir_real), key=lambda a: a.lower())
        except OSError:
            self.send_error(404, "Not found")
            return None
        display = _html.escape(urllib.parse.unquote(self.path), quote=False)
        rows = []
        for name in entries:
            full = os.path.join(dir_real, name)
            if os.path.islink(full):
                continue
            disp = name + ("/" if os.path.isdir(full) else "")
            href = urllib.parse.quote(name, errors="surrogatepass") + ("/" if os.path.isdir(full) else "")
            rows.append(f'<li><a href="{href}">{_html.escape(disp, quote=False)}</a></li>')
        body = (
            f"<!doctype html><html><head><meta charset='utf-8'><title>Outputs {display}</title></head>"
            f"<body><h2>Outputs {display}</h2><ul>{''.join(rows)}</ul></body></html>"
        ).encode("utf-8", errors="replace")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        return _io.BytesIO(body)

    def send_head(self):
        raw_path = self.translate_path(self.path)
        try:
            kind, resolved, fh = _confined_open(self.directory, raw_path)
        except PermissionError:
            self.send_error(403, "Forbidden")
            return None
        except FileNotFoundError:
            self.send_error(404, "File not found")
            return None
        except OSError:
            self.send_error(404, "Not found")
            return None
        if kind == "dir":
            parts = urllib.parse.urlsplit(self.path)
            if not parts.path.endswith("/"):
                self.send_response(301)
                self.send_header("Location", parts.path + "/" + (("?" + parts.query) if parts.query else ""))
                self.send_header("Content-Length", "0")
                self.end_headers()
                return None
            return self.list_directory(resolved)
        try:
            fs = os.fstat(fh.fileno())
            self.send_response(200)
            self.send_header("Content-Type", self.guess_type(resolved))
            self.send_header("Content-Length", str(fs.st_size))
            self.send_header("Last-Modified", self.date_time_string(fs.st_mtime))
            self.end_headers()
            return fh
        except Exception:
            fh.close()
            raise

    def copyfile(self, source, outputfile):
        last = time.monotonic()
        while True:
            chunk = source.read(256 * 1024)
            if not chunk:
                return
            outputfile.write(chunk)
            if time.monotonic() - last >= 30:
                touch_heartbeat()
                last = time.monotonic()

    def _is_health(self):
        return urllib.parse.urlsplit(self.path).path == "/health"

    def do_GET(self):
        if self._is_health():
            body = b"ok"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        touch_heartbeat()
        super().do_GET()

    def do_HEAD(self):
        if self._is_health():
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", "2")
            self.end_headers()
            return
        touch_heartbeat()
        super().do_HEAD()

    def log_message(self, *_):
        pass


def results_server():
    if PORT == 8080 or not 1 <= PORT <= 65535:
        fail("VM port 8080 belongs to Colab; choose another port (1024–65535)")
    os.makedirs(RUN_OUTPUTS, exist_ok=True)
    handler = functools.partial(ResultsHandler, directory=RUN_OUTPUTS)
    try:
        return http.server.ThreadingHTTPServer(("127.0.0.1", PORT), handler)
    except OSError:
        fail("port %d is already in use on the VM; choose another port" % PORT)


# ------------------------------------------------------------- main


def main():
    os.umask(0o077)
    os.makedirs(RUN_DIR, mode=0o700, exist_ok=True)
    signal.signal(signal.SIGTERM, on_sigterm)
    if not NOTEBOOK:
        fail("missing notebook link")
    try:
        params = parse_parameters(PARAMETERS)
        url = notebook_url(NOTEBOOK)
    except ValueError as exc:
        fail(str(exc))
    server = results_server()
    for key in [k for k in os.environ if k.startswith("PLUGIN_")]:
        del os.environ[key]
    if HF_TOKEN:
        os.environ["HF_TOKEN"] = HF_TOKEN

    status("running", "fetch", "downloading %s" % shown_url(url))
    try:
        nb = parse_notebook(download(url))
    except ValueError as exc:
        fail(str(exc))
    except OSError as exc:
        fail("could not download the notebook: %s" % exc)
    name = notebook_name(url, nb.metadata)
    os.makedirs(RUN_OUTPUTS, exist_ok=True)
    ipynb_path = os.path.join(RUN_OUTPUTS, name[:-6] + ".executed.ipynb")
    if params:
        import nbformat

        def new_cell(source):
            return nbformat.v4.new_code_cell(
                source, metadata={"tags": ["injected-parameters"]}
            )

        try:
            in_form, in_cell = set_parameters(nb.cells, params, new_cell)
        except ValueError as exc:
            fail(str(exc))
        if in_form:
            log_line("form fields set: %s" % ", ".join(in_form))
        if in_cell:
            log_line("set in parameters cell: %s" % ", ".join(in_cell))

    started = time.monotonic()
    total = run_cells(nb, ipynb_path)
    took = duration(time.monotonic() - started)

    status("running", "results", "writing HTML copy", progress=0.0)
    html_path = ipynb_path[:-6] + ".html"
    outputs = {
        "notebook": name,
        "cells": total,
        "took": took,
        "outputs_dir": RUN_OUTPUTS,
        "executed_copy": ipynb_path,
    }
    if save_html(nb, html_path):
        outputs["html_copy"] = html_path
    if params:
        outputs["parameters"] = ", ".join(params)
    status(
        "ready",
        "results",
        "ran %d %s in %s; results are in %s (runtime keeps billing until stopped)"
        % (total, "cell" if total == 1 else "cells", took, RUN_OUTPUTS),
        progress=1.0,
        outputs=outputs,
    )
    server.serve_forever()


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as exc:
        fail("worker error: %s: %s" % (type(exc).__name__, exc))
