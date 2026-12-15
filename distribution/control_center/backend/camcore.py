"""CamCore Desktop release automation for the NiYien Control Center.

Reuses the Control Center's existing GitHub, Pan123 (123 Cloud Disk), and
Vercel credentials so CamCore Windows + macOS releases share the exact same
dual-route (CN 123 Pan + Global GitHub Releases) publishing pipeline as Gyroflow.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import re
import shutil
import sys
import tempfile
import time
import zipfile
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Callable, Iterator

import requests

from .helpers import build_proxy_mapping, normalize_proxy_url
from .pan123 import Pan123Client as LightPan123Client
from .vercel import VercelClient

CAMCORE_OWNER = "NiYien"
CAMCORE_DESKTOP_REPO = "camcore-desktop"
CAMCORE_RELEASES_REPO = "camcore-releases"
CAMCORE_WORKFLOW_FILE = "release.yml"
CAMCORE_GLOBAL_RELEASE_BASE = f"https://github.com/{CAMCORE_OWNER}/{CAMCORE_RELEASES_REPO}/releases/download"

_VERSION_RE = re.compile(r"CamCore_(\d+\.\d+\.\d+(?:[-+][A-Za-z0-9._-]+)?)_")
_REPO_ROOT = Path(__file__).resolve().parents[3]


def _gh_headers(token: str) -> dict[str, str]:
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "niyien-control-center",
    }
    tok = (token or "").strip()
    if tok:
        headers["Authorization"] = f"Bearer {tok}"
    return headers


def _gh_request_kwargs(proxy_url: str, *, timeout: int = 30, **extra: Any) -> dict[str, Any]:
    kwargs: dict[str, Any] = dict(extra)
    kwargs["timeout"] = timeout
    proxies = build_proxy_mapping(normalize_proxy_url(proxy_url))
    if proxies:
        kwargs["proxies"] = proxies
    return kwargs


# ----------------------------- progress reporting -----------------------------
#
# publish_camcore_release runs inside TASKS (backend/pan123.py) like the
# Gyroflow publish, so it reports through the same _Reporter (status / log /
# progress events) and the frontend polls poll_publish_progress(token).


class PublishCancelled(BaseException):
    """The operator pressed 取消.

    BaseException on purpose: the 123 uploader retries on RuntimeError and
    requests errors and must not swallow a cancel. publish_camcore_release
    turns it into RuntimeError("用户取消 ...") before it leaves this module.
    """


class _NullReporter:
    def status(self, message: str) -> None:
        pass

    def log(self, message: str) -> None:
        pass

    def progress(self, **_: Any) -> None:
        pass


def _fmt_mb(n: int) -> str:
    return f"{n / (1024 * 1024):.1f} MB"


class _ByteProgress:
    """Throttled byte progress for one file, and the cancel checkpoint of streaming loops.

    Emits at most one event per STEP_BYTES or STEP_S, plus the one from finish().
    """

    STEP_BYTES = 512 * 1024
    STEP_S = 0.5

    def __init__(self, reporter: Any, check_cancel: Callable[[], None], *,
                 phase: str, label: str, total: int) -> None:
        self._reporter = reporter
        self._check_cancel = check_cancel
        self.phase = phase
        self.label = label
        self.total = max(0, int(total or 0))
        self._last_bytes = 0
        self._last_t = time.monotonic()

    def _emit(self, done: int, total: int) -> None:
        msg = f"{_fmt_mb(done)} / {_fmt_mb(total)}" if total > 0 else _fmt_mb(done)
        self._reporter.progress(phase=self.phase, label=self.label, message=msg,
                                current=done, total=total, mode="bytes")
        self._last_bytes = done
        self._last_t = time.monotonic()

    def update(self, done: int) -> None:
        self._check_cancel()
        if done - self._last_bytes >= self.STEP_BYTES or (
            done != self._last_bytes and time.monotonic() - self._last_t >= self.STEP_S
        ):
            self._emit(done, self.total)

    def finish(self, done: int) -> None:
        self._emit(done, max(self.total, done))


class _ProgressReader:
    """File wrapper for a requests upload body.

    requests takes Content-Length from __len__ and streams through read(), so
    every block read reports progress and can be cancelled.
    """

    def __init__(self, fh: Any, total: int, progress: _ByteProgress) -> None:
        self._fh = fh
        self._total = int(total)
        self._progress = progress
        self._done = 0

    def __len__(self) -> int:
        return self._total

    def read(self, size: int = -1) -> bytes:
        chunk = self._fh.read(size)
        self._done += len(chunk)
        self._progress.update(self._done)
        return chunk


def _load_pan123_uploader_module():
    """Import `_scripts/publish_pan123_release.py` on demand, as a CamCore-only module copy.

    It is a separate module object from the one Gyroflow publishes run (those
    run the script as a subprocess), so _pan123_progress_hooks can swap its
    emit_log / emit_progress without touching anything else.
    """
    pub_path = _REPO_ROOT / "_scripts" / "publish_pan123_release.py"
    mod_name = "publish_pan123_release_camcore"
    existing = sys.modules.get(mod_name)
    if existing is not None:
        return existing
    spec = importlib.util.spec_from_file_location(mod_name, pub_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Cannot load {pub_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[mod_name] = module
    spec.loader.exec_module(module)
    return module


def _load_pan123_uploader_class():
    """Import Pan123Client from `_scripts/publish_pan123_release.py` on demand."""
    return _load_pan123_uploader_module().Pan123Client


@contextmanager
def _pan123_progress_hooks(module: Any, reporter: Any,
                           check_cancel: Callable[[], None]) -> Iterator[None]:
    """Route the uploader's log lines and per-slice progress into the task reporter.

    The script prints `[publish_pan123_release] ...` lines and, in jsonl mode,
    `@@CC_EVENT@@{...}` progress events; in-process those would go nowhere
    (pythonw has no stdout), so swap its module-level emitters for the
    duration of the upload. Both are also cancel checkpoints.
    """
    saved = (module.emit_log, module.emit_progress)

    def _log(message: str) -> None:
        check_cancel()
        reporter.log(f"[123] {message}")

    def _progress(*, phase: str = "", label: str = "", message: str = "",
                  current: int | None = None, total: int | None = None, mode: str = "") -> None:
        check_cancel()
        text = f"分片 {current}/{total}" if current is not None and total else (message or phase)
        reporter.progress(phase="pan123", label=label, message=text,
                          current=current, total=total, mode="slices")

    module.emit_log, module.emit_progress = _log, _progress
    try:
        yield
    finally:
        module.emit_log, module.emit_progress = saved


def infer_camcore_version(filename: str) -> str:
    """Extract semver from a CamCore installer filename (e.g. CamCore_0.2.0_x64-setup.exe)."""
    m = _VERSION_RE.search(filename or "")
    return m.group(1) if m else ""


def build_camcore_release_policy(
    *,
    version: str,
    exe_name: str,
    exe_size: int,
    exe_sha256: str,
    win_cn_zip_name: str,
    dmg_name: str,
    dmg_size: int,
    dmg_sha256: str,
    existing_targets: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Construct the canonical `CAMCORE_RELEASE_POLICY_JSON` document consumed by `/api/camcore-manifest`."""
    ver = version.strip().lstrip("v")
    if not ver:
        raise ValueError("version is required")
    tag = f"v{ver}"
    cn_tag = f"camcore-{tag}"
    return {
        "schema_version": "camcore.release_policy.v1",
        "installer": {
            "version": ver,
            "release_tag": tag,
            "cn_tag": cn_tag,
            "github_tag": tag,
            "global_release_base": CAMCORE_GLOBAL_RELEASE_BASE,
            "platforms": {
                "windows": {
                    "version": ver,
                    "filename": exe_name,
                    "size": int(exe_size),
                    "sha256": exe_sha256.lower(),
                    "exe_rel_path": "camcore-desktop.exe",
                    "cn_path": win_cn_zip_name,
                    "github_asset": exe_name,
                },
                "macos": {
                    "version": ver,
                    "filename": dmg_name,
                    "size": int(dmg_size),
                    "sha256": dmg_sha256.lower(),
                    "exe_rel_path": "CamCore.app",
                    "cn_path": dmg_name,
                    "github_asset": dmg_name,
                },
            },
        },
        "targets": existing_targets if isinstance(existing_targets, dict) else {},
    }


def parse_camcore_policy_from_envs(envs: dict[str, Any]) -> dict[str, Any]:
    raw = str(envs.get("CAMCORE_RELEASE_POLICY_JSON", "") or "").strip()
    if not raw:
        return {"installer": None, "targets": {}}
    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict):
            return parsed
    except Exception:
        pass
    return {"installer": None, "targets": {}, "encrypted": True}


def wrap_windows_exe_for_pan123(exe_path: Path, dest_dir: Path) -> Path:
    """Wrap a Windows `.exe` into a 1-level `.zip` so 123 Pan does not rename it to `.exe.bak`."""
    stem = exe_path.name[:-4] if exe_path.name.lower().endswith(".exe") else exe_path.stem
    zip_path = dest_dir / f"{stem}.zip"
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        zf.write(exe_path, arcname=exe_path.name)
    return zip_path


def list_camcore_workflow_runs(cfg: dict[str, Any], *, limit: int = 10) -> list[dict[str, Any]]:
    token = str(cfg.get("github_token", "") or "").strip()
    proxy_url = str(cfg.get("network_proxy", "") or "")
    url = (
        f"https://api.github.com/repos/{CAMCORE_OWNER}/{CAMCORE_DESKTOP_REPO}"
        f"/actions/workflows/{CAMCORE_WORKFLOW_FILE}/runs"
    )
    resp = requests.get(
        url,
        headers=_gh_headers(token),
        params={"per_page": int(limit)},
        **_gh_request_kwargs(proxy_url, timeout=30),
    )
    resp.raise_for_status()
    runs = resp.json().get("workflow_runs") or []
    return [
        {
            "id": str(r.get("id", "")),
            "run_number": r.get("run_number"),
            "status": r.get("status") or "",
            "conclusion": r.get("conclusion") or "",
            "display_title": r.get("display_title") or r.get("name") or "",
            "head_branch": r.get("head_branch") or "",
            "head_sha": str(r.get("head_sha") or "")[:7],
            "created_at": r.get("created_at") or "",
            "html_url": r.get("html_url") or "",
        }
        for r in runs
    ]


def check_pan123_camcore_folder(cfg: dict[str, Any], cn_tag: str) -> dict[str, Any]:
    client_id = str(cfg.get("pan123_client_id", "") or "").strip()
    client_secret = str(cfg.get("pan123_client_secret", "") or "").strip()
    root_raw = str(cfg.get("pan123_releases_root_id", "") or "").strip()
    if not (client_id and client_secret and root_raw and cn_tag):
        return {"checked": False, "folder": cn_tag, "files": [], "error": "missing pan123 config"}
    try:
        client = LightPan123Client(client_id, client_secret)
        root_entries = client.list_directory(int(root_raw))
        folder = next(
            (
                e
                for e in root_entries
                if int(e.get("type", 0)) == 1
                and str(e.get("filename") or e.get("fileName") or "").strip() == cn_tag
            ),
            None,
        )
        if not folder:
            return {"checked": True, "exists": False, "folder": cn_tag, "files": []}
        dir_id = int(folder.get("fileID") or folder.get("fileId") or folder.get("id") or 0)
        children = client.list_directory(dir_id)
        files = [
            {
                "name": str(c.get("filename") or c.get("fileName") or ""),
                "size": int(c.get("size") or 0),
            }
            for c in children
            if int(c.get("type", 0)) == 0
        ]
        return {"checked": True, "exists": True, "folder": cn_tag, "dir_id": dir_id, "files": files}
    except Exception as exc:
        return {"checked": False, "folder": cn_tag, "files": [], "error": str(exc)}


def get_camcore_state(cfg: dict[str, Any]) -> dict[str, Any]:
    errors: dict[str, str] = {}
    policy: dict[str, Any] = {"installer": None, "targets": {}}
    cn_countries_raw = ""
    runs: list[dict[str, Any]] = []

    try:
        vc = VercelClient(
            token=str(cfg.get("vercel_token", "") or ""),
            project=str(cfg.get("vercel_project_id_or_name", "") or ""),
            team_id=str(cfg.get("vercel_team_id", "") or ""),
            proxy_url=str(cfg.get("network_proxy", "") or ""),
        )
        envs = vc.list_envs_decrypted()
        policy = parse_camcore_policy_from_envs(envs)
        cn_countries_raw = str(envs.get("CAMCORE_CN_COUNTRIES_JSON", "") or "").strip()
    except Exception as exc:
        errors["vercel"] = str(exc)

    try:
        runs = list_camcore_workflow_runs(cfg, limit=10)
    except Exception as exc:
        errors["github"] = str(exc)

    installer = policy.get("installer") if isinstance(policy, dict) else None
    cn_tag = str((installer or {}).get("cn_tag") or "").strip()
    pan123 = check_pan123_camcore_folder(cfg, cn_tag) if cn_tag else {"checked": False, "files": []}

    return {
        "policy": policy,
        "installer": installer,
        "cn_countries_raw": cn_countries_raw,
        "cn_pan123_enabled": cn_countries_raw != "[]",
        "pan123": pan123,
        "runs": runs,
        "errors": errors,
    }


def trigger_camcore_build(
    cfg: dict[str, Any],
    *,
    platform: str = "all",
    macos_target: str = "universal-apple-darwin",
) -> dict[str, Any]:
    token = str(cfg.get("github_token", "") or "").strip()
    if not token:
        raise RuntimeError("Missing github_token in control_center.config.json")
    proxy_url = str(cfg.get("network_proxy", "") or "")
    url = (
        f"https://api.github.com/repos/{CAMCORE_OWNER}/{CAMCORE_DESKTOP_REPO}"
        f"/actions/workflows/{CAMCORE_WORKFLOW_FILE}/dispatches"
    )
    resp = requests.post(
        url,
        headers=_gh_headers(token),
        json={
            "ref": "main",
            "inputs": {
                "platform": platform or "all",
                "macos_target": macos_target or "universal-apple-darwin",
            },
        },
        **_gh_request_kwargs(proxy_url, timeout=30),
    )
    resp.raise_for_status()
    return {
        "dispatched": True,
        "workflow": CAMCORE_WORKFLOW_FILE,
        "platform": platform,
        "macos_target": macos_target,
        "actions_url": f"https://github.com/{CAMCORE_OWNER}/{CAMCORE_DESKTOP_REPO}/actions",
    }


def _download_run_installers(
    cfg: dict[str, Any],
    run_id: str,
    dest_dir: Path,
    *,
    reporter: Any = None,
    check_cancel: Callable[[], None] | None = None,
) -> tuple[Path, Path]:
    reporter = reporter or _NullReporter()
    check_cancel = check_cancel or (lambda: None)
    token = str(cfg.get("github_token", "") or "").strip()
    if not token:
        raise RuntimeError("Missing github_token in control_center.config.json")
    proxy_url = str(cfg.get("network_proxy", "") or "")
    url = (
        f"https://api.github.com/repos/{CAMCORE_OWNER}/{CAMCORE_DESKTOP_REPO}"
        f"/actions/runs/{run_id}/artifacts"
    )
    resp = requests.get(
        url,
        headers=_gh_headers(token),
        **_gh_request_kwargs(proxy_url, timeout=30),
    )
    resp.raise_for_status()
    artifacts = resp.json().get("artifacts") or []
    if not artifacts:
        raise RuntimeError(f"No artifacts found for CamCore run {run_id}")

    wanted = [
        art
        for art in artifacts
        if not art.get("expired")
        and str(art.get("name") or "").startswith(("CamCore-Windows", "CamCore-macOS"))
        and art.get("archive_download_url")
    ]
    reporter.log(
        f"run {run_id}: {len(artifacts)} 个产物，下载 {len(wanted)} 个: "
        + ", ".join(f"{a.get('name')} ({_fmt_mb(int(a.get('size_in_bytes') or 0))})" for a in wanted)
    )
    for idx, art in enumerate(wanted, 1):
        check_cancel()
        name = str(art.get("name") or "")
        dl_url = str(art.get("archive_download_url") or "")
        total = int(art.get("size_in_bytes") or 0)
        reporter.log(f"下载 {name} ({idx}/{len(wanted)}, {_fmt_mb(total)})")
        t0 = time.monotonic()
        progress = _ByteProgress(reporter, check_cancel, phase="download", label=name, total=total)
        zip_file = dest_dir / f"{name}.zip"
        done = 0
        with requests.get(
            dl_url,
            headers=_gh_headers(token),
            stream=True,
            **_gh_request_kwargs(proxy_url, timeout=180),
        ) as r:
            r.raise_for_status()
            with zip_file.open("wb") as f:
                for chunk in r.iter_content(chunk_size=1024 * 256):
                    if chunk:
                        f.write(chunk)
                        done += len(chunk)
                        progress.update(done)
        progress.finish(done)
        reporter.log(f"下载完成 {name}: {_fmt_mb(done)}，{time.monotonic() - t0:.1f}s")
        extract_dir = dest_dir / name
        with zipfile.ZipFile(zip_file, "r") as zf:
            zf.extractall(extract_dir)

    exe_files = sorted(dest_dir.rglob("*-setup.exe"))
    dmg_files = sorted(dest_dir.rglob("*.dmg"))
    if not exe_files:
        raise RuntimeError(f"Windows *-setup.exe artifact not found in run {run_id}")
    if not dmg_files:
        raise RuntimeError(f"macOS *.dmg artifact not found in run {run_id}")
    return exe_files[0], dmg_files[0]


def _publish_github_release(
    cfg: dict[str, Any],
    *,
    tag: str,
    files: list[Path],
    notes: str,
    reporter: Any = None,
    check_cancel: Callable[[], None] | None = None,
) -> str:
    reporter = reporter or _NullReporter()
    check_cancel = check_cancel or (lambda: None)
    token = str(cfg.get("github_token", "") or "").strip()
    proxy_url = str(cfg.get("network_proxy", "") or "")
    base_api = f"https://api.github.com/repos/{CAMCORE_OWNER}/{CAMCORE_RELEASES_REPO}/releases"

    rel_resp = requests.get(
        f"{base_api}/tags/{tag}",
        headers=_gh_headers(token),
        **_gh_request_kwargs(proxy_url, timeout=30),
    )
    if rel_resp.status_code == 404:
        reporter.log(f"GitHub: 创建 release {CAMCORE_OWNER}/{CAMCORE_RELEASES_REPO} {tag}")
        create_resp = requests.post(
            base_api,
            headers=_gh_headers(token),
            json={"tag_name": tag, "name": f"CamCore Desktop {tag}", "body": notes},
            **_gh_request_kwargs(proxy_url, timeout=30),
        )
        create_resp.raise_for_status()
        rel = create_resp.json()
    else:
        rel_resp.raise_for_status()
        rel = rel_resp.json()
        reporter.log(f"GitHub: release {tag} 已存在，复用")

    upload_url_tpl = str(rel.get("upload_url") or "")
    upload_base = upload_url_tpl.split("{", 1)[0]
    existing_assets = {str(a.get("name")): int(a.get("id")) for a in (rel.get("assets") or [])}

    for path in files:
        check_cancel()
        if path.name in existing_assets:
            reporter.log(f"GitHub: 删除同名旧附件 {path.name}")
            del_resp = requests.delete(
                f"{base_api}/assets/{existing_assets[path.name]}",
                headers=_gh_headers(token),
                **_gh_request_kwargs(proxy_url, timeout=30),
            )
            del_resp.raise_for_status()
        size = path.stat().st_size
        reporter.log(f"GitHub: 上传 {path.name} ({_fmt_mb(size)})")
        t0 = time.monotonic()
        progress = _ByteProgress(reporter, check_cancel, phase="github", label=path.name, total=size)
        up_headers = {**_gh_headers(token), "Content-Type": "application/octet-stream"}
        with path.open("rb") as fh:
            up_resp = requests.post(
                f"{upload_base}?name={path.name}",
                headers=up_headers,
                data=_ProgressReader(fh, size, progress),
                **_gh_request_kwargs(proxy_url, timeout=300),
            )
            up_resp.raise_for_status()
        progress.finish(size)
        reporter.log(f"GitHub: {path.name} 上传完成，{time.monotonic() - t0:.1f}s")

    return str(rel.get("html_url") or f"https://github.com/{CAMCORE_OWNER}/{CAMCORE_RELEASES_REPO}/releases/tag/{tag}")


def publish_camcore_release(
    cfg: dict[str, Any],
    *,
    run_id: str,
    version: str = "",
    upload_pan123: bool = True,
    publish_github: bool = True,
    reporter: Any = None,
    is_cancelled: Callable[[], bool] | None = None,
) -> dict[str, Any]:
    """Download Win+macOS installers from a CamCore Actions run, publish to GitHub + 123 Pan,
    and update Vercel `CAMCORE_RELEASE_POLICY_JSON` + redeploy docs.

    `reporter` is the TASKS _Reporter (status / log / progress). `is_cancelled`
    is polled at every step and inside every transfer; a cancel is honoured
    up to the Vercel write, so a cancelled publish never changes the website
    manifest. Files already uploaded stay; publishing again replaces them.
    """
    reporter = reporter or _NullReporter()
    cancelled = is_cancelled or (lambda: False)

    def check_cancel() -> None:
        if cancelled():
            raise PublishCancelled()

    run_id_clean = str(run_id or "").strip()
    if not run_id_clean:
        raise ValueError("run_id is required")

    steps = ["下载构建产物"]
    if publish_github:
        steps.append("上传 GitHub Release")
    if upload_pan123:
        steps.append("上传 123 云盘")
    steps.append("更新官网下载信息")
    step_no = 0
    step_t0 = time.monotonic()

    def begin(name: str) -> None:
        nonlocal step_no, step_t0
        check_cancel()
        step_no += 1
        step_t0 = time.monotonic()
        reporter.status(f"{step_no}/{len(steps)} {name}")

    def end(name: str) -> None:
        reporter.log(f"✓ {name}，{time.monotonic() - step_t0:.1f}s")

    tmp_dir = Path(tempfile.mkdtemp(prefix="cc_camcore_pub_"))
    try:
        reporter.log(
            f"发布 CamCore: run {run_id_clean}，步骤: {' → '.join(steps)}"
        )
        begin("下载构建产物")
        exe_path, dmg_path = _download_run_installers(
            cfg, run_id_clean, tmp_dir, reporter=reporter, check_cancel=check_cancel
        )
        resolved_ver = (version or "").strip().lstrip("v") or infer_camcore_version(exe_path.name) or infer_camcore_version(dmg_path.name)
        if not resolved_ver:
            raise ValueError(f"Could not infer version from {exe_path.name}; please specify version")

        exe_bytes = exe_path.read_bytes()
        dmg_bytes = dmg_path.read_bytes()
        exe_sha = hashlib.sha256(exe_bytes).hexdigest()
        dmg_sha = hashlib.sha256(dmg_bytes).hexdigest()
        exe_size = len(exe_bytes)
        dmg_size = len(dmg_bytes)

        win_zip_path = wrap_windows_exe_for_pan123(exe_path, tmp_dir)
        tag = f"v{resolved_ver}"
        cn_tag = f"camcore-{tag}"
        reporter.log(f"版本 {resolved_ver}{'（手填）' if (version or '').strip() else '（从文件名识别）'}")
        reporter.log(f"Windows: {exe_path.name} {_fmt_mb(exe_size)} sha256 {exe_sha[:16]}…")
        reporter.log(f"macOS: {dmg_path.name} {_fmt_mb(dmg_size)} sha256 {dmg_sha[:16]}…")
        end("下载构建产物")

        gh_release_url = ""
        if publish_github:
            begin("上传 GitHub Release")
            notes = (
                f"CamCore Desktop {tag}\n\n"
                f"- **Windows (64-bit)**: `{exe_path.name}` (SHA-256: `{exe_sha}`)\n"
                f"- **macOS (Universal, Signed & Notarized)**: `{dmg_path.name}` (SHA-256: `{dmg_sha}`)\n"
            )
            gh_release_url = _publish_github_release(
                cfg, tag=tag, files=[exe_path, dmg_path], notes=notes,
                reporter=reporter, check_cancel=check_cancel,
            )
            end("上传 GitHub Release")
        else:
            reporter.log("跳过 GitHub Release（未勾选）")

        pan123_dir_id = 0
        if upload_pan123:
            begin("上传 123 云盘")
            client_id = str(cfg.get("pan123_client_id", "") or "").strip()
            client_secret = str(cfg.get("pan123_client_secret", "") or "").strip()
            root_raw = str(cfg.get("pan123_releases_root_id", "") or "").strip()
            if not (client_id and client_secret and root_raw):
                raise RuntimeError("Missing pan123_client_id / pan123_client_secret / pan123_releases_root_id in config")
            uploader_module = _load_pan123_uploader_module()
            reporter.log("123: 直连（不走代理，与 Gyroflow 发布相同）")
            with _pan123_progress_hooks(uploader_module, reporter, check_cancel):
                uploader = uploader_module.Pan123Client(client_id, client_secret, int(root_raw))
                pan123_dir_id = int(uploader.ensure_release_dir(cn_tag))
                for path in (win_zip_path, dmg_path):
                    check_cancel()
                    t0 = time.monotonic()
                    reporter.log(f"123: 上传 {cn_tag}/{path.name} ({_fmt_mb(path.stat().st_size)})")
                    uploader.upload_file(pan123_dir_id, path, path.name)
                    reporter.log(f"123: {path.name} 上传完成，{time.monotonic() - t0:.1f}s")
            end("上传 123 云盘")
        else:
            reporter.log("跳过 123 云盘（未勾选），国内下载将走 GitHub")

        # Last cancel point: from the Vercel write on, the publish runs to the end.
        begin("更新官网下载信息")
        vc = VercelClient(
            token=str(cfg.get("vercel_token", "") or ""),
            project=str(cfg.get("vercel_project_id_or_name", "") or ""),
            team_id=str(cfg.get("vercel_team_id", "") or ""),
            proxy_url=str(cfg.get("network_proxy", "") or ""),
        )
        reporter.log("Vercel: 读取现有 CamCore 策略")
        existing_envs = vc.list_envs_decrypted()
        existing_policy = parse_camcore_policy_from_envs(existing_envs)
        old_inst = existing_policy.get("installer") if isinstance(existing_policy, dict) else None
        old_ver = str((old_inst or {}).get("version") or "-")
        policy = build_camcore_release_policy(
            version=resolved_ver,
            exe_name=exe_path.name,
            exe_size=exe_size,
            exe_sha256=exe_sha,
            win_cn_zip_name=win_zip_path.name,
            dmg_name=dmg_path.name,
            dmg_size=dmg_size,
            dmg_sha256=dmg_sha,
            existing_targets=existing_policy.get("targets") if isinstance(existing_policy, dict) else {},
        )
        cn_countries = '["CN"]' if upload_pan123 else "[]"
        envs_to_upsert = {
            "CAMCORE_RELEASE_POLICY_JSON": json.dumps(policy, ensure_ascii=False, separators=(",", ":")),
            "CAMCORE_CN_COUNTRIES_JSON": cn_countries,
        }
        reporter.log(
            f"Vercel: 写入 CAMCORE_RELEASE_POLICY_JSON ({old_ver} → {resolved_ver})，"
            f"CAMCORE_CN_COUNTRIES_JSON={cn_countries}"
        )
        vc.upsert_envs(envs_to_upsert)
        reporter.log("Vercel: 环境变量已写入（此后取消不再生效）")

        deploy_note = ""
        hook_url = str(cfg.get("deploy_hook_url", "") or "").strip()
        if hook_url:
            reporter.log("Vercel: 触发 Deploy Hook")
            # Errors carry only the status / type: the hook URL is a secret.
            try:
                h_resp = requests.post(
                    hook_url,
                    **_gh_request_kwargs(str(cfg.get("network_proxy", "") or ""), timeout=30),
                )
            except requests.RequestException as exc:
                raise RuntimeError(f"Deploy Hook 调用失败: {type(exc).__name__}") from None
            if not h_resp.ok:
                raise RuntimeError(f"Deploy Hook 返回 HTTP {h_resp.status_code}")
            deploy_note = "已触发 Vercel Deploy Hook"
        else:
            reporter.log("Vercel: 触发生产环境重新部署")
            vc.redeploy_production()
            deploy_note = "已触发 Vercel 生产重新部署"
        reporter.log(f"Vercel: {deploy_note}，官网一般 1–2 分钟后生效")
        end("更新官网下载信息")

        return {
            "version": resolved_ver,
            "tag": tag,
            "cn_tag": cn_tag,
            "windows": {"filename": exe_path.name, "cn_filename": win_zip_path.name, "size": exe_size, "sha256": exe_sha},
            "macos": {"filename": dmg_path.name, "size": dmg_size, "sha256": dmg_sha},
            "github_release_url": gh_release_url,
            "pan123_uploaded": upload_pan123,
            "pan123_dir_id": pan123_dir_id,
            "deploy_note": deploy_note,
            "policy": policy,
        }
    except PublishCancelled:
        reporter.log("已取消：官网下载信息未改动；已上传的文件保留，重新发布会覆盖")
        raise RuntimeError("用户取消（官网下载信息未改动）") from None
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)
