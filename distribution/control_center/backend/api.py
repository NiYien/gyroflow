"""Api class — methods exposed to JS via pywebview's `js_api` bridge.

Every method returns a dict with an `ok: bool` key plus data or `error: str`
so the JS side can handle success and failure uniformly without relying on
exception plumbing through the bridge.
"""

from __future__ import annotations

import importlib.util as _impl_util
import os
import re
import subprocess
import sys
import traceback
from datetime import datetime
from pathlib import Path

from . import camcore as camcore_ops
from . import cargo as cargo_ops
from . import config as config_module
from . import git as git_ops
from . import telemetry as telemetry_api
from .changelog_archive import version_sort_key
from .github import GitHubClient
from .helpers import mask_sensitive, normalize_version
from .pan123 import TASKS, Pan123Client, run_publish_subprocess, load_bundle_cache, save_bundle_cache
from .vercel import VercelClient, parse_policy_from_envs

# GitHub Action workflow that does release builds
APP_BUILD_WORKFLOW_FILE = "release.yml"
IOS_UPLOAD_WORKFLOW_FILE = "ios-upload.yml"
IOS_SOURCE_WORKFLOW_PATHS = {".github/workflows/release.yml", ".github/workflows/ios-release.yml"}
REPO_ROOT = Path(__file__).resolve().parents[3]  # gyroflow/

# Action types that should auto-trigger pan123 publishing after policy push.
PAN123_AUTO_PUBLISH_ACTIONS = {"publish_and_push", "switch_auto", "rollback_auto"}

# Asset names expected per release tag — app bundle (the gyroflow installers
# only). Lens/plugin/sdk live under separate `lens-<sha12>/`, `plugin-<sha12>/`,
# `sdk/` directories on 123 网盘, listed independently below.
FALLBACK_EXPECTED_APP_ASSETS = (
    "gyroflow-niyien-windows64-setup.exe",
    "gyroflow-niyien-windows64.zip",
    "gyroflow-niyien-mac-universal.dmg",
)
EXPECTED_APP_ASSETS = FALLBACK_EXPECTED_APP_ASSETS


def _load_publish_script_constants():
    """Load `_scripts/publish_pan123_release.py` as an importable module so
    we can read its `SDK_FILENAMES` / `PLUGIN_ASSET_NAMES` tuples without
    duplicating them. The publish script is the source of truth — those
    lists grow as new SDK / plugin filenames ship, and this dashboard probe
    must track those changes automatically (no hardcoded mirror in api.py).

    `_scripts/` is not a Python package, so plain `from ... import ...`
    won't work; we load by file path via importlib. The publish script is
    safe to import: module-level only imports stdlib + requests (no env
    vars / network at import time), and `if __name__ == "__main__"` (line
    1895) guards the CLI entrypoint.
    """
    pub_path = REPO_ROOT / "_scripts" / "publish_pan123_release.py"
    spec = _impl_util.spec_from_file_location(
        "publish_pan123_release_static", pub_path
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Cannot prepare module spec for {pub_path}")
    module = _impl_util.module_from_spec(spec)
    # Register in sys.modules BEFORE exec_module — the publish script uses
    # @dataclass, and dataclass introspection internally calls
    # `sys.modules.get(cls.__module__).__dict__`. If the freshly-built
    # module hasn't been registered yet, that lookup returns None and the
    # @dataclass decorator dies with `AttributeError: 'NoneType' object
    # has no attribute '__dict__'`.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


try:
    _PUB_MODULE = _load_publish_script_constants()
    # REQUIRED_APP_ASSET_REMOTE_NAMES is the inventory-comparison source: it
    # rewrites wrapped extensions (.exe / .apk → nightly-style short-name zip)
    # so the directory listing on 123 disk matches. REQUIRED_APP_ASSET_NAMES
    # (raw build artifact names) is still used by the publish pipeline for
    # local-file checks; both come from the same single source of truth.
    EXPECTED_APP_ASSETS = tuple(_PUB_MODULE.REQUIRED_APP_ASSET_REMOTE_NAMES)
    EXPECTED_SDK_ASSETS = tuple(_PUB_MODULE.SDK_FILENAMES)
    EXPECTED_PLUGIN_ASSETS = tuple(_PUB_MODULE.PLUGIN_ASSET_NAMES)
    # Decoupled bundle filename lists (include the per-bundle manifest).
    EXPECTED_LENS_FILENAMES = tuple(_PUB_MODULE.EXPECTED_LENS_FILENAMES)
    EXPECTED_PLUGIN_FILENAMES = tuple(_PUB_MODULE.EXPECTED_PLUGIN_FILENAMES)
    LENS_ASSET_NAME = str(_PUB_MODULE.LENS_ASSET_NAME)
    LENS_METADATA_ASSET_NAME = str(_PUB_MODULE.LENS_METADATA_ASSET_NAME)
    LENS_MANIFEST_ASSET_NAME = str(_PUB_MODULE.LENS_MANIFEST_ASSET_NAME)
    PLUGIN_MANIFEST_ASSET_NAME = str(_PUB_MODULE.PLUGIN_MANIFEST_ASSET_NAME)
    _PUB_LOAD_ERROR: str | None = None
except Exception as _e:
    # Keep the dashboard usable if the publish script ever becomes
    # unimportable (e.g. a syntax error in a future edit). The probes
    # below detect empty constant tuples and report "publish 脚本未加载"
    # instead of crashing the whole get_dashboard_state call.
    EXPECTED_APP_ASSETS = FALLBACK_EXPECTED_APP_ASSETS
    EXPECTED_SDK_ASSETS = ()
    EXPECTED_PLUGIN_ASSETS = ()
    EXPECTED_LENS_FILENAMES = ()
    EXPECTED_PLUGIN_FILENAMES = ()
    LENS_ASSET_NAME = "gyroflow-niyien-lens.cbor.gz"
    LENS_METADATA_ASSET_NAME = "gyroflow-niyien-lens.cbor.gz.json"
    LENS_MANIFEST_ASSET_NAME = "gyroflow-niyien-lens-manifest.json"
    PLUGIN_MANIFEST_ASSET_NAME = "gyroflow-niyien-plugin-manifest.json"
    _PUB_LOAD_ERROR = f"{_e.__class__.__name__}: {_e}"


def _error(exc: Exception, context: str) -> dict:
    return {
        "ok": False,
        "error": f"{context}: {exc}",
        "type": exc.__class__.__name__,
    }


def _bump_cargo_and_commit_if_needed(
    workdir: Path, remote: str, target_version: str
) -> str | None:
    """Sync `[workspace.package].version` in `workdir/Cargo.toml` to `target_version`,
    then commit + push if a change was needed.

    Used right before `git tag` so the build that the tag triggers embeds the
    correct PE FileVersion (build.rs reads CARGO_PKG_VERSION). Without this
    sync, a stale Cargo.toml means the released binary's internal version
    does not match the git tag (see v2.1.2 plugin incident, 2026-04-25).

    Returns:
      None — if Cargo.toml is missing, not a Rust workspace, or already at target.
      "<old> -> <new>" — when a bump + commit + push completed successfully.

    Raises subprocess.CalledProcessError on git failure (caller wraps into _error).
    Raises RuntimeError when the version line cannot be located in Cargo.toml.
    """
    cargo_path = workdir / "Cargo.toml"
    current = cargo_ops.read_workspace_version(cargo_path)
    if current is None or current == target_version:
        return None
    if not cargo_ops.write_workspace_version(cargo_path, target_version):
        raise RuntimeError(
            f"Failed to rewrite [workspace.package].version in {cargo_path!s} "
            f"(current={current!r}, target={target_version!r}) — pattern not matched"
        )
    # File is now dirty on disk. If anything below fails before the commit lands,
    # we must `git checkout -- Cargo.toml` to roll back; otherwise a retry would
    # see the file already at target_version and skip the bump path entirely,
    # leaving an unpushed local commit + a tag referencing it (orphan tag risk).
    cargo_dirty = True
    try:
        branch = git_ops.get_current_branch(workdir)
        if not branch:
            raise RuntimeError(
                f"Cannot determine current branch in {workdir!s} (detached HEAD?). "
                f"Cargo.toml has been edited — please resolve manually."
            )
        # `commit -- Cargo.toml` commits this path's current state without
        # depending on the staging area, so any unrelated `git add`-ed files
        # the user has staged elsewhere are NOT swept into this version-bump
        # commit. Once it returns 0 the working tree is clean for Cargo.toml.
        git_ops.run_git(
            workdir,
            "commit",
            "-m",
            f"chore: bump workspace version to {target_version}",
            "--",
            "Cargo.toml",
        )
        cargo_dirty = False
        git_ops.run_git(workdir, "push", remote, branch)
    except (subprocess.CalledProcessError, RuntimeError):
        # Best-effort rollback so the next retry restarts from a clean state.
        # If the commit succeeded but `push` failed (cargo_dirty is False at
        # that point), we deliberately leave the local commit in place — the
        # user must `git push` manually or `git reset --hard HEAD~1` to undo.
        if cargo_dirty:
            try:
                git_ops.run_git(workdir, "checkout", "--", "Cargo.toml")
            except Exception:
                # Surface the original error; rollback failure is best-effort.
                pass
        raise
    return f"{current} -> {target_version}"


class Api:
    """Exposed to JS as `window.pywebview.api.<method_name>()`."""

    # ---- basic ----

    def ping(self) -> dict:
        return {
            "ok": True,
            "message": "pong",
            "python": sys.version.split()[0],
            "timestamp": datetime.now().isoformat(timespec="seconds"),
        }

    # ---- config ----

    def get_config(self) -> dict:
        try:
            cfg = config_module.load_config()
            return {
                "ok": True,
                "path": str(config_module.CONFIG_FILE),
                "config": mask_sensitive(cfg),
            }
        except Exception as e:
            return _error(e, "get_config")

    def save_config(self, partial: dict) -> dict:
        """Merge `partial` into current config and write. Supports one level
        of dotted key like `publish_defaults.sdk_base`.
        """
        try:
            cfg = config_module.load_config()
            for key, value in (partial or {}).items():
                if "." in key:
                    top, sub = key.split(".", 1)
                    if not isinstance(cfg.get(top), dict):
                        cfg[top] = {}
                    cfg[top][sub] = value
                else:
                    cfg[key] = value
            config_module.save_config(cfg)
            return {"ok": True, "path": str(config_module.CONFIG_FILE)}
        except Exception as e:
            return _error(e, "save_config")

    # Keys shown as read-only constants in the Settings view
    _READ_ONLY_CONSTANT_KEYS = (
        "github_owner", "github_repo",
        "lens_data_owner", "lens_data_repo",
        "plugins_owner", "plugins_repo",
        "telemetry_base_url", "distribution_config_path",
    )

    def get_config_for_edit(self) -> dict:
        """Full config for the settings view. Sensitive values returned as-is
        so the UI can populate password fields (they stay masked in the input
        type=password element). No mask_sensitive here.
        """
        try:
            cfg = config_module.load_config()
            constants = {k: cfg.get(k, "") for k in self._READ_ONLY_CONSTANT_KEYS}
            return {"ok": True, "config": cfg, "constants": constants, "path": str(config_module.CONFIG_FILE)}
        except Exception as e:
            return _error(e, "get_config_for_edit")

    # ---- client factories ----

    def _vercel(self, cfg: dict | None = None) -> VercelClient:
        cfg = cfg if cfg is not None else config_module.load_config()
        return VercelClient(
            token=cfg.get("vercel_token", ""),
            project=cfg.get("vercel_project_id_or_name", ""),
            team_id=cfg.get("vercel_team_id", ""),
            proxy_url=cfg.get("network_proxy", ""),
        )

    def _github(self, cfg: dict | None = None) -> GitHubClient:
        cfg = cfg if cfg is not None else config_module.load_config()
        return GitHubClient(
            owner=cfg.get("github_owner", ""),
            repo=cfg.get("github_repo", ""),
            token=cfg.get("github_token", ""),
            proxy_url=cfg.get("network_proxy", ""),
        )

    # ---- dashboard ----

    def get_dashboard_state(self) -> dict:
        """Aggregated dashboard payload: 4 component versions + recent releases.

        Errors in individual sections are isolated — e.g. if GitHub is down
        we still return Vercel-sourced info.
        """
        cfg = config_module.load_config()
        state: dict = {
            "ok": True,
            "app": None,
            "lens": None,
            "plugin": None,
            "sdk": None,
            "recent_releases": [],
            "errors": {},
        }

        # --- Vercel envs → policy + lens + plugin + sdk ---
        # list_envs_decrypted() transparently falls back to single-env endpoint
        # for `type=encrypted` records (list endpoint leaves them wrapped as
        # `{"v":"v2","c":"..."}` even with ?decrypt=true).
        envs: dict = {}
        try:
            vercel = self._vercel(cfg)
            envs = vercel.list_envs_decrypted()
        except Exception as e:
            state["errors"]["vercel"] = f"{e.__class__.__name__}: {e}"

        defaults = (cfg.get("publish_defaults") or {})

        if envs:
            policy = parse_policy_from_envs(envs)
            if policy.get("encrypted"):
                state["errors"]["policy"] = (
                    "NIYIEN_RELEASE_POLICY_JSON 仍是加密态 — 检查 Vercel token scope"
                )
            # Current pushed app version = policy.auto_version if set, else 1st version in list
            auto_version = (policy.get("auto_version") or "").strip()
            versions = policy.get("versions") or []
            current_app = None
            if auto_version:
                current_app = next(
                    (v for v in versions if str(v.get("version", "")).strip() == auto_version),
                    None,
                )
            if current_app is None and versions:
                current_app = versions[0]
            if current_app:
                state["app"] = {
                    "version": current_app.get("version", ""),
                    "tag": current_app.get("tag", ""),
                    "recommended": bool(current_app.get("recommended", False)),
                    "is_auto_pushed": bool(auto_version and current_app.get("version") == auto_version),
                    "source": "vercel",
                    "missing_from_github": False,
                }

        # Lens/Plugin/SDK: fallback to publish_defaults if Vercel envs missing
        lens_hidden = self._env_flag_enabled(envs, "NIYIEN_LENS_DISABLED")
        lens_tag_env = str(envs.get("NIYIEN_LENS_DATA_TAG", "")).strip()
        lens_tag = "" if lens_hidden else lens_tag_env or str(defaults.get("lens_data_tag", "")).strip()
        # NIYIEN_LENS_RELEASE_TAG = the bundle directory name on 123 网盘
        # (`lens-<sha12>/`). Set by the publish script's finalize_summary.
        lens_release_tag = str(envs.get("NIYIEN_LENS_RELEASE_TAG", "")).strip()
        state["lens"] = {
            "tag": lens_tag,
            "version": "" if lens_hidden else str(envs.get("NIYIEN_LENS_VERSION", "")).strip(),
            "source": "hidden" if lens_hidden else ("vercel" if lens_tag_env else ("defaults" if lens_tag else "none")),
            # Pan123 probe results (parallel to plugin / sdk probes).
            "missing_files": None,
            "pan123_error": None,
            "release_tag": lens_release_tag,
            "expected_count": len(EXPECTED_LENS_FILENAMES),
        }

        plugin_hidden = self._env_flag_enabled(envs, "NIYIEN_PLUGINS_DISABLED")
        plugin_mode_env = str(envs.get("NIYIEN_PLUGINS_SOURCE_MODE", "")).strip().lower()
        plugin_mode = "" if plugin_hidden else plugin_mode_env or str(defaults.get("plugins_source_mode", "release")).strip().lower() or "release"
        plugin_tag_env = str(envs.get("NIYIEN_PLUGINS_TAG", "")).strip()
        plugin_tag = "" if plugin_hidden else plugin_tag_env or str(defaults.get("plugins_tag", "")).strip()
        plugin_artifact_env = str(envs.get("NIYIEN_PLUGINS_ARTIFACT_NAME", "")).strip()
        plugin_artifact = "" if plugin_hidden else plugin_artifact_env or str(defaults.get("plugins_artifact_name", "")).strip()
        has_plugin_env = bool(plugin_mode_env or plugin_tag_env or plugin_artifact_env)
        # NIYIEN_PLUGIN_RELEASE_TAG = the bundle directory name on 123 网盘
        # (`plugin-<sha12>/`). Set by the publish script's finalize_summary.
        plugin_release_tag = str(envs.get("NIYIEN_PLUGIN_RELEASE_TAG", "")).strip()
        state["plugin"] = {
            "mode": plugin_mode,
            "tag": plugin_tag,
            "artifact_name": plugin_artifact,
            "source": "hidden" if plugin_hidden else ("vercel" if has_plugin_env else ("defaults" if (plugin_tag or plugin_artifact or plugin_mode_env) else "none")),
            # Filled below by the plugin pan123 probe (parallel to the SDK probe).
            # None = probe didn't run; [] = all expected files present;
            # non-empty list = filenames missing from `releases/plugin-<x>/`.
            "missing_files": None,
            "pan123_error": None,
            "release_tag": plugin_release_tag,
            "expected_count": len(EXPECTED_PLUGIN_ASSETS),
        }

        sdk_hidden = self._env_flag_enabled(envs, "NIYIEN_SDK_DISABLED")
        sdk_base_env = str(envs.get("NIYIEN_SDK_BASE", "")).strip()
        sdk_base = "" if sdk_hidden else sdk_base_env or str(defaults.get("sdk_base", "")).strip()
        state["sdk"] = {
            "base": sdk_base,
            "source": "hidden" if sdk_hidden else ("vercel" if sdk_base_env else ("defaults" if sdk_base else "none")),
            # Filled below by the pan123 probe. None = probe didn't run (no creds
            # / network error); [] = all expected SDK files present; non-empty
            # list = filenames missing from `releases/sdk/` on pan123.
            "missing_files": None,
            "pan123_error": None,
            "expected_count": len(EXPECTED_SDK_ASSETS),
        }

        # --- pan123 probe: detect missing SDK assets in `releases/sdk/` ---
        # Cross-check against EXPECTED_SDK_ASSETS (sourced live from the publish
        # script — see _load_publish_script_constants). Failure here is isolated
        # — sdk metadata above stays usable even if the probe blows up (no
        # creds, network down, pan123 down, publish script unimportable).
        try:
            if not EXPECTED_SDK_ASSETS:
                state["sdk"]["pan123_error"] = (
                    f"publish 脚本未加载 (跳过 SDK 探测): {_PUB_LOAD_ERROR}"
                )
            else:
                cid = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=envs, cfg=cfg)
                csec = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=envs, cfg=cfg)
                root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=envs)
                if cid and csec and root_id:
                    client = Pan123Client(
                        cid, csec, proxy_url=str(cfg.get("network_proxy", "") or "")
                    )
                    sdk_entry = client.find_child(root_id, "sdk", is_dir=True)
                    if not sdk_entry:
                        # No `sdk/` directory at all — every expected file is missing.
                        state["sdk"]["missing_files"] = list(EXPECTED_SDK_ASSETS)
                        state["sdk"]["pan123_error"] = "pan123 上 releases/sdk/ 目录不存在"
                    else:
                        sdk_dir_id = Pan123Client._entry_id(sdk_entry)
                        files = client.list_directory(sdk_dir_id)
                        present = {
                            str(item.get("filename") or item.get("name") or "").strip()
                            for item in files
                        }
                        state["sdk"]["missing_files"] = [
                            name for name in EXPECTED_SDK_ASSETS if name not in present
                        ]
                else:
                    state["sdk"]["pan123_error"] = "pan123 凭据未配置 (无法探测 SDK)"
        except Exception as e:
            state["sdk"]["pan123_error"] = f"{e.__class__.__name__}: {e}"

        # --- pan123 probe: lens bundle in `releases/<lens_release_tag>/` ---
        try:
            cid = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=envs, cfg=cfg)
            csec = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=envs, cfg=cfg)
            root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=envs)
            if not (cid and csec and root_id):
                state["lens"]["pan123_error"] = "pan123 凭据未配置 (无法探测 lens)"
            elif lens_release_tag:
                client = Pan123Client(
                    cid, csec, proxy_url=str(cfg.get("network_proxy", "") or "")
                )
                lens_entry = client.find_child(root_id, lens_release_tag, is_dir=True)
                if not lens_entry:
                    expected = list(EXPECTED_LENS_FILENAMES) if EXPECTED_LENS_FILENAMES \
                        else [LENS_ASSET_NAME, LENS_METADATA_ASSET_NAME]
                    state["lens"]["missing_files"] = expected
                    state["lens"]["pan123_error"] = (
                        f"pan123 上 releases/{lens_release_tag}/ 目录不存在"
                    )
                else:
                    lens_dir_id = Pan123Client._entry_id(lens_entry)
                    files = client.list_directory(lens_dir_id)
                    present = {
                        str(item.get("filename") or item.get("name") or "").strip()
                        for item in files
                    }
                    expected = list(EXPECTED_LENS_FILENAMES) if EXPECTED_LENS_FILENAMES \
                        else [LENS_ASSET_NAME, LENS_METADATA_ASSET_NAME]
                    state["lens"]["missing_files"] = [
                        name for name in expected if name not in present
                    ]
            else:
                state["lens"]["pan123_error"] = (
                    "无 NIYIEN_LENS_RELEASE_TAG (运行一次「全量」发布以初始化)"
                )
        except Exception as e:
            state["lens"]["pan123_error"] = f"{e.__class__.__name__}: {e}"

        # --- pan123 probe: plugin bundle in `releases/<plugin_release_tag>/` ---
        # Flat layout (no `plugins/` subdir). EXPECTED_PLUGIN_ASSETS comes
        # from the publish script.
        try:
            if not EXPECTED_PLUGIN_ASSETS:
                state["plugin"]["pan123_error"] = (
                    f"publish 脚本未加载 (跳过 plugin 探测): {_PUB_LOAD_ERROR}"
                )
            else:
                cid = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=envs, cfg=cfg)
                csec = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=envs, cfg=cfg)
                root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=envs)
                if not (cid and csec and root_id):
                    state["plugin"]["pan123_error"] = "pan123 凭据未配置 (无法探测 plugin)"
                elif plugin_release_tag:
                    client = Pan123Client(
                        cid, csec, proxy_url=str(cfg.get("network_proxy", "") or "")
                    )
                    plugin_entry = client.find_child(root_id, plugin_release_tag, is_dir=True)
                    if not plugin_entry:
                        state["plugin"]["missing_files"] = list(EXPECTED_PLUGIN_ASSETS)
                        state["plugin"]["pan123_error"] = (
                            f"pan123 上 releases/{plugin_release_tag}/ 目录不存在"
                        )
                    else:
                        plugin_dir_id = Pan123Client._entry_id(plugin_entry)
                        files = client.list_directory(plugin_dir_id)
                        present = {
                            str(item.get("filename") or item.get("name") or "").strip()
                            for item in files
                        }
                        state["plugin"]["missing_files"] = [
                            name for name in EXPECTED_PLUGIN_ASSETS
                            if name not in present
                        ]
                else:
                    state["plugin"]["pan123_error"] = (
                        "无 NIYIEN_PLUGIN_RELEASE_TAG (运行一次「全量」发布以初始化)"
                    )
        except Exception as e:
            state["plugin"]["pan123_error"] = f"{e.__class__.__name__}: {e}"

        # --- GitHub recent releases (top 3) + cross-check app.tag existence ---
        try:
            gh = self._github(cfg)
            releases = gh.list_releases()
            recent = []
            for r in releases[:3]:
                recent.append({
                    "tag": r.get("tag_name", ""),
                    "name": r.get("name", ""),
                    "published_at": r.get("published_at", ""),
                    "prerelease": bool(r.get("prerelease", False)),
                    "draft": bool(r.get("draft", False)),
                })
            state["recent_releases"] = recent
            # Cross-check: does the app's tag still exist on GitHub?
            #   run-<digits>  → artifact mode; check if the Action run itself still exists
            #   other tags    → release mode; check against releases list
            if state["app"]:
                app_tag = str(state["app"].get("tag", "")).strip()
                if app_tag:
                    m = re.fullmatch(r"run-(\d+)", app_tag)
                    if m:
                        try:
                            run = gh.get_workflow_run(run_id=int(m.group(1)))
                            state["app"]["missing_from_github"] = run is None
                        except Exception:
                            # Leave as False if probe fails — avoid false positives on transient errors
                            pass
                    else:
                        all_tag_names = {str(r.get("tag_name", "")).strip() for r in releases}
                        state["app"]["missing_from_github"] = app_tag not in all_tag_names
        except Exception as e:
            state["errors"]["github"] = f"{e.__class__.__name__}: {e}"

        # ---- Lens / Plugin: detect latest upstream release tag ----
        # Compare the latest GitHub release of each upstream repo against the
        # tag currently pushed via Vercel envs. UI shows a ⬆ banner so the
        # operator can opt-in to switch.
        state["updates_available"] = {}
        try:
            lens_owner = str(cfg.get("lens_data_owner", "")).strip()
            lens_repo = str(cfg.get("lens_data_repo", "")).strip()
            if lens_owner and lens_repo:
                lens_releases = self._gh_for(lens_owner, lens_repo, cfg).list_repo_releases(
                    lens_owner, lens_repo,
                )
                # Skip drafts/prereleases for the "is there a stable update?" check
                latest_lens = next(
                    (r for r in lens_releases
                     if not r.get("draft") and not r.get("prerelease")),
                    lens_releases[0] if lens_releases else None,
                )
                if latest_lens:
                    latest_tag = str(latest_lens.get("tag_name", "")).strip()
                    current_tag = str(state.get("lens", {}).get("tag", "")).strip()
                    if latest_tag and latest_tag != current_tag:
                        state["updates_available"]["lens"] = {
                            "latest_tag": latest_tag,
                            "current_tag": current_tag,
                            "published_at": str(latest_lens.get("published_at", "")),
                        }
        except Exception as e:
            state["errors"]["lens_update"] = f"{e.__class__.__name__}: {e}"

        try:
            # Plugin update detection + missing-from-github check. Both rely on
            # listing the upstream plugin repo's releases — artifact mode tracks
            # Action runs by id rather than release tag, so neither check is
            # meaningful in that mode.
            plugin_state = state.get("plugin") or {}
            plugin_state["missing_from_github"] = False
            if str(plugin_state.get("mode", "")).lower() == "release":
                pl_owner = str(cfg.get("plugins_owner", "")).strip()
                pl_repo = str(cfg.get("plugins_repo", "")).strip()
                if pl_owner and pl_repo:
                    pl_releases = self._gh_for(pl_owner, pl_repo, cfg).list_repo_releases(
                        pl_owner, pl_repo,
                    )
                    # Cross-check: is the currently-pushed plugin tag still on
                    # GitHub? (User may have manually deleted the release.)
                    current_tag = str(plugin_state.get("tag", "")).strip()
                    if current_tag:
                        all_tag_names = {
                            str(r.get("tag_name", "")).strip() for r in pl_releases
                        }
                        plugin_state["missing_from_github"] = (
                            current_tag not in all_tag_names
                        )
                    latest_pl = next(
                        (r for r in pl_releases
                         if not r.get("draft") and not r.get("prerelease")),
                        pl_releases[0] if pl_releases else None,
                    )
                    if latest_pl:
                        latest_tag = str(latest_pl.get("tag_name", "")).strip()
                        if latest_tag and latest_tag != current_tag:
                            state["updates_available"]["plugin"] = {
                                "latest_tag": latest_tag,
                                "current_tag": current_tag,
                                "published_at": str(latest_pl.get("published_at", "")),
                            }
        except Exception as e:
            state["errors"]["plugin_update"] = f"{e.__class__.__name__}: {e}"

        return state

    # ---- lower-level probes (kept for debugging from JS console) ----

    def get_current_policy(self) -> dict:
        try:
            envs = self._vercel().list_envs_decrypted()
            policy = parse_policy_from_envs(envs)
            return {"ok": True, "policy": policy}
        except Exception as e:
            return _error(e, "get_current_policy")

    def update_resource_field(self, field: str, value: str) -> dict:
        """Surgically update one Vercel env (lens / plugin / sdk) without
        touching the others.

        Used by the dashboard's "⬆ 切换到新版本" buttons. apply_resources_now()
        overwrites the full payload (and would clear plugin if you only meant
        to bump lens) — this method is the non-destructive alternative.
        """
        allowed = {
            "lens_tag": "NIYIEN_LENS_DATA_TAG",
            "plugin_tag": "NIYIEN_PLUGINS_TAG",
            "sdk_base": "NIYIEN_SDK_BASE",
        }
        env_name = allowed.get(str(field or "").strip())
        if not env_name:
            return {"ok": False, "error": f"未知字段: {field} (允许: {list(allowed.keys())})"}
        v = str(value or "").strip()
        if not v:
            return {"ok": False, "error": "value 不能为空"}
        try:
            self._vercel().upsert_envs({env_name: v})
            return {"ok": True, "field": field, "env_name": env_name, "value": v,
                    "message": f"已更新 {env_name} = {v}"}
        except Exception as e:
            return _error(e, "update_resource_field")

    def list_releases(self) -> dict:
        try:
            releases = self._github().list_releases()
            return {
                "ok": True,
                "releases": [
                    {
                        "tag": r.get("tag_name", ""),
                        "name": r.get("name", ""),
                        "body": r.get("body", ""),
                        "published_at": r.get("published_at", ""),
                        "prerelease": bool(r.get("prerelease", False)),
                        "draft": bool(r.get("draft", False)),
                    }
                    for r in releases
                ],
            }
        except Exception as e:
            return _error(e, "list_releases")

    def list_policy_orphan_versions(self) -> dict:
        """policy.versions[] entries whose `tag` no longer exists as a GitHub release.

        These are leftovers from releases that were deleted on GitHub but never
        pruned from the policy whitelist. Surface them so the user can run
        hide_version against them without needing them to appear in the
        live release list.
        """
        try:
            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            versions = policy.get("versions", []) or []
            auto_version = str(policy.get("auto_version", "") or "").strip()

            gh = self._github(cfg)
            releases = gh.list_releases()
            release_tags = {str(r.get("tag_name", "")).strip() for r in releases}

            # An entry is "orphan" if its tag is non-empty and not present in
            # the GitHub releases list. (Entries with empty tag — e.g.
            # artifact-mode rows from older flows — are also orphans.)
            out = []
            for v in versions:
                version = str(v.get("version", "")).strip()
                tag = str(v.get("tag", "")).strip()
                if not version:
                    continue
                missing = (not tag) or (tag not in release_tags)
                if not missing:
                    continue
                # `changelogs` is the multi-language map written by the new
                # publisher UI; missing / non-dict for legacy entries.
                raw_changelogs = v.get("changelogs")
                changelogs_out: dict[str, str] = {}
                if isinstance(raw_changelogs, dict):
                    for code, text in raw_changelogs.items():
                        if isinstance(code, str) and isinstance(text, str):
                            changelogs_out[code] = text
                out.append({
                    "version": version,
                    "tag": tag,
                    "channels": list(v.get("channels", []) or []),
                    "recommended": bool(v.get("recommended", False)),
                    "changelog": str(v.get("changelog", "") or ""),
                    "changelogs": changelogs_out,
                    "is_auto_version": version == auto_version,
                })
            return {"ok": True, "orphans": out, "auto_version": auto_version}
        except Exception as e:
            return _error(e, "list_policy_orphan_versions")

    def list_policy_versions_changelog_map(self) -> dict:
        """Flat lookup map of `{version: {changelog, changelogs}}` over
        `policy.versions[]`. Used by the publisher UI to pre-fill changelog
        tabs when a release/artifact source's final version string exactly
        matches a previously-published entry (avoids re-typing + re-translation
        for plugin-only re-publishes).

        Entries with missing/non-string `version` are skipped. Missing
        `changelogs` (or non-dict) yields an empty dict; missing legacy
        `changelog` yields empty string. No GitHub call — purely policy
        bound, so it's cheap enough to invoke at page load.
        """
        try:
            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            versions = policy.get("versions", []) or []

            out: dict[str, dict] = {}
            for v in versions:
                if not isinstance(v, dict):
                    continue
                version_raw = v.get("version")
                if not isinstance(version_raw, str):
                    continue
                version = version_raw.strip()
                if not version:
                    continue
                raw_changelogs = v.get("changelogs")
                changelogs_out: dict[str, str] = {}
                if isinstance(raw_changelogs, dict):
                    for code, text in raw_changelogs.items():
                        if isinstance(code, str) and isinstance(text, str):
                            changelogs_out[code] = text
                out[version] = {
                    "changelog": str(v.get("changelog", "") or ""),
                    "changelogs": changelogs_out,
                }
            return {"ok": True, "map": out}
        except Exception as e:
            return _error(e, "list_policy_versions_changelog_map")

    def list_action_builds(self, limit: int = 20) -> dict:
        """Recent Action runs for the configured owner/repo.

        Each entry includes `run_number` (repo-local sequential ID, matches
        build.rs's `GITHUB_RUN_NUMBER` used for canonical version suffix).
        """
        try:
            gh = self._github()
            runs = gh.list_repo_workflow_runs(per_page=limit, status="")
            out = []
            for r in runs:
                if str(r.get("path", "")).split("@", 1)[0] == f".github/workflows/{IOS_UPLOAD_WORKFLOW_FILE}":
                    continue
                out.append({
                    "run_id": int(r.get("id", 0) or 0),
                    "run_number": int(r.get("run_number", 0) or 0),
                    "name": r.get("name", ""),
                    "title": r.get("display_title", "") or r.get("head_commit", {}).get("message", "").split("\n", 1)[0],
                    "branch": r.get("head_branch", ""),
                    "head_sha": r.get("head_sha", ""),
                    "status": r.get("status", ""),
                    "conclusion": r.get("conclusion", ""),
                    "url": r.get("html_url", ""),
                    "created_at": r.get("created_at", ""),
                })
            return {"ok": True, "builds": out}
        except Exception as e:
            return _error(e, "list_action_builds")

    def get_action_build_base_version(self, head_sha: str) -> dict:
        """Read the app version at the selected build's immutable commit."""
        import base64

        try:
            if not isinstance(head_sha, str) or not re.fullmatch(r"[0-9a-fA-F]{40}", head_sha):
                raise ValueError("构建提交 SHA 无效")
            payload = self._github().get_contents(path="Cargo.toml", ref=head_sha)
            if payload is None:
                raise RuntimeError("所选构建的提交中没有 Cargo.toml")
            text = base64.b64decode(payload["content"]).decode("utf-8")
            version = cargo_ops.parse_workspace_version(text)
            if not version or not re.fullmatch(r"\d{1,3}\.\d{1,3}\.\d{1,3}", version):
                raise RuntimeError("所选构建的 Cargo.toml 中没有有效的 workspace.package.version")
            return {"ok": True, "version": version}
        except Exception as e:
            return _error(e, "get_action_build_base_version")

    def _ios_source_eligible(self, run: dict, gh) -> bool:
        return bool(
            run.get("status") == "completed"
            and run.get("event") in {"push", "workflow_dispatch"}
            and str(run.get("path", "")).split("@", 1)[0] in IOS_SOURCE_WORKFLOW_PATHS
            and str((run.get("head_repository") or {}).get("full_name", "")).lower()
            == f"{gh.owner}/{gh.repo}".lower()
        )

    def list_ios_upload_builds(self, limit: int = 20) -> dict:
        """List completed builds that still have an IPA, including failed uploads."""
        try:
            gh = self._github()
            limit = max(1, min(int(limit), 50))
            artifacts = gh.list_repo_artifacts(name="niyien-ios", per_page=100)
            builds, seen = [], set()
            for artifact in artifacts:
                if artifact.get("name") != "niyien-ios" or artifact.get("expired"):
                    continue
                run_id = int((artifact.get("workflow_run") or {}).get("id", 0) or 0)
                if not run_id or run_id in seen:
                    continue
                seen.add(run_id)
                run = gh.get_workflow_run(run_id=run_id)
                if not run or not self._ios_source_eligible(run, gh):
                    continue
                builds.append({
                    "run_id": run_id, "run_number": run.get("run_number", 0),
                    "name": run.get("name", ""), "title": run.get("display_title", ""),
                    "branch": run.get("head_branch", ""), "head_sha": run.get("head_sha", ""),
                    "created_at": run.get("created_at", ""), "conclusion": run.get("conclusion", ""),
                })
                if len(builds) >= limit:
                    break
            return {"ok": True, "builds": builds}
        except Exception as e:
            return _error(e, "list_ios_upload_builds")

    def list_ios_connect_uploads(self) -> dict:
        """Return recent standalone upload statuses without opening GitHub."""
        try:
            gh = self._github()
            runs = gh.list_repo_workflow_runs(per_page=100, status="")
            uploads = [{
                "run_id": run.get("id", 0), "title": run.get("display_title", ""),
                "status": run.get("status", ""), "conclusion": run.get("conclusion", ""),
                "created_at": run.get("created_at", ""),
            } for run in runs if str(run.get("path", "")).split("@", 1)[0]
                == f".github/workflows/{IOS_UPLOAD_WORKFLOW_FILE}"]
            return {"ok": True, "uploads": uploads[:10]}
        except Exception as e:
            return _error(e, "list_ios_connect_uploads")

    def upload_existing_ios_ipa(self, source_run_id: int) -> dict:
        """Revalidate the selected artifact and dispatch only the upload workflow."""
        try:
            if type(source_run_id) is not int or not 0 < source_run_id <= 9007199254740991:
                return {"ok": False, "error": "请选择有效的 iOS 构建"}
            gh = self._github()
            run = gh.get_workflow_run(run_id=source_run_id)
            if not run or not self._ios_source_eligible(run, gh):
                return {"ok": False, "error": "所选来源不是本仓库已结束的 iOS 构建，请刷新列表"}
            artifacts = [item for item in gh.list_run_artifacts(run_id=source_run_id)
                         if item.get("name") == "niyien-ios" and not item.get("expired")]
            if len(artifacts) != 1:
                return {"ok": False, "error": "该构建的 IPA 产物已过期、被删除或不唯一，请重新选择"}
            workflows = gh.list_workflows()
            workflow = next((item for item in workflows if item.get("path")
                             == f".github/workflows/{IOS_UPLOAD_WORKFLOW_FILE}"), None)
            if not workflow or workflow.get("state") != "active":
                return {"ok": False, "error": "独立 iOS 上传工作流尚未启用，请先将 ios-upload.yml 和配套脚本推送到仓库默认分支"}
            branch = str(gh.get_repo().get("default_branch", "")).strip()
            if not branch:
                return {"ok": False, "error": "无法读取仓库默认分支，尚未触发上传"}
            gh.dispatch_workflow(IOS_UPLOAD_WORKFLOW_FILE, branch,
                                 inputs={"source_run_id": str(source_run_id)})
            return {"ok": True, "source_run_id": source_run_id,
                    "message": f"已提交构建 #{run.get('run_number', source_run_id)} 的 iOS 上传任务；需要时会先补签名，不重新编译。请刷新下方上传记录查看结果。"}
        except Exception as e:
            return _error(e, "upload_existing_ios_ipa")

    def list_plugin_action_builds(self, limit: int = 20) -> dict:
        """Recent Action runs for the configured plugins owner/repo."""
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            gh = self._gh_for(owner, repo, cfg)
            runs = gh.list_repo_workflow_runs(owner, repo, per_page=limit, status="")
            out = []
            for r in runs:
                run_id = int(r.get("id", 0) or 0)
                artifact_names = []
                if run_id:
                    for a in gh.list_run_artifacts(owner, repo, run_id=run_id):
                        if bool(a.get("expired")):
                            continue
                        name = str(a.get("name", "") or "").strip()
                        if name:
                            artifact_names.append(name)
                out.append({
                    "run_id": run_id,
                    "run_number": int(r.get("run_number", 0) or 0),
                    "name": r.get("name", ""),
                    "title": r.get("display_title", "") or r.get("head_commit", {}).get("message", "").split("\n", 1)[0],
                    "branch": r.get("head_branch", ""),
                    "head_sha": r.get("head_sha", ""),
                    "status": r.get("status", ""),
                    "conclusion": r.get("conclusion", ""),
                    "url": r.get("html_url", ""),
                    "created_at": r.get("created_at", ""),
                    "artifact_names": artifact_names,
                    "artifact_name": ",".join(artifact_names),
                })
            return {"ok": True, "builds": out}
        except Exception as e:
            return _error(e, "list_plugin_action_builds")

    # ---- Publish actions ----

    def get_head_commit_subject(self) -> dict:
        """Return gyroflow repo HEAD commit subject for prefilling build_label."""
        try:
            subject = git_ops.get_head_commit_subject(REPO_ROOT)
            branch = git_ops.get_current_branch(REPO_ROOT)
            return {"ok": True, "subject": subject, "branch": branch}
        except Exception as e:
            return _error(e, "get_head_commit_subject")

    def trigger_action_build(self, build_label: str = "", upload_to_connect: bool = False) -> dict:
        """Dispatch the release workflow for all platforms. No tag created.

        `build_label` surfaces in the Action run name. Empty → fall back to
        the current HEAD commit subject so the old auto-label behavior is
        preserved when the UI doesn't provide one.
        """
        try:
            if type(upload_to_connect) is not bool:
                return {"ok": False, "error": "Connect 上传选项必须是布尔值"}
            branch = git_ops.get_current_branch(REPO_ROOT)
            if not branch:
                return {"ok": False, "error": "无法读取当前分支"}
            local_head = git_ops.get_head_commit_sha(REPO_ROOT)
            cfg = config_module.load_config()
            remote = (cfg.get("git_remote", "origin") or "origin").strip()
            remote_head = git_ops.get_remote_branch_sha(REPO_ROOT, remote, branch)
            if not remote_head:
                return {"ok": False, "error": f"远端 {remote} 上还没有分支 {branch},请先 push"}
            if local_head != remote_head:
                return {
                    "ok": False,
                    "error": f"本地 HEAD ({local_head[:8]}) 与远端 ({remote_head[:8]}) 不一致,Action 只会基于远端已推送的提交编译,请先 git push",
                }
            label = str(build_label or "").strip() or git_ops.get_head_commit_subject(REPO_ROOT) or branch
            self._github(cfg).dispatch_workflow(
                APP_BUILD_WORKFLOW_FILE,
                branch,
                inputs={"build_label": label[:80], "upload_to_connect": "true" if upload_to_connect else "false"},
            )
            return {
                "ok": True,
                "branch": branch,
                "label": label[:80],
                "upload_to_connect": upload_to_connect,
                "message": f"已在 {branch} 分支触发 release 全平台编译" + ("，iOS 编译后上传 Connect" if upload_to_connect else "，iOS 仅编译"),
            }
        except Exception as e:
            return _error(e, "trigger_action_build")

    def create_and_push_tag(self, major: int, minor: int, patch: int, upload_to_connect: bool = False) -> dict:
        """Create and push `v<major>.<minor>.<patch>` tag at current HEAD."""
        try:
            if type(upload_to_connect) is not bool:
                return {"ok": False, "error": "Connect 上传选项必须是布尔值"}
            for v in (major, minor, patch):
                if not isinstance(v, int) or v < 0 or v > 999:
                    return {"ok": False, "error": "版本号必须是 0-999 的整数"}
            tag = f"v{major}.{minor}.{patch}"
            cfg = config_module.load_config()
            remote = (cfg.get("git_remote", "origin") or "origin").strip()
            stale_cleanup: str | None = None
            if git_ops.local_tag_exists(REPO_ROOT, tag):
                # Decide whether the local tag is actually stale (remote already
                # cleared it — typical when the user deleted the GitHub release
                # with "Also delete tag" checked, then wants to redo the same
                # version) or genuinely conflicts with remote.
                remote_has = git_ops.remote_tag_exists(REPO_ROOT, remote, tag)
                if not remote_has:
                    # Stale: remote is the source of truth. Drop the local ref
                    # so the retry can proceed without forcing the user to
                    # `git tag -d` by hand.
                    try:
                        git_ops.run_git(REPO_ROOT, "tag", "-d", tag)
                    except subprocess.CalledProcessError as e:
                        return {
                            "ok": False,
                            "error": (
                                f"清理 stale 本地 tag {tag} 失败: "
                                f"{e.stderr or e.stdout or str(e)};请手动 `git tag -d {tag}` 后重试"
                            ),
                        }
                    stale_cleanup = f"已清理 stale 本地 tag {tag} (远端已不存在)"
                else:
                    # Genuine conflict — both sides have it. Give the user the
                    # context they need to decide (different commit? same?).
                    try:
                        existing_sha = git_ops.run_git(REPO_ROOT, "rev-list", "-n", "1", tag).stdout.strip()[:8]
                    except Exception:
                        existing_sha = "unknown"
                    head_sha = git_ops.get_head_commit_sha(REPO_ROOT)[:8]
                    hint = "与当前 HEAD 一致" if existing_sha == head_sha else f"指向历史 commit (当前 HEAD 是 {head_sha})"
                    return {
                        "ok": False,
                        "error": (
                            f"本地与远端都已存在 tag {tag} → commit {existing_sha} ({hint})。\n"
                            f"处理方式: (1) 换版本号 (默认建议已 +1);或 (2) 若要覆盖:"
                            f"先在 GitHub 上删 release+tag, 然后 `git tag -d {tag}` 删本地后再点打 tag"
                        ),
                    }
            if git_ops.remote_tag_exists(REPO_ROOT, remote, tag):
                return {"ok": False, "error": f"远端 {remote} 已存在 Tag: {tag}"}
            target_version = f"{major}.{minor}.{patch}"
            try:
                bump_diff = _bump_cargo_and_commit_if_needed(
                    REPO_ROOT, remote, target_version
                )
            except subprocess.CalledProcessError as e:
                return {
                    "ok": False,
                    "error": (
                        f"Cargo.toml bump 失败 (git): {e.stderr or e.stdout or str(e)};"
                        f" Cargo.toml 可能已被本地修改但未提交,请手动检查 git status"
                    ),
                }
            except RuntimeError as e:
                return {"ok": False, "error": f"Cargo.toml bump 失败: {e}"}
            if upload_to_connect:
                annotation = f"NiYien release {tag}\n\nNiYien-IOS-Upload-To-Connect: true"
                git_ops.create_and_push_tag(REPO_ROOT, remote, tag, annotation=annotation)
            else:
                git_ops.create_and_push_tag(REPO_ROOT, remote, tag)
            parts = []
            if stale_cleanup:
                parts.append(stale_cleanup)
            if bump_diff:
                parts.append(f"Cargo.toml workspace.version 已同步 ({bump_diff}) 并提交")
            parts.append(f"Tag {tag} 已推送到 {remote}")
            return {
                "ok": True,
                "tag": tag,
                "upload_to_connect": upload_to_connect,
                "cargo_bump": bump_diff,
                "stale_cleanup": stale_cleanup,
                "message": ";".join(parts),
            }
        except subprocess.CalledProcessError as e:
            return {
                "ok": False,
                "error": f"git 命令失败: {e.stderr or e.stdout or str(e)}",
            }
        except Exception as e:
            return _error(e, "create_and_push_tag")

    # ---- Remote tag creation for plugin / lens repos (no local clone needed) ----

    def _gh_for(self, owner: str, repo: str, cfg: dict | None = None) -> GitHubClient:
        """GitHubClient targeting a specific owner/repo (vs. main gyroflow)."""
        cfg = cfg if cfg is not None else config_module.load_config()
        return GitHubClient(
            owner=owner,
            repo=repo,
            token=cfg.get("github_token", ""),
            proxy_url=cfg.get("network_proxy", ""),
        )

    # ---- Local-clone probing + tag suggestion ----

    def _find_local_clone(self, repo_name: str) -> Path | None:
        """Return local path to a sibling clone if it exists as a git repo.

        Convention: clones live alongside gyroflow at `<gyroflow parent>/<repo_name>`.
        e.g. C:/Users/Jhe/Desktop/github/gyroflow-plugins
        """
        candidate = REPO_ROOT.parent / repo_name
        if candidate.is_dir() and (candidate / ".git").exists():
            return candidate
        return None

    @staticmethod
    def _parse_semver_tag(tag: str) -> tuple[int, int, int] | None:
        """Parse `vX.Y.Z` or `X.Y.Z` (ignoring any trailing pre-release)."""
        m = re.match(r"^v?(\d+)\.(\d+)\.(\d+)", str(tag or "").strip())
        if not m:
            return None
        return int(m.group(1)), int(m.group(2)), int(m.group(3))

    def _latest_semver_tag(self, tags: list[dict]) -> tuple[int, int, int] | None:
        best: tuple[int, int, int] | None = None
        for t in tags:
            parsed = self._parse_semver_tag(t.get("name", ""))
            if parsed and (best is None or parsed > best):
                best = parsed
        return best

    def _cargo_version(self) -> tuple[int, int, int] | None:
        try:
            cargo = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
            m = re.search(r'^\s*version\s*=\s*"(\d+)\.(\d+)\.(\d+)', cargo, re.MULTILINE)
            if m:
                return int(m.group(1)), int(m.group(2)), int(m.group(3))
        except Exception:
            pass
        return None

    def get_gyroflow_latest_tag_suggestion(self) -> dict:
        """Suggest next gyroflow tag — always the max(latest tag, Cargo.toml)
        with patch incremented by 1. So an existing `v1.6.3` or a Cargo.toml
        pinned at `1.6.3` both produce `1.6.4` as the next default.
        """
        try:
            cfg = config_module.load_config()
            gh = self._github(cfg)
            candidates: list[tuple[int, int, int]] = []
            try:
                tags = gh.list_repo_tags(gh.owner, gh.repo, per_page=100)
                latest = self._latest_semver_tag(tags)
                if latest:
                    candidates.append(latest)
            except Exception:
                pass
            cargo = self._cargo_version()
            if cargo:
                candidates.append(cargo)
            if not candidates:
                return {"ok": True, "major": 1, "minor": 0, "patch": 1, "source": "default"}
            base = max(candidates)
            return {
                "ok": True,
                "major": base[0],
                "minor": base[1],
                "patch": base[2] + 1,
                "source": "latest_tag" if base == candidates[0] else "cargo_toml",
            }
        except Exception as e:
            return _error(e, "get_gyroflow_latest_tag_suggestion")

    def get_plugin_latest_tag_suggestion(self) -> dict:
        """Suggest next plugin tag — max(latest plugin tag, gyroflow Cargo.toml) + 1.
        Plugin versions typically track gyroflow main's version, so the
        Cargo.toml fallback keeps them aligned on a fresh plugin repo.
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            candidates: list[tuple[int, int, int]] = []
            try:
                gh = self._gh_for(owner, repo, cfg)
                tags = gh.list_repo_tags(owner, repo, per_page=100)
                latest = self._latest_semver_tag(tags)
                if latest:
                    candidates.append(latest)
            except Exception:
                pass
            cargo = self._cargo_version()
            if cargo:
                candidates.append(cargo)
            if not candidates:
                return {"ok": True, "major": 1, "minor": 0, "patch": 1, "source": "default"}
            base = max(candidates)
            return {
                "ok": True,
                "major": base[0],
                "minor": base[1],
                "patch": base[2] + 1,
                "source": "latest_tag" if base == candidates[0] else "cargo_toml",
            }
        except Exception as e:
            return _error(e, "get_plugin_latest_tag_suggestion")

    def _push_tag_via_api_or_clone(
        self,
        repo_folder_name: str,
        owner: str,
        repo: str,
        tag: str,
        cfg: dict,
        *,
        bump_cargo_to: str | None = None,
    ) -> dict:
        """Preferred: GitHub API (zero local dependency).
        Fallback: local clone + git push (reuses system git credentials).

        When `bump_cargo_to` is set, the GitHub API path is skipped — editing a
        file (Cargo.toml) requires a local checkout. The local clone path then
        bumps `[workspace.package].version` if it does not already match
        `bump_cargo_to`, commits the change, and pushes before tagging.
        """
        api_error: str | None = None
        if bump_cargo_to is None:
            # --- Try API first (no Cargo edit needed) ---
            try:
                gh = self._gh_for(owner, repo, cfg)
                sha = gh.get_default_branch_sha(owner, repo)
                if not sha:
                    raise RuntimeError(f"{owner}/{repo} 默认分支 HEAD sha 读取失败")
                gh.create_remote_tag(owner, repo, tag, sha)
                return {
                    "ok": True,
                    "tag": tag,
                    "repo": f"{owner}/{repo}",
                    "via": "api",
                    "sha": sha,
                    "message": f"已通过 GitHub API 为 {owner}/{repo} 创建 tag {tag}",
                }
            except Exception as e:
                api_error = f"{e.__class__.__name__}: {e}"

        # --- Local clone path (forced when bump_cargo_to is set) ---
        local = self._find_local_clone(repo_folder_name)
        if not local:
            if bump_cargo_to is not None:
                return {
                    "ok": False,
                    "error": (
                        f"需要本地 clone {repo_folder_name}/ 来同步 Cargo.toml workspace.version"
                        f" 到 {bump_cargo_to},但未找到。请先 clone {owner}/{repo} 到 {repo_folder_name}/。"
                    ),
                }
            return {
                "ok": False,
                "error": f"API 失败 ({api_error}),且未找到本地 clone {repo_folder_name}/",
            }
        remote = (cfg.get("git_remote", "origin") or "origin").strip()
        stale_cleanup: str | None = None
        if git_ops.local_tag_exists(local, tag):
            # Same logic as the main repo path: if the remote already cleared
            # the tag (typical when the user deleted the GitHub release with
            # "Also delete tag" checked, then wants to redo the same version),
            # the local ref is stale — drop it and continue.
            if not git_ops.remote_tag_exists(local, remote, tag):
                try:
                    git_ops.run_git(local, "tag", "-d", tag)
                except subprocess.CalledProcessError as e:
                    return {
                        "ok": False,
                        "error": (
                            f"清理 stale 本地 tag {tag} ({local.name}) 失败: "
                            f"{e.stderr or e.stdout or str(e)};"
                            f" 请手动 `git tag -d {tag}` 后重试"
                        ),
                    }
                stale_cleanup = f"已清理 stale 本地 tag {tag} (远端已不存在)"
            else:
                note = "" if bump_cargo_to is None else " (Cargo.toml 未做改动)"
                return {
                    "ok": False,
                    "error": (
                        f"本地与 {owner}/{repo} 远端都已存在 tag: {tag}{note}。"
                        f"请先在 GitHub 上删 release+tag, 然后 `git tag -d {tag}` 删本地后重试"
                        + (f" (API 错误: {api_error})" if api_error else "")
                    ),
                }
        elif git_ops.remote_tag_exists(local, remote, tag):
            note = "" if bump_cargo_to is None else " (Cargo.toml 未做改动)"
            return {
                "ok": False,
                "error": (
                    f"{owner}/{repo} 远端已存在 tag: {tag}{note}"
                    + (f" (API 错误: {api_error})" if api_error else "")
                ),
            }
        bump_diff: str | None = None
        if bump_cargo_to is not None:
            try:
                bump_diff = _bump_cargo_and_commit_if_needed(
                    local, remote, bump_cargo_to
                )
            except subprocess.CalledProcessError as e:
                return {
                    "ok": False,
                    "error": (
                        f"Cargo.toml bump 失败 (git): {e.stderr or e.stdout or str(e)};"
                        f" 本地 {local!s} 的 Cargo.toml 可能已被改动但未提交,请手动 git status / checkout 处理"
                    ),
                }
            except RuntimeError as e:
                return {"ok": False, "error": f"Cargo.toml bump 失败: {e}"}
        try:
            git_ops.create_and_push_tag(local, remote, tag)
        except subprocess.CalledProcessError as e:
            err_msg = (
                f"本地 git 失败: {e.stderr or e.stdout or str(e)}"
                if bump_cargo_to is not None
                else f"API 失败 ({api_error});本地 git 也失败: {e.stderr or e.stdout or str(e)}"
            )
            return {"ok": False, "error": err_msg}
        result = {
            "ok": True,
            "tag": tag,
            "repo": f"{owner}/{repo}",
            "via": "local-clone" if bump_cargo_to is not None else "local-clone-fallback",
            "workdir": str(local),
            "cargo_bump": bump_diff,
            "stale_cleanup": stale_cleanup,
        }
        if bump_cargo_to is not None:
            parts: list[str] = []
            if stale_cleanup:
                parts.append(stale_cleanup)
            if bump_diff:
                parts.append(f"Cargo.toml workspace.version 已同步 ({bump_diff}) 并提交")
            parts.append(f"已在本地 {local.name} 打 tag {tag} 并 push 到 {remote}")
            result["message"] = "; ".join(parts)
        else:
            result["api_error"] = api_error
            cleanup_prefix = f"{stale_cleanup}; " if stale_cleanup else ""
            result["message"] = (
                f"{cleanup_prefix}API 失败({api_error}),"
                f"已 fallback 到本地 {local.name} 打 tag 并 push 到 {remote}"
            )
        return result

    def get_plugin_head_commit_subject(self) -> dict:
        """Return remote default branch HEAD commit subject for the plugin repo.

        Plugin repo is not locally cloned (per setup convention), so we hit
        GitHub `/repos/{owner}/{repo}/commits/{default_branch}` and take the
        first line of the commit message. Matches the prefill semantics of
        gyroflow's own `get_head_commit_subject` (which uses `git log`).
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            gh = self._gh_for(owner, repo, cfg)
            meta = gh.get_repo(owner, repo)
            branch = str(meta.get("default_branch", "")).strip() or "main"
            commit = gh.get_branch_head_commit(owner, repo, branch)
            message = str((commit.get("commit") or {}).get("message", "")).strip()
            subject = message.splitlines()[0].strip() if message else ""
            return {"ok": True, "subject": subject, "branch": branch, "owner": owner, "repo": repo}
        except Exception as e:
            return _error(e, "get_plugin_head_commit_subject")

    def trigger_plugin_action_build(self, build_label: str = "") -> dict:
        """Dispatch the plugin repo's release.yml on its default branch — no tag.

        Mirrors `trigger_action_build` for the plugin repo. There is no local
        clone to compare HEAD against, so we just dispatch on whatever the
        remote default branch points at right now. Empty `build_label` falls
        back to the latest pushed commit's subject (same behavior as the
        gyroflow trigger).
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            gh = self._gh_for(owner, repo, cfg)
            meta = gh.get_repo(owner, repo)
            branch = str(meta.get("default_branch", "")).strip() or "main"
            label = str(build_label or "").strip()
            if not label:
                try:
                    commit = gh.get_branch_head_commit(owner, repo, branch)
                    message = str((commit.get("commit") or {}).get("message", "")).strip()
                    label = (message.splitlines()[0].strip() if message else "") or branch
                except Exception:
                    label = branch
            gh.dispatch_workflow(
                APP_BUILD_WORKFLOW_FILE,
                branch,
                inputs={"build_label": label[:80]},
                owner=owner,
                repo=repo,
            )
            return {
                "ok": True,
                "branch": branch,
                "label": label[:80],
                "owner": owner,
                "repo": repo,
                "message": f"已在 {owner}/{repo} 的 {branch} 分支触发 {APP_BUILD_WORKFLOW_FILE}",
            }
        except Exception as e:
            return _error(e, "trigger_plugin_action_build")

    def create_plugin_tag(self, major: int, minor: int, patch: int) -> dict:
        """Create `v<major>.<minor>.<patch>` tag on plugin repo.

        Forces the local-clone path (bypassing the GitHub API tag shortcut) so we
        can sync `[workspace.package].version` in the plugin repo's Cargo.toml
        before tagging. plugin build.rs reads CARGO_PKG_VERSION at compile time
        to embed the PE FileVersion — without this sync the tagged release
        carries a stale internal version (see v2.1.2 incident on 2026-04-25).
        """
        try:
            for v in (major, minor, patch):
                if not isinstance(v, int) or v < 0 or v > 999:
                    return {"ok": False, "error": "版本号必须是 0-999 的整数"}
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            target_version = f"{major}.{minor}.{patch}"
            return self._push_tag_via_api_or_clone(
                repo,
                owner,
                repo,
                f"v{target_version}",
                cfg,
                bump_cargo_to=target_version,
            )
        except Exception as e:
            return _error(e, "create_plugin_tag")

    def get_lens_next_tag_suggestion(self) -> dict:
        """Pre-fill suggestion for lens tag UI: today's YYYYMMDD + next N.

        N is computed by scanning existing tags for `data-v<today>.*` and
        adding 1 to the max suffix (start at 1 if none).
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("lens_data_owner", "")).strip()
            repo = str(cfg.get("lens_data_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 lens_data_owner / lens_data_repo"}
            today = datetime.now().strftime("%Y%m%d")
            try:
                tags = self._gh_for(owner, repo, cfg).list_repo_tags(owner, repo, per_page=100)
            except Exception as e:
                return {
                    "ok": True,
                    "date": today,
                    "suggested_n": 1,
                    "suggested_tag": f"data-v{today}.1",
                    "warning": f"list_repo_tags 失败 ({e.__class__.__name__}: {e});序号默认为 1",
                }
            max_n = 0
            prefix = f"data-v{today}."
            for t in tags:
                name = str(t.get("name", ""))
                if name.startswith(prefix):
                    try:
                        n = int(name[len(prefix):])
                        if n > max_n:
                            max_n = n
                    except ValueError:
                        continue
            suggested_n = max_n + 1
            return {
                "ok": True,
                "date": today,
                "suggested_n": suggested_n,
                "suggested_tag": f"data-v{today}.{suggested_n}",
            }
        except Exception as e:
            return _error(e, "get_lens_next_tag_suggestion")

    def create_lens_tag(self, date: str = "", suffix_n: int = 0) -> dict:
        """Create `data-v<YYYYMMDD>.<N>` tag on lens repo default branch.

        date: empty → today's YYYYMMDD; otherwise must be 8-digit string.
        suffix_n: 0 → auto-compute as max existing + 1; otherwise use as given.
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("lens_data_owner", "")).strip()
            repo = str(cfg.get("lens_data_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 lens_data_owner / lens_data_repo"}
            date = str(date or "").strip() or datetime.now().strftime("%Y%m%d")
            if not re.fullmatch(r"\d{8}", date):
                return {"ok": False, "error": f"date 必须是 8 位数字 YYYYMMDD,收到: {date!r}"}
            gh = self._gh_for(owner, repo, cfg)
            n = int(suffix_n or 0)
            if n <= 0:
                tags = gh.list_repo_tags(owner, repo, per_page=100)
                prefix = f"data-v{date}."
                max_n = 0
                for t in tags:
                    name = str(t.get("name", ""))
                    if name.startswith(prefix):
                        try:
                            max_n = max(max_n, int(name[len(prefix):]))
                        except ValueError:
                            continue
                n = max_n + 1
            tag = f"data-v{date}.{n}"
            return self._push_tag_via_api_or_clone(repo, owner, repo, tag, cfg)
        except Exception as e:
            return _error(e, "create_lens_tag")

    def get_plugin_latest_run(self) -> dict:
        """Return plugin repo's most recent successful workflow run, so the
        resources view can show 'currently serving run #N · <title>'.
        """
        try:
            cfg = config_module.load_config()
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if not (owner and repo):
                return {"ok": False, "error": "config 里缺少 plugins_owner / plugins_repo"}
            runs = self._gh_for(owner, repo, cfg).list_repo_workflow_runs(
                owner, repo, per_page=10, status=""
            )
            latest = next(
                (r for r in runs if r.get("conclusion") == "success"),
                None,
            )
            if not latest:
                return {"ok": True, "run": None, "note": "plugin 仓库没有 successful run"}
            return {
                "ok": True,
                "run": {
                    "run_id": int(latest.get("id", 0) or 0),
                    "run_number": int(latest.get("run_number", 0) or 0),
                    "title": latest.get("display_title", "") or latest.get("head_commit", {}).get("message", "").split("\n", 1)[0],
                    "branch": latest.get("head_branch", ""),
                    "html_url": latest.get("html_url", ""),
                    "created_at": latest.get("created_at", ""),
                },
            }
        except Exception as e:
            return _error(e, "get_plugin_latest_run")

    # ---- Resources orchestration ----

    def get_resources_state(self) -> dict:
        """Current Lens/Plugin/SDK envs from Vercel + stored publish_defaults."""
        try:
            cfg = config_module.load_config()
            defaults = (cfg.get("publish_defaults") or {})
            envs = {}
            try:
                envs = self._vercel(cfg).list_envs_decrypted()
            except Exception as e:
                return {
                    "ok": True,
                    "defaults": defaults,
                    "current": {},
                    "error": f"Vercel 读取失败: {e}",
                }
            return {
                "ok": True,
                "defaults": defaults,
                "current": {
                    # Decoupled bundle tags (`lens-<sha12>` / `plugin-<sha12>`).
                    "NIYIEN_LENS_RELEASE_TAG": envs.get("NIYIEN_LENS_RELEASE_TAG", ""),
                    "NIYIEN_PLUGIN_RELEASE_TAG": envs.get("NIYIEN_PLUGIN_RELEASE_TAG", ""),
                    "NIYIEN_LENS_VERSION": envs.get("NIYIEN_LENS_VERSION", ""),
                    "NIYIEN_LENS_DATA_TAG": envs.get("NIYIEN_LENS_DATA_TAG", ""),
                    "NIYIEN_PLUGINS_SOURCE_MODE": envs.get("NIYIEN_PLUGINS_SOURCE_MODE", ""),
                    "NIYIEN_PLUGINS_TAG": envs.get("NIYIEN_PLUGINS_TAG", ""),
                    "NIYIEN_PLUGINS_ARTIFACT_NAME": envs.get("NIYIEN_PLUGINS_ARTIFACT_NAME", ""),
                    "NIYIEN_PLUGINS_RUN_ID": envs.get("NIYIEN_PLUGINS_RUN_ID", ""),
                    "NIYIEN_SDK_BASE": envs.get("NIYIEN_SDK_BASE", ""),
                    "NIYIEN_LENS_DISABLED": envs.get("NIYIEN_LENS_DISABLED", ""),
                    "NIYIEN_PLUGINS_DISABLED": envs.get("NIYIEN_PLUGINS_DISABLED", ""),
                    "NIYIEN_SDK_DISABLED": envs.get("NIYIEN_SDK_DISABLED", ""),
                },
            }
        except Exception as e:
            return _error(e, "get_resources_state")

    def get_latest_resource_tags(self) -> dict:
        """Best-effort latest tag lookup for the publish-plan UI.

        When NIYIEN_LENS_RELEASE_TAG / NIYIEN_PLUGINS_TAG are empty (first
        publish on a fresh deploy), the publish-plan inputs would otherwise
        stay blank and trip the `_start_pan123_publish` narrow-scope guard.
        This API gives the frontend a "fill the blank with the upstream
        latest release" suggestion so the operator can just click submit.

        Returns {ok, lens_tag, plugin_tag, sdk_base, errors}. Per-resource
        failures populate `errors[resource]` but never throw — callers
        always get a complete shape, with empty strings for unavailable
        sources.
        """
        DEFAULT_SDK_BASE = "https://www.niyien.com/api/sdk/"
        out: dict = {
            "ok": True,
            "lens_tag": "",
            "plugin_tag": "",
            "sdk_base": DEFAULT_SDK_BASE,
            "errors": {},
        }
        try:
            cfg = config_module.load_config()
        except Exception as e:
            return _error(e, "get_latest_resource_tags")
        try:
            owner = str(cfg.get("lens_data_owner", "")).strip()
            repo = str(cfg.get("lens_data_repo", "")).strip()
            if owner and repo:
                releases = self._gh_for(owner, repo, cfg).list_repo_releases(owner, repo)
                latest = next(
                    (r for r in releases
                     if not r.get("draft") and not r.get("prerelease")),
                    releases[0] if releases else None,
                )
                if latest:
                    out["lens_tag"] = str(latest.get("tag_name", "")).strip()
        except Exception as e:
            out["errors"]["lens"] = f"{e.__class__.__name__}: {e}"
        try:
            owner = str(cfg.get("plugins_owner", "")).strip()
            repo = str(cfg.get("plugins_repo", "")).strip()
            if owner and repo:
                releases = self._gh_for(owner, repo, cfg).list_repo_releases(owner, repo)
                latest = next(
                    (r for r in releases
                     if not r.get("draft") and not r.get("prerelease")),
                    releases[0] if releases else None,
                )
                if latest:
                    out["plugin_tag"] = str(latest.get("tag_name", "")).strip()
        except Exception as e:
            out["errors"]["plugin"] = f"{e.__class__.__name__}: {e}"
        return out

    def _fetch_lens_metadata_for_tag(self, cfg: dict, lens_tag: str) -> dict:
        """Read lens release's metadata.json to extract version + sha256.

        Returns {"version": int|str, "sha256": str} or {} on any failure.
        Used by apply_resources_now to populate NIYIEN_LENS_VERSION /
        NIYIEN_LENS_SHA256 envs alongside NIYIEN_LENS_DATA_TAG — without
        these the manifest API hands clients lens.version=0 which
        disables the auto-update path for bundled lens data.
        """
        if not lens_tag:
            return {}
        try:
            owner = str(cfg.get("lens_data_owner", "")).strip()
            repo = str(cfg.get("lens_data_repo", "")).strip()
            if not (owner and repo):
                return {}
            gh = self._gh_for(owner, repo, cfg)
            releases = gh.list_repo_releases(owner, repo)
            target = next(
                (r for r in releases if str(r.get("tag_name", "")).strip() == lens_tag),
                None,
            )
            if not target:
                return {}
            asset = next(
                (a for a in target.get("assets", [])
                 if str(a.get("name", "")).strip() == "gyroflow-niyien-lens.cbor.gz.json"),
                None,
            )
            download_url = str((asset or {}).get("browser_download_url", "")).strip()
            if not download_url:
                return {}
            import json as _json
            import requests
            from .helpers import build_proxy_mapping
            token = self._get_publish_secret("GITHUB_TOKEN", cfg=cfg)
            headers = {"Accept": "application/json"}
            if token:
                headers["Authorization"] = f"Bearer {token}"
            proxies = build_proxy_mapping(cfg.get("network_proxy", ""))
            kwargs = {"headers": headers, "timeout": 30}
            if proxies:
                kwargs["proxies"] = proxies
            resp = requests.get(download_url, **kwargs)
            resp.raise_for_status()
            meta = _json.loads(resp.text)
            if isinstance(meta, dict):
                return {"version": meta.get("version"), "sha256": meta.get("sha256")}
        except Exception:
            pass
        return {}

    def apply_resources_now(self, payload: dict) -> dict:
        """Immediately upsert Lens/Plugin/SDK env vars to Vercel (live).

        `payload` keys: lens_tag, plugin_mode, plugin_tag, plugin_artifact_name, sdk_base.

        `lens_tag` is the niyien-lens-data GitHub release tag (mapped to
        `entry.lens_release_tag`). `plugin_tag` is the gyroflow-plugins
        release tag (release mode only). The 123 网盘 directory names
        (`lens-<sha12>` / `plugin-<sha12>`) are read back from vercel envs
        `NIYIEN_LENS_RELEASE_TAG` / `NIYIEN_PLUGIN_RELEASE_TAG`, which the
        publish flow set on the prior `publish_and_push`. This lets the
        switch operate on already-uploaded bundles without re-running the
        whole publish pipeline.
        """
        try:
            lens_tag = str(payload.get("lens_tag", "")).strip()
            plugin_mode = str(payload.get("plugin_mode", "")).strip().lower() or "release"
            plugin_tag = str(payload.get("plugin_tag", "")).strip()
            plugin_artifact = str(payload.get("plugin_artifact_name", "")).strip()
            try:
                plugin_run_id = int(payload.get("plugin_run_id", 0) or 0)
            except (TypeError, ValueError):
                plugin_run_id = 0
            sdk_base = str(payload.get("sdk_base", "")).strip()
            if not lens_tag:
                return {"ok": False, "error": "Lens Tag 不能为空"}
            if plugin_mode not in ("release", "artifact"):
                return {"ok": False, "error": f"plugin_mode 必须是 release/artifact,不是 {plugin_mode}"}
            if plugin_mode == "release" and not plugin_tag:
                return {"ok": False, "error": "release 模式下 Plugin Tag 不能为空"}
            if plugin_mode == "artifact" and not plugin_artifact:
                return {"ok": False, "error": "artifact 模式下 Plugin Artifact Name 不能为空"}
            cfg = config_module.load_config()
            mapping = {
                "NIYIEN_LENS_DATA_TAG": lens_tag,
                "NIYIEN_PLUGINS_SOURCE_MODE": plugin_mode,
                "NIYIEN_PLUGINS_TAG": plugin_tag if plugin_mode == "release" else "",
                "NIYIEN_PLUGINS_ARTIFACT_NAME": plugin_artifact if plugin_mode == "artifact" else "",
                "NIYIEN_PLUGINS_RUN_ID": str(plugin_run_id) if plugin_mode == "artifact" and plugin_run_id > 0 else "",
                "NIYIEN_SDK_BASE": sdk_base,
                "NIYIEN_LENS_DISABLED": "",
                "NIYIEN_PLUGINS_DISABLED": "",
                "NIYIEN_SDK_DISABLED": "",
            }
            # Pull lens version/sha256 from the release's metadata.json so
            # the manifest API can hand a non-zero lens.version to clients.
            meta = self._fetch_lens_metadata_for_tag(cfg, lens_tag)
            lens_extras: list[str] = []
            if meta.get("version") is not None:
                mapping["NIYIEN_LENS_VERSION"] = str(meta["version"])
                lens_extras.append(f"version={meta['version']}")
            if meta.get("sha256"):
                mapping["NIYIEN_LENS_SHA256"] = str(meta["sha256"])
                lens_extras.append(f"sha256={str(meta['sha256'])[:10]}...")
            extras_note = f" (lens metadata: {', '.join(lens_extras)})" if lens_extras else " (lens metadata 未读到)"
            # Read the 123 网盘 dir tags that the prior publish flow recorded.
            # Without these the policy entry can't surface a working
            # `entry.lens_tag` / `entry.plugin_tag` for CN clients (CN URLs
            # walk RELEASES_ROOT/<dir_tag>/...).
            current_envs = self._vercel(cfg).list_envs_decrypted()
            lens_dir_tag = str(current_envs.get("NIYIEN_LENS_RELEASE_TAG", "")).strip()
            plugin_dir_tag = str(current_envs.get("NIYIEN_PLUGIN_RELEASE_TAG", "")).strip()
            # Resolve plugin nightly.link in artifact mode. Prefer an explicit
            # run id from the selected artifact list; fall back to the most
            # recent run that produced the requested artifact name.
            plugin_owner = str(cfg.get("plugins_owner", "") or "NiYien").strip()
            plugin_repo = str(cfg.get("plugins_repo", "") or "gyroflow-plugins").strip()
            artifact_resolve_note = ""
            if plugin_mode == "artifact" and plugin_artifact:
                # plugin_artifact may be a CSV list (publish scripts treat it
                # the same way). All names in one publish come from the same
                # workflow run, so any one of them resolves to the same run_id.
                # Try them in order and stop at the first match.
                csv_names = [
                    item.strip()
                    for item in str(plugin_artifact).split(",")
                    if item.strip()
                ]
                if not csv_names:
                    artifact_resolve_note = "⚠ plugin_artifact_name 为空, global_plugins_base 留空"
                elif plugin_run_id > 0:
                    gh_client = self._gh_for(plugin_owner, plugin_repo, cfg)
                    try:
                        artifacts = gh_client.list_run_artifacts(
                            plugin_owner, plugin_repo, run_id=plugin_run_id,
                        )
                    except Exception as e:
                        artifact_resolve_note = f"⚠ 指定 run_id={plugin_run_id} 的 artifact 查询失败({e})"
                        artifacts = []
                    valid = [
                        a for a in artifacts
                        if not bool(a.get("expired"))
                        and str(a.get("name", "")).strip() in csv_names
                    ]
                    matched_names = {str(a.get("name", "")).strip() for a in valid}
                    if all(name in matched_names for name in csv_names):
                        artifact_resolve_note = f"plugin nightly.link 已解析: run-{plugin_run_id} (explicit run_id)"
                    else:
                        artifact_resolve_note = (
                            f"⚠ 指定 run_id={plugin_run_id} 未找到全部 artifact name, "
                            "global_plugins_base 留空"
                        )
                        plugin_run_id = 0
                else:
                    gh_client = self._gh_for(plugin_owner, plugin_repo, cfg)
                    last_err: Exception | None = None
                    tried_names: list[str] = []
                    for name in csv_names:
                        tried_names.append(name)
                        try:
                            artifacts = gh_client.list_repo_artifacts(
                                plugin_owner, plugin_repo, name=name, per_page=10,
                            )
                        except Exception as e:
                            last_err = e
                            continue
                        valid = [
                            a for a in artifacts
                            if not bool(a.get("expired"))
                            and isinstance(a.get("workflow_run"), dict)
                            and int(a["workflow_run"].get("id", 0) or 0) > 0
                        ]
                        if valid:
                            # GitHub returns artifacts newest-first.
                            plugin_run_id = int(valid[0]["workflow_run"]["id"])
                            artifact_resolve_note = (
                                f"plugin nightly.link 已解析: run-{plugin_run_id} "
                                f"(via artifact={name})"
                            )
                            break
                    if plugin_run_id == 0:
                        if last_err is not None:
                            artifact_resolve_note = (
                                f"⚠ GitHub artifact 查询失败({last_err}), "
                                f"已试 {len(tried_names)} 个 name, global_plugins_base 留空"
                            )
                        else:
                            artifact_resolve_note = (
                                f"⚠ {len(tried_names)} 个 artifact name 都没有未过期的 run, "
                                f"global_plugins_base 留空(docs 将回退到 release-latest)"
                            )
            if plugin_mode == "release" and plugin_tag != str(current_envs.get("NIYIEN_PLUGINS_TAG", "")).strip():
                plugin_dir_tag = self._resolve_plugin_bundle_tag_for_source_ref(
                    cfg=cfg,
                    vercel_envs=current_envs,
                    current_tag=plugin_dir_tag,
                    target_source_ref=plugin_tag,
                )
                mapping["NIYIEN_PLUGIN_RELEASE_TAG"] = plugin_dir_tag
            if plugin_mode == "artifact":
                target_plugin_source_ref = (
                    f"actions-run-{int(plugin_run_id)}" if int(plugin_run_id or 0) > 0 else ""
                )
                if not target_plugin_source_ref:
                    return {
                        "ok": False,
                        "error": (
                            "artifact 模式未能解析插件 GitHub Actions run；"
                            f"{artifact_resolve_note or '请检查 Plugin Artifact Name'}"
                        ),
                    }
                plugin_dir_tag = self._resolve_plugin_bundle_tag_for_source_ref(
                    cfg=cfg,
                    vercel_envs=current_envs,
                    current_tag=plugin_dir_tag,
                    target_source_ref=target_plugin_source_ref,
                )
                mapping["NIYIEN_PLUGIN_RELEASE_TAG"] = plugin_dir_tag
            mapping["NIYIEN_PLUGINS_RUN_ID"] = (
                str(plugin_run_id) if plugin_mode == "artifact" and plugin_run_id > 0 else ""
            )
            sync_note, policy_json = self._prepare_resources_policy_update(
                cfg,
                vercel_envs=current_envs,
                lens_release_tag=lens_tag,
                lens_dir_tag=lens_dir_tag,
                lens_version=meta.get("version"),
                lens_sha=str(meta.get("sha256") or ""),
                plugin_mode=plugin_mode,
                plugin_release_tag=plugin_tag,
                plugin_dir_tag=plugin_dir_tag,
                plugin_artifact_name=plugin_artifact,
                plugin_run_id=plugin_run_id,
                plugin_owner=plugin_owner,
                plugin_repo=plugin_repo,
            )
            if policy_json:
                mapping["NIYIEN_RELEASE_POLICY_JSON"] = policy_json
            self._vercel(cfg).upsert_envs(mapping)
            # Vercel runtime env vars only affect new deployments. Without a
            # redeploy the manifest API keeps serving the previous env
            # snapshot, which is what made earlier "立即切换" calls look
            # like no-ops. Trigger unconditionally; _trigger_deploy_hook
            # falls back to the Vercel REST API if no hook is configured.
            try:
                hook_note = self._trigger_deploy_hook(cfg)
            except Exception as e:
                hook_note = f"redeploy 触发失败: {e}"
            # The switch changes the effective lens data tag → refresh the
            # docs supported-camera list. Warning-only, never blocks.
            cameras_note = self._sync_supported_cameras_after_publish(cfg, lens_tag)
            cameras_segment = f"; {cameras_note}" if cameras_note else ""
            artifact_segment = f"; {artifact_resolve_note}" if artifact_resolve_note else ""
            return {
                "ok": True,
                "message": f"已 upsert {len(mapping)} 个 env 到 Vercel{extras_note}{artifact_segment}; {sync_note}; {hook_note}{cameras_segment}",
                "deploy_hook": hook_note,
                "policy_sync": sync_note,
                "artifact_resolve": artifact_resolve_note,
            }
        except Exception as e:
            return _error(e, "apply_resources_now")

    def _resolve_plugin_bundle_tag_for_source_ref(self, *, cfg: dict,
                                                  vercel_envs: dict,
                                                  current_tag: str,
                                                  target_source_ref: str) -> str:
        client_id = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=vercel_envs, cfg=cfg)
        client_secret = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=vercel_envs, cfg=cfg)
        root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=vercel_envs)
        if not (client_id and client_secret and root_id):
            raise RuntimeError("切换插件来源需要 PAN123 凭据来确认对应的 plugin bundle")
        client = Pan123Client(client_id, client_secret, proxy_url=cfg.get("network_proxy", ""))
        bundles = self._list_plugin_bundle_sources(client, root_id)
        return self._select_plugin_bundle_tag_for_source_ref(
            bundles,
            current_tag=current_tag,
            target_source_ref=target_source_ref,
        )

    def _list_plugin_bundle_sources(self, client: Pan123Client, root_id: int) -> list[dict]:
        if not EXPECTED_PLUGIN_FILENAMES:
            raise RuntimeError("EXPECTED_PLUGIN_FILENAMES is empty; refusing to validate plugin bundles")
        bundles: list[dict] = []
        for child in client.list_directory(root_id):
            if int(child.get("type", -1)) != 1:
                continue
            tag = str(child.get("filename") or child.get("name") or "").strip()
            if not tag.startswith("plugin-"):
                continue
            bundle_dir_id = client._entry_id(child)
            if bundle_dir_id <= 0:
                continue
            entries = client.list_directory(bundle_dir_id)
            file_names = {
                str(entry.get("filename") or entry.get("name") or "").strip()
                for entry in entries
                if int(entry.get("type", -1)) == 0
            }
            files_missing = [name for name in EXPECTED_PLUGIN_FILENAMES if name not in file_names]
            manifest, manifest_error = self._read_plugin_bundle_manifest(client, entries)
            declared_files = [str(item.get("path", "")) for item in manifest.get("files", []) if isinstance(item, dict)]
            files_missing.extend(name for name in declared_files if name not in file_names and name not in files_missing)
            bundles.append({
                "tag": tag,
                "plugin_source_ref": str(manifest.get("plugin_source_ref", "")).strip(),
                "complete": not files_missing,
                "files_missing": files_missing,
                "manifest_error": manifest_error,
                "plugins_packages": self._plugin_packages_from_manifest(manifest),
            })
        return bundles

    @staticmethod
    def _plugin_packages_from_manifest(manifest: dict) -> dict:
        packages = {}
        for item in manifest.get("files", []):
            if not isinstance(item, dict):
                continue
            name, sha, size = item.get("path"), item.get("sha256"), item.get("size")
            if name not in EXPECTED_PLUGIN_ASSETS or not isinstance(sha, str):
                continue
            if len(sha) != 64 or any(c not in "0123456789abcdefABCDEF" for c in sha):
                continue
            if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
                continue
            packages[name] = {"sha256": sha.lower(), "size": size}
        return packages

    @staticmethod
    def _plugin_packages_env(summary: dict) -> str:
        import json as _json
        return _json.dumps({
            "plugin_tag": summary["plugin_tag"],
            "plugin_source_ref": summary.get("plugin_source_ref", ""),
            "global_plugins_base": summary.get("global_plugins_base", ""),
            "packages": summary.get("plugins_packages", {}),
        }, separators=(",", ":"))

    def _plugin_packages_for_bundle(self, cfg: dict, envs: dict, tag: str, source_ref: str) -> dict:
        import json as _json
        try:
            stored = _json.loads(envs.get("NIYIEN_PLUGINS_PACKAGES_JSON", "{}"))
        except (TypeError, ValueError):
            stored = {}
        if isinstance(stored, dict) and stored.get("plugin_tag") == tag and stored.get("plugin_source_ref") == source_ref:
            return stored.get("packages", {})
        client_id = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=envs, cfg=cfg)
        client_secret = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=envs, cfg=cfg)
        root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=envs)
        if not (client_id and client_secret and root_id and tag and source_ref):
            return {}
        client = Pan123Client(client_id, client_secret, proxy_url=cfg.get("network_proxy", ""))
        bundle = next((item for item in self._list_plugin_bundle_sources(client, root_id)
                       if item["tag"] == tag and item["plugin_source_ref"] == source_ref and item["complete"]), None)
        return bundle["plugins_packages"] if bundle else {}

    def _read_plugin_bundle_manifest(self, client: Pan123Client, entries: list[dict]) -> tuple[dict, str]:
        manifest_entry = next(
            (
                entry for entry in entries
                if str(entry.get("filename") or entry.get("name") or "").strip() == PLUGIN_MANIFEST_ASSET_NAME
                and int(entry.get("type", -1)) == 0
            ),
            None,
        )
        if not manifest_entry:
            return {}, "missing manifest"
        manifest_id = client._entry_id(manifest_entry)
        if manifest_id <= 0:
            return {}, "invalid manifest file id"
        try:
            import json as _json
            parsed = _json.loads(client.fetch_file_text(manifest_id))
        except Exception as err:
            return {}, str(err)
        if not isinstance(parsed, dict):
            return {}, "manifest is not a JSON object"
        return parsed, ""

    @staticmethod
    def _select_plugin_bundle_tag_for_source_ref(bundles: list[dict], *,
                                                 current_tag: str,
                                                 target_source_ref: str) -> str:
        target_ref = str(target_source_ref or "").strip()
        if not target_ref:
            raise RuntimeError("plugin_source_ref 不能为空")
        current = str(current_tag or "").strip()
        matches: list[str] = []
        seen: list[str] = []
        for bundle in bundles:
            tag = str(bundle.get("tag", "")).strip()
            source_ref = str(bundle.get("plugin_source_ref", "")).strip()
            complete = bool(bundle.get("complete", False))
            if tag:
                suffix = "" if complete else " (incomplete)"
                manifest_error = str(bundle.get("manifest_error", "")).strip()
                error_suffix = f" ({manifest_error})" if manifest_error else ""
                seen.append(f"{tag}:{source_ref or 'no-source-ref'}{suffix}{error_suffix}")
            if tag and complete and source_ref == target_ref:
                matches.append(tag)
        if current and current in matches:
            return current
        if matches:
            return matches[0]
        details = ", ".join(seen[:8]) if seen else "no plugin bundles found"
        raise RuntimeError(f"123 plugin bundle not found for {target_ref}; available: {details}")

    def _prepare_resources_policy_update(self, cfg: dict, *,
                                         vercel_envs: dict | None = None,
                                         lens_release_tag: str = "",
                                         lens_dir_tag: str = "",
                                         lens_version=None,
                                         lens_sha: str = "",
                                         plugin_mode: str = "",
                                         plugin_release_tag: str = "",
                                         plugin_dir_tag: str = "",
                                         plugin_artifact_name: str = "",
                                         plugin_run_id: int = 0,
                                         plugin_owner: str = "NiYien",
                                         plugin_repo: str = "gyroflow-plugins") -> tuple[str, str]:
        """Mirror Lens/Plugin fields into every NIYIEN_RELEASE_POLICY_JSON entry.

        Two distinct lens identifiers exist and the manifest reads them in
        different places:
        - `lens_release_tag` is the niyien-lens-data GitHub release tag, used
          by the docs Global branch to build `releases/download/<tag>/...`.
        - `lens_dir_tag` is the 123 网盘 directory name (`lens-<sha12>`),
          used by the CN branch to walk `RELEASES_ROOT/<tag>/...`.
        The same split applies to plugins (`plugin_release_tag` vs
        `plugin_dir_tag`). Empty inputs leave the existing entry value
        untouched so a partial switch can't blank out the other component's
        state.

        In artifact mode the function also computes `global_plugins_base`
        (nightly.link wrapper) and `plugins_source_ref` from `plugin_run_id`
        so the docs Global branch returns nightly URLs without requiring a
        full publish_and_push run.
        """
        import json as _json
        envs = vercel_envs if vercel_envs is not None else self._vercel(cfg).list_envs_decrypted()
        raw = str(envs.get("NIYIEN_RELEASE_POLICY_JSON", "")).strip()
        if not raw:
            return "policy 为空,跳过 entry 镜像", ""
        try:
            policy = _json.loads(raw)
        except _json.JSONDecodeError:
            return "policy 不是合法 JSON,跳过 entry 镜像", ""
        versions = policy.get("versions") or []
        if not versions:
            return "policy.versions 为空,跳过 entry 镜像", ""
        try:
            lens_version_val = int(lens_version) if lens_version is not None and str(lens_version).strip() != "" else None
        except (TypeError, ValueError):
            lens_version_val = lens_version
        plugin_mode_norm = str(plugin_mode or "").strip().lower()
        global_plugins_base = ""
        plugins_source_ref = ""
        plugins_source_tag = ""
        if plugin_mode_norm == "artifact":
            if int(plugin_run_id or 0) > 0 and plugin_owner and plugin_repo:
                global_plugins_base = (
                    f"https://nightly.link/{plugin_owner}/{plugin_repo}"
                    f"/actions/runs/{int(plugin_run_id)}/"
                )
                plugins_source_ref = f"actions-run-{int(plugin_run_id)}"
            if plugin_artifact_name:
                plugins_source_tag = plugin_artifact_name
        elif plugin_mode_norm == "release":
            if plugin_release_tag:
                plugins_source_ref = plugin_release_tag
                plugins_source_tag = plugin_release_tag
                global_plugins_base = (
                    f"https://github.com/{plugin_owner}/{plugin_repo}/releases/download/{plugin_release_tag}/"
                )
        plugin_packages = self._plugin_packages_for_bundle(cfg, envs, plugin_dir_tag, plugins_source_ref) if plugin_mode_norm else None
        changed_entries = 0
        for entry in versions:
            if not isinstance(entry, dict):
                continue
            entry_changed = False
            # Lens
            if lens_release_tag and entry.get("lens_release_tag") != lens_release_tag:
                entry["lens_release_tag"] = lens_release_tag
                entry_changed = True
            if lens_dir_tag and entry.get("lens_tag") != lens_dir_tag:
                entry["lens_tag"] = lens_dir_tag
                entry_changed = True
            if lens_version_val is not None and entry.get("lens_version") != lens_version_val:
                entry["lens_version"] = lens_version_val
                entry_changed = True
            if lens_sha and entry.get("lens_sha256") != lens_sha:
                entry["lens_sha256"] = lens_sha
                entry_changed = True
            # Plugin
            if plugin_packages is not None and entry.get("plugins_packages") != plugin_packages:
                entry["plugins_packages"] = plugin_packages
                entry_changed = True
            if plugin_mode_norm and entry.get("plugins_source_mode") != plugin_mode_norm:
                entry["plugins_source_mode"] = plugin_mode_norm
                entry_changed = True
            if plugin_dir_tag and entry.get("plugin_tag") != plugin_dir_tag:
                entry["plugin_tag"] = plugin_dir_tag
                entry_changed = True
            if global_plugins_base and entry.get("global_plugins_base") != global_plugins_base:
                entry["global_plugins_base"] = global_plugins_base
                entry_changed = True
            if plugins_source_ref and entry.get("plugins_source_ref") != plugins_source_ref:
                entry["plugins_source_ref"] = plugins_source_ref
                entry_changed = True
            if plugins_source_tag and entry.get("plugins_source_tag") != plugins_source_tag:
                entry["plugins_source_tag"] = plugins_source_tag
                entry_changed = True
            if entry_changed:
                changed_entries += 1
        if not changed_entries:
            return "所有 entry 已与新值一致,无需写回", ""
        policy_json = _json.dumps(policy, ensure_ascii=False, indent=2)
        return f"已镜像到 {changed_entries}/{len(versions)} 个 policy entry", policy_json

    def _sync_resources_into_policy_entries(self, cfg: dict, **kwargs) -> str:
        sync_note, policy_json = self._prepare_resources_policy_update(cfg, **kwargs)
        if policy_json:
            self._vercel(cfg).upsert_envs({"NIYIEN_RELEASE_POLICY_JSON": policy_json})
        return sync_note

    def save_resources_defaults(self, payload: dict) -> dict:
        """Save Lens/Plugin/SDK defaults to control_center.config.json's publish_defaults."""
        try:
            cfg = config_module.load_config()
            defaults = dict(cfg.get("publish_defaults") or {})
            defaults["lens_data_tag"] = str(payload.get("lens_tag", "")).strip()
            defaults["plugins_source_mode"] = str(payload.get("plugin_mode", "release")).strip().lower() or "release"
            defaults["plugins_tag"] = str(payload.get("plugin_tag", "")).strip()
            defaults["plugins_artifact_name"] = str(payload.get("plugin_artifact_name", "")).strip()
            defaults["sdk_base"] = str(payload.get("sdk_base", "")).strip()
            cfg["publish_defaults"] = defaults
            config_module.save_config(cfg)
            return {"ok": True, "message": f"已保存到 {config_module.CONFIG_FILE}"}
        except Exception as e:
            return _error(e, "save_resources_defaults")

    # ---- Pan123 secrets resolution ----
    # Three-layer fallback (vercel -> os.environ -> config) — copied from the
    # legacy Tkinter UI so we keep the same operator workflow.

    @staticmethod
    def _pan123_config_key(env_name: str) -> str:
        return {
            "PAN123_CLIENT_ID": "pan123_client_id",
            "PAN123_CLIENT_SECRET": "pan123_client_secret",
            "PAN123_RELEASES_ROOT_ID": "pan123_releases_root_id",
            "GITHUB_TOKEN": "github_token",
        }.get(env_name, "")

    def _get_publish_secret(self, env_name: str, *, vercel_envs: dict | None = None,
                            cfg: dict | None = None) -> str:
        """Resolve PAN123_* / GITHUB_TOKEN from vercel envs → os.environ → config."""
        if vercel_envs is None:
            vercel_envs = {}
        if cfg is None:
            cfg = config_module.load_config()
        for candidate in (
            str(vercel_envs.get(env_name, "")).strip(),
            str(os.environ.get(env_name, "")).strip(),
            str(cfg.get(self._pan123_config_key(env_name), "")).strip()
            if self._pan123_config_key(env_name) else "",
        ):
            if candidate:
                return candidate
        return ""

    def _pan123_releases_root_id(self, *, cfg: dict | None = None,
                                 vercel_envs: dict | None = None) -> int:
        raw = self._get_publish_secret("PAN123_RELEASES_ROOT_ID",
                                       vercel_envs=vercel_envs, cfg=cfg)
        try:
            return int(raw)
        except (TypeError, ValueError):
            return 0

    # ---- Pan123 auto-publish on action ----

    def _build_pan123_publish_command(self, *, app_tag: str, cfg: dict,
                                      vercel_envs: dict, output_dir: Path,
                                      app_run_id: int = 0,
                                      scope: list[str] | None = None,
                                      publish_overrides: dict | None = None) -> list[str]:
        """Construct the publish_pan123_release.py CLI.

        `app_run_id > 0` switches to artifact mode (`--app-source-mode=artifact
        --app-run-id=N`); zero stays release mode. The `app_tag` is still
        required in either mode because the script uses it to name the 123
        网盘 directory (`pan123.ensure_release_dir(app_tag)`).

        `scope` selects which bundles to publish; defaults to all three
        (app + lens + plugin). When narrower (e.g. ["plugin"]) the script
        skips other downloads/uploads and `finalize_summary` only carries
        the published component's tags.
        """
        script_path = REPO_ROOT / "_scripts" / "publish_pan123_release.py"
        overrides = dict(publish_overrides or {})
        # Lens / plugin / sdk pulled from current Vercel env values (same as
        # what the manifest API will hand out — keeps cn 123 mirror in sync).
        # Fall back to publish_defaults from control_center.config.json when a
        # Vercel env is missing, so a stale or unset env doesn't silently feed
        # the publish script empty / outdated artifact names.
        defaults = dict(cfg.get("publish_defaults") or {})
        lens_tag = str(overrides.get("lens_tag", "")).strip() \
            or str(vercel_envs.get("NIYIEN_LENS_DATA_TAG", "")).strip() \
            or str(defaults.get("lens_data_tag", "")).strip()
        plugins_mode = str(overrides.get("plugin_mode", "")).strip().lower() \
            or str(vercel_envs.get("NIYIEN_PLUGINS_SOURCE_MODE", "")).strip().lower() \
            or str(defaults.get("plugins_source_mode", "")).strip().lower() \
            or "release"
        plugins_tag = str(overrides.get("plugin_tag", "")).strip() \
            or str(vercel_envs.get("NIYIEN_PLUGINS_TAG", "")).strip() \
            or str(defaults.get("plugins_tag", "")).strip()
        plugins_artifact = str(overrides.get("plugin_artifact_name", "")).strip() \
            or str(vercel_envs.get("NIYIEN_PLUGINS_ARTIFACT_NAME", "")).strip() \
            or str(defaults.get("plugins_artifact_name", "")).strip()
        try:
            plugins_run_id = int(
                overrides.get("plugin_run_id", "")
                or vercel_envs.get("NIYIEN_PLUGINS_RUN_ID", "")
                or defaults.get("plugins_run_id", "")
                or 0
            )
        except (TypeError, ValueError):
            plugins_run_id = 0
        sdk_base = str(overrides.get("sdk_base", "")).strip() \
            or str(vercel_envs.get("NIYIEN_SDK_BASE", "")).strip() \
            or str(defaults.get("sdk_base", "")).strip()

        app_source_mode = "artifact" if int(app_run_id or 0) > 0 else "release"
        cmd: list[str] = [
            sys.executable,
            str(script_path),
            "--workspace", str(REPO_ROOT),
            "--output-dir", str(output_dir),
            "--app-tag", app_tag,
            "--app-source-mode", app_source_mode,
            "--app-owner", str(cfg.get("github_owner", "")).strip(),
            "--app-repo", str(cfg.get("github_repo", "")).strip(),
            "--lens-owner", str(cfg.get("lens_data_owner", "")).strip(),
            "--lens-repo", str(cfg.get("lens_data_repo", "")).strip(),
            "--plugins-owner", str(cfg.get("plugins_owner", "")).strip(),
            "--plugins-repo", str(cfg.get("plugins_repo", "")).strip(),
            "--plugins-source-mode", plugins_mode,
        ]
        if scope:
            cmd.extend(["--scope", ",".join(scope)])
        if app_source_mode == "artifact":
            cmd.extend(["--app-run-id", str(int(app_run_id))])
        if lens_tag:
            cmd.extend(["--lens-tag", lens_tag])
        if plugins_tag:
            cmd.extend(["--plugins-tag", plugins_tag])
        if plugins_artifact:
            cmd.extend(["--plugins-artifact-name", plugins_artifact])
        if plugins_mode == "artifact" and plugins_run_id > 0:
            cmd.extend(["--plugins-run-id", str(plugins_run_id)])
        if sdk_base:
            cmd.extend(["--sdk-base", sdk_base])
        return cmd

    def _start_pan123_publish(self, *, app_tag: str, app_version: str,
                              app_run_id: int = 0,
                              scope: list[str] | None = None,
                              publish_overrides: dict | None = None,
                              on_finalize=None) -> dict:
        """Submit a pan123 publish task. Returns {ok, token} or {ok:False, error}.

        Spawns publish_pan123_release.py in a worker thread; the frontend
        polls poll_publish_progress(token) for live updates.

        `scope` is a subset of {"app","lens","plugin"} (default: all three).
        Narrow scopes are rejected when NIYIEN_LENS_RELEASE_TAG /
        NIYIEN_PLUGIN_RELEASE_TAG aren't seeded yet — first publish on the
        decoupled layout must run full to initialize those envs.
        """
        try:
            cfg = config_module.load_config()
            try:
                vercel_envs = self._vercel(cfg).list_envs_decrypted()
            except Exception:
                vercel_envs = {}
            # Validate required secrets up-front so the user sees a clear error
            # instead of a buried subprocess crash.
            missing = [
                name for name in ("GITHUB_TOKEN", "PAN123_CLIENT_ID",
                                  "PAN123_CLIENT_SECRET", "PAN123_RELEASES_ROOT_ID")
                if not self._get_publish_secret(name, vercel_envs=vercel_envs, cfg=cfg)
            ]
            if missing:
                return {
                    "ok": False,
                    "error": "缺少必要凭据: " + ", ".join(missing)
                             + " — 在 Vercel envs / 系统环境变量 / control_center.config.json 任一处配齐",
                }

            # Default scope = full publish. Lens-only / plugin-only narrow
            # scopes need both new envs already populated — otherwise the
            # manifest URL builder produces broken `lens.url` / `plugins_base`
            # for the *other* component. App-only scope doesn't touch
            # lens/plugin URLs, so it doesn't need this guard.
            full_scope = ["app", "lens", "plugin"]
            scope_list = list(scope) if scope else list(full_scope)
            touches_resources = "lens" in scope_list or "plugin" in scope_list
            is_full = scope_list == full_scope
            if touches_resources and not is_full:
                if not str(vercel_envs.get("NIYIEN_LENS_RELEASE_TAG", "")).strip() \
                   or not str(vercel_envs.get("NIYIEN_PLUGIN_RELEASE_TAG", "")).strip():
                    return {
                        "ok": False,
                        "error": "首次解耦发布请先用「推送全量」初始化 NIYIEN_LENS_RELEASE_TAG / "
                                 "NIYIEN_PLUGIN_RELEASE_TAG,然后再用「仅 Lens」或「仅 Plugin」",
                    }

            output_dir = REPO_ROOT / "_deployment" / "_publish_local" / app_tag
            command = self._build_pan123_publish_command(
                app_tag=app_tag, cfg=cfg, vercel_envs=vercel_envs, output_dir=output_dir,
                app_run_id=app_run_id, scope=scope_list, publish_overrides=publish_overrides,
            )

            # Build env: copy os.environ + inject required secrets + proxy
            env = dict(os.environ)
            for name in ("GITHUB_TOKEN", "PAN123_CLIENT_ID",
                         "PAN123_CLIENT_SECRET", "PAN123_RELEASES_ROOT_ID"):
                env[name] = self._get_publish_secret(name, vercel_envs=vercel_envs, cfg=cfg)
            from .helpers import normalize_proxy_url
            proxy = normalize_proxy_url(cfg.get("network_proxy", ""))
            if proxy:
                for k in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY",
                          "http_proxy", "https_proxy", "all_proxy"):
                    env[k] = proxy

            stdout_log = output_dir / "publish_local_stdout.log"
            script_path = REPO_ROOT / "_scripts" / "publish_pan123_release.py"

            mode_label = f"artifact (run={app_run_id})" if app_run_id else "release"

            def _runner(reporter, task):
                reporter.status(f"准备同步 {app_tag} → 123 网盘 [{mode_label}] (version={app_version})")
                summary = run_publish_subprocess(
                    reporter, task,
                    script_path=script_path,
                    command=command,
                    cwd=REPO_ROOT,
                    env=env,
                    stdout_log_path=stdout_log,
                )
                summary["app_tag"] = app_tag
                summary["app_version"] = app_version
                summary["app_run_id"] = app_run_id

                # Phase 2 of two-phase commit: now that 123 网盘 has the
                # files, push policy to Vercel + trigger deploy hook so
                # cn clients see the new manifest. Run this inside the
                # task runner (vs. the previous on_success callback) so
                # the operator sees the phase 2 progress in the log
                # panel as it happens, and so a manifest push failure
                # turns into a real task failure (task.ok=False).
                if callable(on_finalize):
                    reporter.status("phase 2/2: 推送 policy + 触发 deploy hook")
                    reporter.log("123 上传完成,开始推送 manifest...")
                    finalize_summary = summary.get("finalize_summary") or {}
                    if finalize_summary:
                        reporter.log(
                            f"finalize_summary: scope={finalize_summary.get('scope')}, "
                            f"lens_tag={finalize_summary.get('lens_tag') or '(skipped)'}, "
                            f"plugin_tag={finalize_summary.get('plugin_tag') or '(skipped)'}, "
                            f"lens_version={finalize_summary.get('lens_version')}, "
                            f"lens_sha256={(finalize_summary.get('lens_sha256') or '')[:16]}..."
                        )
                    try:
                        hook_note = on_finalize(finalize_summary)
                    except Exception as e:
                        reporter.log(f"✗ manifest push failed: {e}")
                        raise
                    summary["manifest_finalize_note"] = hook_note
                    summary["manifest_pushed"] = True
                    reporter.log(f"✓ manifest pushed: {hook_note}")
                return summary

            return TASKS.submit(_runner)
        except Exception as e:
            return _error(e, "_start_pan123_publish")

    # ---- Public API for frontend ----

    def start_pan123_publish_manual(self, tag: str = "", version: str = "",
                                    run_id: int = 0,
                                    scope: list[str] | None = None) -> dict:
        """User-initiated retry of pan123 sync for a specific tag.

        `run_id > 0` triggers artifact-mode (--app-source-mode=artifact
        --app-run-id=N). `scope` selects which bundles to publish (default:
        all three). When scope omits 'app', `tag` may be empty — the script
        won't touch any app installer directory in that case.

        Used by the dashboard "手动上传" button (full scope) and by the
        inventory shows a missing/incomplete tag dir. Returns {ok, token}
        or {ok:False, error}. Single-task model — refuses if another
        publish is already running.
        """
        tag = str(tag or "").strip()
        scope_list = list(scope) if scope else ["app", "lens", "plugin"]
        if "app" in scope_list and not tag:
            return {"ok": False, "error": "tag 必填 (当 scope 包含 app 时)"}
        try:
            run_id_int = int(run_id or 0)
        except (TypeError, ValueError):
            run_id_int = 0
        # Manual publish runs need a finalize callback too — without it the
        # newly-uploaded lens_tag / plugin_tag would never get persisted to
        # Vercel envs, leaving manifest API stuck on the old (or empty)
        # values. policy is NOT touched (that's execute_app_action's job).
        cfg_capture = config_module.load_config()
        def _on_resource_finalize(finalize_summary: dict) -> str:
            return self._finalize_resource_envs_to_vercel(cfg_capture, finalize_summary)
        return self._start_pan123_publish(
            app_tag=tag,
            app_version=str(version or "").strip(),
            app_run_id=run_id_int,
            scope=scope_list,
            on_finalize=_on_resource_finalize,
        )

    def _finalize_resource_envs_to_vercel(self, cfg: dict, finalize_summary: dict) -> str:
        """Upsert lens/plugin/lens-version envs after a manual publish.

        Same retry behaviour as `_finalize_publish_to_manifest`, but doesn't
        touch NIYIEN_RELEASE_POLICY_JSON. Used by `start_pan123_publish_manual`
        (dashboard "手动上传" + resources-view scoped publishes) — those
        flows must not move auto_version or rewrite policy entries.
        """
        import time as _time
        upsert: dict[str, str] = {}
        summary_scope = {
            str(item).strip().lower()
            for item in finalize_summary.get("scope", [])
            if str(item).strip()
        } if isinstance(finalize_summary.get("scope"), (list, tuple, set)) else set()
        sdk_in_scope = bool({"lens", "plugin", "sdk"} & summary_scope)
        if finalize_summary.get("lens_tag"):
            upsert["NIYIEN_LENS_RELEASE_TAG"] = str(finalize_summary["lens_tag"])
            upsert["NIYIEN_LENS_DISABLED"] = ""
        if finalize_summary.get("plugin_tag"):
            upsert["NIYIEN_PLUGIN_RELEASE_TAG"] = str(finalize_summary["plugin_tag"])
            upsert["NIYIEN_PLUGINS_DISABLED"] = ""
            upsert["NIYIEN_PLUGINS_PACKAGES_JSON"] = self._plugin_packages_env(finalize_summary)
        if finalize_summary.get("lens_version") is not None:
            upsert["NIYIEN_LENS_VERSION"] = str(finalize_summary["lens_version"])
        if finalize_summary.get("lens_sha256"):
            upsert["NIYIEN_LENS_SHA256"] = str(finalize_summary["lens_sha256"])
        if sdk_in_scope and finalize_summary.get("global_sdk_base"):
            upsert["NIYIEN_SDK_BASE"] = str(finalize_summary["global_sdk_base"])
            upsert["NIYIEN_SDK_DISABLED"] = ""
        if not upsert:
            return "no resource env to upsert (scope=app only?)"
        last_err: Exception | None = None
        attempts = 0
        for attempt in range(3):
            attempts = attempt + 1
            try:
                self._vercel(cfg).upsert_envs(upsert)
                last_err = None
                break
            except Exception as e:
                last_err = e
                if attempt < 2 and self._is_retryable_http_error(e):
                    _time.sleep(1.5 * (2 ** attempt))
                else:
                    break  # deterministic 4xx → don't waste the backoff
        if last_err is not None:
            raise RuntimeError(f"upsert resource envs failed after {attempts} attempt(s): {last_err}")
        try:
            hook_note = self._trigger_deploy_hook(cfg)
            return f"resource envs upserted ({', '.join(upsert.keys())}); {hook_note}"
        except Exception as e:
            return f"resource envs upserted but deploy hook failed: {e}"

    def poll_publish_progress(self, token: str) -> dict:
        """Frontend polls this every ~500ms while a publish task is running."""
        return TASKS.poll(token)

    def cancel_publish(self, token: str) -> dict:
        """User-initiated cancel — sends SIGTERM to the publish subprocess."""
        return TASKS.cancel(token)

    def get_pan123_inventory(self) -> dict:
        """For each entry in policy.versions[], list which expected files exist
        on 123 网盘. Returns a list of {version, tag, files_present, files_missing,
        complete, is_auto_version}.

        Only checks app installer files (per EXPECTED_APP_ASSETS). Lens/plugin/
        sdk are uploaded under the same tag dir but their filenames depend on
        the upstream release content, so we don't gate completeness on them.
        """
        try:
            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            # IMPORTANT: list_env_records returns raw `value` field which is
            # the encrypted envelope (`{"v":"v2","c":"..."}` or its base64
            # form starting with `eyJ`) for any env with `type=encrypted`.
            # NIYIEN_LENS_RELEASE_TAG / NIYIEN_PLUGIN_RELEASE_TAG are written
            # as encrypted (upsert_envs default), so we must use
            # list_envs_decrypted which falls back to the single-env decrypt
            # endpoint per record. Without this, dashboard surfaces the raw
            # envelope blob as "current: <ciphertext>".
            vercel_envs = vercel.list_envs_decrypted()

            cid = self._get_publish_secret("PAN123_CLIENT_ID", vercel_envs=vercel_envs, cfg=cfg)
            csec = self._get_publish_secret("PAN123_CLIENT_SECRET", vercel_envs=vercel_envs, cfg=cfg)
            root_id = self._pan123_releases_root_id(cfg=cfg, vercel_envs=vercel_envs)
            if not (cid and csec and root_id):
                return {"ok": False, "error": "pan123 凭据未配置 (PAN123_CLIENT_ID/SECRET/RELEASES_ROOT_ID)"}

            client = Pan123Client(cid, csec, proxy_url=cfg.get("network_proxy", ""))
            auto_version = str(policy.get("auto_version", "") or "").strip()
            versions = policy.get("versions", []) or []

            out: list[dict] = []
            for v in versions:
                tag = str(v.get("tag", "")).strip()
                version = str(v.get("version", "")).strip()
                if not version:
                    continue
                run_id = int(v.get("run_id", 0) or 0)
                packages = v.get("packages") if isinstance(v.get("packages"), dict) else {}
                if not tag:
                    # Legacy artifact-mode entry without a synthetic tag —
                    # can't address a pan123 directory. Newer entries get
                    # `tag=run-<run_id>` set on creation so they go through
                    # the normal exists/complete checks below.
                    out.append({
                        "version": version, "tag": "",
                        "channels": list(v.get("channels", []) or []),
                        "is_auto_version": version == auto_version,
                        "exists": False,
                        "files_present": [],
                        "files_missing": [],
                        "complete": False,
                        "no_tag": True,
                        "run_id": run_id,
                        "packages": packages,
                    })
                    continue
                tag_entry = client.find_child(root_id, tag, is_dir=True)
                if not tag_entry:
                    out.append({
                        "version": version, "tag": tag,
                        "channels": list(v.get("channels", []) or []),
                        "is_auto_version": version == auto_version,
                        "exists": False,
                        "files_present": [],
                        "files_missing": list(EXPECTED_APP_ASSETS),
                        "complete": False,
                        "run_id": run_id,
                        "packages": packages,
                    })
                    continue
                tag_dir_id = int(tag_entry.get("fileID") or tag_entry.get("fileId") or 0)
                children = client.list_directory(tag_dir_id)
                names = {str(c.get("filename") or c.get("name") or "").strip() for c in children}
                present = [n for n in EXPECTED_APP_ASSETS if n in names]
                missing = [n for n in EXPECTED_APP_ASSETS if n not in names]
                out.append({
                    "version": version, "tag": tag,
                    "channels": list(v.get("channels", []) or []),
                    "is_auto_version": version == auto_version,
                    "exists": True,
                    "files_present": present,
                    "files_missing": missing,
                    "complete": not missing,
                    "run_id": run_id,
                    "packages": packages,
                })
            # ---- Decoupled bundle scan: lens-* / plugin-* / sdk/ ----
            # Per-component bundle directories are hash-named (immutable
            # contents), so we cache derived fields keyed by `<name>#<fileID>`
            # and re-use across refreshes. SDK is a single flat directory.
            current_lens_tag = str(vercel_envs.get("NIYIEN_LENS_RELEASE_TAG", "")).strip()
            current_plugin_tag = str(vercel_envs.get("NIYIEN_PLUGIN_RELEASE_TAG", "")).strip()
            lens_bundles: list[dict] = []
            plugin_bundles: list[dict] = []
            sdk_status: dict = {
                "exists": False,
                "files_present": [],
                "files_missing": list(EXPECTED_SDK_ASSETS),
                "complete": False,
                "total_size_mb": 0.0,
                "file_count": 0,
            }
            scan_error = ""
            try:
                bundle_cache = load_bundle_cache()
                cache_dirty = False

                root_children = client.list_directory(root_id)

                def _scan_bundle(child: dict, expected_filenames: tuple,
                                 manifest_filename: str, current_tag: str) -> dict:
                    """Scan a single bundle directory; reuse cached manifest fields."""
                    name = str(child.get("filename") or child.get("name") or "").strip()
                    bundle_dir_id = client._entry_id(child)
                    cache_key = f"{name}#{bundle_dir_id}"
                    cached = bundle_cache.get(cache_key)
                    # Cache stores manifest_* fields only — file presence still
                    # has to be re-verified each scan because partial uploads
                    # can leave a directory in a half-populated state that the
                    # cache can't observe.
                    bundle_entries = client.list_directory(bundle_dir_id)
                    file_names = {
                        str(f.get("filename") or f.get("name") or "").strip()
                        for f in bundle_entries
                        if int(f.get("type", -1)) == 0
                    }
                    files_present = [n for n in expected_filenames if n in file_names]
                    files_missing = [n for n in expected_filenames if n not in file_names]
                    has_manifest = manifest_filename in file_names
                    total_size, file_count = client.directory_total_size(bundle_dir_id)

                    manifest_fields: dict = {}
                    manifest_clean = False
                    if cached and not cached.get("manifest_error"):
                        manifest_fields = {k: v for k, v in cached.items()
                                           if k.startswith("manifest_")}
                        manifest_clean = True
                    elif has_manifest:
                        try:
                            manifest_entry = next(
                                (f for f in bundle_entries
                                 if str(f.get("filename") or f.get("name") or "").strip() == manifest_filename
                                 and int(f.get("type", -1)) == 0),
                                None,
                            )
                            if manifest_entry:
                                manifest_fid = client._entry_id(manifest_entry)
                                text = client.fetch_file_text(manifest_fid)
                                import json as _json
                                parsed = _json.loads(text)
                                if isinstance(parsed, dict):
                                    # Surface the manifest fields useful to ops.
                                    # Both lens and plugin manifests share these
                                    # keys in the new schema (see publish
                                    # script's build_lens_manifest /
                                    # build_plugin_manifest).
                                    for k in (
                                        "lens_tag", "lens_hash", "lens_release_tag",
                                        "plugin_tag", "plugin_hash",
                                        "plugin_source_mode", "plugin_source_ref",
                                        "plugins_release_tag",
                                        "generated_at", "kind",
                                    ):
                                        if k in parsed:
                                            manifest_fields[f"manifest_{k}"] = parsed[k]
                                    manifest_clean = True
                        except Exception as merr:
                            manifest_fields = {"manifest_error": str(merr)}

                    bundle = {
                        "tag": name,
                        "fileID": bundle_dir_id,
                        "is_current": bool(current_tag) and name == current_tag,
                        "files_present": files_present,
                        "files_missing": files_missing,
                        "complete": not files_missing,
                        "has_manifest": has_manifest,
                        "file_count": file_count,
                        "expected_count": len(expected_filenames),
                        "total_size_mb": round(total_size / 1024 / 1024, 2),
                        "created_at": str(child.get("createAt") or child.get("createTime") or ""),
                        "from_cache": bool(cached and not cached.get("manifest_error")),
                        **manifest_fields,
                    }
                    if manifest_clean and not cached:
                        # Only cache when the manifest read succeeded fresh.
                        cache_entry = {k: v for k, v in bundle.items()
                                       if k.startswith("manifest_")}
                        bundle_cache[cache_key] = cache_entry
                        nonlocal cache_dirty
                        cache_dirty = True
                    return bundle

                for child in root_children:
                    if int(child.get("type", -1)) != 1:
                        continue
                    name = str(child.get("filename") or child.get("name") or "").strip()
                    if name.startswith("lens-"):
                        if EXPECTED_LENS_FILENAMES:
                            lens_bundles.append(_scan_bundle(
                                child, EXPECTED_LENS_FILENAMES,
                                LENS_MANIFEST_ASSET_NAME, current_lens_tag,
                            ))
                    elif name.startswith("plugin-"):
                        if EXPECTED_PLUGIN_FILENAMES:
                            plugin_bundles.append(_scan_bundle(
                                child, EXPECTED_PLUGIN_FILENAMES,
                                PLUGIN_MANIFEST_ASSET_NAME, current_plugin_tag,
                            ))
                    elif name == "sdk":
                        # SDK = flat dir at releases/sdk/. Files carry version
                        # in their filename so older clients still find their
                        # version even after a new SDK was uploaded.
                        sdk_dir_id = client._entry_id(child)
                        sdk_entries = client.list_directory(sdk_dir_id)
                        sdk_names = {
                            str(f.get("filename") or f.get("name") or "").strip()
                            for f in sdk_entries
                            if int(f.get("type", -1)) == 0
                        }
                        total_size, file_count = client.directory_total_size(sdk_dir_id)
                        present = [n for n in EXPECTED_SDK_ASSETS if n in sdk_names]
                        missing = [n for n in EXPECTED_SDK_ASSETS if n not in sdk_names]
                        sdk_status = {
                            "exists": True,
                            "fileID": sdk_dir_id,
                            "files_present": present,
                            "files_missing": missing,
                            "complete": not missing,
                            "expected_count": len(EXPECTED_SDK_ASSETS),
                            "total_size_mb": round(total_size / 1024 / 1024, 2),
                            "file_count": file_count,
                        }

                if cache_dirty:
                    save_bundle_cache(bundle_cache)

                # Sort each bundle list: current first, then by
                # manifest_generated_at desc / tag asc.
                def _bundle_sort_key(b: dict):
                    return (
                        not b.get("is_current"),  # current first (False sorts before True)
                        -1 * (1 if b.get("manifest_generated_at") else 0),
                        b.get("manifest_generated_at") or "",
                        b.get("tag") or "",
                    )
                lens_bundles.sort(key=_bundle_sort_key)
                plugin_bundles.sort(key=_bundle_sort_key)
            except Exception as exc:
                scan_error = f"{exc.__class__.__name__}: {exc}"

            return {
                "ok": True,
                "auto_version": auto_version,
                "current_lens_tag": current_lens_tag,
                "current_plugin_tag": current_plugin_tag,
                "app_versions": out,
                # `items` kept as alias for older clients that still call it.
                "items": out,
                "lens_bundles": lens_bundles,
                "plugin_bundles": plugin_bundles,
                "sdk_status": sdk_status,
                "scan_error": scan_error,
            }
        except Exception as e:
            return _error(e, "get_pan123_inventory")

    # ---- Real policy mutation (execute_app_action) ----

    def _load_current_policy(self, cfg: dict, vercel: VercelClient, env_records: dict) -> dict:
        """Fetch and decode the current NIYIEN_RELEASE_POLICY_JSON from Vercel.
        Uses the single-env endpoint to get a decrypted value.
        Returns a policy dict or an empty default if nothing exists yet.
        """
        import json as _json
        policy_rec = env_records.get("NIYIEN_RELEASE_POLICY_JSON") or {}
        env_id = str(policy_rec.get("id", "")).strip()
        default = {"auto_version": "", "versions": []}
        if not env_id:
            return default
        try:
            plain = vercel.get_env_value(env_id)
        except Exception as e:
            raise RuntimeError(f"无法读取当前 policy (single-env decrypt 失败): {e}")
        if not plain:
            return default
        try:
            parsed = _json.loads(plain)
        except _json.JSONDecodeError as e:
            raise RuntimeError(f"当前 policy value 不是合法 JSON: {e}")
        if not isinstance(parsed, dict):
            return default
        if not isinstance(parsed.get("versions"), list):
            parsed["versions"] = []
        if "auto_version" not in parsed:
            parsed["auto_version"] = ""
        # hidden_plugins: optional plugin blacklist used by docs manifest API
        # to fall back per-entry when a plugin identity matches a row here.
        # Defaults to empty list so older policy values stay forward-compatible.
        if not isinstance(parsed.get("hidden_plugins"), list):
            parsed["hidden_plugins"] = []
        return parsed

    # Plugin / lens / sdk fields that an app-only publish must inherit from
    # the existing auto entry so a new policy entry doesn't silently blank
    # them out in the manifest. publish flows that DO touch these resources
    # (scope contains "plugin"/"lens"/"sdk") will overwrite the inherited
    # values via _finalize_publish_to_manifest after pan123 success.
    _RESOURCE_INHERIT_KEYS = (
        "plugins_source_mode",
        "plugins_source_ref",
        "plugins_source_tag",
        "plugin_tag",
        "plugins_release_tag",
        "global_plugins_base",
        "plugins_packages",
        "lens_tag",
        "lens_release_tag",
        "lens_version",
        "lens_sha256",
        "global_sdk_base",
    )

    @staticmethod
    def _upsert_version_entry(versions: list[dict], version: str, tag: str,
                               changelog: str, recommended: bool, channels: list[str],
                               run_id: int = 0,
                               app_source_mode: str = "",
                               app_urls: dict | None = None,
                               changelogs: dict[str, str] | None = None) -> None:
        """Add or replace the policy entry for `version` in place.

        `run_id` is non-zero for artifact-mode entries — it lets later
        operations (e.g. dashboard-triggered pan123 re-sync) reconstruct
        the `--app-source-mode=artifact --app-run-id=N` invocation
        without the user having to re-pick the run.

        `app_source_mode` ("artifact" or "release") + `app_urls`
        ({platform: {installer_url?, package_url?, archive_url?}}) tell the docs
        manifest API how to build global-region URLs. Without these,
        artifact-mode synthetic tags (run-<id>) leak into the
        release-mode GitHub URL builder and produce a 404.

        New entries inherit plugin/lens/sdk fields from the current auto
        entry (or, failing that, the most recent existing entry that
        carries them). Without this inheritance, an app-only publish
        ships a new entry with no plugin info, causing the docs manifest
        Global branch to fall back to GitHub release-latest while leaving
        plugins_source_ref/tag empty — which the gyroflow client sees as
        a permanent "plugin update available" false-positive (because
        nle_plugins.rs::source_changed compares fallback vs install base
        URLs that can never match).
        """
        # Multi-language release notes: keep `changelog` (legacy single
        # string) for old clients and add `changelogs` (lang -> text map)
        # for new clients. Only keys with non-empty stripped values land in
        # the map.
        #
        # Legacy `changelog` fallback priority when the caller doesn't
        # provide one explicitly: en first, then zh. English is the
        # better default for old international clients than Chinese; zh
        # is the required primary so it's always available as a final
        # fallback when en wasn't translated.
        filtered_changelogs: dict[str, str] = {}
        if changelogs:
            for code, text in changelogs.items():
                if not isinstance(text, str):
                    continue
                stripped = text.strip()
                if stripped:
                    filtered_changelogs[code] = text
        legacy_changelog = changelog or ""
        if not legacy_changelog.strip():
            for fallback_lang in ("en", "zh"):
                if filtered_changelogs.get(fallback_lang):
                    legacy_changelog = filtered_changelogs[fallback_lang]
                    break

        entry = {
            "version": version,
            "tag": tag,
            "channels": channels,
            "recommended": recommended,
        }
        # Only write a release-notes key when the caller actually provides
        # content. An empty payload from a caller that doesn't carry
        # release notes (e.g. a future switch_auto-style action, or a CLI
        # tool that omits the field) MUST NOT clobber whatever changelog
        # the existing policy entry already has — that would silently
        # erase a previously translated entry's release notes.
        if legacy_changelog.strip():
            entry["changelog"] = legacy_changelog
        if filtered_changelogs:
            entry["changelogs"] = filtered_changelogs
        if int(run_id or 0) > 0:
            entry["run_id"] = int(run_id)
        if app_source_mode:
            entry["app_source_mode"] = app_source_mode
        if app_urls:
            entry["app_urls"] = app_urls
        for i, v in enumerate(versions):
            if v.get("version") == version:
                # Preserve unknown fields (e.g. release_summary fields set previously)
                merged = dict(v)
                merged.update(entry)
                # If we're now release-mode (run_id absent), drop any old run_id
                # and clear artifact-only fields so the docs API stops treating
                # this as artifact mode.
                if int(run_id or 0) <= 0:
                    merged.pop("run_id", None)
                    if not app_source_mode:
                        merged.pop("app_source_mode", None)
                    if not app_urls:
                        merged.pop("app_urls", None)
                versions[i] = merged
                return
        donor = next(
            (v for v in versions if "auto" in (v.get("channels") or [])),
            None,
        )
        if donor is None:
            donor = next(
                (
                    v for v in versions
                    if any(v.get(k) for k in Api._RESOURCE_INHERIT_KEYS)
                ),
                None,
            )
        if donor is not None:
            for key in Api._RESOURCE_INHERIT_KEYS:
                value = donor.get(key)
                if value in (None, ""):
                    continue
                entry.setdefault(key, value)
        versions.append(entry)

    @staticmethod
    def _prune_policy_versions(policy: dict, keep: int = 10) -> int:
        """Cap policy.versions[] to the `keep` most-recent entries.

        NIYIEN_RELEASE_POLICY_JSON is a single Vercel env var bounded by the
        64KB env-size ceiling; with no pruning it grew ~3KB per publish and
        eventually made the env upsert return 400. Callers sort versions
        newest-first before serializing, so the first `keep` are the most
        recent.

        Ordering MUST come from `version_sort_key` (which mirrors the client's
        `compare_app_versions`), never from raw string comparison: the string
        order only matches the numeric one while every sequence has the same
        digit count. `1.6.3-ni.100` compares BELOW `1.6.3-ni.81` as a string
        ('1' < '8'), so it lands last and gets pruned as if it were the oldest
        entry — the publish reports success and the version silently never
        reaches the manifest.

        The currently-served `auto_version` is ALWAYS retained even if it
        falls outside the window — dropping it would leave the docs manifest
        unable to resolve the in-service build. When that happens the oldest
        kept entry is evicted instead so the cap still holds, and newest-first
        order is restored. Returns the number of entries removed.
        """
        versions = policy.get("versions")
        if not isinstance(versions, list) or keep < 1 or len(versions) <= keep:
            return 0
        original = len(versions)
        kept = versions[:keep]
        auto_v = str(policy.get("auto_version", "")).strip()
        if auto_v and not any(str(v.get("version", "")).strip() == auto_v for v in kept):
            auto_entry = next(
                (v for v in versions if str(v.get("version", "")).strip() == auto_v),
                None,
            )
            if auto_entry is not None:
                # Evict the oldest kept entry to make room, then restore the
                # newest-first ordering callers expect.
                kept = kept[: keep - 1] + [auto_entry]
                kept.sort(key=lambda x: version_sort_key(x.get("version", "")), reverse=True)
        policy["versions"] = kept
        return original - len(kept)

    @staticmethod
    def _is_retryable_http_error(e: Exception) -> bool:
        """Whether an upsert failure is worth retrying.

        4xx (except 408 Request Timeout / 429 Too Many Requests) are
        deterministic client errors — the identical request will fail the same
        way, so retrying just burns the backoff window (this is why the env
        upsert 400 looked like it "hung" for ~5s before giving up). Missing
        response (connection reset / timeout) and 5xx are transient → retry.
        """
        resp = getattr(e, "response", None)
        status = getattr(resp, "status_code", None)
        if status is None:
            return True  # network/timeout error with no HTTP response
        if status in (408, 429):
            return True
        if 400 <= status < 500:
            return False
        return True  # 5xx and anything else transient

    @staticmethod
    def _canonical_plugin_key(entry: dict) -> dict | None:
        """Return a canonical {kind, ref|run_id} key for the plugin bound to
        a policy.versions[i] entry, or None if the entry has no plugin info.

        Release-mode entries map to {"kind": "release", "ref": <plugin_tag>}.
        Artifact-mode entries map to {"kind": "artifact", "run_id": <int>}
        — the run_id is parsed from `plugins_source_ref` (shape
        "actions-run-<id>", written by api.py:1832). Entries with neither
        a plugin_tag nor a parseable artifact ref return None.
        """
        if not isinstance(entry, dict):
            return None
        mode = str(entry.get("plugins_source_mode", "")).strip().lower()
        if mode == "artifact":
            ref = str(entry.get("plugins_source_ref", "")).strip()
            prefix = "actions-run-"
            if ref.startswith(prefix):
                try:
                    return {"kind": "artifact", "run_id": int(ref[len(prefix):])}
                except ValueError:
                    return None
            return None
        # Default to release mode whenever a plugin_tag is present.
        tag = str(entry.get("plugin_tag", "")).strip()
        if tag:
            return {"kind": "release", "ref": tag}
        return None

    @staticmethod
    def _plugin_keys_match(a: dict, b: dict) -> bool:
        """Equality on canonical plugin keys (kind + ref|run_id).

        Release tags compare case-sensitive; artifact run_ids compare as
        integers so callers passing a stringified run_id still match.
        """
        if not isinstance(a, dict) or not isinstance(b, dict):
            return False
        kind = a.get("kind")
        if kind != b.get("kind"):
            return False
        if kind == "release":
            return str(a.get("ref", "")) == str(b.get("ref", ""))
        if kind == "artifact":
            try:
                return int(a.get("run_id", 0)) == int(b.get("run_id", 0))
            except (TypeError, ValueError):
                return False
        return False

    @staticmethod
    def _derive_plugin_inventory(versions: list[dict]) -> list[dict]:
        """Walk policy.versions[] and return distinct plugin identities.

        Each output row: {"key": <canonical_plugin_key>, "used_by_app_versions": [...]}
        Order follows first appearance in `versions`. Entries whose key
        is None (no plugin info or unparseable artifact ref) are skipped.
        """
        seen: list[dict] = []
        for v in versions:
            key = Api._canonical_plugin_key(v)
            if key is None:
                continue
            version_id = str(v.get("version", "")).strip()
            existing = None
            for row in seen:
                if Api._plugin_keys_match(row["key"], key):
                    existing = row
                    break
            if existing is None:
                seen.append({
                    "key": key,
                    "used_by_app_versions": [version_id] if version_id else [],
                })
            elif version_id and version_id not in existing["used_by_app_versions"]:
                existing["used_by_app_versions"].append(version_id)
        return seen

    @staticmethod
    def _apply_hide_resource_scope(policy: dict, hidden_entry: dict | None,
                                   scope: set[str], preserve_unchecked: bool,
                                   current_envs: dict | None = None) -> dict[str, str]:
        """Apply hide_version's resource checkboxes to policy/env state.

        App versions are per-entry, but Lens/Plugin metadata is mirrored into
        policy entries so a promoted auto version can keep the same resources.
        Checked resources are explicitly disabled so manifest fallback does not
        expose legacy paths. When the hidden entry was the active auto version,
        unchecked resources are copied only into the promoted auto entry.
        """
        source = hidden_entry if isinstance(hidden_entry, dict) else {}
        envs = current_envs if isinstance(current_envs, dict) else {}
        versions = [v for v in policy.get("versions", []) if isinstance(v, dict)]
        policy_fields = {
            "lens": ("lens_tag", "lens_release_tag", "lens_version", "lens_sha256"),
            "plugin": (
                "plugin_tag",
                "plugins_release_tag",
                "plugins_source_mode",
                "plugins_source_ref",
                "plugins_source_tag",
                "global_plugins_base",
                "plugins_packages",
            ),
            "sdk": ("global_sdk_base",),
        }
        env_fields = {
            "lens": (
                "NIYIEN_LENS_DATA_TAG",
                "NIYIEN_LENS_RELEASE_TAG",
                "NIYIEN_LENS_VERSION",
                "NIYIEN_LENS_SHA256",
            ),
            "plugin": (
                "NIYIEN_PLUGINS_SOURCE_MODE",
                "NIYIEN_PLUGINS_TAG",
                "NIYIEN_PLUGINS_ARTIFACT_NAME",
                "NIYIEN_PLUGINS_RUN_ID",
                "NIYIEN_PLUGIN_RELEASE_TAG",
                "NIYIEN_PLUGINS_PACKAGES_JSON",
            ),
            "sdk": ("NIYIEN_SDK_BASE",),
        }
        disabled_fields = {
            "lens": "NIYIEN_LENS_DISABLED",
            "plugin": "NIYIEN_PLUGINS_DISABLED",
            "sdk": "NIYIEN_SDK_DISABLED",
        }

        def _env_preserved_fields(resource: str) -> dict:
            if resource == "lens":
                preserved = {}
                if str(envs.get("NIYIEN_LENS_RELEASE_TAG", "")).strip():
                    preserved["lens_tag"] = str(envs["NIYIEN_LENS_RELEASE_TAG"]).strip()
                if str(envs.get("NIYIEN_LENS_DATA_TAG", "")).strip():
                    preserved["lens_release_tag"] = str(envs["NIYIEN_LENS_DATA_TAG"]).strip()
                if str(envs.get("NIYIEN_LENS_VERSION", "")).strip():
                    try:
                        preserved["lens_version"] = int(str(envs["NIYIEN_LENS_VERSION"]).strip())
                    except (TypeError, ValueError):
                        preserved["lens_version"] = str(envs["NIYIEN_LENS_VERSION"]).strip()
                if str(envs.get("NIYIEN_LENS_SHA256", "")).strip():
                    preserved["lens_sha256"] = str(envs["NIYIEN_LENS_SHA256"]).strip()
                return preserved
            if resource == "plugin":
                preserved = {}
                mode = str(envs.get("NIYIEN_PLUGINS_SOURCE_MODE", "")).strip().lower()
                plugin_tag = str(envs.get("NIYIEN_PLUGINS_TAG", "")).strip()
                artifact = str(envs.get("NIYIEN_PLUGINS_ARTIFACT_NAME", "")).strip()
                run_id = str(envs.get("NIYIEN_PLUGINS_RUN_ID", "")).strip()
                source_ref = f"actions-run-{run_id}" if mode == "artifact" and run_id else plugin_tag if mode == "release" else ""
                if str(envs.get("NIYIEN_PLUGIN_RELEASE_TAG", "")).strip():
                    preserved["plugin_tag"] = str(envs["NIYIEN_PLUGIN_RELEASE_TAG"]).strip()
                import json as _json
                try:
                    stored = _json.loads(envs.get("NIYIEN_PLUGINS_PACKAGES_JSON", "{}"))
                except (TypeError, ValueError):
                    stored = {}
                if isinstance(stored, dict) and stored.get("plugin_tag") == preserved.get("plugin_tag") and stored.get("plugin_source_ref") == source_ref:
                    preserved["plugins_packages"] = stored.get("packages", {})
                    if stored.get("global_plugins_base"):
                        preserved["global_plugins_base"] = stored["global_plugins_base"]
                if mode:
                    preserved["plugins_source_mode"] = mode
                if mode == "release" and plugin_tag:
                    preserved["plugins_release_tag"] = plugin_tag
                    preserved["plugins_source_ref"] = plugin_tag
                    preserved["plugins_source_tag"] = plugin_tag
                    preserved.setdefault("global_plugins_base", "")
                elif mode == "artifact":
                    if run_id:
                        preserved["plugins_source_ref"] = f"actions-run-{run_id}"
                    if artifact:
                        preserved["plugins_source_tag"] = artifact
                return preserved
            if resource == "sdk":
                sdk_base = str(envs.get("NIYIEN_SDK_BASE", "")).strip()
                return {"global_sdk_base": sdk_base} if sdk_base else {}
            return {}

        env_overrides: dict[str, str] = {}
        for resource, fields in policy_fields.items():
            if resource in scope:
                for entry in versions:
                    for field in fields:
                        entry.pop(field, None)
                env_overrides[disabled_fields[resource]] = "1"
                for key in env_fields.get(resource, ()):
                    env_overrides[key] = ""
                continue
            if not preserve_unchecked:
                continue
            if Api._env_flag_enabled(envs, disabled_fields[resource]):
                continue
            promoted = next(
                (entry for entry in versions
                 if entry.get("version") == policy.get("auto_version")),
                None,
            )
            if promoted is None:
                continue
            preserved = _env_preserved_fields(resource)
            source_preserved = {field: source[field] for field in fields if field in source}
            if preserved:
                for field, value in source_preserved.items():
                    preserved.setdefault(field, value)
            else:
                preserved = source_preserved
            if not preserved:
                continue
            promoted.update(preserved)
        return env_overrides

    @staticmethod
    def _changelog_archive_target(cfg: dict) -> tuple[str, str, str, str] | None:
        """Resolve (owner, repo, branch, path) of the docs repo changelog
        archive from config, falling back to DEFAULT_CONFIG per field.
        Returns None when the target is incomplete."""
        archive_cfg = cfg.get("changelog_archive")
        if not isinstance(archive_cfg, dict):
            archive_cfg = {}
        defaults = config_module.DEFAULT_CONFIG.get("changelog_archive", {})
        owner = str(archive_cfg.get("owner", "") or defaults.get("owner", "")).strip()
        repo = str(archive_cfg.get("repo", "") or defaults.get("repo", "")).strip()
        branch = str(archive_cfg.get("branch", "") or defaults.get("branch", "")).strip()
        path = str(archive_cfg.get("path", "") or defaults.get("path", "")).strip()
        if not (owner and repo and branch and path):
            return None
        return owner, repo, branch, path

    def migrate_changelog_archive(self) -> dict:
        """One-time import: backfill every current policy version into the
        docs repo changelog archive (published_at="" for historical
        entries). Idempotent — versions already archived are skipped and
        never overwritten. Returns {ok, added, skipped} or {ok: False}.
        """
        try:
            from . import changelog_archive as _archive

            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            policy_versions = policy.get("versions", []) if isinstance(policy, dict) else []
            valid_count = sum(
                1 for v in policy_versions if _archive.entry_from_policy(v) is not None
            )
            target = self._changelog_archive_target(cfg)
            if target is None:
                return {"ok": False, "error": "changelog_archive 配置不完整 (owner/repo/branch/path)"}
            owner, repo, branch, path = target
            token = self._get_publish_secret("GITHUB_TOKEN", cfg=cfg)
            client = GitHubClient(
                owner=owner,
                repo=repo,
                token=token,
                proxy_url=cfg.get("network_proxy", ""),
            )
            stats = _archive.sync_archive(
                client,
                owner=owner,
                repo=repo,
                branch=branch,
                path=path,
                commit_message="changelog: migrate policy versions",
                policy_versions=policy_versions,
            )
            added = int(stats.get("backfilled", 0))
            return {"ok": True, "added": added, "skipped": max(0, valid_count - added)}
        except Exception as e:
            return _error(e, "migrate_changelog_archive")

    @staticmethod
    def _supported_cameras_target(cfg: dict) -> tuple[str, str, str, str] | None:
        """Resolve (owner, repo, branch, path) of the docs repo supported-camera
        snapshot from config, falling back to DEFAULT_CONFIG per field.
        Returns None when the target is incomplete."""
        cameras_cfg = cfg.get("supported_cameras")
        if not isinstance(cameras_cfg, dict):
            cameras_cfg = {}
        defaults = config_module.DEFAULT_CONFIG.get("supported_cameras", {})
        owner = str(cameras_cfg.get("owner", "") or defaults.get("owner", "")).strip()
        repo = str(cameras_cfg.get("repo", "") or defaults.get("repo", "")).strip()
        branch = str(cameras_cfg.get("branch", "") or defaults.get("branch", "")).strip()
        path = str(cameras_cfg.get("path", "") or defaults.get("path", "")).strip()
        if not (owner and repo and branch and path):
            return None
        return owner, repo, branch, path

    def _sync_supported_cameras(self, cfg: dict, lens_tag: str) -> dict:
        """Regenerate docs cameras.json from the given lens data tag's
        camera_db. Raises on failure — callers pick their own degradation.
        """
        from . import supported_cameras as _cameras

        target = self._supported_cameras_target(cfg)
        if target is None:
            raise RuntimeError("supported_cameras 配置不完整 (owner/repo/branch/path)")
        docs_owner, docs_repo, docs_branch, docs_path = target
        lens_owner = str(cfg.get("lens_data_owner", "") or "NiYien").strip()
        lens_repo = str(cfg.get("lens_data_repo", "") or "niyien-lens-data").strip()
        token = self._get_publish_secret("GITHUB_TOKEN", cfg=cfg)
        proxy = cfg.get("network_proxy", "")
        lens_client = GitHubClient(owner=lens_owner, repo=lens_repo, token=token, proxy_url=proxy)
        docs_client = GitHubClient(owner=docs_owner, repo=docs_repo, token=token, proxy_url=proxy)
        return _cameras.sync_supported_cameras(
            lens_client,
            docs_client,
            lens_owner=lens_owner,
            lens_repo=lens_repo,
            lens_ref=lens_tag,
            docs_owner=docs_owner,
            docs_repo=docs_repo,
            docs_branch=docs_branch,
            docs_path=docs_path,
            commit_message=f"cameras: sync supported-camera list ({lens_tag})",
        )

    def _sync_supported_cameras_after_publish(self, cfg: dict, lens_tag: str) -> str:
        """Mirror the published lens tag's camera_db into the docs supported
        cameras page (control-center-supported-cameras).

        Best-effort by design: any failure returns a warning note for the
        publish result message and never raises — publishing must not be
        blocked by the list. The manual button recovers a failed sync.
        """
        lens_tag = str(lens_tag or "").strip()
        if not lens_tag:
            return ""
        if self._supported_cameras_target(cfg) is None:
            return "⚠ 支持列表配置不完整 (supported_cameras), 跳过"
        try:
            result = self._sync_supported_cameras(cfg, lens_tag)
            if result.get("changed"):
                return (
                    f"支持列表已同步 ({result['brands']} 品牌 "
                    f"{result['models']} 机型, {lens_tag})"
                )
            return "支持列表无变化"
        except Exception as e:
            return f"⚠ 支持列表同步失败: {e.__class__.__name__}: {e}; 可用手动按钮重试"

    def sync_supported_cameras_now(self) -> dict:
        """Manual re-sync of the docs supported-camera list from the currently
        effective lens data tag (env NIYIEN_LENS_DATA_TAG →
        publish_defaults.lens_data_tag). Returns {ok, changed, brands,
        models, tag} or {ok: False, error}.
        """
        try:
            cfg = config_module.load_config()
            tag = ""
            try:
                envs = self._vercel(cfg).list_envs_decrypted()
                tag = str(envs.get("NIYIEN_LENS_DATA_TAG", "")).strip()
            except Exception:
                tag = ""
            if not tag:
                defaults = cfg.get("publish_defaults") or {}
                tag = str(defaults.get("lens_data_tag", "")).strip()
            if not tag:
                return {
                    "ok": False,
                    "error": "无法解析当前生效的 lens data tag "
                             "(env NIYIEN_LENS_DATA_TAG 与 publish_defaults.lens_data_tag 均为空)",
                }
            result = self._sync_supported_cameras(cfg, tag)
            return {"ok": True, **result}
        except Exception as e:
            return _error(e, "sync_supported_cameras_now")

    def _sync_changelog_archive_after_publish(self, cfg: dict, policy_json: str,
                                              version: str) -> str:
        """Mirror the just-published version's release notes into the docs
        repo changelog archive (changelog-history-page-and-cumulative-notes).

        Best-effort by design: any failure returns a warning note for the
        publish result message and never raises — publishing must not be
        blocked by the archive. Missing versions self-heal on the next
        publish (sync_archive backfills every policy version absent from
        the archive).
        """
        import json as _json

        version = str(version or "").strip()
        if not version:
            return ""
        try:
            from . import changelog_archive as _archive

            policy = _json.loads(policy_json)
            policy_versions = policy.get("versions", []) if isinstance(policy, dict) else []
            upserts = [v for v in policy_versions if isinstance(v, dict) and v.get("version") == version]
            target = self._changelog_archive_target(cfg)
            if target is None:
                return "⚠ changelog 存档配置不完整 (changelog_archive), 跳过"
            owner, repo, branch, path = target
            token = self._get_publish_secret("GITHUB_TOKEN", cfg=cfg)
            client = GitHubClient(
                owner=owner,
                repo=repo,
                token=token,
                proxy_url=cfg.get("network_proxy", ""),
            )
            stats = _archive.sync_archive(
                client,
                owner=owner,
                repo=repo,
                branch=branch,
                path=path,
                commit_message=f"changelog: v{version.lstrip('v')}",
                policy_versions=policy_versions,
                upsert_versions=upserts,
            )
            if not upserts:
                return f"⚠ changelog 存档: policy 中未找到版本 {version}, 仅补齐 {stats['backfilled']} 条"
            return (
                f"changelog 存档已更新 (upsert {stats['added'] + stats['updated']}, "
                f"backfill {stats['backfilled']})"
            )
        except Exception as e:
            return f"⚠ changelog 存档写入失败: {e.__class__.__name__}: {e}; 下次发版将自动补齐"

    def _finalize_publish_to_manifest(self, cfg: dict, policy_json: str,
                                       finalize_summary: dict | None = None,
                                       *, target_version: str = "",
                                       extra_envs: dict | None = None,
                                       changelog_archive_version: str = "") -> str:
        """Two-phase commit step 2: push policy to Vercel + trigger deploy hook.

        Called either inline (manual_only / hide_version actions, no
        finalize_summary) or from the pan123 task success callback
        (publish_and_push / switch_auto / rollback_auto, with summary).

        When `finalize_summary` is provided, augment the staged policy
        entry with content_tag / lens_release_tag / plugin_source_* and
        upsert NIYIEN_LENS_VERSION / NIYIEN_LENS_SHA256 /
        NIYIEN_CONTENT_RELEASE_TAG envs alongside the policy. Without
        these, the manifest API can't construct plugins_base or surface
        a non-zero lens.version to clients.

        Vercel upsert is retried with exponential backoff because by the
        time we call this from the pan123 success path, the operator has
        already waited 5-30 minutes for upload — a single transient
        Vercel hiccup shouldn't force a re-publish.
        """
        import json as _json
        import time as _time

        # Merge runtime-only fields (lens_tag/plugin_tag, lens metadata,
        # plugin source refs) into the policy entry for `auto_version`.
        # Decoupled layout: lens_tag and plugin_tag are independent and
        # may be missing from finalize_summary when scope was narrower
        # (e.g. scope=["plugin"] only carries plugin_tag). We mutate
        # only fields actually present so a partial publish doesn't
        # clobber the other component's existing tag.
        upsert_map = {"NIYIEN_RELEASE_POLICY_JSON": policy_json}
        if finalize_summary:
            summary_scope = {
                str(item).strip().lower()
                for item in finalize_summary.get("scope", [])
                if str(item).strip()
            } if isinstance(finalize_summary.get("scope"), (list, tuple, set)) else set()
            sdk_in_scope = bool({"lens", "plugin", "sdk"} & summary_scope)
            try:
                policy = _json.loads(policy_json)
                auto_v = str(target_version or policy.get("auto_version", "")).strip()
                target = next(
                    (v for v in policy.get("versions", []) if v.get("version") == auto_v),
                    None,
                )
                if target is not None:
                    if finalize_summary.get("lens_tag"):
                        target["lens_tag"] = str(finalize_summary["lens_tag"])
                    if finalize_summary.get("plugin_tag"):
                        target["plugin_tag"] = str(finalize_summary["plugin_tag"])
                        target["plugins_packages"] = finalize_summary.get("plugins_packages", {})
                    if finalize_summary.get("lens_release_tag"):
                        target["lens_release_tag"] = str(finalize_summary["lens_release_tag"])
                    if finalize_summary.get("lens_version") is not None:
                        target["lens_version"] = finalize_summary["lens_version"]
                    if finalize_summary.get("lens_sha256"):
                        target["lens_sha256"] = str(finalize_summary["lens_sha256"])
                    if finalize_summary.get("plugins_release_tag"):
                        target["plugins_release_tag"] = str(finalize_summary["plugins_release_tag"])
                    if finalize_summary.get("plugin_source_mode"):
                        target["plugins_source_mode"] = str(finalize_summary["plugin_source_mode"])
                    if finalize_summary.get("plugin_source_ref"):
                        target["plugins_source_ref"] = str(finalize_summary["plugin_source_ref"])
                    if finalize_summary.get("plugin_source_tag"):
                        target["plugins_source_tag"] = str(finalize_summary["plugin_source_tag"])
                    # Without this mirror, docs manifest Global+artifact branch
                    # has no nightly.link base for plugins and falls back to
                    # release-latest, which is wrong for nightly publishes.
                    if finalize_summary.get("global_plugins_base"):
                        target["global_plugins_base"] = str(finalize_summary["global_plugins_base"])
                    if sdk_in_scope and finalize_summary.get("global_sdk_base"):
                        target["global_sdk_base"] = str(finalize_summary["global_sdk_base"])
                    packages = finalize_summary.get("packages")
                    if isinstance(packages, dict):
                        target["packages"] = packages
                upsert_map["NIYIEN_RELEASE_POLICY_JSON"] = _json.dumps(
                    policy, ensure_ascii=False, indent=2,
                )
            except Exception:
                # If anything goes wrong merging, fall back to the bare
                # staged_policy_json — manifest will still push, but
                # plugins_base / lens fields may be empty until the next
                # publish.
                pass

            # Top-level envs that the manifest API also consults. Only
            # write the ones that the publish actually produced — a
            # plugin-only publish must not nuke NIYIEN_LENS_RELEASE_TAG.
            if finalize_summary.get("lens_tag"):
                upsert_map["NIYIEN_LENS_RELEASE_TAG"] = str(finalize_summary["lens_tag"])
                upsert_map["NIYIEN_LENS_DISABLED"] = ""
            if finalize_summary.get("plugin_tag"):
                upsert_map["NIYIEN_PLUGIN_RELEASE_TAG"] = str(finalize_summary["plugin_tag"])
                upsert_map["NIYIEN_PLUGINS_DISABLED"] = ""
                upsert_map["NIYIEN_PLUGINS_PACKAGES_JSON"] = self._plugin_packages_env(finalize_summary)
            if finalize_summary.get("lens_version") is not None:
                upsert_map["NIYIEN_LENS_VERSION"] = str(finalize_summary["lens_version"])
            if finalize_summary.get("lens_sha256"):
                upsert_map["NIYIEN_LENS_SHA256"] = str(finalize_summary["lens_sha256"])
            if sdk_in_scope and finalize_summary.get("global_sdk_base"):
                upsert_map["NIYIEN_SDK_BASE"] = str(finalize_summary["global_sdk_base"])
                upsert_map["NIYIEN_SDK_DISABLED"] = ""
        if extra_envs:
            for key, value in extra_envs.items():
                if key:
                    upsert_map[str(key)] = "" if value is None else str(value)

        last_err: Exception | None = None
        attempts = 0
        for attempt in range(3):
            attempts = attempt + 1
            try:
                self._vercel(cfg).upsert_envs(upsert_map)
                last_err = None
                break
            except Exception as e:
                last_err = e
                if attempt < 2 and self._is_retryable_http_error(e):
                    _time.sleep(1.5 * (2 ** attempt))  # 1.5s, 3s
                else:
                    break  # deterministic 4xx → don't waste the backoff
        if last_err is not None:
            raise RuntimeError(f"upsert envs failed after {attempts} attempt(s): {last_err}")
        try:
            hook_note = self._trigger_deploy_hook(cfg)
        except Exception as e:
            hook_note = f"deploy hook failed: {e}"
        # Release-notes-writing actions mirror the published version into
        # the docs repo changelog archive. Warning-only: the note is
        # appended to the publish message, the publish itself already
        # succeeded (env upsert done) regardless of the archive outcome.
        archive_note = self._sync_changelog_archive_after_publish(
            cfg, upsert_map["NIYIEN_RELEASE_POLICY_JSON"], changelog_archive_version,
        )
        if archive_note:
            hook_note = f"{hook_note}; {archive_note}"
        # Lens-publishing actions also refresh the docs supported-camera
        # list from the published data tag. Same warning-only semantics.
        cameras_note = self._sync_supported_cameras_after_publish(
            cfg, (finalize_summary or {}).get("lens_release_tag", ""),
        )
        if cameras_note:
            hook_note = f"{hook_note}; {cameras_note}"
        return hook_note

    def _trigger_deploy_hook(self, cfg: dict) -> str:
        """Force a fresh production deployment so upserted env vars actually
        take effect. Try the configured deploy hook first; fall back to the
        Vercel REST API (clone the latest production deployment's gitSource
        into a new one) when no hook is configured or the hook call fails.
        """
        import requests
        from .helpers import build_proxy_mapping
        proxies = build_proxy_mapping(cfg.get("network_proxy", ""))
        url = str(cfg.get("deploy_hook_url", "")).strip()
        hook_err: Exception | None = None
        if url:
            try:
                r = requests.post(url, timeout=30, proxies=proxies)
                r.raise_for_status()
                return f"deploy hook triggered ({r.status_code})"
            except Exception as e:
                hook_err = e
        try:
            self._vercel(cfg).redeploy_production()
            if hook_err is not None:
                return f"deploy hook failed ({hook_err}); fell back to Vercel REST API redeploy"
            return "deploy hook absent; redeployed via Vercel REST API"
        except Exception as e:
            if hook_err is not None:
                raise RuntimeError(f"hook failed ({hook_err}); REST fallback failed: {e}") from e
            raise

    @staticmethod
    def _normalize_release_plan_resources(payload: dict) -> dict:
        resources = payload.get("resources") if isinstance(payload.get("resources"), dict) else {}

        def _pick(key: str, default: str = "") -> str:
            value = resources.get(key, payload.get(key, default))
            return str(value or "").strip()

        def _pick_bool(key: str, default: bool = True) -> bool:
            value = resources.get(key, payload.get(key, default))
            if isinstance(value, bool):
                return value
            text = str(value).strip().lower()
            if text in {"0", "false", "no", "off"}:
                return False
            if text in {"1", "true", "yes", "on"}:
                return True
            return default

        plugin_mode = (_pick("plugin_mode", "release") or "release").lower()
        return {
            "lens_tag": _pick("lens_tag"),
            "plugin_mode": plugin_mode,
            "plugin_tag": _pick("plugin_tag"),
            "plugin_artifact_name": _pick("plugin_artifact_name"),
            "plugin_run_id": _pick("plugin_run_id"),
            "sdk_base": _pick("sdk_base"),
            "include_sdk": _pick_bool("include_sdk", True),
        }

    @staticmethod
    def _normalize_release_plan_app(payload: dict) -> dict:
        source_kind = str(payload.get("source_kind", payload.get("kind", ""))).strip().lower()
        version = str(payload.get("version", "")).strip()
        tag = str(payload.get("tag", "")).strip()
        try:
            run_id = int(payload.get("run_id", payload.get("runId", 0)) or 0)
        except (TypeError, ValueError):
            run_id = 0
        if source_kind == "artifact" and run_id > 0 and not tag:
            tag = f"run-{run_id}"
        return {
            "action": str(payload.get("action", "")).strip(),
            "source_kind": source_kind,
            "version": version,
            "tag": tag,
            "run_id": run_id,
            "changelog": str(payload.get("changelog", "")).strip(),
            "changelogs": Api._normalize_changelogs_input(payload.get("changelogs")),
            "recommended": payload.get("recommended") if "recommended" in payload else None,
        }

    @staticmethod
    def _normalize_changelogs_input(raw) -> dict[str, str]:
        """Coerce a frontend-supplied `changelogs` value into a clean
        {lang_code: text} dict, dropping empty entries and non-string values.

        Accepts None / dict; anything else returns {}. Whitespace is preserved
        inside each value (Markdown indentation matters), but values that
        strip-to-empty are dropped to keep the policy entry minimal.
        """
        if not isinstance(raw, dict):
            return {}
        out: dict[str, str] = {}
        for code, value in raw.items():
            if not isinstance(code, str):
                continue
            if not isinstance(value, str):
                continue
            if value.strip():
                out[code] = value
        return out

    @staticmethod
    def _env_flag_enabled(envs: dict, key: str) -> bool:
        return str(envs.get(key, "")).strip().lower() in {"1", "true", "yes", "on"}

    @staticmethod
    def _normalize_scope(raw_scope) -> list[str]:
        if isinstance(raw_scope, str):
            items = [item.strip().lower() for item in raw_scope.split(",") if item.strip()]
        elif isinstance(raw_scope, (list, tuple, set)):
            items = [str(item).strip().lower() for item in raw_scope if str(item).strip()]
        else:
            items = []
        seen: list[str] = []
        for item in items:
            if item not in seen:
                seen.append(item)
        return seen

    def execute_release_plan(self, payload: dict) -> dict:
        try:
            return self._execute_release_plan(payload or {})
        except Exception as e:
            return _error(e, "execute_release_plan")

    def translate_changelog(self, payload: dict) -> dict:
        """Translate the Chinese release notes into 8 target languages.

        Payload: {"zh": "<markdown text>"}.
        Returns: {"ok": True, "changelogs": {lang: text, ...}} on success,
                 or {"ok": False, "error": "...", "kind": "config|http|parse"}
                 on failure so the frontend can pick an appropriate toast.
        """
        try:
            from . import translate as translate_module
            zh_text = str((payload or {}).get("zh", "") or "")
            cfg = config_module.load_config()
            translations = translate_module.translate_to_all(zh_text, cfg=cfg)
            return {"ok": True, "changelogs": translations}
        except Exception as e:
            # Map our own exception hierarchy to a `kind` discriminator so
            # the frontend can tell apart "config missing" (user must edit
            # config.json) from "transient HTTP error" (retry button).
            try:
                from . import translate as _translate_for_kind
            except Exception:
                _translate_for_kind = None
            kind = "unknown"
            if _translate_for_kind is not None:
                if isinstance(e, _translate_for_kind.TranslateConfigError):
                    kind = "config"
                elif isinstance(e, _translate_for_kind.TranslateHTTPError):
                    kind = "http"
                elif isinstance(e, _translate_for_kind.TranslateParseError):
                    kind = "parse"
                elif isinstance(e, _translate_for_kind.TranslateError):
                    kind = "translate"
            result = _error(e, "translate_changelog")
            result["kind"] = kind
            return result

    def _execute_release_plan(self, payload: dict) -> dict:
        import json as _json

        plan = self._normalize_release_plan_app(payload)
        resources = self._normalize_release_plan_resources(payload)
        action = plan["action"]
        if action in {"hide_version"}:
            return self.execute_app_action(payload)
        rollback_auto = action == "rollback_auto"
        if rollback_auto:
            action = "switch_auto"
            plan["recommended"] = True

        version = plan["version"]
        if not version:
            return {"ok": False, "error": "缺少 version"}
        tag = plan["tag"]
        if not tag and action in {"manual_only", "publish_and_push", "switch_auto"}:
            return {"ok": False, "error": "缺少 tag"}

        cfg = config_module.load_config()
        vercel = self._vercel(cfg)
        env_records = vercel.list_env_records()
        policy = self._load_current_policy(cfg, vercel, env_records)
        versions = policy.get("versions", [])

        app_source_mode_field = ""
        app_urls_field: dict | None = None
        if plan["source_kind"] == "artifact" and plan["run_id"] > 0:
            app_source_mode_field = "artifact"
            if _PUB_MODULE is not None:
                app_urls_field = _PUB_MODULE.build_global_artifact_app_urls(
                    tag,
                    _PUB_MODULE.REQUIRED_APP_ASSET_NAMES,
                )

        already_present = any(v.get("version") == version for v in versions)
        if action == "manual_only":
            self._upsert_version_entry(
                versions, version, tag, plan["changelog"], bool(plan["recommended"]), ["manual"],
                run_id=plan["run_id"],
                app_source_mode=app_source_mode_field,
                app_urls=app_urls_field,
                changelogs=plan["changelogs"],
            )
        elif action == "publish_and_push":
            self._upsert_version_entry(
                versions, version, tag, plan["changelog"], bool(plan["recommended"]), ["auto", "manual"],
                run_id=plan["run_id"],
                app_source_mode=app_source_mode_field,
                app_urls=app_urls_field,
                changelogs=plan["changelogs"],
            )
            for item in versions:
                if item.get("version") != version and "auto" in item.get("channels", []):
                    item["channels"] = [c for c in item.get("channels", []) if c != "auto"] or ["manual"]
            policy["auto_version"] = version
        elif action == "switch_auto":
            if not already_present:
                return {
                    "ok": False,
                    "error": f"版本 {version} 不在 policy.versions 白名单中,请先发布或加入手动列表",
                }
            for item in versions:
                if item.get("version") == version:
                    item["channels"] = sorted(set(item.get("channels", []) + ["auto", "manual"]))
                    if plan["recommended"] is not None:
                        item["recommended"] = plan["recommended"]
                    if rollback_auto:
                        item["recommended"] = True
                    if tag and not str(item.get("tag", "")).strip():
                        item["tag"] = tag
                    if plan["run_id"] > 0 and int(item.get("run_id", 0) or 0) <= 0:
                        item["run_id"] = plan["run_id"]
                    if app_source_mode_field and not str(item.get("app_source_mode", "")).strip():
                        item["app_source_mode"] = app_source_mode_field
                    if app_urls_field and not item.get("app_urls"):
                        item["app_urls"] = app_urls_field
                elif "auto" in item.get("channels", []):
                    item["channels"] = [c for c in item.get("channels", []) if c != "auto"] or ["manual"]
            policy["auto_version"] = version
        else:
            return {"ok": False, "error": f"未知发布动作: {action}"}

        # Newest-first via the client-mirroring comparator — `_prune_policy_versions`
        # trusts this order and keeps only the leading `keep` entries.
        policy["versions"].sort(key=lambda x: version_sort_key(x.get("version", "")), reverse=True)
        pruned_count = self._prune_policy_versions(policy, keep=10)
        staged_policy_json = _json.dumps(policy, ensure_ascii=False, indent=2)

        scope_list = self._normalize_scope(payload.get("scope"))
        if not scope_list:
            if tag:
                scope_list.append("app")
            if resources.get("lens_tag"):
                scope_list.append("lens")
            if resources.get("plugin_mode") == "artifact":
                if resources.get("plugin_artifact_name"):
                    scope_list.append("plugin")
            elif resources.get("plugin_tag"):
                scope_list.append("plugin")
        scope_list = [item for item in scope_list if item in {"app", "lens", "plugin"}]
        if not scope_list:
            return {"ok": False, "error": "没有可执行的发布内容"}

        publish_overrides = {k: v for k, v in resources.items() if k != "include_sdk"}
        if not publish_overrides.get("plugin_mode"):
            publish_overrides["plugin_mode"] = "release"
        if not resources.get("include_sdk", True):
            publish_overrides["sdk_base"] = ""

        scope_set = set(scope_list)

        def _extra_envs() -> dict[str, str]:
            plugin_mode = str(resources.get("plugin_mode", "release")).strip().lower() or "release"
            lens_tag = str(resources.get("lens_tag", "")).strip()
            plugin_tag = str(resources.get("plugin_tag", "")).strip()
            plugin_artifact_name = str(resources.get("plugin_artifact_name", "")).strip()
            plugin_run_id = str(resources.get("plugin_run_id", "")).strip()
            sdk_base = str(resources.get("sdk_base", "")).strip()
            include_sdk = bool(resources.get("include_sdk", True))
            extra: dict[str, str] = {}
            if "lens" in scope_set and lens_tag:
                extra["NIYIEN_LENS_DATA_TAG"] = lens_tag
                extra["NIYIEN_LENS_DISABLED"] = ""
            if "plugin" in scope_set:
                extra["NIYIEN_PLUGINS_DISABLED"] = ""
                if plugin_mode == "release" and plugin_tag:
                    extra["NIYIEN_PLUGINS_SOURCE_MODE"] = "release"
                    extra["NIYIEN_PLUGINS_TAG"] = plugin_tag
                    extra["NIYIEN_PLUGINS_ARTIFACT_NAME"] = ""
                    extra["NIYIEN_PLUGINS_RUN_ID"] = ""
                elif plugin_mode == "artifact" and plugin_artifact_name:
                    extra["NIYIEN_PLUGINS_SOURCE_MODE"] = "artifact"
                    extra["NIYIEN_PLUGINS_TAG"] = ""
                    extra["NIYIEN_PLUGINS_ARTIFACT_NAME"] = plugin_artifact_name
                    extra["NIYIEN_PLUGINS_RUN_ID"] = plugin_run_id
                if include_sdk and sdk_base:
                    extra["NIYIEN_SDK_BASE"] = sdk_base
                    extra["NIYIEN_SDK_DISABLED"] = ""
            elif "lens" in scope_set and include_sdk and sdk_base:
                extra["NIYIEN_SDK_BASE"] = sdk_base
                extra["NIYIEN_SDK_DISABLED"] = ""
            return extra

        base_message = (
            f"已执行 {action} · policy.versions 共 {len(policy['versions'])} 条 · "
            f"auto_version={policy.get('auto_version') or '(空)'}"
            + (f" · 已裁剪 {pruned_count} 条旧版本" if pruned_count else "")
        )
        result = {
            "ok": True,
            "action": action,
            "version": version,
            "auto_version": policy.get("auto_version", ""),
            "versions_count": len(policy["versions"]),
            "pruned_versions": pruned_count,
            "staged_until_pan123": False,
            "plan_scope": scope_list,
        }

        effective_run_id = plan["run_id"] or int(
            next((v.get("run_id", 0) for v in policy.get("versions", []) if v.get("version") == version), 0) or 0
        )

        # Only release-notes-writing actions mirror into the changelog
        # archive; switch_auto / rollback_auto don't produce new notes.
        archive_version = version if action in {"manual_only", "publish_and_push"} else ""

        def _on_pan123_finalize(finalize_summary: dict) -> str:
            return self._finalize_publish_to_manifest(
                cfg,
                staged_policy_json,
                finalize_summary,
                target_version=version,
                extra_envs=_extra_envs(),
                changelog_archive_version=archive_version,
            )

        pan_result = self._start_pan123_publish(
            app_tag=tag,
            app_version=version,
            app_run_id=effective_run_id,
            scope=scope_list,
            publish_overrides=publish_overrides,
            on_finalize=_on_pan123_finalize,
        )
        if pan_result.get("ok"):
            result["pan123_task_token"] = pan_result["token"]
            result["pan123_target_tag"] = tag
            result["staged_until_pan123"] = True
            result["message"] = (
                f"{base_message} · pan123 同步已启动 (token={pan_result['token'][:8]}); "
                f"上传成功后才会自动推送 manifest"
            )
        else:
            result["pan123_error"] = pan_result.get("error", "pan123 同步启动失败")
            result["ok"] = False
            result["error"] = result["pan123_error"]
        return result

    def execute_app_action(self, payload: dict) -> dict:
        """One of 5 publish actions — real policy mutation + Vercel upsert.

        manual_only       — add version to policy.versions (channels=['manual']), leave auto_version
        publish_and_push  — add + set auto_version to this version (channels=['auto','manual']), clear others' auto
        switch_auto       — version must already be in policy.versions; switch auto_version to it
        rollback_auto     — legacy action id; same behavior as switch_auto but also forces recommended=True
        hide_version      — remove from policy.versions; if it was auto_version, pick next available

        Scope (by design): this method only mutates policy JSON and upserts to Vercel. It
        does NOT:
        - upload anything to PAN123 (use a separate publish script)
        - sync NIYIEN_CONTENT_RELEASE_TAG / NIYIEN_LENS_* / NIYIEN_PLUGINS_* / NIYIEN_SDK_BASE
          envs — for that use "资源编排 → 立即切换当前内容版本"
        - fetch and merge GitHub release summary assets
        """
        import json as _json
        try:
            action = str(payload.get("action", "")).strip()
            valid = {"manual_only", "publish_and_push", "switch_auto", "rollback_auto", "hide_version"}
            if action not in valid:
                return {"ok": False, "error": f"未知发布动作: {action}"}
            if action == "manual_only":
                return self.execute_release_plan(payload)
            version = str(payload.get("version", "")).strip()
            if not version:
                return {"ok": False, "error": "缺少 version"}
            tag = str(payload.get("tag", "")).strip()
            source_kind = str(payload.get("source_kind", "")).strip().lower()
            run_id = int(payload.get("run_id", 0) or 0)
            # Artifact-mode entries don't have a real GitHub release tag.
            # Synthesize a `run-<run_id>` virtual tag — this is the same
            # name `pan123.ensure_release_dir(app_tag)` will use as the 123
            # 网盘 directory, so cn manifest URLs (download.niyien.com/
            # releases/<tag>/<asset>) line up with what's actually uploaded.
            if source_kind == "artifact" and run_id > 0 and not tag:
                tag = f"run-{run_id}"
            changelog = str(payload.get("changelog", "")).strip()
            changelogs = Api._normalize_changelogs_input(payload.get("changelogs"))
            recommended = bool(payload.get("recommended", False))

            cfg = config_module.load_config()
            # Build app_source_mode + app_urls for artifact-mode entries so
            # docs manifest can serve global users through the 123 download route.
            # Without these the entry looks like a release-mode entry, and
            # docs builds github.com/.../releases/download/run-<id>/<asset>
            # which 404s because the synthetic tag has no GitHub release.
            app_source_mode_field = ""
            app_urls_field: dict | None = None
            if source_kind == "artifact" and run_id > 0:
                app_source_mode_field = "artifact"
                if _PUB_MODULE is not None:
                    app_urls_field = _PUB_MODULE.build_global_artifact_app_urls(
                        tag,
                        _PUB_MODULE.REQUIRED_APP_ASSET_NAMES,
                    )
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            versions = policy.get("versions", [])
            already_present = any(v.get("version") == version for v in versions)
            hidden_entry = next((v for v in versions if v.get("version") == version), None)
            hidden_was_auto = policy.get("auto_version") == version
            hide_resource_envs: dict[str, str] = {}
            hide_current_envs: dict[str, str] = {}
            if action == "hide_version":
                hide_current_envs = vercel.list_envs_decrypted()

            if action == "manual_only":
                self._upsert_version_entry(
                    versions, version, tag, changelog, recommended, ["manual"],
                    run_id=run_id,
                    app_source_mode=app_source_mode_field,
                    app_urls=app_urls_field,
                    changelogs=changelogs,
                )

            elif action == "publish_and_push":
                self._upsert_version_entry(
                    versions, version, tag, changelog, recommended, ["auto", "manual"],
                    run_id=run_id,
                    app_source_mode=app_source_mode_field,
                    app_urls=app_urls_field,
                    changelogs=changelogs,
                )
                # Clear auto channel from other versions
                for v in versions:
                    if v.get("version") != version and "auto" in v.get("channels", []):
                        v["channels"] = [c for c in v.get("channels", []) if c != "auto"] or ["manual"]
                policy["auto_version"] = version

            elif action == "switch_auto":
                if not already_present:
                    return {
                        "ok": False,
                        "error": f"版本 {version} 不在 policy.versions 白名单中,请先用 "
                                 f"'加入手动版本列表(不推送)' 或 '发布并立即自动推送' 将它加入",
                    }
                for v in versions:
                    if v.get("version") == version:
                        v["channels"] = sorted(set(v.get("channels", []) + ["auto", "manual"]))
                        if payload.get("recommended") is not None:
                            v["recommended"] = recommended
                        # Backfill tag/run_id for legacy entries that were
                        # written before artifact-mode synthesized a tag.
                        if tag and not str(v.get("tag", "")).strip():
                            v["tag"] = tag
                        if run_id > 0 and int(v.get("run_id", 0) or 0) <= 0:
                            v["run_id"] = run_id
                        # Backfill artifact-mode fields for legacy entries
                        # written before docs needed app_source_mode/app_urls.
                        if app_source_mode_field and not str(v.get("app_source_mode", "")).strip():
                            v["app_source_mode"] = app_source_mode_field
                        if app_urls_field and not v.get("app_urls"):
                            v["app_urls"] = app_urls_field
                    elif "auto" in v.get("channels", []):
                        v["channels"] = [c for c in v.get("channels", []) if c != "auto"] or ["manual"]
                policy["auto_version"] = version

            elif action == "rollback_auto":
                if not already_present:
                    return {"ok": False, "error": f"版本 {version} 不在白名单,无法切换到此版本"}
                for v in versions:
                    if v.get("version") == version:
                        v["channels"] = sorted(set(v.get("channels", []) + ["auto", "manual"]))
                        v["recommended"] = True
                        if tag and not str(v.get("tag", "")).strip():
                            v["tag"] = tag
                        if run_id > 0 and int(v.get("run_id", 0) or 0) <= 0:
                            v["run_id"] = run_id
                        if app_source_mode_field and not str(v.get("app_source_mode", "")).strip():
                            v["app_source_mode"] = app_source_mode_field
                        if app_urls_field and not v.get("app_urls"):
                            v["app_urls"] = app_urls_field
                    elif "auto" in v.get("channels", []):
                        v["channels"] = [c for c in v.get("channels", []) if c != "auto"] or ["manual"]
                policy["auto_version"] = version

            elif action == "hide_version":
                policy["versions"] = [v for v in versions if v.get("version") != version]

            # Sort versions newest-first with the client-mirroring comparator.
            # We sort FIRST and only then pick the auto_version fallback for
            # hide — otherwise hide_version ends up promoting whatever happened
            # to be unsorted-first instead of the highest remaining version.
            policy["versions"].sort(key=lambda x: version_sort_key(x.get("version", "")), reverse=True)

            if action == "hide_version" and policy.get("auto_version") == version:
                policy["auto_version"] = (
                    policy["versions"][0].get("version", "") if policy["versions"] else ""
                )

            if action == "hide_version":
                hide_scope = {
                    item for item in self._normalize_scope(payload.get("scope"))
                    if item in {"app", "lens", "plugin", "sdk"}
                } or {"app"}
                hide_scope.add("app")
                hide_resource_envs = self._apply_hide_resource_scope(
                    policy,
                    hidden_entry,
                    hide_scope,
                    hidden_was_auto,
                    hide_current_envs,
                )

            # Stage policy_json — it will be pushed to Vercel either inline
            # (no pan123 needed) or from the pan123 task success callback
            # (after upload completes, so cn clients see new manifest only
            # when 123 网盘 already has the files).
            pruned_count = self._prune_policy_versions(policy, keep=10)
            staged_policy_json = _json.dumps(policy, ensure_ascii=False, indent=2)

            base_message = (
                f"已执行 {action} · policy.versions 共 {len(policy['versions'])} 条 · "
                f"auto_version={policy.get('auto_version') or '(空)'}"
                + (f" · 已裁剪 {pruned_count} 条旧版本" if pruned_count else "")
            )
            result = {
                "ok": True,
                "action": action,
                "version": version,
                "auto_version": policy.get("auto_version", ""),
                "versions_count": len(policy["versions"]),
                "pruned_versions": pruned_count,
                "staged_until_pan123": False,
            }

            needs_pan123 = action in PAN123_AUTO_PUBLISH_ACTIONS and tag
            if needs_pan123:
                # For switch_auto / rollback_auto the entry was created earlier;
                # reach back into policy.versions[] to recover its run_id (if any)
                # so artifact-mode entries also fire artifact-mode pan123 sync.
                target_entry = next(
                    (v for v in policy.get("versions", []) if v.get("version") == version),
                    {},
                )
                effective_run_id = run_id or int(target_entry.get("run_id", 0) or 0)

                # Two-phase commit: pan123 first, then manifest. The
                # finalize hook runs inside the task runner so its
                # progress shows in the log panel and any failure marks
                # the whole task as failed (manifest never pushed).
                policy_to_push = staged_policy_json
                cfg_for_finalize = cfg
                archive_version = version if action == "publish_and_push" else ""
                def _on_pan123_finalize(finalize_summary: dict) -> str:
                    return self._finalize_publish_to_manifest(
                        cfg_for_finalize, policy_to_push, finalize_summary,
                        changelog_archive_version=archive_version,
                    )

                # Strict scope: app-only. execute_app_action publishes a new
                # gyroflow version — lens / plugin are managed independently
                # via the resources-view scoped publish buttons. Without this,
                # an app release would also re-pull whatever NIYIEN_LENS_DATA_TAG
                # currently points at and overwrite NIYIEN_LENS_RELEASE_TAG /
                # NIYIEN_PLUGIN_RELEASE_TAG, leaking unrelated resource changes
                # into an app-only release.
                pan_result = self._start_pan123_publish(
                    app_tag=tag, app_version=version, app_run_id=effective_run_id,
                    scope=["app"],
                    on_finalize=_on_pan123_finalize,
                )
                if pan_result.get("ok"):
                    result["pan123_task_token"] = pan_result["token"]
                    result["pan123_target_tag"] = tag
                    result["staged_until_pan123"] = True
                    result["message"] = (
                        f"{base_message} · pan123 同步已启动 (token={pan_result['token'][:8]}); "
                        f"上传成功后才会自动推送 manifest"
                    )
                else:
                    # pan123 didn't even start (e.g. missing creds). Don't
                    # push policy either — the operator likely wants to
                    # fix creds and retry, not commit to a manifest the
                    # files won't be there for.
                    result["pan123_error"] = pan_result.get("error", "pan123 同步启动失败")
                    result["message"] = (
                        f"{base_message} · ⚠ pan123 启动失败 (manifest 未推送): {result['pan123_error']}"
                    )
            else:
                # Actions that don't move release artifacts (manual_only,
                # hide_version): push manifest immediately.
                hook_note = self._finalize_publish_to_manifest(
                    cfg,
                    staged_policy_json,
                    extra_envs=hide_resource_envs or None,
                    changelog_archive_version=(version if action == "manual_only" else ""),
                )
                result["deploy_hook"] = hook_note
                result["message"] = f"{base_message} · {hook_note}"

            return result
        except Exception as e:
            return _error(e, "execute_app_action")

    # ---- Hidden Management tab (release-hidden-management capability) ----

    def list_hidden_view_data(self) -> dict:
        """Aggregate the data the Hidden Management tab needs.

        Returns:
            ok: bool
            app_versions[i]: {version, tag, channels, recommended, changelog,
                              plugin_tag, plugin_run_id, published_at}
            derived_plugins[i]: {kind, ref|run_id, used_by_app_versions, hidden}
            extra_hidden_plugins[i]: blacklist entries with no matching version
            auto_version: current main-pushed version (UI disables its checkbox)

        `published_at` is best-effort from GitHub releases — empty string when
        the GitHub call fails or the entry's tag is missing or unmatched.
        """
        try:
            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            versions = policy.get("versions", []) or []
            hidden_plugins = policy.get("hidden_plugins", []) or []
            auto_version = str(policy.get("auto_version", "") or "").strip()

            # Best-effort published_at lookup. Failure leaves all values empty;
            # the UI does not depend on this data being present.
            tag_to_published: dict[str, str] = {}
            try:
                gh = self._github(cfg)
                for r in gh.list_releases():
                    t = str(r.get("tag_name", "")).strip()
                    if t:
                        tag_to_published[t] = str(r.get("published_at", "") or "")
            except Exception:
                tag_to_published = {}

            app_versions: list[dict] = []
            for v in versions:
                version = str(v.get("version", "")).strip()
                if not version:
                    continue
                tag = str(v.get("tag", "")).strip()
                plugin_tag = str(v.get("plugin_tag", "")).strip()
                # Surface the artifact-mode run_id for UI without exposing
                # the encoded `actions-run-<id>` form.
                plugin_run_id = 0
                mode = str(v.get("plugins_source_mode", "")).strip().lower()
                if mode == "artifact":
                    ref = str(v.get("plugins_source_ref", "")).strip()
                    prefix = "actions-run-"
                    if ref.startswith(prefix):
                        try:
                            plugin_run_id = int(ref[len(prefix):])
                        except ValueError:
                            plugin_run_id = 0
                app_versions.append({
                    "version": version,
                    "tag": tag,
                    "channels": list(v.get("channels", []) or []),
                    "recommended": bool(v.get("recommended", False)),
                    "changelog": str(v.get("changelog", "") or ""),
                    "plugin_tag": plugin_tag,
                    "plugin_run_id": plugin_run_id,
                    "published_at": tag_to_published.get(tag, "") if tag else "",
                })

            inventory = self._derive_plugin_inventory(versions)
            derived_plugins: list[dict] = []
            for row in inventory:
                key = row["key"]
                hidden = any(
                    self._plugin_keys_match(key, h)
                    for h in hidden_plugins
                    if isinstance(h, dict)
                )
                entry_out: dict = {
                    "kind": str(key.get("kind", "")),
                    "used_by_app_versions": list(row.get("used_by_app_versions", [])),
                    "hidden": hidden,
                }
                if key.get("kind") == "release":
                    entry_out["ref"] = str(key.get("ref", ""))
                elif key.get("kind") == "artifact":
                    entry_out["run_id"] = int(key.get("run_id", 0) or 0)
                derived_plugins.append(entry_out)

            # Orphan blacklist entries: in policy.hidden_plugins[] but no
            # corresponding entry in inventory. Surface so operators can
            # unhide them even when no app version still references them.
            extra_hidden_plugins: list[dict] = []
            for h in hidden_plugins:
                if not isinstance(h, dict):
                    continue
                if any(self._plugin_keys_match(h, row["key"]) for row in inventory):
                    continue
                entry_out = {
                    "kind": str(h.get("kind", "")),
                    "used_by_app_versions": [],
                    "hidden": True,
                }
                if h.get("kind") == "release":
                    entry_out["ref"] = str(h.get("ref", ""))
                elif h.get("kind") == "artifact":
                    try:
                        entry_out["run_id"] = int(h.get("run_id", 0) or 0)
                    except (TypeError, ValueError):
                        entry_out["run_id"] = 0
                extra_hidden_plugins.append(entry_out)

            return {
                "ok": True,
                "app_versions": app_versions,
                "derived_plugins": derived_plugins,
                "extra_hidden_plugins": extra_hidden_plugins,
                "auto_version": auto_version,
            }
        except Exception as e:
            return _error(e, "list_hidden_view_data")

    def apply_hidden_changes(self, payload: dict) -> dict:
        """Atomic batch hide/unhide for the Hidden Management tab.

        Payload:
            app_versions_to_hide:   list[str]   — version IDs to remove from policy.versions[]
            plugin_keys_to_hide:    list[dict]  — canonical plugin keys to add to hidden_plugins[]
            plugin_keys_to_unhide:  list[dict]  — canonical plugin keys to drop from hidden_plugins[]

        Pre-flight rejects (no side effects on Vercel):
            - Any app version equals current auto_version
            - Any plugin key has wrong shape (kind not in release/artifact, or missing ref/run_id)

        On commit: single Vercel env upsert + single manifest deploy hook.
        Plugin entry's plugin_tag fields in policy.versions[] stay untouched —
        manifest API consults policy.hidden_plugins[] separately to decide
        per-entry plugin fallback.
        """
        import json as _json
        try:
            if not isinstance(payload, dict):
                return {"ok": False, "error": "payload must be an object"}

            app_to_hide_raw = payload.get("app_versions_to_hide") or []
            plugin_hide_raw = payload.get("plugin_keys_to_hide") or []
            plugin_unhide_raw = payload.get("plugin_keys_to_unhide") or []

            if not isinstance(app_to_hide_raw, list) \
               or not isinstance(plugin_hide_raw, list) \
               or not isinstance(plugin_unhide_raw, list):
                return {
                    "ok": False,
                    "error": "app_versions_to_hide / plugin_keys_to_hide / plugin_keys_to_unhide must be arrays",
                }

            app_to_hide = [str(v).strip() for v in app_to_hide_raw if str(v).strip()]

            def _validate_plugin_keys(items: list, label: str) -> list[dict]:
                out: list[dict] = []
                for item in items:
                    if not isinstance(item, dict):
                        raise ValueError(f"{label}: 条目必须是 object")
                    kind = str(item.get("kind", "")).strip().lower()
                    if kind == "release":
                        ref = str(item.get("ref", "")).strip()
                        if not ref:
                            raise ValueError(f"{label}: release 条目缺少 ref")
                        out.append({"kind": "release", "ref": ref})
                    elif kind == "artifact":
                        try:
                            run_id = int(item.get("run_id", 0))
                        except (TypeError, ValueError):
                            raise ValueError(f"{label}: artifact 条目 run_id 不是整数")
                        if run_id <= 0:
                            raise ValueError(f"{label}: artifact 条目 run_id 必须 > 0")
                        out.append({"kind": "artifact", "run_id": run_id})
                    else:
                        raise ValueError(f"{label}: 未知 kind '{kind}'")
                return out

            try:
                plugin_hide = _validate_plugin_keys(plugin_hide_raw, "plugin_keys_to_hide")
                plugin_unhide = _validate_plugin_keys(plugin_unhide_raw, "plugin_keys_to_unhide")
            except ValueError as ve:
                return {"ok": False, "error": str(ve)}

            cfg = config_module.load_config()
            vercel = self._vercel(cfg)
            env_records = vercel.list_env_records()
            policy = self._load_current_policy(cfg, vercel, env_records)
            versions = list(policy.get("versions", []) or [])
            hidden_plugins = list(policy.get("hidden_plugins", []) or [])
            auto_version = str(policy.get("auto_version", "") or "").strip()

            # Pre-flight: protect the current main-pushed version.
            if auto_version and auto_version in app_to_hide:
                return {
                    "ok": False,
                    "error": f"无法隐藏当前 auto_version ({auto_version})。请先在「发布」tab 切换 auto，再来隐藏。",
                }

            # Compute new versions[] (remove hides). Preserve sort order via
            # the same key used by execute_app_action's hide_version branch.
            if app_to_hide:
                hide_set = set(app_to_hide)
                versions = [
                    v for v in versions
                    if str(v.get("version", "")).strip() not in hide_set
                ]
            versions.sort(key=lambda x: version_sort_key(x.get("version", "")), reverse=True)
            policy["versions"] = versions
            pruned_count = self._prune_policy_versions(policy, keep=10)

            # Compute new hidden_plugins[]: (existing - unhide) + hide,
            # deduplicated using canonical key match.
            new_hidden: list[dict] = []
            for h in hidden_plugins:
                if not isinstance(h, dict):
                    continue
                if any(self._plugin_keys_match(h, u) for u in plugin_unhide):
                    continue
                new_hidden.append(h)
            for k in plugin_hide:
                if not any(self._plugin_keys_match(k, existing) for existing in new_hidden):
                    new_hidden.append(k)
            policy["hidden_plugins"] = new_hidden

            # Single Vercel env upsert + single manifest deploy hook.
            # Reuses the same finalize path as execute_app_action's
            # hide_version branch — keeps the dispatch behavior identical.
            policy_json = _json.dumps(policy, ensure_ascii=False, indent=2)
            hook_note = self._finalize_publish_to_manifest(cfg, policy_json)

            return {
                "ok": True,
                "app_hidden_count": len(app_to_hide),
                "plugin_hidden_count": len(plugin_hide),
                "plugin_unhidden_count": len(plugin_unhide),
                "versions_count": len(policy["versions"]),
                "pruned_versions": pruned_count,
                "hidden_plugins_count": len(new_hidden),
                "deploy_hook": hook_note,
                "summary": (
                    f"已隐藏 {len(app_to_hide)} 个 app · "
                    f"已隐藏 {len(plugin_hide)} 个 plugin · "
                    f"已恢复 {len(plugin_unhide)} 个 plugin · "
                    + (f"已裁剪 {pruned_count} 条旧版本 · " if pruned_count else "")
                    + f"{hook_note}"
                ),
            }
        except Exception as e:
            return _error(e, "apply_hidden_changes")

    # ---- CamCore Release ----

    def get_camcore_state(self) -> dict:
        try:
            cfg = config_module.load_config()
            data = camcore_ops.get_camcore_state(cfg)
            return {"ok": True, **data}
        except Exception as e:
            return _error(e, "get_camcore_state")

    def trigger_camcore_build(
        self,
        platform: str = "all",
        macos_target: str = "universal-apple-darwin",
    ) -> dict:
        try:
            cfg = config_module.load_config()
            data = camcore_ops.trigger_camcore_build(
                cfg, platform=platform, macos_target=macos_target
            )
            return {"ok": True, **data}
        except Exception as e:
            return _error(e, "trigger_camcore_build")

    def publish_camcore_release(
        self,
        run_id: str,
        version: str = "",
        upload_pan123: bool = True,
        publish_github: bool = True,
    ) -> dict:
        """Submit a CamCore publish task. Returns {ok, token} or {ok:False, error}.

        Runs in TASKS like the Gyroflow publish (single task at a time, so it
        cannot overlap a Gyroflow publish that also writes Vercel envs); the
        frontend polls poll_publish_progress(token) and cancels with
        cancel_publish(token). The summary of a finished task is the dict
        camcore_ops.publish_camcore_release returns.
        """
        run_id_clean = str(run_id or "").strip()
        if not run_id_clean:
            return {"ok": False, "error": "publish_camcore_release: run_id is required"}

        def _runner(reporter, task):
            cfg = config_module.load_config()
            # Same secret lookup as the Gyroflow publish: Vercel envs →
            # os.environ → control_center.config.json.
            try:
                vercel_envs = self._vercel(cfg).list_envs_decrypted()
            except Exception:
                vercel_envs = {}
            for env_name in ("GITHUB_TOKEN", "PAN123_CLIENT_ID",
                             "PAN123_CLIENT_SECRET", "PAN123_RELEASES_ROOT_ID"):
                cfg[self._pan123_config_key(env_name)] = self._get_publish_secret(
                    env_name, vercel_envs=vercel_envs, cfg=cfg)
            return camcore_ops.publish_camcore_release(
                cfg,
                run_id=run_id_clean,
                version=version,
                upload_pan123=bool(upload_pan123),
                publish_github=bool(publish_github),
                reporter=reporter,
                is_cancelled=lambda: task.cancelled,
            )

        try:
            return TASKS.submit(_runner)
        except Exception as e:
            return _error(e, "publish_camcore_release")

    # ---- Telemetry ----

    def fetch_stats(self, days: int = 7, event: str = "") -> dict:
        try:
            cfg = config_module.load_config()
            data = telemetry_api.fetch_stats(
                base_url=cfg.get("telemetry_base_url", ""),
                token=cfg.get("telemetry_stats_token", ""),
                days=days,
                event=event,
                proxy_url=cfg.get("network_proxy", ""),
            )
            return {"ok": True, "data": data}
        except Exception as e:
            return _error(e, "fetch_stats")

    def trigger_rebuild(self, start_day: str, end_day: str) -> dict:
        try:
            cfg = config_module.load_config()
            data = telemetry_api.trigger_rebuild(
                base_url=cfg.get("telemetry_base_url", ""),
                token=cfg.get("telemetry_rebuild_token", ""),
                start_day=start_day,
                end_day=end_day,
                proxy_url=cfg.get("network_proxy", ""),
            )
            return {"ok": True, "data": data}
        except Exception as e:
            return _error(e, "trigger_rebuild")

    def preview_manifest(self, country: str = "CN", platform: str = "windows") -> dict:
        try:
            cfg = config_module.load_config()
            data = telemetry_api.fetch_manifest(
                base_url=cfg.get("telemetry_base_url", ""),
                country=country,
                platform=platform,
                proxy_url=cfg.get("network_proxy", ""),
            )
            return {"ok": True, "data": data}
        except Exception as e:
            return _error(e, "preview_manifest")

    def _trace(self) -> str:
        return traceback.format_exc()
