"""Unit tests for CamCore release integration in NiYien Control Center."""

from __future__ import annotations

import hashlib
import os
import threading
import time
import types
import unittest
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

import requests

from distribution.control_center.backend import camcore as camcore_ops
from distribution.control_center.backend import pan123 as pan123_ops
from distribution.control_center.backend.api import Api


class TestCamCorePublishHelpers(unittest.TestCase):
    def test_infer_camcore_version_from_filenames(self):
        self.assertEqual(
            camcore_ops.infer_camcore_version("CamCore_0.2.0_x64-setup.exe"),
            "0.2.0",
        )
        self.assertEqual(
            camcore_ops.infer_camcore_version("CamCore_1.3.4_universal.dmg"),
            "1.3.4",
        )
        self.assertEqual(camcore_ops.infer_camcore_version("unrelated.bin"), "")

    def test_wrap_windows_exe_for_pan123_produces_single_entry_zip(self):
        with TemporaryDirectory() as td:
            root = Path(td)
            exe = root / "CamCore_0.2.0_x64-setup.exe"
            exe.write_bytes(b"MZ-TEST-INSTALLER")
            wrapped = camcore_ops.wrap_windows_exe_for_pan123(exe, root)
            self.assertEqual(wrapped.name, "CamCore_0.2.0_x64-setup.zip")
            with zipfile.ZipFile(wrapped, "r") as zf:
                self.assertEqual(zf.namelist(), ["CamCore_0.2.0_x64-setup.exe"])
                self.assertEqual(zf.read("CamCore_0.2.0_x64-setup.exe"), b"MZ-TEST-INSTALLER")

    def test_build_camcore_release_policy_preserves_targets_and_dual_routes(self):
        policy = camcore_ops.build_camcore_release_policy(
            version="v0.2.0",
            exe_name="CamCore_0.2.0_x64-setup.exe",
            exe_size=7172176,
            exe_sha256="A" * 64,
            win_cn_zip_name="CamCore_0.2.0_x64-setup.zip",
            dmg_name="CamCore_0.2.0_universal.dmg",
            dmg_size=12290085,
            dmg_sha256="B" * 64,
            existing_targets={"panasonic_dc_s5_v290": {"fw_version": "2.90"}},
        )
        self.assertEqual(policy["schema_version"], "camcore.release_policy.v1")
        inst = policy["installer"]
        self.assertEqual(inst["version"], "0.2.0")
        self.assertEqual(inst["cn_tag"], "camcore-v0.2.0")
        self.assertEqual(inst["github_tag"], "v0.2.0")
        self.assertEqual(inst["platforms"]["windows"]["cn_path"], "CamCore_0.2.0_x64-setup.zip")
        self.assertEqual(inst["platforms"]["windows"]["github_asset"], "CamCore_0.2.0_x64-setup.exe")
        self.assertEqual(inst["platforms"]["macos"]["cn_path"], "CamCore_0.2.0_universal.dmg")
        self.assertEqual(policy["targets"]["panasonic_dc_s5_v290"]["fw_version"], "2.90")

    def test_control_center_ui_exposes_camcore_view(self):
        cc_dir = Path(__file__).resolve().parents[1]
        html = (cc_dir / "frontend" / "index.html").read_text(encoding="utf-8")
        js = (cc_dir / "frontend" / "app.js").read_text(encoding="utf-8")
        self.assertIn('data-view="camcore"', html)
        self.assertIn('id="cc-publish-btn"', html)
        self.assertIn("publish_camcore_release", js)
        # Progress panel fed by the shared TASKS poll, with cancel.
        for elem_id in ("cc-progress-panel", "cc-cancel-btn", "cc-phase-line",
                        "cc-progress-bar", "cc-log"):
            self.assertIn(f'id="{elem_id}"', html)
        cc_js = js[js.index("cc-publish-btn"):]
        self.assertIn("poll_publish_progress", cc_js)
        self.assertIn("cancel_publish", cc_js)


class _RecordingReporter:
    def __init__(self):
        self.events = []

    def status(self, message):
        self.events.append({"type": "status", "message": message})

    def log(self, message):
        self.events.append({"type": "log", "message": message})

    def progress(self, **payload):
        self.events.append({"type": "progress", **payload})

    def of(self, kind):
        return [e for e in self.events if e["type"] == kind]


class _UploadSink(BaseHTTPRequestHandler):
    received = {}

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        type(self).received = {"length": length, "sha": hashlib.sha256(body).hexdigest(),
                               "chunked": self.headers.get("Transfer-Encoding")}
        self.send_response(201)
        self.end_headers()

    def log_message(self, *args):
        pass


class TestCamCorePublishProgress(unittest.TestCase):
    """Progress, logs and cancel of the CamCore publish (runs in TASKS)."""

    def _serve(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), _UploadSink)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_address[1]}/upload"

    def test_progress_reader_streams_whole_file_with_content_length(self):
        url = self._serve()
        payload = os.urandom(5 * 512 * 1024 + 123)
        rep = _RecordingReporter()
        with TemporaryDirectory() as td, \
                mock.patch.object(camcore_ops._ByteProgress, "STEP_S", 3600), \
                mock.patch.dict(os.environ, {"NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}):
            path = Path(td) / "a.bin"
            path.write_bytes(payload)
            prog = camcore_ops._ByteProgress(rep, lambda: None, phase="github", label="a.bin", total=len(payload))
            with path.open("rb") as fh:
                resp = requests.post(url, data=camcore_ops._ProgressReader(fh, len(payload), prog),
                                     timeout=30, proxies={"http": None, "https": None})
            prog.finish(len(payload))
        self.assertEqual(resp.status_code, 201)
        self.assertEqual(_UploadSink.received["length"], len(payload))
        self.assertEqual(_UploadSink.received["sha"], hashlib.sha256(payload).hexdigest())
        self.assertIsNone(_UploadSink.received["chunked"])
        events = rep.of("progress")
        self.assertLessEqual(len(events), len(payload) // camcore_ops._ByteProgress.STEP_BYTES + 1)
        self.assertGreaterEqual(len(events), 2)
        self.assertEqual([e["current"] for e in events], sorted(e["current"] for e in events))
        self.assertEqual((events[-1]["current"], events[-1]["total"]), (len(payload), len(payload)))
        self.assertTrue(all(e["mode"] == "bytes" and e["phase"] == "github" for e in events))

    def test_cancel_inside_upload_body_escapes_requests(self):
        url = self._serve()
        reads = []

        def check_cancel():
            reads.append(1)
            if len(reads) > 1:
                raise camcore_ops.PublishCancelled()

        with TemporaryDirectory() as td:
            path = Path(td) / "a.bin"
            path.write_bytes(b"x" * (256 * 1024))
            prog = camcore_ops._ByteProgress(_RecordingReporter(), check_cancel, phase="github",
                                             label="a.bin", total=256 * 1024)
            with path.open("rb") as fh, self.assertRaises(camcore_ops.PublishCancelled):
                requests.post(url, data=camcore_ops._ProgressReader(fh, 256 * 1024, prog),
                              timeout=30, proxies={"http": None, "https": None})

    # ---- whole publish with the network parts faked ----

    def _fakes(self, *, cancel_after_slices=None):
        state = {"slices": 0, "upserts": [], "redeploys": 0, "uploaded": []}
        module = types.SimpleNamespace()

        def orig_log(message):
            raise AssertionError("original emit_log must be swapped out during the upload")

        def orig_progress(**kwargs):
            raise AssertionError("original emit_progress must be swapped out during the upload")

        module.emit_log, module.emit_progress = orig_log, orig_progress
        module.originals = (orig_log, orig_progress)

        class FakeUploader:
            def __init__(self, cid, secret, root_id):
                state["root_id"] = root_id

            def ensure_release_dir(self, name):
                module.emit_log(f"123 target dir created: name={name}")
                return 42

            def upload_file(self, parent_id, local_path, remote_name=None):
                for i in range(1, 4):
                    state["slices"] += 1
                    module.emit_progress(phase="upload", label=local_path.name,
                                         message="upload slices", current=i, total=3)
                state["uploaded"].append(remote_name)
                return 7

        module.Pan123Client = FakeUploader

        class FakeVercel:
            def __init__(self, **kwargs):
                pass

            def list_envs_decrypted(self):
                return {}

            def upsert_envs(self, envs):
                state["upserts"].append(envs)

            def redeploy_production(self):
                state["redeploys"] += 1

        def fake_download(cfg, run_id, dest_dir, *, reporter=None, check_cancel=None):
            exe = dest_dir / "CamCore_0.9.1_x64-setup.exe"
            dmg = dest_dir / "CamCore_0.9.1_universal.dmg"
            exe.write_bytes(b"MZ" * 100)
            dmg.write_bytes(b"DMG" * 100)
            return exe, dmg

        def fake_github(cfg, *, tag, files, notes, reporter=None, check_cancel=None):
            state["github"] = [p.name for p in files]
            return f"https://example.invalid/{tag}"

        cancelled = (lambda: state["slices"] >= cancel_after_slices) if cancel_after_slices else None
        patches = [
            mock.patch.object(camcore_ops, "_download_run_installers", fake_download),
            mock.patch.object(camcore_ops, "_publish_github_release", fake_github),
            mock.patch.object(camcore_ops, "_load_pan123_uploader_module", lambda: module),
            mock.patch.object(camcore_ops, "VercelClient", FakeVercel),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)
        cfg = {"pan123_client_id": "id", "pan123_client_secret": "s", "pan123_releases_root_id": "9"}
        return state, module, cfg, cancelled

    def test_publish_reports_steps_and_slice_progress_then_writes_vercel_once(self):
        state, module, cfg, _ = self._fakes()
        rep = _RecordingReporter()
        summary = camcore_ops.publish_camcore_release(cfg, run_id="123", reporter=rep)
        self.assertEqual([e["message"] for e in rep.of("status")],
                         ["1/4 下载构建产物", "2/4 上传 GitHub Release", "3/4 上传 123 云盘", "4/4 更新官网下载信息"])
        slices = [e for e in rep.of("progress") if e["phase"] == "pan123"]
        self.assertEqual([(e["current"], e["total"]) for e in slices], [(1, 3), (2, 3), (3, 3)] * 2)
        self.assertTrue(all(e["mode"] == "slices" for e in slices))
        self.assertTrue(any(e["message"].startswith("[123] 123 target dir created") for e in rep.of("log")))
        self.assertEqual(state["uploaded"], ["CamCore_0.9.1_x64-setup.zip", "CamCore_0.9.1_universal.dmg"])
        self.assertEqual(len(state["upserts"]), 1)
        self.assertIn('"version":"0.9.1"', state["upserts"][0]["CAMCORE_RELEASE_POLICY_JSON"])
        self.assertEqual(state["redeploys"], 1)
        self.assertEqual(summary["version"], "0.9.1")
        self.assertEqual((module.emit_log, module.emit_progress), module.originals)

    def test_cancel_during_pan123_upload_leaves_vercel_untouched(self):
        state, module, cfg, cancelled = self._fakes(cancel_after_slices=2)
        rep = _RecordingReporter()
        with self.assertRaisesRegex(RuntimeError, "用户取消"):
            camcore_ops.publish_camcore_release(cfg, run_id="123", reporter=rep, is_cancelled=cancelled)
        self.assertEqual(state["slices"], 2)
        self.assertEqual(state["upserts"], [])
        self.assertEqual(state["redeploys"], 0)
        self.assertEqual((module.emit_log, module.emit_progress), module.originals)
        self.assertNotIn("4/4 更新官网下载信息", [e["message"] for e in rep.of("status")])

    def test_hooks_match_the_real_pan123_script(self):
        # The hooks swap module globals; the real uploader must look them up as globals.
        module = camcore_ops._load_pan123_uploader_module()
        cls = module.Pan123Client
        for fn, name in ((cls.upload_file, "emit_log"), (cls._upload_slices, "emit_progress"),
                         (cls.ensure_release_dir, "emit_log")):
            self.assertIn(name, fn.__code__.co_names)
            self.assertIs(fn.__globals__, vars(module))
        saved = (module.emit_log, module.emit_progress)
        rep = _RecordingReporter()
        with camcore_ops._pan123_progress_hooks(module, rep, lambda: None):
            module.emit_log("x")
            module.emit_progress(phase="upload", label="f", message="upload slices", current=1, total=2)
        self.assertEqual((module.emit_log, module.emit_progress), saved)
        self.assertEqual(rep.events[0], {"type": "log", "message": "[123] x"})
        self.assertEqual(rep.events[1]["message"], "分片 1/2")

    def test_api_runs_publish_as_task_with_gyroflow_secret_order(self):
        seen = {}

        def fake_publish(cfg, *, run_id, version, upload_pan123, publish_github, reporter, is_cancelled):
            seen.update(cfg=cfg, run_id=run_id)
            reporter.log("hello from runner")
            return {"version": "0.9.1"}

        api = Api()
        with mock.patch.object(camcore_ops, "publish_camcore_release", fake_publish), \
                mock.patch("distribution.control_center.backend.api.config_module.load_config",
                           return_value={"pan123_client_id": "from-config", "github_token": "gh-config"}), \
                mock.patch.object(Api, "_vercel", side_effect=RuntimeError("offline")), \
                mock.patch.dict(os.environ, {"PAN123_CLIENT_ID": "from-env"}):
            self.assertFalse(api.publish_camcore_release("")["ok"])
            r = api.publish_camcore_release("4870", "", True, True)
            self.assertTrue(r["ok"], r)
            deadline = time.time() + 10
            events, res = [], {}
            while time.time() < deadline:
                res = api.poll_publish_progress(r["token"])
                events += res.get("events", [])
                if res.get("finished"):
                    break
                time.sleep(0.05)
        self.assertTrue(res.get("finished"))
        self.assertTrue(res["task_ok"], res)
        self.assertEqual(res["summary"], {"version": "0.9.1"})
        self.assertIn("hello from runner", [e.get("message") for e in events])
        self.assertEqual(seen["run_id"], "4870")
        self.assertEqual(seen["cfg"]["pan123_client_id"], "from-env")
        self.assertEqual(seen["cfg"]["github_token"], "gh-config")
        self.assertIsNone(pan123_ops.TASKS.active_token())


if __name__ == "__main__":
    unittest.main()
