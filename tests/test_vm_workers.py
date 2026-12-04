import importlib.util
import io
import os
import stat
import tarfile
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import MagicMock, Mock, mock_open, patch
from urllib.error import HTTPError


def load_asset(relative_path):
    file = Path(__file__).resolve().parents[1] / "assets" / relative_path
    spec = importlib.util.spec_from_file_location("worker_fixture", file)
    module = importlib.util.module_from_spec(spec)
    with patch.dict(os.environ, {}, clear=True):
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


if __name__ == "__main__":
    unittest.main()
