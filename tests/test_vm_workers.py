import importlib.util
import io
import os
import stat
import sys
import tarfile
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import MagicMock, Mock, mock_open, patch
from urllib.error import HTTPError


def load_asset(relative_path, env=None):
    file = Path(__file__).resolve().parents[1] / "assets" / relative_path
    spec = importlib.util.spec_from_file_location("worker_fixture", file)
    module = importlib.util.module_from_spec(spec)
    with patch.dict(os.environ, env or {}, clear=True):
        spec.loader.exec_module(module)
    return module


def make_tar_gz(path: Path, entries):
    with tarfile.open(path, "w:gz") as tf:
        for entry in entries:
            kind = entry["kind"]
            info = tarfile.TarInfo(name=entry["name"])
            if kind == "file":
                data = entry["data"]
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            elif kind == "symlink":
                info.type = tarfile.SYMTYPE
                info.linkname = entry["linkname"]
                tf.addfile(info)
            elif kind == "fifo":
                info.type = tarfile.FIFOTYPE
                tf.addfile(info)
            elif kind == "dir":
                info.type = tarfile.DIRTYPE
                tf.addfile(info)


class WorkerSafety(unittest.TestCase):
    def test_invalid_api_key_fails_before_hardware_or_downloads(self):
        worker = load_asset("plugins/llama-cpp/worker.py")
        with (
            patch.object(worker, "REPO", "fixture/repo"),
            patch.object(worker, "API_KEY", "invalid\nkey"),
            patch.object(worker.signal, "signal"),
            patch.object(worker, "detect_gpu") as gpu,
            patch.object(worker, "pick_gguf_files") as metadata,
            patch.object(worker, "download_model") as download,
            patch.object(worker, "write_status") as status,
        ):
            self.assertEqual(worker.main(), 1)
            gpu.assert_not_called()
            metadata.assert_not_called()
            download.assert_not_called()
            self.assertEqual(status.call_args.args[:2], ("failed", "detect"))

    def test_failed_cuda_warmup_never_reports_ready(self):
        worker = load_asset("plugins/llama-cpp/worker.py")
        health = MagicMock()
        health.__enter__.return_value.status = 200
        warmup = HTTPError("http://fixture.invalid", 503, "fixture", None, None)
        with tempfile.TemporaryDirectory() as directory, ExitStack() as cleanup:
            settings = {
                "REPO": "fixture/repo",
                "RUN_DIR": directory,
                "detect_gpu": Mock(return_value=("Fixture GPU", 16000)),
                "pick_gguf_files": Mock(return_value={"quant": "Q4", "files": []}),
                "ensure_llama_server": Mock(return_value="fixture-server"),
                "download_model": Mock(return_value="fixture.gguf"),
                "serve_until_exit": Mock(),
                "write_status": Mock(),
                "HTTP": Mock(open=Mock(side_effect=[health, warmup])),
            }
            for name, replacement in settings.items():
                cleanup.enter_context(patch.object(worker, name, replacement))
            cleanup.enter_context(patch.object(worker.signal, "signal"))
            cleanup.enter_context(patch.object(worker.os, "umask"))
            cleanup.enter_context(patch.object(worker.socket, "socket"))
            process = cleanup.enter_context(patch.object(worker.subprocess, "Popen"))
            process.return_value.poll.return_value = None
            self.assertEqual(worker.main(), 1)
            calls = [call.args for call in worker.write_status.call_args_list]
            self.assertFalse(any(call[0] == "ready" for call in calls))
            self.assertEqual(calls[-1][:2], ("failed", "warmup"))
            self.assertIn("HTTP 503", calls[-1][3])
            worker.serve_until_exit.assert_not_called()
            process.return_value.terminate.assert_called_once()

    def test_watchdog_runtime_url_ipv4_and_port_allowlist_b09(self):
        script = load_asset("watchdog.py")
        # Valid Colab bridge private IPv4 addresses on port 8011
        self.assertEqual(
            script.runtime_url("172.16.0.1:8011"),
            "http://172.16.0.1:8011/unassign",
        )
        self.assertEqual(
            script.runtime_url("172.28.0.12:8011"),
            "http://172.28.0.12:8011/unassign",
        )
        self.assertEqual(
            script.runtime_url("172.31.255.254:8011"),
            "http://172.31.255.254:8011/unassign",
        )
        # Adversarial / out-of-range / wrong-port / non-IPv4 rejections
        for bad in [
            "",
            "172.15.255.255:8011",
            "172.32.0.1:8011",
            "127.0.0.1:8011",
            "169.254.169.254:8011",
            "10.0.0.1:8011",
            "192.168.1.1:8011",
            "172.28.0.12:8080",
            "172.28.0.12:8012",
            "172.28.0.12",
            "172.28.0.12:8011:extra",
            "localhost:8011",
            "http://172.28.0.12:8011",
            "[::1]:8011",
            " 172.28.0.12:8011",
            "172.28.0.12:8011\n",
            "172.28.0.12:8011/../../x",
        ]:
            self.assertIsNone(script.runtime_url(bad), f"expected None for {bad!r}")

    def test_watchdog_valid_config_rejects_booleans_nan_and_bad_instances_b09(self):
        script = load_asset("watchdog.py")
        good = {
            "instance": "inst-01",
            "cancelled": False,
            "deadline_epoch": 1796003600,
            "idle_timeout_s": None,
            "started": 1796000000,
            "grace_s": 0,
        }
        self.assertTrue(script.valid_config(good, "inst-01"))
        for mut in [
            {"cancelled": True},
            {"instance": "other"},
            {"deadline_epoch": None, "idle_timeout_s": None},
            {"deadline_epoch": float("nan")},
            {"deadline_epoch": float("inf")},
            {"deadline_epoch": True},  # bool is subclass of int in Python!
            {"started": 0},
            {"grace_s": -1},
        ]:
            cfg = dict(good)
            cfg.update(mut)
            self.assertFalse(script.valid_config(cfg, "inst-01"), f"accepted {mut!r}")
        self.assertFalse(script.valid_config(good, "../evil"))

    def test_watchdog_rechecks_cancellation_and_policy_before_each_release_attempt_b09(self):
        script = load_asset("watchdog.py")
        watchdog = script.Watchdog("fixture.json", "fixture")
        watchdog.release_url = "http://172.28.0.12:8011/unassign"
        watchdog.config = {"instance": "fixture", "cancelled": True}
        with patch.object(watchdog, "load"), patch.object(watchdog, "http") as http:
            self.assertFalse(watchdog.release("deadline", lambda: True))
            http.open.assert_not_called()

        # Attempt 1 gets HTTP 500; before attempt 2, policy is cancelled -> must stop retrying
        states = iter([
            {"instance": "fixture", "cancelled": False, "deadline_epoch": 100},
            {"instance": "fixture", "cancelled": True, "deadline_epoch": 100},
        ])
        resp500 = MagicMock()
        resp500.__enter__.return_value.status = 500

        def load_next():
            watchdog.config = next(states)

        with (
            patch.object(watchdog, "load", side_effect=load_next),
            patch.object(watchdog, "log"),
            patch.object(script.time, "sleep"),
            patch.object(watchdog, "http") as http,
        ):
            http.open.return_value = resp500
            self.assertFalse(watchdog.release("deadline", lambda: True))
            self.assertEqual(http.open.call_count, 1)

    def test_watchdog_resumes_when_candidate_activation_rolls_back(self):
        script = load_asset("watchdog.py")
        watchdog = script.Watchdog("fixture.json", "original")
        watchdog.release_url = "http://fixture.invalid/unassign"
        original = {"instance": "original", "deadline_epoch": 1}
        policies = iter([original, {"instance": "candidate"}, original])

        def load():
            watchdog.config = next(policies)

        with (
            patch.object(watchdog, "load", side_effect=load),
            patch.object(watchdog, "log"),
            patch("builtins.open", mock_open()),
            patch.object(script.fcntl, "flock") as lock,
            patch.object(watchdog, "release", return_value=True) as release,
        ):
            self.assertEqual(watchdog.run(), 0)
            lock.assert_called_once()
            self.assertEqual(lock.call_args.args[1], script.fcntl.LOCK_SH)
            self.assertEqual(release.call_args.args[0], "deadline")

    def test_worker_open_https_scopes_hf_token_per_hop_and_blocks_bad_redirects_b10(self):
        worker = load_asset("plugins/llama-cpp/worker.py")
        seen_requests = []
        ok_resp = MagicMock()
        synth_tok = "hf_" + "per_hop_fixture_secret"

        def fake_open(req, timeout=30):
            seen_requests.append((req.full_url, dict(req.header_items())))
            if len(seen_requests) == 1:
                hdrs = {"Location": "https://cdn-lfs-us-1.hf.co/blobs/model.gguf"}
                raise HTTPError(req.full_url, 302, "Found", hdrs, None)
            return ok_resp

        with patch.object(worker, "HTTP", Mock(open=Mock(side_effect=fake_open))):
            resp = worker.open_https(
                "https://huggingface.co/org/repo/resolve/main/model.gguf",
                worker.hf_host,
                hf_token=synth_tok,
            )
            self.assertIs(resp, ok_resp)

        self.assertEqual(len(seen_requests), 2)
        self.assertEqual(
            seen_requests[0][1].get("Authorization"),
            f"Bearer {synth_tok}",
            "first hop to huggingface.co must carry Authorization",
        )
        self.assertNotIn(
            "Authorization",
            seen_requests[1][1],
            "B10 FAIL: redirect hop to *.hf.co must NOT receive Authorization header",
        )

        # Redirect to non-allowlisted host MUST fail closed
        def evil_redirect(req, timeout=30):
            raise HTTPError(
                req.full_url, 302, "Found", {"Location": "https://evil.invalid/steal"}, None
            )

        with patch.object(worker, "HTTP", Mock(open=Mock(side_effect=evil_redirect))):
            with self.assertRaises(RuntimeError):
                worker.open_https(
                    "https://huggingface.co/org/repo/resolve/main/model.gguf",
                    worker.hf_host,
                    hf_token=synth_tok,
                )

        # Non-HTTPS, non-443 port, userinfo, control/whitespace/backslash URLs MUST fail closed
        for bad_url in [
            "http://huggingface.co/model.gguf",
            "https://huggingface.co:8443/model.gguf",
            "https://user:pass@huggingface.co/model.gguf",
            "https://huggingface.co/model.gguf\r\nX-Inject: 1",
            "https://huggingface.co/a\\b",
            "https://127.0.0.1/model.gguf",
        ]:
            with self.assertRaises(RuntimeError, msg=f"B10 FAIL: accepted {bad_url!r}"):
                worker.open_https(bad_url, worker.hf_host, hf_token=synth_tok)

    def test_worker_archive_files_bounded_extraction_and_path_traversal_rejection_b10(self):
        worker = load_asset("plugins/llama-cpp/worker.py")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # 1. Valid archive: llama-server (0700), libggml.so.1 (0600), libggml.so -> libggml.so.1 (hardlink)
            good_tar = root / "good.tar.gz"
            make_tar_gz(
                good_tar,
                [
                    {"kind": "dir", "name": "bin"},
                    {"kind": "file", "name": "bin/llama-server", "data": b"#!/bin/sh\necho ok\n"},
                    {"kind": "file", "name": "bin/libggml.so.1", "data": b"ELF-LIB"},
                    {"kind": "symlink", "name": "bin/libggml.so", "linkname": "libggml.so.1"},
                    {"kind": "file", "name": "bin/README.txt", "data": b"ignored"},
                ],
            )
            out_ok = root / "out_ok"
            out_ok.mkdir()
            worker.archive_files(good_tar, out_ok)
            self.assertEqual(stat.S_IMODE((out_ok / "llama-server").stat().st_mode), 0o700)
            self.assertEqual(stat.S_IMODE((out_ok / "libggml.so.1").stat().st_mode), 0o600)
            self.assertFalse((out_ok / "libggml.so").is_symlink())
            self.assertEqual((out_ok / "libggml.so").read_bytes(), b"ELF-LIB")
            self.assertFalse((out_ok / "README.txt").exists())

            # 2. Adversarial archives: .. traversal, absolute path, backslash, symlink llama-server,
            #    symlink escape, duplicate library, FIFO member
            bad_cases = [
                ("traversal", [{"kind": "file", "name": "../llama-server", "data": b"x"}]),
                ("abs_path", [{"kind": "file", "name": "/tmp/llama-server", "data": b"x"}]),
                ("backslash", [{"kind": "file", "name": "a\\llama-server", "data": b"x"}]),
                ("sym_bin", [{"kind": "symlink", "name": "llama-server", "linkname": "libfoo.so"}]),
                (
                    "sym_escape",
                    [
                        {"kind": "file", "name": "liba.so.1", "data": b"x"},
                        {"kind": "symlink", "name": "liba.so", "linkname": "../../etc/passwd"},
                    ],
                ),
                (
                    "dup_lib",
                    [
                        {"kind": "file", "name": "a/libdup.so", "data": b"1"},
                        {"kind": "file", "name": "b/libdup.so", "data": b"2"},
                    ],
                ),
                ("fifo", [{"kind": "fifo", "name": "pipe"}]),
            ]
            for label, entries in bad_cases:
                tpath = root / f"bad_{label}.tar.gz"
                make_tar_gz(tpath, entries)
                dest = root / f"dest_{label}"
                dest.mkdir()
                with self.assertRaises(RuntimeError, msg=f"B10 FAIL: accepted archive {label}"):
                    worker.archive_files(tpath, dest)

            # 3. MAX_EXPANDED overflow fails closed
            with patch.object(worker, "MAX_EXPANDED", 4):
                big_tar = root / "big.tar.gz"
                make_tar_gz(
                    big_tar, [{"kind": "file", "name": "llama-server", "data": b"0123456789"}]
                )
                dest_big = root / "dest_big"
                dest_big.mkdir()
                with self.assertRaises(RuntimeError):
                    worker.archive_files(big_tar, dest_big)

    def test_llama_cpp_extra_args_mmproj_gguf_metadata_and_tags(self):
        worker = load_asset("plugins/llama-cpp/worker.py")
        # Valid extra_args pass through
        self.assertEqual(
            worker.parse_extra_args("--flash-attn --threads 4"),
            ["--flash-attn", "--threads", "4"],
        )
        # Disallowed server binding / auth overrides fail closed (including underscore forms, CWE-88)
        for bad in [
            "--host 0.0.0.0",
            "--port=9000",
            "--api-key secret",
            "--api_key secret",
            "--api_key=secret",
            "--api-key-file /etc/passwd",
            "--api_key_file=/etc/passwd",
            "--ssl-key-file /tmp/k",
            "--ssl_key_file /tmp/k",
        ]:
            with self.assertRaises(RuntimeError, msg=f"expected rejection for {bad}"):
                worker.parse_extra_args(bad)

        # pick_mmproj selects matching precision, allows auto/none when empty, and rejects missing explicit choice
        mm = [
            ("mmproj-F16.gguf", 500_000_000),
            ("mmproj-BF16.gguf", 480_000_000),
            ("mmproj-Q8_0.gguf", 260_000_000),
        ]
        self.assertEqual(worker.pick_mmproj(mm, "auto")[0], "mmproj-F16.gguf")
        self.assertEqual(worker.pick_mmproj(mm, "Q8_0")[0], "mmproj-Q8_0.gguf")
        self.assertIsNone(worker.pick_mmproj(mm, "none"))
        self.assertIsNone(worker.pick_mmproj([], "auto"))
        self.assertIsNone(worker.pick_mmproj([], "none"))
        with self.assertRaises(RuntimeError):
            worker.pick_mmproj([], "Q8_0")

        # Per-candidate GGUF header metadata is used instead of reusing the smallest variant's header
        tree = [
            {"type": "file", "path": "model-Q8_0.gguf", "size": 4 * 1024**3},
            {"type": "file", "path": "model-Q4_K_M.gguf", "size": 2 * 1024**3},
        ]
        headers_by_path = {
            "model-Q8_0.gguf": {
                "general.architecture": "qwen3",
                "qwen3.block_count": 32,
                "qwen3.attention.head_count_kv": 8,
                "qwen3.attention.key_length": 128,
                "qwen3.context_length": 16384,
                "qwen3.nextn_predict_layers": 1,
            },
            "model-Q4_K_M.gguf": {
                "general.architecture": "qwen3",
                "qwen3.block_count": 32,
                "qwen3.attention.head_count_kv": 8,
                "qwen3.attention.key_length": 128,
                "qwen3.context_length": 65536,
            },
        }
        with (
            patch.object(worker, "hf_get_json", return_value=tree),
            patch.object(worker, "read_gguf_header", side_effect=lambda _r, p: headers_by_path[p]),
        ):
            picked = worker.pick_gguf_files("org/model", 24000, "Q8_0")
            self.assertEqual(picked["quant"], "Q8_0")
            self.assertEqual(picked["ctx"], 16384)
            self.assertTrue(picked["has_mtp"])

        # Synthetic GGUF v3 header metadata parsing + kv_params calculation
        import struct
        def pack_str(s: str) -> bytes:
            b = s.encode("utf-8")
            return struct.pack("<Q", len(b)) + b

        buf = bytearray(b"GGUF")
        buf += struct.pack("<IQQ", 3, 0, 5)  # version=3, tensors=0, kv_count=5
        kvs = [
            ("general.architecture", 8, pack_str("qwen3")),
            ("qwen3.block_count", 4, struct.pack("<I", 32)),
            ("qwen3.attention.head_count_kv", 4, struct.pack("<I", 8)),
            ("qwen3.attention.key_length", 4, struct.pack("<I", 128)),
            ("qwen3.context_length", 4, struct.pack("<I", 32768)),
        ]
        for k, vtype, raw in kvs:
            buf += pack_str(k) + struct.pack("<I", vtype) + raw
        meta = worker.parse_gguf_metadata(bytes(buf))
        self.assertEqual(meta["general.architecture"], "qwen3")
        self.assertEqual(meta["qwen3.block_count"], 32)
        kv_bpt, ctx_limit, mtp_layers = worker.kv_params(meta)
        self.assertEqual(ctx_limit, 32768)
        self.assertEqual(mtp_layers, 0)
        # 32 layers * 8 kv_heads * (128 + 128) * 2 bytes (f16) = 131072 bytes/token
        self.assertEqual(kv_bpt, 32 * 8 * 256 * 2)

        # resolve_llama_tags rejects bad tags and falls back for pinned
        with self.assertRaises((ValueError, RuntimeError)):
            worker.resolve_llama_tags("../bad")
        self.assertEqual(worker.resolve_llama_tags("b9999")[0], "b9999")

    def test_notebook_job_url_rewrite_params_and_redaction(self):
        nb_worker = load_asset("plugins/notebook-job/worker.py")
        # GitHub blob -> raw.githubusercontent.com
        self.assertEqual(
            nb_worker.notebook_url("https://github.com/org/repo/blob/main/dir/exp.ipynb"),
            "https://raw.githubusercontent.com/org/repo/main/dir/exp.ipynb",
        )
        # Colab GitHub link -> raw.githubusercontent.com
        self.assertEqual(
            nb_worker.notebook_url("https://colab.research.google.com/github/org/repo/blob/main/a.ipynb"),
            "https://raw.githubusercontent.com/org/repo/main/a.ipynb",
        )
        # Hugging Face blob -> resolve
        self.assertEqual(
            nb_worker.notebook_url("https://huggingface.co/org/ds/blob/main/demo.ipynb"),
            "https://huggingface.co/org/ds/resolve/main/demo.ipynb",
        )
        # Non-HTTPS rejected
        with self.assertRaises(ValueError):
            nb_worker.notebook_url("http://example.com/a.ipynb")
        with self.assertRaises(ValueError):
            nb_worker.notebook_url("file:///etc/passwd")

        # Parameters JSON validation
        self.assertEqual(nb_worker.parse_parameters('{"lr": 0.01, "epochs": 3}'), {"lr": 0.01, "epochs": 3})
        with self.assertRaises(ValueError):
            nb_worker.parse_parameters("[1, 2, 3]")
        with self.assertRaises(ValueError):
            nb_worker.parse_parameters('{"bad-ident": 1}')

        # Parameter injection updates # @param form fields (ignoring strings) and injects after tagged cell
        cells = [
            {
                "cell_type": "code",
                "metadata": {"tags": ["parameters"]},
                "source": (
                    'lr = 0.1 # @param {type:"number"}\n'
                    'msg = "keep # @param text"  # @param {type:"string"}\n'
                    'note = "literal # @param only"\n'
                    "seed = 0\n"
                ),
            }
        ]
        nb_worker.set_parameters(
            cells,
            {"lr": 0.005, "msg": "updated", "note": "injected", "seed": 42},
            lambda src: {"cell_type": "code", "metadata": {"tags": ["injected-parameters"]}, "source": src},
        )
        self.assertEqual(len(cells), 2)
        self.assertIn("lr = 0.005", cells[0]["source"])
        self.assertIn("msg = 'updated'", cells[0]["source"])
        self.assertIn('note = "literal # @param only"', cells[0]["source"])
        self.assertIn("seed = 0", cells[0]["source"])
        self.assertIn("seed = 42", cells[1]["source"])
        self.assertIn("note = 'injected'", cells[1]["source"])

        # Duplicate 'parameters'-tagged cells must fail closed when injecting parameters
        dup_cells = [
            {"cell_type": "code", "metadata": {"tags": ["parameters"]}, "source": "seed = 0\n"},
            {"cell_type": "code", "metadata": {"tags": ["parameters"]}, "source": "seed = 1\n"},
        ]
        with self.assertRaises(ValueError):
            nb_worker.set_parameters(
                dup_cells,
                {"seed": 42},
                lambda src: {"cell_type": "code", "metadata": {"tags": ["injected-parameters"]}, "source": src},
            )

        # CWE-59: _confined_open blocks symlink escapes while permitting regular files under root
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "outputs"
            root.mkdir()
            outside = Path(td) / "secret.txt"
            outside.write_text("top-secret", encoding="utf-8")
            good_file = root / "report.txt"
            good_file.write_text("ok", encoding="utf-8")
            sym_file = root / "leak.txt"
            os.symlink(outside, sym_file)
            sub_dir = Path(td) / "outside_dir"
            sub_dir.mkdir()
            (sub_dir / "nested.txt").write_text("nope", encoding="utf-8")
            sym_dir = root / "sub"
            os.symlink(sub_dir, sym_dir)

            kind, _resolved, fh = nb_worker._confined_open(str(root), str(good_file))
            self.assertEqual(kind, "file")
            with fh:
                self.assertEqual(fh.read(), b"ok")
            for escaped in (sym_file, sym_dir / "nested.txt", outside):
                with self.assertRaises((PermissionError, OSError), msg=f"CWE-59: accepted {escaped}"):
                    nb_worker._confined_open(str(root), str(escaped))

            # save_html treats write_atomic OSError as optional export failure and removes stale files
            html_path = str(root / "out.html")
            Path(html_path).write_text("partial", encoding="utf-8")
            fake_exporter = MagicMock()
            fake_exporter.return_value.from_notebook_node.return_value = ("<html>ok</html>", {})
            with (
                patch.dict(sys.modules, {"nbconvert": Mock(HTMLExporter=fake_exporter)}),
                patch.object(nb_worker, "write_atomic", side_effect=OSError("disk full")),
            ):
                self.assertFalse(nb_worker.save_html({}, html_path))
                self.assertFalse(Path(html_path).exists())

        # Secret redaction
        with patch.object(nb_worker, "SECRETS", ["top-secret-token-xyz"]):
            self.assertEqual(nb_worker.redact("got top-secret-token-xyz here"), "got *** here")

    def test_notebook_job_per_run_isolated_outputs_and_cross_run_confinement(self):
        worker_a = load_asset(
            "plugins/notebook-job/worker.py",
            env={"PLUGIN_RUN_ID": "run-alpha-1", "PLUGIN_RUN_DIR": "/root/.colab-mcp/runs/run-alpha-1"},
        )
        worker_b = load_asset(
            "plugins/notebook-job/worker.py",
            env={"PLUGIN_RUN_ID": "run-beta-2", "PLUGIN_RUN_DIR": "/root/.colab-mcp/runs/run-beta-2"},
        )
        self.assertEqual(worker_a.RUN_OUTPUTS, "/content/outputs/run-alpha-1")
        self.assertEqual(worker_b.RUN_OUTPUTS, "/content/outputs/run-beta-2")
        self.assertNotEqual(worker_a.RUN_OUTPUTS, worker_b.RUN_OUTPUTS)

        # Slug sanitization strips invalid chars, rejects '.' / '..', and falls back safely.
        self.assertEqual(worker_a.run_output_slug("run 1/2?3!", "/runs/fallback"), "run123")
        self.assertEqual(worker_a.run_output_slug("..", "/runs/from-dir/"), "from-dir")
        self.assertEqual(worker_a.run_output_slug(".", "/runs/.."), "manual")
        self.assertEqual(worker_a.run_output_slug("", ""), "manual")
        self.assertEqual(worker_a.run_output_slug("/../", "/runs/."), "manual")

        # Two concurrent runs on one VM cannot traverse or symlink across run output directories.
        with tempfile.TemporaryDirectory() as td:
            base = Path(td) / "outputs"
            run_a_dir = base / worker_a.RUN_SLUG
            run_b_dir = base / worker_b.RUN_SLUG
            run_a_dir.mkdir(parents=True)
            run_b_dir.mkdir(parents=True)
            a_file = run_a_dir / "exp.executed.ipynb"
            b_file = run_b_dir / "secret.executed.ipynb"
            a_file.write_text('{"cells": []}', encoding="utf-8")
            b_file.write_text('{"secret": true}', encoding="utf-8")
            cross_link = run_a_dir / "peek.ipynb"
            os.symlink(b_file, cross_link)

            kind, _resolved, fh = worker_a._confined_open(str(run_a_dir), str(a_file))
            self.assertEqual(kind, "file")
            with fh:
                self.assertEqual(fh.read(), b'{"cells": []}')

            for forbidden in (
                b_file,
                run_a_dir / ".." / worker_b.RUN_SLUG / "secret.executed.ipynb",
                cross_link,
            ):
                with self.assertRaises(
                    (PermissionError, OSError), msg=f"cross-run access allowed for {forbidden}"
                ):
                    worker_a._confined_open(str(run_a_dir), str(forbidden))

            # results_server serves ONLY RUN_OUTPUTS (not the shared parent OUTPUTS directory).
            captured = {}

            def fake_server(addr, handler):
                captured["addr"] = addr
                captured["directory"] = handler.keywords["directory"]
                return MagicMock()

            with (
                patch.object(worker_a, "RUN_OUTPUTS", str(run_a_dir)),
                patch.object(worker_a, "PORT", 8123),
                patch.object(worker_a.http.server, "ThreadingHTTPServer", side_effect=fake_server),
            ):
                worker_a.results_server()
            self.assertEqual(captured["addr"], ("127.0.0.1", 8123))
            self.assertEqual(captured["directory"], str(run_a_dir))

            # main() saves executed notebook/HTML inside RUN_OUTPUTS and exposes outputs_dir.
            run_dir = Path(td) / "run-meta"
            hb_file = Path(td) / "hb"
            status_calls = []

            class FakeNB(dict):
                def __init__(self):
                    super().__init__(cells=[], metadata={})
                    self.cells = []
                    self.metadata = {}

            fake_srv = MagicMock()
            with (
                patch.object(worker_a, "RUN_DIR", str(run_dir)),
                patch.object(worker_a, "RUN_OUTPUTS", str(run_a_dir)),
                patch.object(worker_a, "STATUS_FILE", str(run_dir / "status.json")),
                patch.object(worker_a, "HEARTBEAT", str(hb_file)),
                patch.object(worker_a, "NOTEBOOK", "https://example.com/train.ipynb"),
                patch.object(worker_a, "PARAMETERS", ""),
                patch.object(worker_a.signal, "signal"),
                patch.object(worker_a.os, "umask"),
                patch.object(worker_a, "results_server", return_value=fake_srv),
                patch.object(worker_a, "download", return_value=b"{}"),
                patch.object(worker_a, "parse_notebook", return_value=FakeNB()),
                patch.object(worker_a, "run_cells", return_value=2) as mock_run_cells,
                patch.object(worker_a, "save_html", return_value=True) as mock_save_html,
                patch.object(
                    worker_a,
                    "status",
                    side_effect=lambda *a, **kw: status_calls.append((a, kw)),
                ),
            ):
                worker_a.main()

            expected_ipynb = str(run_a_dir / "train.executed.ipynb")
            expected_html = str(run_a_dir / "train.executed.html")
            self.assertEqual(mock_run_cells.call_args.args[1], expected_ipynb)
            self.assertEqual(mock_save_html.call_args.args[1], expected_html)
            ready_kw = status_calls[-1][1]
            self.assertEqual(status_calls[-1][0][0], "ready")
            self.assertEqual(ready_kw["outputs"]["outputs_dir"], str(run_a_dir))
            self.assertEqual(ready_kw["outputs"]["executed_copy"], expected_ipynb)
            self.assertEqual(ready_kw["outputs"]["html_copy"], expected_html)
            fake_srv.serve_forever.assert_called_once()

    def test_notebook_job_progress_coupled_heartbeat_and_idle_safety(self):
        nb_worker = load_asset(
            "plugins/notebook-job/worker.py",
            env={"PLUGIN_RUN_ID": "run-hb-1"},
        )
        # Unconditional blind background heartbeat timer must be removed.
        self.assertFalse(hasattr(nb_worker, "heartbeat_until"))

        with tempfile.TemporaryDirectory() as td:
            hb_path = Path(td) / "heartbeat"
            run_outputs = Path(td) / "outputs" / "run-hb-1"
            status_path = Path(td) / "status.json"
            clock = [100.0]
            utime_times = []

            real_utime = os.utime

            def spy_utime(path, times=None):
                utime_times.append(clock[0])
                return real_utime(path, times)

            class FakeCell(dict):
                def __init__(self, source):
                    super().__init__(cell_type="code", source=source, metadata={})
                    self.cell_type = "code"

            class FakeNB:
                def __init__(self):
                    self.cells = [FakeCell("print('step 1')")]
                    self.metadata = {}

            captured_resources = {}

            class FakeNotebookClient:
                def __init__(self, nb, **kwargs):
                    self.nb = nb
                    self.kc = Mock(kernel_info=Mock(return_value="req-1"))
                    captured_resources.update(kwargs.get("resources") or {})

                def setup_kernel(self):
                    class _Ctx:
                        def __enter__(self_inner):
                            clock[0] = 105.0
                            return self

                        def __exit__(self_inner, *_):
                            return False

                    return _Ctx()

                def process_message(self, msg, cell, cell_index):
                    return msg

                def execute_cell(self, cell, cell_index):
                    # Cell starts at t=105 (pre-cell touch already ran at t=105).
                    # Emit iopub activity within 15s -> must be rate-limited (no touch).
                    clock[0] = 106.0
                    self.process_message(
                        {"msg_type": "stream", "content": {"name": "stdout", "text": "a\n"}},
                        cell,
                        cell_index,
                    )
                    clock[0] = 115.0
                    self.process_message(
                        {"msg_type": "stream", "content": {"name": "stdout", "text": "b\n"}},
                        cell,
                        cell_index,
                    )
                    # At t=121 (16s since last touch at 105) -> MUST touch heartbeat.
                    clock[0] = 121.0
                    self.process_message(
                        {"msg_type": "stream", "content": {"name": "stdout", "text": "c\n"}},
                        cell,
                        cell_index,
                    )
                    # At t=125 (4s since last touch at 121) -> rate-limited skip.
                    clock[0] = 125.0
                    self.process_message(
                        {"msg_type": "stream", "content": {"name": "stdout", "text": "d\n"}},
                        cell,
                        cell_index,
                    )
                    # Silent deadlock / idle period (t=125 -> t=500 with NO iopub activity):
                    # zero heartbeat touches occur while stalled!
                    before_stall = len(utime_times)
                    clock[0] = 500.0
                    assert len(utime_times) == before_stall

                def set_widgets_metadata(self):
                    pass

                def wait_for_reply(self, _):
                    return {"content": {"language_info": {"name": "python"}}}

            fake_nbclient = Mock(NotebookClient=FakeNotebookClient)
            fake_exc = Mock(CellExecutionError=RuntimeError, DeadKernelError=RuntimeError)
            fake_ksm = Mock(
                KernelSpecManager=Mock(
                    return_value=Mock(find_kernel_specs=Mock(return_value={"python3": "/k"}))
                )
            )
            fake_nbformat = Mock(writes=Mock(return_value='{"cells": []}'))

            with (
                patch.object(nb_worker, "HEARTBEAT", str(hb_path)),
                patch.object(nb_worker, "RUN_OUTPUTS", str(run_outputs)),
                patch.object(nb_worker, "STATUS_FILE", str(status_path)),
                patch.object(nb_worker.time, "monotonic", side_effect=lambda: clock[0]),
                patch.object(nb_worker.os, "utime", side_effect=spy_utime),
                patch.dict(
                    sys.modules,
                    {
                        "nbclient": fake_nbclient,
                        "nbclient.exceptions": fake_exc,
                        "jupyter_client": Mock(),
                        "jupyter_client.kernelspec": fake_ksm,
                        "nbformat": fake_nbformat,
                    },
                ),
            ):
                nb_worker._last_heartbeat[0] = None
                total = nb_worker.run_cells(FakeNB(), str(run_outputs / "out.executed.ipynb"))

            self.assertEqual(total, 1)
            self.assertEqual(captured_resources, {"metadata": {"path": str(run_outputs)}})
            self.assertTrue(hb_path.exists())
            # Touches: kernel start (100), kernel ready (105), pre-cell (105),
            # rate-limited iopub (121), post-cell checkpoint (500), final save (500).
            # Crucially NO touches at 106, 115, 125, or during the silent stall.
            self.assertEqual(utime_times, [100.0, 105.0, 105.0, 121.0, 500.0, 500.0])

            # Download prefers read1(256 KiB) for partial chunks and refreshes heartbeat (>= 15s).
            utime_times.clear()
            nb_worker._last_heartbeat[0] = None
            clock[0] = 600.0
            read1_sizes = []
            read1_seq = iter([b"p1", b"p2", b"p3", b""])

            class FakeRead1Response:
                def __enter__(self):
                    return self

                def __exit__(self, *_):
                    return False

                def read1(self, size):
                    read1_sizes.append(size)
                    val = next(read1_seq)
                    if val == b"p2":
                        clock[0] = 605.0  # < 15s -> skipped
                    elif val == b"p3":
                        clock[0] = 620.0  # >= 15s -> touched
                    return val

                def read(self, _size):
                    raise AssertionError("download must prefer read1 over read when available")

            fake_opener = Mock(open=Mock(return_value=FakeRead1Response()))
            with (
                patch.object(nb_worker, "HEARTBEAT", str(hb_path)),
                patch.object(nb_worker.time, "monotonic", side_effect=lambda: clock[0]),
                patch.object(nb_worker.os, "utime", side_effect=spy_utime),
                patch.object(nb_worker.urllib.request, "build_opener", return_value=fake_opener),
            ):
                payload = nb_worker.download("https://example.com/a.ipynb")
            self.assertEqual(payload, b"p1p2p3")
            self.assertEqual(read1_sizes, [256 * 1024] * 4)
            self.assertEqual(utime_times, [600.0, 620.0])

            # Fallback to read(65536) when response has no callable read1, keeping byte & heartbeat limits.
            utime_times.clear()
            nb_worker._last_heartbeat[0] = None
            clock[0] = 700.0
            read_sizes = []
            chunk_seq = iter([b"part1", b"part2", b"part3", b""])

            class FakeReadOnlyResponse:
                def __enter__(self):
                    return self

                def __exit__(self, *_):
                    return False

                def read(self, size):
                    read_sizes.append(size)
                    val = next(chunk_seq)
                    if val == b"part2":
                        clock[0] = 705.0  # < 15s -> skipped
                    elif val == b"part3":
                        clock[0] = 720.0  # >= 15s -> touched
                    return val

            fake_opener = Mock(open=Mock(return_value=FakeReadOnlyResponse()))
            with (
                patch.object(nb_worker, "HEARTBEAT", str(hb_path)),
                patch.object(nb_worker.time, "monotonic", side_effect=lambda: clock[0]),
                patch.object(nb_worker.os, "utime", side_effect=spy_utime),
                patch.object(nb_worker.urllib.request, "build_opener", return_value=fake_opener),
            ):
                payload = nb_worker.download("https://example.com/b.ipynb")
            self.assertEqual(payload, b"part1part2part3")
            self.assertEqual(read_sizes, [65536] * 4)
            self.assertEqual(utime_times, [700.0, 720.0])

            # Byte limit is still enforced on read1 partial chunks.
            class FakeHugeRead1Response:
                def __enter__(self):
                    return self

                def __exit__(self, *_):
                    return False

                def read1(self, _size):
                    return b"x" * 16

            with (
                patch.object(nb_worker, "HEARTBEAT", str(hb_path)),
                patch.object(nb_worker, "MAX_NOTEBOOK_BYTES", 20),
                patch.object(
                    nb_worker.urllib.request,
                    "build_opener",
                    return_value=Mock(open=Mock(return_value=FakeHugeRead1Response())),
                ),
            ):
                with self.assertRaises(ValueError):
                    nb_worker.download("https://example.com/huge.ipynb")

            # /health GET and HEAD probes must NOT touch heartbeat.
            utime_times.clear()
            handler = nb_worker.ResultsHandler.__new__(nb_worker.ResultsHandler)
            handler.path = "/health"
            handler.send_response = Mock()
            handler.send_header = Mock()
            handler.end_headers = Mock()
            handler.wfile = io.BytesIO()
            with (
                patch.object(nb_worker, "HEARTBEAT", str(hb_path)),
                patch.object(nb_worker.os, "utime", side_effect=spy_utime),
            ):
                handler.do_GET()
                handler.do_HEAD()
            self.assertEqual(utime_times, [])


if __name__ == "__main__":
    unittest.main()
