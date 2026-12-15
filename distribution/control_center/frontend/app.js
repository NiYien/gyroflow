// app.js — Dashboard + view switching

// ---- Utility ----

function logOutput(msg, data) {
  const out = document.getElementById('poc-output');
  if (!out) return;
  const ts = new Date().toLocaleTimeString();
  const payload = data === undefined ? '' : '\n' + JSON.stringify(data, null, 2);
  out.textContent = `[${ts}] ${msg}${payload}\n\n` + out.textContent;
}

function fmtRelativeTime(iso) {
  if (!iso) return '';
  const d = new Date(iso);
  if (isNaN(d)) return iso;
  const sec = Math.round((Date.now() - d.getTime()) / 1000);
  if (sec < 60) return `${sec} 秒前`;
  const min = Math.round(sec / 60);
  if (min < 60) return `${min} 分钟前`;
  const hr = Math.round(min / 60);
  if (hr < 24) return `${hr} 小时前`;
  const day = Math.round(hr / 24);
  if (day < 30) return `${day} 天前`;
  const mo = Math.round(day / 30);
  return `${mo} 个月前`;
}

function escapeHtml(value) {
  const div = document.createElement('div');
  div.textContent = value == null ? '' : String(value);
  return div.innerHTML;
}

function waitForApi() {
  return new Promise((resolve, reject) => {
    if (window.pywebview && pywebview.api) return resolve();
    let elapsed = 0;
    const interval = setInterval(() => {
      if (window.pywebview && pywebview.api) {
        clearInterval(interval);
        resolve();
      } else if ((elapsed += 100) > 5000) {
        clearInterval(interval);
        reject(new Error('pywebview bridge did not initialize within 5s'));
      }
    }, 100);
  });
}

// ---- Connection status ----

const connStatus = document.getElementById('conn-status');

function setConn(ok, text) {
  connStatus.textContent = text;
  connStatus.classList.remove('text-slate-500', 'text-emerald-600', 'text-red-600', 'text-amber-600');
  if (ok === true) connStatus.classList.add('text-emerald-600');
  else if (ok === false) connStatus.classList.add('text-red-600');
  else connStatus.classList.add('text-amber-600');
}

// ---- Dashboard state ----

function renderDashboard(state) {
  // App card
  const appEl = document.getElementById('app-version');
  const appMeta = document.getElementById('app-meta');
  if (state.app) {
    appEl.textContent = state.app.version || '-';
    const bits = [];
    if (state.app.tag) bits.push(state.app.tag);
    if (state.app.is_auto_pushed) bits.push('当前推送');
    if (state.app.recommended) bits.push('推荐');
    const base = bits.join(' · ') || ' ';
    if (state.app.missing_from_github) {
      appMeta.innerHTML = `${base} <span class="text-red-600 font-semibold">· ⚠ tag 已从 GitHub 删除</span>`;
    } else {
      appMeta.textContent = base;
    }
  } else {
    appEl.textContent = '-';
    if (state.errors.vercel) appMeta.textContent = 'Vercel 未连接';
    else if (state.errors.policy) appMeta.textContent = 'policy 加密态 · 待 decrypt';
    else appMeta.textContent = '无策略';
  }

  // Source tag helper
  function sourceTag(source) {
    if (source === 'vercel') return '<span class="text-emerald-600 text-[11px]">· vercel (已推送)</span>';
    if (source === 'defaults') return '<span class="text-amber-600 text-[11px]">· publish_defaults (未推送)</span>';
    if (source === 'hidden') return '<span class="text-slate-500 text-[11px]">· 已隐藏</span>';
    return '<span class="text-slate-400 text-[11px]">· 未配置</span>';
  }

  // Lens
  const lensEl = document.getElementById('lens-version');
  const lensMeta = document.getElementById('lens-meta');
  if (state.lens && state.lens.tag) {
    lensEl.textContent = state.lens.tag;
    const bits = [];
    if (state.lens.version) bits.push(`v${state.lens.version}`);
    lensMeta.innerHTML = `${bits.join(' ')} ${sourceTag(state.lens.source)}`.trim();
  } else {
    lensEl.textContent = '-';
    lensMeta.innerHTML = state.errors.vercel ? 'Vercel 未连接' : sourceTag(state.lens?.source || 'none');
  }
  // Lens upgrade banner
  renderUpdateBanner(
    'lens-meta', 'lens_tag',
    (state.updates_available || {}).lens, '上游 lens 仓库',
  );

  // Plugin
  const pluginEl = document.getElementById('plugin-version');
  const pluginMeta = document.getElementById('plugin-meta');
  if (state.plugin && (state.plugin.tag || state.plugin.artifact_name)) {
    if (state.plugin.mode === 'artifact') {
      pluginEl.textContent = state.plugin.artifact_name ? '(artifact)' : '(最新 artifact)';
      const an = state.plugin.artifact_name || 'auto-latest';
      const short = an.length > 38 ? an.slice(0, 38) + '...' : an;
      pluginEl.title = state.plugin.artifact_name || '';
      pluginMeta.innerHTML = `${short} ${sourceTag(state.plugin.source)}`;
    } else {
      pluginEl.textContent = state.plugin.tag || '-';
      let pluginMetaHtml = `release mode ${sourceTag(state.plugin.source)}`;
      let pluginTitle = state.plugin.tag || '';
      if (state.plugin.missing_from_github) {
        pluginMetaHtml += ` <span class="text-red-600 font-semibold">· ⚠ tag 已从 GitHub 删除</span>`;
      }
      // pan123 probe (parallel to SDK card). Same red/amber/green ladder:
      //   non-empty missing_files = directory exists but missing some files
      //   pan123_error            = probe failed (no creds / no content_tag / network)
      //   empty missing_files     = full set present on pan123
      const pluginMissing = state.plugin.missing_files;
      const pluginExpected = state.plugin.expected_count || 0;
      if (Array.isArray(pluginMissing) && pluginMissing.length > 0) {
        pluginMetaHtml += ` <span class="text-red-600 font-semibold">· ⚠ pan123 缺失 ${pluginMissing.length} 个 plugin 文件</span>`;
        pluginTitle += '\n\nMissing on pan123:\n  ' + pluginMissing.join('\n  ');
      } else if (state.plugin.pan123_error) {
        pluginMetaHtml += ` <span class="text-amber-600 text-[11px]">· pan123 探测失败</span>`;
        pluginTitle += '\n\npan123 probe error: ' + state.plugin.pan123_error;
      } else if (Array.isArray(pluginMissing) && pluginExpected > 0) {
        pluginMetaHtml += ` <span class="text-emerald-600 text-[11px]">· pan123 ${pluginExpected}/${pluginExpected} 完整</span>`;
      }
      pluginEl.title = pluginTitle;
      pluginMeta.innerHTML = pluginMetaHtml;
    }
  } else {
    pluginEl.textContent = '-';
    pluginMeta.innerHTML = state.errors.vercel ? 'Vercel 未连接' : sourceTag(state.plugin?.source || 'none');
  }
  // Plugin upgrade banner (release mode only — backend already filters)
  renderUpdateBanner(
    'plugin-meta', 'plugin_tag',
    (state.updates_available || {}).plugin, '上游 plugin 仓库',
  );

  // SDK
  const sdkEl = document.getElementById('sdk-version');
  const sdkMeta = document.getElementById('sdk-meta');
  if (state.sdk && state.sdk.base) {
    const base = state.sdk.base;
    const short = base.length > 26 ? base.slice(0, 23) + '...' : base;
    sdkEl.textContent = short;
    let sdkTitle = base;
    let sdkMetaHtml = `source base ${sourceTag(state.sdk.source)}`;
    // pan123 probe — non-empty missing_files means the SDK directory on
    // pan123 is incomplete (user manually deleted a file, or upload skipped).
    // pan123_error covers both "creds missing" and "network/list failure".
    const missing = state.sdk.missing_files;
    const sdkExpected = state.sdk.expected_count || 0;
    if (Array.isArray(missing) && missing.length > 0) {
      sdkMetaHtml += ` <span class="text-red-600 font-semibold">· ⚠ pan123 缺失 ${missing.length} 个 SDK 文件</span>`;
      sdkTitle = base + '\n\nMissing on pan123:\n  ' + missing.join('\n  ');
    } else if (state.sdk.pan123_error) {
      // probe didn't yield a definitive list — show as a softer warning
      sdkMetaHtml += ` <span class="text-amber-600 text-[11px]">· pan123 探测失败</span>`;
      sdkTitle = base + '\n\npan123 probe error: ' + state.sdk.pan123_error;
    } else if (Array.isArray(missing) && sdkExpected > 0) {
      // empty array = full set present; expected_count comes from publish
      // script (live), so the ratio updates automatically when new SDK
      // versions are added there.
      sdkMetaHtml += ` <span class="text-emerald-600 text-[11px]">· pan123 ${sdkExpected}/${sdkExpected} 完整</span>`;
    }
    sdkEl.title = sdkTitle;
    sdkMeta.innerHTML = sdkMetaHtml;
  } else {
    sdkEl.textContent = '-';
    sdkMeta.innerHTML = state.errors.vercel ? 'Vercel 未连接' : sourceTag(state.sdk?.source || 'none');
  }

  // Recent releases
  renderRecentReleases(state.recent_releases, state.errors.github);

  // Overall connection badge
  const errs = [];
  if (state.errors.vercel) errs.push('Vercel');
  if (state.errors.github) errs.push('GitHub');
  if (state.errors.policy) errs.push('policy decrypt');

  if (errs.length) {
    setConn(false, `连接 OK，但以下异常: ${errs.join(' + ')}`);
  } else {
    setConn(true, 'pywebview 桥已连通 · Vercel + GitHub OK');
  }
}

function renderRecentReleases(releases, errMsg) {
  const container = document.getElementById('recent-releases');
  if (!container) return;
  if (errMsg) {
    container.innerHTML = `<div class="text-xs text-red-600 p-3 bg-red-50 rounded">GitHub 读取失败: ${errMsg}</div>`;
    return;
  }
  if (!releases || !releases.length) {
    container.innerHTML = '<div class="text-xs text-slate-500 p-3">仓库没有 release · 可通过发布中心打 tag 后生成</div>';
    return;
  }
  container.innerHTML = releases.map(r => {
    const tag = r.tag || '-';
    let flag = '';
    if (r.draft) flag = '<span class="ml-2 text-xs text-amber-600">[draft]</span>';
    else if (r.prerelease) flag = '<span class="ml-2 text-xs text-purple-600">[pre]</span>';
    return `<div class="recent-release-item px-3 py-2 bg-slate-50 rounded mb-1 flex justify-between items-center text-sm">
      <span class="font-mono">${tag}${flag}</span>
      <span class="text-xs text-slate-500">${fmtRelativeTime(r.published_at)}</span>
    </div>`;
  }).join('');
}

// Render an update banner under a card's meta line. Dashboard is status-only.
function renderUpdateBanner(metaElId, fieldName, update, sourceLabel) {
  const metaEl = document.getElementById(metaElId);
  if (!metaEl) return;
  // Clear any previous banner — refreshDashboard re-renders the whole state
  metaEl.querySelectorAll('.cc-update-banner').forEach(b => b.remove());
  if (!update || !update.latest_tag) return;
  const banner = document.createElement('div');
  banner.className = 'cc-update-banner mt-1 px-2 py-1 bg-blue-50 border border-blue-200 rounded text-[11px] text-blue-700';
  const publishedNote = update.published_at ? ` · ${fmtRelativeTime(update.published_at)}` : '';
  banner.innerHTML =
    `<span>${sourceLabel}有新版 <span class="font-mono font-semibold">${update.latest_tag}</span>${publishedNote}</span>`;
  metaEl.appendChild(banner);
}

async function refreshDashboard() {
  setConn(null, '正在拉取 Vercel + GitHub...');
  try {
    const state = await pywebview.api.get_dashboard_state();
    renderDashboard(state);
  } catch (e) {
    setConn(false, `桥调用失败: ${e}`);
  }
  // Auto-scan 123 网盘 inventory if user opted in (persisted in localStorage)
  if (dashPan123AutoEnabled()) {
    loadDashboardPan123Status();
  }
}

// ---- Dashboard pan123 inventory status ----

function formatPackageSize(size) {
  const n = Number(size || 0);
  if (!Number.isFinite(n) || n <= 0) return '缺 size';
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`;
  return `${(n / 1024 / 1024 / 1024).toFixed(1)} GB`;
}

function renderPackageMetadata(packages) {
  if (!packages || !Object.keys(packages).length) {
    return '<div class="mt-1 text-[11px] text-slate-500">packages metadata: 未写入</div>';
  }
  const platformLabel = { windows: 'Windows', macos: 'macOS', linux: 'Linux', android: 'Android' };
  const rows = [];
  for (const [platform, meta] of Object.entries(packages)) {
    if (!meta || typeof meta !== 'object') continue;
    const label = platformLabel[platform] || platform;
    const parts = [];
    if ('installer_filename' in meta || 'installer_sha256' in meta || 'installer_size' in meta) {
      parts.push(renderPackageMetadataPart('installer', {
        filename: meta.installer_filename,
        size: meta.installer_size,
        sha256: meta.installer_sha256,
      }));
    }
    if ('package_filename' in meta || 'package_sha256' in meta || 'package_size' in meta) {
      parts.push(renderPackageMetadataPart('package', {
        filename: meta.package_filename,
        size: meta.package_size,
        sha256: meta.package_sha256,
      }));
    }
    if ('archive_filename' in meta || 'archive_sha256' in meta || 'archive_size' in meta) {
      parts.push(renderPackageMetadataPart('archive', {
        filename: meta.archive_filename,
        size: meta.archive_size,
        sha256: meta.archive_sha256,
      }));
    }
    rows.push(`<div><span class="font-semibold">${label}</span>: ${parts.join(' · ') || '无 package 字段'}</div>`);
  }
  return `<div class="mt-1 text-[11px] text-slate-600">${rows.join('')}</div>`;
}

function renderPackageMetadataPart(label, item) {
  const filenameOk = !!String(item.filename || '').trim();
  const sizeOk = Number(item.size || 0) > 0;
  const shaOk = /^[a-f0-9]{64}$/i.test(String(item.sha256 || '').trim());
  const filename = filenameOk ? String(item.filename).trim() : '缺 filename';
  return `${label}: ${filename} / ${sizeOk ? formatPackageSize(item.size) : '缺 size'} / ${shaOk ? 'sha256 OK' : '缺 sha256'}`;
}

function dashRenderPan123(payload) {
  const el = document.getElementById('dash-pan123-status');
  el.classList.remove('italic');
  el.classList.remove('bg-slate-50');
  const items = payload.app_versions || payload.items || [];
  const lensBundles = payload.lens_bundles || [];
  const pluginBundles = payload.plugin_bundles || [];
  const sdkStatus = payload.sdk_status || null;
  const scanError = payload.scan_error || '';

  // Summary stats: aggregate across the 4 sections.
  const sumEl = document.getElementById('dash-pan123-summary');
  const summaryParts = [];
  const appComplete = items.filter(it => it.complete).length;
  const appIncomplete = items.filter(it => !it.no_tag && it.exists && !it.complete).length;
  const appMissingDir = items.filter(it => !it.no_tag && !it.exists).length;
  if (appComplete) summaryParts.push(`<span class="text-emerald-600">App 完整 ${appComplete}</span>`);
  if (appIncomplete) summaryParts.push(`<span class="text-amber-600">App 不全 ${appIncomplete}</span>`);
  if (appMissingDir) summaryParts.push(`<span class="text-red-600">App 缺 ${appMissingDir}</span>`);
  summaryParts.push(`<span class="text-slate-600">Lens ${lensBundles.length}</span>`);
  summaryParts.push(`<span class="text-slate-600">Plugin ${pluginBundles.length}</span>`);
  if (sdkStatus) {
    const sdkBadge = sdkStatus.complete
      ? `<span class="text-emerald-600">SDK ✓</span>`
      : `<span class="text-amber-600">SDK 缺 ${(sdkStatus.files_missing || []).length}</span>`;
    summaryParts.push(sdkBadge);
  }
  sumEl.innerHTML = summaryParts.join(' · ');

  // Compose 4 sections; if app list is empty, still render lens/plugin/sdk so
  // the operator can see those even before any policy.versions is set.
  let html = '';
  if (!items.length) {
    html += '<div class="text-slate-500 mb-3">policy.versions[] 是空的,先发版本后再扫</div>';
  } else {
    html += dashRenderAppSection(items);
  }
  html += dashRenderBundleSection('Lens bundles', lensBundles,
    payload.current_lens_tag || '', 'lens');
  html += dashRenderBundleSection('Plugin bundles', pluginBundles,
    payload.current_plugin_tag || '', 'plugin');
  html += dashRenderSdkSection(sdkStatus);
  if (scanError) {
    html += `<div class="mt-3 text-red-600 text-xs px-3 py-2">扫描局部失败: ${scanError}</div>`;
  }
  el.innerHTML = html;
}

function dashRenderAppSection(items) {
  const itemsHtml = items.map(it => {
    const auto = it.is_auto_version
      ? '<span class="ml-2 px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">auto</span>'
      : '';
    let statusBadge, alertText = '';
    if (it.no_tag) {
      statusBadge = '<span class="px-1.5 py-0.5 bg-slate-200 text-slate-700 rounded text-[10px]">无 tag · artifact 模式</span>';
      alertText = '⚠ 此条是用 Action artifact 发的版本(无 GitHub release tag),无法直接定位 123 网盘目录。' +
                  '需要手动跑 publish_pan123_release.py --app-source-mode=artifact --app-run-id=N 上传,或重新打 release tag。';
    } else if (!it.exists) {
      statusBadge = '<span class="px-1.5 py-0.5 bg-red-100 text-red-700 rounded text-[10px]">目录不存在</span>';
      alertText = '⚠ 123 网盘上没有此版本目录,客户端 cn 用户无法下载';
    } else if (it.complete) {
      statusBadge = '<span class="px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">完整</span>';
    } else {
      statusBadge = `<span class="px-1.5 py-0.5 bg-amber-100 text-amber-700 rounded text-[10px]">缺 ${it.files_missing.length}/${it.files_present.length + it.files_missing.length}</span>`;
      alertText = `⚠ 缺少 ${it.files_missing.join(', ')} — 上传可能失败,建议在发布中心重推`;
    }
    const tagDisplay = it.tag || '<span class="text-slate-400">(无 tag)</span>';
    const alertLine = alertText
      ? `<div class="mt-1 text-[11px] text-amber-700">${alertText}</div>`
      : '';
    const packageLine = renderPackageMetadata(it.packages);
    return `<div class="px-3 py-2 mb-1 bg-white border border-slate-200 rounded text-xs">
      <div class="flex items-center justify-between">
        <span class="font-mono">${it.version} <span class="text-slate-400">·</span> ${tagDisplay}${auto}</span>
        <div class="flex items-center">${statusBadge}</div>
      </div>
      ${alertLine}${packageLine}
    </div>`;
  }).join('');

  return '<div class="text-[11px] text-slate-500 mb-1">App 主程序 (gyroflow-niyien-*) — 按 policy.versions[] 逐版本检查</div>' +
    itemsHtml;
}

// kind = "lens" | "plugin"; currentTag = the live NIYIEN_*_RELEASE_TAG value.
function dashRenderBundleSection(title, bundles, currentTag, kind) {
  const headerNote = `<div class="mt-4 mb-1 text-[11px] text-slate-500">${title} — `
    + (kind === 'lens'
       ? '按 <code>lens-&lt;sha12&gt;/</code> 子目录罗列'
       : '按 <code>plugin-&lt;sha12&gt;/</code> 子目录罗列')
    + (currentTag ? ` · 当前: <code class="font-mono">${currentTag}</code>` : ' · <span class="text-amber-600">未设置 current</span>')
    + `</div>`;
  if (!bundles || !bundles.length) {
    return headerNote + `<div class="text-slate-500 italic text-xs px-3 py-2">123 网盘上没有 ${kind}-* 目录</div>`;
  }
  const rows = bundles.map(b => {
    let statusBadge;
    if (b.complete) {
      statusBadge = '<span class="px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">完整</span>';
    } else {
      const total = (b.files_present || []).length + (b.files_missing || []).length;
      statusBadge = `<span class="px-1.5 py-0.5 bg-amber-100 text-amber-700 rounded text-[10px]">缺 ${(b.files_missing||[]).length}/${total}</span>`;
    }
    const currentBadge = b.is_current
      ? '<span class="ml-1 px-1.5 py-0.5 bg-emerald-600 text-white rounded text-[10px]" title="当前 manifest 指向此 bundle">current</span>'
      : '';
    const cacheBadge = b.from_cache
      ? '<span class="ml-1 px-1.5 py-0.5 bg-slate-100 text-slate-500 rounded text-[10px]">cache</span>'
      : '';
    const sizeText = b.total_size_mb >= 1
      ? `${b.total_size_mb} MB`
      : `${Math.round((b.total_size_mb || 0) * 1024)} KB`;

    const versionLines = [];
    if (kind === 'lens' && b.manifest_lens_release_tag) {
      versionLines.push(`<div><span class="text-slate-500">Lens release:</span> <span class="font-mono">${b.manifest_lens_release_tag}</span></div>`);
    }
    if (kind === 'plugin') {
      const ptag = b.manifest_plugins_release_tag || b.manifest_plugin_source_ref || '';
      if (ptag) {
        const pmode = b.manifest_plugin_source_mode ? ` (${b.manifest_plugin_source_mode})` : '';
        versionLines.push(`<div><span class="text-slate-500">Plugin source:</span> <span class="font-mono">${ptag}</span>${pmode}</div>`);
      }
    }
    if (b.manifest_generated_at) {
      versionLines.push(`<div><span class="text-slate-500">生成:</span> ${b.manifest_generated_at}</div>`);
    }
    const missingLine = (b.files_missing && b.files_missing.length)
      ? `<div class="mt-1 text-[11px] text-amber-700">⚠ 缺: ${b.files_missing.join(', ')}</div>`
      : '';
    if (b.manifest_error) {
      versionLines.push(`<div class="text-red-600">manifest 解析失败: ${b.manifest_error}</div>`);
    }
    const versionsBlock = versionLines.length
      ? `<div class="mt-1 text-[11px] space-y-0.5">${versionLines.join('')}</div>`
      : '';

    const fidLine = b.fileID ? ` <span class="text-slate-400">(fileId=${b.fileID})</span>` : '';
    const rowBg = b.is_current ? 'bg-emerald-50 border-emerald-300' : 'bg-white border-slate-200';
    return `<div class="px-3 py-2 mb-1 ${rowBg} border rounded text-xs">
      <div class="flex items-center justify-between">
        <span class="font-mono">${b.tag}${fidLine}${currentBadge}${cacheBadge}</span>
        ${statusBadge}
      </div>
      <div class="mt-1 text-[11px] text-slate-500">
        ${b.file_count || 0}/${b.expected_count || '?'} 文件 · ${sizeText}
        ${b.created_at ? ' · ' + b.created_at : ''}
      </div>
      ${missingLine}${versionsBlock}
    </div>`;
  }).join('');
  return headerNote + rows;
}

function dashRenderSdkSection(sdk) {
  const headerNote = '<div class="mt-4 mb-1 text-[11px] text-slate-500">SDK — '
    + '<code>releases/sdk/</code> 扁平目录,跨版本共享</div>';
  if (!sdk || !sdk.exists) {
    return headerNote + '<div class="text-red-600 italic text-xs px-3 py-2">123 网盘上没有 sdk/ 目录</div>';
  }
  const sizeText = sdk.total_size_mb >= 1
    ? `${sdk.total_size_mb} MB`
    : `${Math.round((sdk.total_size_mb || 0) * 1024)} KB`;
  let statusBadge;
  if (sdk.complete) {
    statusBadge = '<span class="px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">完整</span>';
  } else {
    const total = (sdk.files_present || []).length + (sdk.files_missing || []).length;
    statusBadge = `<span class="px-1.5 py-0.5 bg-amber-100 text-amber-700 rounded text-[10px]">缺 ${(sdk.files_missing||[]).length}/${total}</span>`;
  }
  const missingLine = (sdk.files_missing && sdk.files_missing.length)
    ? `<div class="mt-1 text-[11px] text-amber-700">⚠ 缺: ${sdk.files_missing.join(', ')}</div>`
    : '';
  const fidLine = sdk.fileID ? ` <span class="text-slate-400">(fileId=${sdk.fileID})</span>` : '';
  const rowBg = sdk.complete ? 'bg-white border-slate-200' : 'bg-amber-50 border-amber-300';
  return headerNote + `<div class="px-3 py-2 mb-1 ${rowBg} border rounded text-xs">
    <div class="flex items-center justify-between">
      <span class="font-mono">sdk${fidLine}</span>
      ${statusBadge}
    </div>
    <div class="mt-1 text-[11px] text-slate-500">
      ${sdk.file_count || 0}/${sdk.expected_count || '?'} 文件 · ${sizeText}
    </div>
    ${missingLine}
  </div>`;
}

async function loadDashboardPan123Status() {
  const el = document.getElementById('dash-pan123-status');
  const sumEl = document.getElementById('dash-pan123-summary');
  el.innerHTML = '<div class="text-slate-500">扫描中...</div>';
  sumEl.textContent = '';
  try {
    const r = await pywebview.api.get_pan123_inventory();
    if (!r.ok) {
      el.innerHTML = `<div class="text-red-600">扫描失败: ${r.error}</div>`;
      return;
    }
    dashRenderPan123(r);
  } catch (e) {
    el.innerHTML = `<div class="text-red-600">调用失败: ${e}</div>`;
  }
}

document.getElementById('dash-pan123-refresh-btn')?.addEventListener('click', loadDashboardPan123Status);

// "自动扫" toggle — persisted in localStorage so the preference survives restart
const DASH_PAN123_AUTO_KEY = 'cc_dash_pan123_auto';
function dashPan123AutoEnabled() {
  // Default on (first launch sees no key → returns true)
  return localStorage.getItem(DASH_PAN123_AUTO_KEY) !== '0';
}
(function initDashPan123Auto() {
  const cb = document.getElementById('dash-pan123-auto');
  if (!cb) return;
  cb.checked = dashPan123AutoEnabled();
  cb.addEventListener('change', () => {
    localStorage.setItem(DASH_PAN123_AUTO_KEY, cb.checked ? '1' : '0');
    if (cb.checked) loadDashboardPan123Status();
  });
})();

// ---- View switching ----

function showView(target) {
  // Update sidebar nav highlight (only for top-level views that exist in nav)
  document.querySelectorAll('.nav-btn').forEach(b => {
    b.classList.toggle('active', b.dataset.view === target);
  });
  document.querySelectorAll('.view').forEach(v => {
    v.classList.toggle('hidden', v.dataset.view !== target);
  });
  // Prefill publish view fields on every entry — covers all paths
  // (Dashboard card, recent-release list, manual pan123 sync). Idempotent:
  // user-edited inputs are not overwritten (see prefillPublishView).
  if (target === 'publish') {
    prefillPublishView();
    if (!resourcesState.loaded) loadResourcesState();
    initResourcesExtrasOnce();
    // Re-check translate API availability on every publish-view entry so
    // adding the key in Settings → switching back enables the buttons
    // without restarting the publisher.
    checkTranslateAvailability();
  }
  if (target === 'hidden') {
    loadHiddenView();
  }
  if (target === 'camcore') {
    loadCamCoreView();
  }
}

document.querySelectorAll('.nav-btn').forEach(btn => {
  btn.addEventListener('click', () => showView(btn.dataset.view));
});

// Inline action buttons that navigate to a view (e.g. "发布新版本" card)
document.querySelectorAll('[data-action-nav]').forEach(btn => {
  btn.addEventListener('click', () => showView(btn.dataset.actionNav));
});

// ---- Publish view logic ----

const publishState = {
  mode: null,       // 'trigger' | 'tag' | 'select' | 'ios-upload'
  source: null,     // 'release' | 'artifact' (only for mode=select)
  selected: null,   // selected release/artifact entry
  // Lookup map refreshed with the source list. `null` means "not loaded / load failed"
  // — selectSourceItem then degrades to the commit-name fallback. Shape:
  // { version: { changelog: string, changelogs: { lang: string } } }
  changelogReuseMap: null,
  // The final version string that the current changelog tabs were
  // pre-filled from (when reuse hit). Empty string = no active reuse.
  // Used by the reuse indicator bar to detect drift after major/minor/
  // patch edits and offer a "re-resolve" action.
  reuseSnapshotVersion: '',
};

// ---- Multi-language changelog tabs (release-notes-i18n) ----
//
// `texts` holds the full content of each language tab; only the active
// language's textarea is rendered in the DOM, and we swap content in/out
// on tab change. `dirty` marks "modified since last reset/translate" so
// the UI can flag unsaved auto-filled tabs visually. `activeLang` is the
// currently focused tab.

const CHANGELOG_LANGS = ['zh', 'en', 'ja', 'ko', 'de', 'fr', 'es', 'ru', 'pt'];
const CHANGELOG_LANG_LABELS = {
  zh: '中文 ★',
  en: 'English',
  ja: '日本語',
  ko: '한국어',
  de: 'Deutsch',
  fr: 'Français',
  es: 'Español',
  ru: 'Русский',
  pt: 'Português',
};

const changelogTabsState = {
  texts: Object.fromEntries(CHANGELOG_LANGS.map(l => [l, ''])),
  dirty: Object.fromEntries(CHANGELOG_LANGS.map(l => [l, false])),
  activeLang: 'zh',
  translateAvailable: false,        // set by checkTranslateAvailability()
  translateInFlight: false,
};

function setActiveChangelogLang(lang) {
  if (!CHANGELOG_LANGS.includes(lang)) return;
  // Persist whatever is currently in the visible textarea before switching.
  syncActiveChangelogToState();
  changelogTabsState.activeLang = lang;
  const editor = document.getElementById('pub-changelog-active');
  if (editor) editor.value = changelogTabsState.texts[lang] || '';
  renderChangelogTabs();
  updateChangelogValidationHint();
  updateTranslateButtons();
}

function syncActiveChangelogToState() {
  const editor = document.getElementById('pub-changelog-active');
  if (!editor) return;
  const lang = changelogTabsState.activeLang;
  const prior = changelogTabsState.texts[lang] || '';
  const current = editor.value;
  if (current !== prior) {
    changelogTabsState.texts[lang] = current;
    changelogTabsState.dirty[lang] = true;
  }
}

function renderChangelogTabs() {
  const wrap = document.getElementById('pub-changelog-tabs');
  if (!wrap) return;
  const active = changelogTabsState.activeLang;
  wrap.innerHTML = CHANGELOG_LANGS.map(lang => {
    const text = changelogTabsState.texts[lang] || '';
    const isActive = lang === active;
    const isPrimary = lang === 'zh';
    const filled = text.trim().length > 0;
    const dirty = changelogTabsState.dirty[lang];
    // Visual hint: active tab gets blue underline; primary required-but-empty
    // tab gets a rose ring; filled tabs get a subtle dot; dirty tabs get
    // a "●" indicator.
    let cls = 'px-2 py-1 text-xs rounded-t-md border-b-2 cursor-pointer hover:bg-slate-50';
    if (isActive) {
      cls += ' border-blue-500 text-blue-700 bg-white';
    } else {
      cls += ' border-transparent text-slate-600';
    }
    if (isPrimary && !filled) {
      cls += ' ring-1 ring-rose-300';
    }
    const dirtyDot = dirty ? '<span class="text-amber-500 ml-0.5" title="未保存">●</span>' : '';
    const filledDot = (filled && !dirty) ? '<span class="text-emerald-500 ml-0.5" title="已填写">·</span>' : '';
    return `<button type="button" class="${cls}" data-changelog-lang="${lang}" role="tab">${CHANGELOG_LANG_LABELS[lang]}${filledDot}${dirtyDot}</button>`;
  }).join('');
  wrap.querySelectorAll('button[data-changelog-lang]').forEach(btn => {
    btn.addEventListener('click', () => setActiveChangelogLang(btn.dataset.changelogLang));
  });
}

function updateChangelogValidationHint() {
  const hint = document.getElementById('pub-changelog-empty-hint');
  if (!hint) return;
  // Pull latest active-tab text in case the user typed since last render.
  syncActiveChangelogToState();
  const zhEmpty = !(changelogTabsState.texts.zh || '').trim();
  hint.classList.toggle('hidden', !zhEmpty);
}

function resetChangelogTabsFromEntry(entry) {
  // Called when publisher selects a release/artifact/orphan source — pre-fill
  // tabs and clear all dirty flags. For orphans we may have a `changelogs`
  // map; otherwise we have a single legacy `changelog` string.
  for (const lang of CHANGELOG_LANGS) {
    changelogTabsState.texts[lang] = '';
    changelogTabsState.dirty[lang] = false;
  }
  if (entry) {
    const map = entry.changelogs;
    if (map && typeof map === 'object' && Object.keys(map).length > 0) {
      for (const lang of CHANGELOG_LANGS) {
        if (typeof map[lang] === 'string') {
          changelogTabsState.texts[lang] = map[lang];
        }
      }
    } else if (typeof entry.changelog === 'string' && entry.changelog) {
      changelogTabsState.texts.zh = entry.changelog;
    } else if (typeof entry.body === 'string') {
      // Release source: pre-fill zh with the first line of GitHub release notes.
      changelogTabsState.texts.zh = (entry.body || '').split('\n')[0] || '';
    } else if (typeof entry.title === 'string') {
      // Artifact source: pre-fill zh with the action build title.
      changelogTabsState.texts.zh = entry.title;
    }
  }
  changelogTabsState.activeLang = 'zh';
  const editor = document.getElementById('pub-changelog-active');
  if (editor) editor.value = changelogTabsState.texts.zh || '';
  renderChangelogTabs();
  updateChangelogValidationHint();
  updateTranslateButtons();
}

function clearChangelogTabs() {
  for (const lang of CHANGELOG_LANGS) {
    changelogTabsState.texts[lang] = '';
    changelogTabsState.dirty[lang] = false;
  }
  changelogTabsState.activeLang = 'zh';
  const editor = document.getElementById('pub-changelog-active');
  if (editor) editor.value = '';
  renderChangelogTabs();
  updateChangelogValidationHint();
  updateTranslateButtons();
}

function collectChangelogsForPayload() {
  // Snapshot the active textarea into state first, then build a {lang: text}
  // map with only non-empty (trim) entries.
  syncActiveChangelogToState();
  const out = {};
  for (const lang of CHANGELOG_LANGS) {
    const v = changelogTabsState.texts[lang] || '';
    if (v.trim()) out[lang] = v;
  }
  return out;
}

function getZhChangelog() {
  syncActiveChangelogToState();
  return changelogTabsState.texts.zh || '';
}

// Pick the string that goes into the legacy `changelog` field of the
// policy entry. Old gyroflow clients (i18n feature was added in 1.6.4+)
// don't know about `changelogs` and only read this single string —
// English is the better default for an international tool than Chinese,
// so we prefer en when the publisher filled it. zh is the required
// primary, so it's always available as the fallback.
function getLegacyChangelog() {
  syncActiveChangelogToState();
  const en = (changelogTabsState.texts.en || '').trim();
  if (en) return changelogTabsState.texts.en;
  return changelogTabsState.texts.zh || '';
}

function updateTranslateButtons() {
  const allBtn = document.getElementById('pub-translate-btn');
  const curBtn = document.getElementById('pub-translate-current-btn');
  if (!allBtn || !curBtn) return;
  const zhFilled = (changelogTabsState.texts.zh || '').trim().length > 0;
  const available = changelogTabsState.translateAvailable;
  const busy = changelogTabsState.translateInFlight;
  const disabledReason = (() => {
    if (busy) return '翻译中...';
    if (!available) return '需在 control_center.config.json 配置 translate_api_base / translate_api_key / translate_model';
    if (!zhFilled) return '请先填中文';
    return '';
  })();
  allBtn.disabled = busy || !available || !zhFilled;
  allBtn.title = disabledReason || '一键翻译 zh 到其他 8 种语言';
  // 重译当前 tab is only meaningful for non-zh tabs.
  const curIsZh = changelogTabsState.activeLang === 'zh';
  curBtn.disabled = busy || !available || !zhFilled || curIsZh;
  curBtn.title = (() => {
    if (busy) return '翻译中...';
    if (curIsZh) return '当前是 zh tab, 无需重译';
    if (!available) return disabledReason;
    if (!zhFilled) return '请先填中文';
    return '只更新当前 tab 的翻译';
  })();
}

async function loadChangelogReuseMap() {
  // Load before displaying sources so the first selection can restore notes.
  // Failure path: leave the cache as `null` (the source-select code treats
  // that as "reuse unavailable" and degrades to the commit-name fallback).
  try {
    await waitForApi();
    const r = await pywebview.api.list_policy_versions_changelog_map();
    if (r && r.ok && r.map && typeof r.map === 'object') {
      publishState.changelogReuseMap = r.map;
      return;
    }
    publishState.changelogReuseMap = null;
    if (r && r.error) {
      console.warn('list_policy_versions_changelog_map error:', r.error);
    }
  } catch (e) {
    publishState.changelogReuseMap = null;
    console.warn('list_policy_versions_changelog_map exception:', e);
  }
}

async function checkTranslateAvailability() {
  // Surface translate_api_* presence via get_config (sensitive values are
  // masked, but empty stays empty). Frontend never sees the raw key.
  //
  // `DOMContentLoaded` can fire before pywebview injects the JS API
  // bridge, so wait for it explicitly — otherwise this would silently
  // resolve to "translate unavailable" even when the user has configured
  // valid credentials.
  try {
    await waitForApi();
    const r = await pywebview.api.get_config();
    const cfg = (r && r.ok) ? (r.config || {}) : {};
    changelogTabsState.translateAvailable = !!(cfg.translate_api_base && cfg.translate_api_key && cfg.translate_model);
  } catch {
    changelogTabsState.translateAvailable = false;
  }
  updateTranslateButtons();
}

async function runTranslate(targetLang) {
  // targetLang == null → fill all 8 non-zh tabs. Otherwise overwrite only
  // that single tab from the translation result.
  syncActiveChangelogToState();
  const zh = (changelogTabsState.texts.zh || '').trim();
  if (!zh) {
    setTranslateStatus('请先在 zh tab 填中文', 'error');
    return;
  }
  changelogTabsState.translateInFlight = true;
  updateTranslateButtons();
  setTranslateStatus('正在调用 LLM ...', 'info');
  try {
    const r = await pywebview.api.translate_changelog({ zh });
    if (!r || !r.ok) {
      const msg = (r && r.error) ? r.error : '翻译失败';
      const kind = r && r.kind ? `[${r.kind}] ` : '';
      setTranslateStatus(`${kind}${msg}`, 'error');
      return;
    }
    const map = r.changelogs || {};
    let filledCount = 0;
    const missingLangs = [];
    for (const lang of CHANGELOG_LANGS) {
      if (lang === 'zh') continue;
      if (targetLang && lang !== targetLang) continue;
      if (typeof map[lang] === 'string' && map[lang].trim()) {
        changelogTabsState.texts[lang] = map[lang];
        changelogTabsState.dirty[lang] = true;
        filledCount += 1;
      } else {
        missingLangs.push(lang);
      }
    }
    // Re-render active textarea in case the active tab got overwritten.
    const editor = document.getElementById('pub-changelog-active');
    if (editor) editor.value = changelogTabsState.texts[changelogTabsState.activeLang] || '';
    renderChangelogTabs();
    // Surface partial / empty results loudly: shipping a "translated" set
    // that secretly lost languages would make publishers think they sent
    // i18n release notes when they actually sent a half-baked map. The
    // backend already raises TranslateParseError for the typical case
    // (missing keys); this guard catches edge cases like a model that
    // returns an empty string for some languages.
    if (filledCount === 0) {
      setTranslateStatus(
        '✗ 翻译未填充任何 tab,可能是 LLM 返回不完整或所有目标语言均为空',
        'error',
      );
    } else if (missingLangs.length > 0) {
      setTranslateStatus(
        `⚠ 已填充 ${filledCount} 个 tab,但 ${missingLangs.join('/')} 未返回内容,请手工补全`,
        'error',
      );
    } else {
      setTranslateStatus(`✓ 已填充 ${filledCount} 个 tab, 可逐个校对再发布`, 'success');
    }
  } catch (e) {
    setTranslateStatus(`翻译异常: ${String(e)}`, 'error');
  } finally {
    changelogTabsState.translateInFlight = false;
    updateTranslateButtons();
  }
}

function setTranslateStatus(text, level) {
  const el = document.getElementById('pub-translate-status');
  if (!el) return;
  el.textContent = text;
  el.className = 'text-xs ml-1 ' + ({
    error: 'text-rose-600',
    success: 'text-emerald-600',
    info: 'text-slate-500',
  }[level] || 'text-slate-500');
}

// Initial render so the tab strip is present even before any source is selected.
document.addEventListener('DOMContentLoaded', () => {
  renderChangelogTabs();
  updateChangelogValidationHint();
  updateTranslateButtons();
  checkTranslateAvailability();
  const editor = document.getElementById('pub-changelog-active');
  if (editor) {
    editor.addEventListener('input', () => {
      syncActiveChangelogToState();
      updateChangelogValidationHint();
      // Refresh tab strip so dirty / filled markers track typing.
      renderChangelogTabs();
      updateTranslateButtons();
    });
  }
  const allBtn = document.getElementById('pub-translate-btn');
  if (allBtn) allBtn.addEventListener('click', () => runTranslate(null));
  const curBtn = document.getElementById('pub-translate-current-btn');
  if (curBtn) curBtn.addEventListener('click', () => runTranslate(changelogTabsState.activeLang));
});

const releasePlanState = {
  pluginMode: 'release',
  pluginArtifactBuilds: [],
  pluginArtifactLoaded: false,
  pluginArtifactLoading: false,
  running: false,
  lastResult: '',
  lastAction: '',
};

const RELEASE_PLAN_ACTIONS = new Set(['manual_only', 'publish_and_push', 'switch_auto', 'rollback_auto']);

function releasePlanActionUsesPan123(action) {
  return RELEASE_PLAN_ACTIONS.has(action);
}

function releasePlanActionUsesResourceScope(action) {
  return releasePlanActionUsesPan123(action) || action === 'hide_version';
}

function clearReleasePlanOutcomeIfIdle() {
  if (releasePlanState.running) return;
  releasePlanState.lastResult = '';
  releasePlanState.lastAction = '';
}

function setReleasePlanControlsLocked(locked) {
  const ids = [
    'execute-publish-btn',
    'pub-action',
    'pub-recommended',
    'pub-major',
    'pub-minor',
    'pub-patch',
    'pub-changelog-active',
    'pub-translate-btn',
    'pub-translate-current-btn',
    'plan-include-lens',
    'plan-include-plugin',
    'plan-include-sdk',
    'plan-lens-tag',
    'plan-lens-tag-refresh',
    'plan-plugin-tag',
    'plan-plugin-artifact',
    'plan-plugin-run-id',
    'plan-plugin-artifact-refresh',
    'plan-sdk-base',
    'reload-sources-btn',
  ];
  ids.forEach(id => {
    const el = document.getElementById(id);
    if (!el) return;
    el.disabled = locked || (id === 'execute-publish-btn' && !publishState.selected);
  });
  document.querySelectorAll('.source-btn, .plan-plugin-mode-btn').forEach(btn => {
    btn.disabled = locked;
  });
  const sourceList = document.getElementById('source-list');
  if (sourceList) {
    sourceList.classList.toggle('pointer-events-none', locked);
    sourceList.classList.toggle('opacity-60', locked);
  }
  const pluginArtifactList = document.getElementById('plan-plugin-artifact-list');
  if (pluginArtifactList) {
    pluginArtifactList.classList.toggle('pointer-events-none', locked);
    pluginArtifactList.classList.toggle('opacity-60', locked);
  }
}

function setReleasePlanStep(step, status) {
  const el = document.querySelector(`[data-plan-step="${step}"]`);
  if (!el) return;
  const icon = el.querySelector('span.w-4');
  if (icon) {
    icon.textContent = status === 'active' ? '>'
      : status === 'done' ? '✓'
      : status === 'error' ? '✗'
      : status === 'skipped' ? '-'
      : '·';
  }
  const classes = ['text-slate-500', 'text-slate-400', 'text-blue-600', 'text-emerald-600', 'text-red-600'];
  el.classList.remove(...classes);
  el.classList.add(
    status === 'active' ? 'text-blue-600'
      : status === 'done' ? 'text-emerald-600'
      : status === 'error' ? 'text-red-600'
      : status === 'skipped' ? 'text-slate-400'
      : 'text-slate-500',
  );
}

function pluginArtifactSummary(value) {
  const names = String(value || '').split(',').map(x => x.trim()).filter(Boolean);
  if (!names.length) return '(无 artifact)';
  if (names.length <= 2) return names.join(', ');
  return `${names.slice(0, 2).join(', ')} +${names.length - 2}`;
}

function pluginArtifactValueFromBuild(item) {
  if (!item) return '';
  if (item.artifact_name) return String(item.artifact_name).trim();
  return (item.artifact_names || []).map(x => String(x || '').trim()).filter(Boolean).join(',');
}

function updatePlanPluginArtifactSelected(item) {
  const selectedEl = document.getElementById('plan-plugin-artifact-selected');
  const value = document.getElementById('plan-plugin-artifact')?.value.trim() || '';
  const runId = document.getElementById('plan-plugin-run-id')?.value.trim() || '';
  if (!selectedEl) return;
  if (!value) {
    selectedEl.textContent = '未选择 Plugin Action Artifact';
    return;
  }
  if (item) {
    const runNumber = item.run_number || item.run_id || '';
    const title = item.title || item.branch || '(no title)';
    selectedEl.innerHTML = `<span class="font-mono">run #${escapeHtml(runNumber)}</span> · ${escapeHtml(title)} · <span class="font-mono">${escapeHtml(pluginArtifactSummary(value))}</span>`;
    return;
  }
  if (runId) {
    selectedEl.textContent = `已选择 run ${runId}: ${pluginArtifactSummary(value)}`;
    return;
  }
  selectedEl.textContent = `已选择: ${pluginArtifactSummary(value)}`;
}

function setPlanPluginArtifactValue(value, runId = '', item = null) {
  const input = document.getElementById('plan-plugin-artifact');
  if (input) input.value = value || '';
  const runInput = document.getElementById('plan-plugin-run-id');
  if (runInput) runInput.value = runId ? String(runId) : '';
  updatePlanPluginArtifactSelected(item);
}

function renderPluginArtifactBuilds() {
  const container = document.getElementById('plan-plugin-artifact-list');
  if (!container) return;
  const items = releasePlanState.pluginArtifactBuilds || [];
  const selectedValue = document.getElementById('plan-plugin-artifact')?.value.trim() || '';
  const selectedRunId = document.getElementById('plan-plugin-run-id')?.value.trim() || '';
  if (!items.length) {
    container.innerHTML = '<div class="p-3 text-xs text-slate-500">没有最近 Plugin Action 构建</div>';
    updatePlanPluginArtifactSelected(null);
    return;
  }
  container.innerHTML = items.map((item, index) => {
    const artifactName = pluginArtifactValueFromBuild(item);
    const runId = String(item.run_id || '');
    const active = runId && runId === selectedRunId ? ' active' : '';
    const disabled = artifactName ? '' : ' opacity-50 pointer-events-none';
    const statusText = [item.status, item.conclusion].filter(Boolean).join(' · ') || 'unknown';
    const ok = item.status === 'completed' && item.conclusion === 'success';
    const badge = ok ? 'text-emerald-600'
      : item.conclusion && item.conclusion !== 'success' ? 'text-red-600'
      : 'text-amber-600';
    const runNumber = item.run_number || item.run_id || '';
    const title = item.title || item.branch || '(no title)';
    const meta = [item.branch, fmtRelativeTime(item.created_at)].filter(Boolean).join(' · ');
    return `<div class="plugin-artifact-item${active}${disabled}" data-plugin-artifact-index="${index}" ${artifactName ? '' : 'aria-disabled="true"'}>
      <div class="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <div class="font-mono">run #${escapeHtml(runNumber)}</div>
        <div class="text-xs ${badge}">${escapeHtml(statusText)}</div>
      </div>
      <div class="text-xs text-slate-500">${escapeHtml(title)}${meta ? ' · ' + escapeHtml(meta) : ''}</div>
      <div class="text-[11px] text-slate-500 font-mono mt-0.5">${artifactName ? escapeHtml(pluginArtifactSummary(artifactName)) : 'no artifact'}</div>
    </div>`;
  }).join('');
  container.querySelectorAll('.plugin-artifact-item').forEach(it => {
    it.addEventListener('click', () => selectPluginArtifactItem(it));
  });
  const selectedItem = items.find(item => String(item.run_id || '') === selectedRunId)
    || items.find(item => pluginArtifactValueFromBuild(item) === selectedValue);
  updatePlanPluginArtifactSelected(selectedItem);
}

async function loadPluginArtifactBuilds(force = false) {
  const container = document.getElementById('plan-plugin-artifact-list');
  if (!container) return;
  if (releasePlanState.pluginArtifactLoading) return;
  if (releasePlanState.pluginArtifactLoaded && !force) {
    renderPluginArtifactBuilds();
    return;
  }
  releasePlanState.pluginArtifactLoading = true;
  container.innerHTML = '<div class="p-3 text-xs text-slate-500">加载 Plugin Action 构建...</div>';
  try {
    const r = await pywebview.api.list_plugin_action_builds();
    if (!r.ok) {
      container.innerHTML = `<div class="p-3 text-xs text-red-600">加载失败: ${escapeHtml(r.error)}</div>`;
      return;
    }
    releasePlanState.pluginArtifactBuilds = r.builds || [];
    releasePlanState.pluginArtifactLoaded = true;
    renderPluginArtifactBuilds();
  } catch (e) {
    container.innerHTML = `<div class="p-3 text-xs text-red-600">调用失败: ${escapeHtml(e)}</div>`;
  } finally {
    releasePlanState.pluginArtifactLoading = false;
  }
}

function selectPluginArtifactItem(el) {
  const index = Number(el.dataset.pluginArtifactIndex);
  const item = releasePlanState.pluginArtifactBuilds[index];
  const artifactName = pluginArtifactValueFromBuild(item);
  if (!artifactName) return;
  document.querySelectorAll('.plugin-artifact-item').forEach(i => i.classList.remove('active'));
  el.classList.add('active');
  setPlanPluginArtifactValue(artifactName, item?.run_id || '', item);
  clearReleasePlanOutcomeIfIdle();
  refreshReleasePlanChecklist();
}

function setReleasePlanPluginMode(mode) {
  releasePlanState.pluginMode = mode === 'artifact' ? 'artifact' : 'release';
  clearReleasePlanOutcomeIfIdle();
  document.querySelectorAll('.plan-plugin-mode-btn').forEach(b =>
    b.classList.toggle('active', b.dataset.planPluginMode === releasePlanState.pluginMode)
  );
  document.querySelectorAll('.plan-plugin-mode-panel').forEach(p =>
    p.classList.toggle('hidden', p.dataset.planPluginModePanel !== releasePlanState.pluginMode)
  );
  if (releasePlanState.pluginMode === 'artifact') {
    loadPluginArtifactBuilds();
  }
  refreshReleasePlanChecklist();
}

function releasePlanFields() {
  return {
    lens_tag: document.getElementById('plan-lens-tag')?.value.trim() || '',
    plugin_mode: releasePlanState.pluginMode,
    plugin_tag: document.getElementById('plan-plugin-tag')?.value.trim() || '',
    plugin_artifact_name: document.getElementById('plan-plugin-artifact')?.value.trim() || '',
    plugin_run_id: document.getElementById('plan-plugin-run-id')?.value.trim() || '',
    sdk_base: document.getElementById('plan-sdk-base')?.value.trim() || '',
    include_sdk: !!document.getElementById('plan-include-sdk')?.checked,
  };
}

function releasePlanSdkWillRun(scope, fields) {
  return !!fields.include_sdk && (scope.includes('lens') || scope.includes('plugin') || scope.includes('sdk'));
}

function releasePlanScope(actionValue) {
  if (!releasePlanActionUsesResourceScope(actionValue)) return [];
  if (!publishState.selected) return [];
  const hideAction = actionValue === 'hide_version';
  if (!hideAction && publishState.selected.kind === 'orphan') return [];
  const fields = releasePlanFields();
  const scope = ['app'];
  const includeLens = !!document.getElementById('plan-include-lens')?.checked;
  const includePlugin = !!document.getElementById('plan-include-plugin')?.checked;
  const includeSdk = !!document.getElementById('plan-include-sdk')?.checked;
  if (includeLens && (hideAction || fields.lens_tag)) scope.push('lens');
  if (includePlugin) {
    const pluginSelected = fields.plugin_mode === 'artifact'
      ? !!fields.plugin_artifact_name
      : !!fields.plugin_tag;
    if (hideAction || pluginSelected) scope.push('plugin');
  }
  if (hideAction && includeSdk) scope.push('sdk');
  return scope;
}

function fillReleasePlanFieldsFromResourcesPayload(payload) {
  if (!payload || !payload.ok) return;
  const d = payload.defaults || {};
  const cur = payload.current || {};
  const lens = document.getElementById('plan-lens-tag');
  const pluginTag = document.getElementById('plan-plugin-tag');
  const sdkBase = document.getElementById('plan-sdk-base');
  const includeLens = document.getElementById('plan-include-lens');
  const includePlugin = document.getElementById('plan-include-plugin');
  const includeSdk = document.getElementById('plan-include-sdk');
  const lensHidden = envFlagEnabled(cur.NIYIEN_LENS_DISABLED);
  const pluginHidden = envFlagEnabled(cur.NIYIEN_PLUGINS_DISABLED);
  const sdkHidden = envFlagEnabled(cur.NIYIEN_SDK_DISABLED);
  if (lens) lens.value = lensHidden ? '' : cur.NIYIEN_LENS_DATA_TAG || d.lens_data_tag || '';
  if (pluginTag) pluginTag.value = pluginHidden ? '' : cur.NIYIEN_PLUGINS_TAG || d.plugins_tag || '';
  setPlanPluginArtifactValue(
    pluginHidden ? '' : cur.NIYIEN_PLUGINS_ARTIFACT_NAME || d.plugins_artifact_name || '',
    pluginHidden ? '' : cur.NIYIEN_PLUGINS_RUN_ID || d.plugins_run_id || '',
  );
  if (sdkBase) sdkBase.value = sdkHidden ? '' : cur.NIYIEN_SDK_BASE || d.sdk_base || 'https://www.niyien.com/api/sdk/';
  if (includeLens) includeLens.checked = !lensHidden;
  if (includePlugin) includePlugin.checked = !pluginHidden;
  if (includeSdk) includeSdk.checked = !sdkHidden;
  setReleasePlanPluginMode((pluginHidden ? 'release' : cur.NIYIEN_PLUGINS_SOURCE_MODE || d.plugins_source_mode || 'release').toLowerCase());
  refreshReleasePlanChecklist();
}

function refreshReleasePlanChecklist() {
  const selected = !!publishState.selected;
  const action = releasePlanState.lastAction || document.getElementById('pub-action')?.value || '';
  const fields = releasePlanFields();
  const includeLens = !!document.getElementById('plan-include-lens')?.checked;
  const includePlugin = !!document.getElementById('plan-include-plugin')?.checked;
  const scope = releasePlanScope(action);
  const sdkSelected = releasePlanSdkWillRun(scope, fields);
  const hideAction = action === 'hide_version';
  const needsPan123 = selected
    && publishState.selected?.kind !== 'orphan'
    && releasePlanActionUsesPan123(action);
  setReleasePlanStep('app', selected ? 'done' : 'pending');
  setReleasePlanStep('lens', includeLens ? (hideAction || fields.lens_tag ? 'done' : 'pending') : 'skipped');
  if (fields.plugin_mode === 'artifact') {
    setReleasePlanStep('plugin', includePlugin ? (hideAction || fields.plugin_artifact_name ? 'done' : 'pending') : 'skipped');
  } else {
    setReleasePlanStep('plugin', includePlugin ? (hideAction || fields.plugin_tag ? 'done' : 'pending') : 'skipped');
  }
  setReleasePlanStep('sdk', sdkSelected ? (hideAction || fields.sdk_base ? 'done' : 'pending') : 'skipped');
  if (releasePlanState.running && needsPan123) {
    setReleasePlanStep('pan123', 'active');
    setReleasePlanStep('manifest', 'pending');
  } else if (releasePlanState.lastResult === 'success') {
    setReleasePlanStep('pan123', needsPan123 ? 'done' : 'skipped');
    setReleasePlanStep('manifest', 'done');
  } else if (releasePlanState.lastResult === 'error') {
    setReleasePlanStep('pan123', needsPan123 ? 'error' : 'skipped');
    setReleasePlanStep('manifest', needsPan123 ? 'pending' : 'error');
  } else {
    setReleasePlanStep('pan123', needsPan123 ? 'pending' : 'skipped');
    setReleasePlanStep('manifest', 'pending');
  }
}

// Upload an existing iOS build without entering a run ID.
const iosUploadState = { builds: [], loading: false, submitting: false, historyLoading: false, submittedRunId: null };

function refreshIosUploadControls() {
  const select = document.getElementById('ios-upload-build');
  const busy = iosUploadState.loading || iosUploadState.submitting;
  const selected = iosUploadState.builds.find(build => String(build.run_id) === select.value);
  select.disabled = busy || !iosUploadState.builds.length;
  document.getElementById('ios-upload-builds-refresh').disabled = busy;
  document.getElementById('ios-upload-submit').disabled = busy || !selected
    || selected.run_id === iosUploadState.submittedRunId;
}

async function loadIosUploadBuilds() {
  if (iosUploadState.loading || iosUploadState.submitting) return;
  iosUploadState.loading = true;
  iosUploadState.builds = [];
  iosUploadState.submittedRunId = null;
  const select = document.getElementById('ios-upload-build');
  const status = document.getElementById('ios-upload-builds-status');
  select.replaceChildren();
  const placeholder = document.createElement('option');
  placeholder.value = '';
  placeholder.textContent = '请选择一个已有构建';
  select.appendChild(placeholder);
  status.textContent = '正在查找仍保留 IPA 的构建…';
  refreshIosUploadControls();
  try {
    const result = await pywebview.api.list_ios_upload_builds();
    if (!result.ok) throw new Error(result.error);
    iosUploadState.builds = result.builds || [];
    for (const build of iosUploadState.builds) {
      const option = document.createElement('option');
      option.value = String(build.run_id);
      option.textContent = `#${build.run_number} · ${build.title || build.name} · ${build.branch} · ${fmtRelativeTime(build.created_at)}`;
      select.appendChild(option);
    }
    status.textContent = iosUploadState.builds.length
      ? `找到 ${iosUploadState.builds.length} 个可选构建，版本号以所选 IPA 为准。`
      : '没有找到可用 IPA。请先触发一次包含 iOS 的构建；已过期或已删除的产物不会显示。';
  } catch (error) {
    status.textContent = `加载构建失败：${error.message || error}`;
  } finally {
    iosUploadState.loading = false;
    refreshIosUploadControls();
  }
}

async function loadIosUploadHistory() {
  if (iosUploadState.historyLoading) return;
  iosUploadState.historyLoading = true;
  const button = document.getElementById('ios-upload-history-refresh');
  const container = document.getElementById('ios-upload-history');
  button.disabled = true;
  container.textContent = '正在读取上传状态…';
  try {
    const result = await pywebview.api.list_ios_connect_uploads();
    if (!result.ok) throw new Error(result.error);
    const uploads = result.uploads || [];
    if (!uploads.length) {
      container.textContent = '暂无独立上传记录。新提交的任务可能需要稍等片刻再刷新。';
      return;
    }
    container.innerHTML = uploads.map(upload => {
      let status = '排队中';
      let color = 'text-slate-600';
      if (upload.status === 'in_progress') status = '正在签名或上传';
      if (upload.status === 'completed') {
        status = ({ success: '已上传，等待苹果处理', failure: '上传失败', cancelled: '已取消',
          timed_out: '上传超时', skipped: '已跳过' })[upload.conclusion] || '未完成上传';
        color = upload.conclusion === 'success' ? 'text-emerald-600' : 'text-red-600';
      }
      const sourceId = String(upload.title).match(/^Upload iOS IPA from run ([0-9]+)$/)?.[1];
      const source = iosUploadState.builds.find(build => String(build.run_id) === sourceId);
      const title = source ? `构建 #${source.run_number} · ${source.title || source.name}` : upload.title;
      return `<div class="py-2 border-b border-slate-100"><div>${escapeHtml(title)}</div>
        <div class="text-xs mt-1"><span class="${color}">${escapeHtml(status)}</span>
        · ${escapeHtml(fmtRelativeTime(upload.created_at))}</div></div>`;
    }).join('');
  } catch (error) {
    container.textContent = `读取上传状态失败：${error.message || error}`;
  } finally {
    iosUploadState.historyLoading = false;
    button.disabled = false;
  }
}

document.getElementById('ios-upload-builds-refresh')?.addEventListener('click', loadIosUploadBuilds);
document.getElementById('ios-upload-history-refresh')?.addEventListener('click', loadIosUploadHistory);
document.getElementById('ios-upload-build')?.addEventListener('change', () => {
  document.getElementById('ios-upload-result').textContent = '';
  refreshIosUploadControls();
});
document.getElementById('ios-upload-submit')?.addEventListener('click', async () => {
  if (iosUploadState.submitting || iosUploadState.loading) return;
  const selected = iosUploadState.builds.find(build => String(build.run_id) === document.getElementById('ios-upload-build').value);
  if (!selected || selected.run_id === iosUploadState.submittedRunId) return;
  iosUploadState.submitting = true;
  refreshIosUploadControls();
  const resultEl = document.getElementById('ios-upload-result');
  resultEl.textContent = '正在提交上传任务…';
  resultEl.className = 'text-sm text-slate-600';
  try {
    const result = await pywebview.api.upload_existing_ios_ipa(selected.run_id);
    if (!result.ok) throw new Error(result.error);
    iosUploadState.submittedRunId = selected.run_id;
    resultEl.textContent = result.message;
    resultEl.className = 'text-sm text-emerald-600';
    await loadIosUploadHistory();
  } catch (error) {
    resultEl.textContent = `提交未成功确认：${error.message || error}。请先刷新上传状态，确认是否已启动再重试。`;
    resultEl.className = 'text-sm text-red-600';
  } finally {
    iosUploadState.submitting = false;
    refreshIosUploadControls();
  }
});

// Mode switcher
document.querySelectorAll('.mode-btn').forEach(btn => {
  btn.addEventListener('click', () => {
    const mode = btn.dataset.mode;
    publishState.mode = mode;
    document.getElementById('ios-connect-option')?.classList.toggle('hidden', !['trigger', 'tag'].includes(mode));
    document.querySelectorAll('.mode-btn').forEach(b => b.classList.toggle('active', b === btn));
    document.querySelectorAll('.mode-panel').forEach(p => {
      p.classList.toggle('hidden', p.dataset.modePanel !== mode);
    });
    if (mode === 'select' && !publishState.source) {
      // Default to release when first entering mode=select
      document.querySelector('.source-btn[data-source="release"]').click();
    }
    if (mode === 'ios-upload') {
      loadIosUploadBuilds();
      loadIosUploadHistory();
    }
  });
});

document.querySelectorAll('.plan-plugin-mode-btn').forEach(btn => {
  btn.addEventListener('click', () => setReleasePlanPluginMode(btn.dataset.planPluginMode));
});
document.getElementById('plan-lens-tag-refresh')?.addEventListener('click', loadLatestLensTagForPlan);
document.getElementById('plan-plugin-artifact-refresh')?.addEventListener('click', () => loadPluginArtifactBuilds(true));
['plan-include-lens', 'plan-include-plugin', 'plan-include-sdk', 'plan-lens-tag', 'plan-plugin-tag', 'plan-plugin-artifact', 'plan-sdk-base'].forEach(id => {
  document.getElementById(id)?.addEventListener('input', () => {
    clearReleasePlanOutcomeIfIdle();
    refreshReleasePlanChecklist();
  });
});
setReleasePlanPluginMode('release');

// ---- Mode 1: Trigger action build ----

function iosUploadToConnectSelected() {
  return document.getElementById('ios-upload-to-connect')?.checked === true;
}

document.getElementById('trigger-action-btn')?.addEventListener('click', async () => {
  const resultEl = document.getElementById('trigger-action-result');
  const label = document.getElementById('trigger-build-label').value.trim();
  resultEl.textContent = '触发中...';
  resultEl.className = 'text-sm text-slate-600';
  try {
    const r = await pywebview.api.trigger_action_build(label, iosUploadToConnectSelected());
    if (r.ok) {
      resultEl.textContent = `✓ ${r.message || '已触发'} · ${r.label ? 'label=' + r.label : ''}`;
      resultEl.className = 'text-sm text-emerald-600';
    } else {
      resultEl.textContent = `✗ 失败: ${r.error}`;
      resultEl.className = 'text-sm text-red-600';
    }
  } catch (e) {
    resultEl.textContent = `✗ 调用失败: ${e}`;
    resultEl.className = 'text-sm text-red-600';
  }
});

// Prefill publish view fields on every entry (called from showView).
//   Mode ① build_label ← current HEAD commit subject
//   Mode ② 3 digits  ← latest gyroflow tag patch+1 (or Cargo.toml version)
// Idempotent: build_label only fills when input is empty so user edits
// survive view switches; tag digits always refresh to latest suggestion.
async function prefillPublishView() {
  // Surface diagnosis on screen + console so silent failures are visible.
  // Old code swallowed every error which hid pywebview-not-ready / API
  // shape mismatches from users.
  const reportDebug = (msg) => {
    console.error('[prefillPublishView]', msg);
    const el = document.getElementById('trigger-action-result');
    if (el) {
      el.textContent = `[debug] ${msg}`;
      el.className = 'text-xs text-amber-600';
    }
  };
  try {
    if (typeof pywebview === 'undefined' || !pywebview.api) {
      reportDebug('pywebview.api not ready when prefill ran');
    } else {
      const r = await pywebview.api.get_head_commit_subject();
      if (!r) {
        reportDebug('get_head_commit_subject returned null/undefined');
      } else if (!r.ok) {
        reportDebug(`get_head_commit_subject err: ${r.error || '(no err msg)'}`);
      } else if (!r.subject) {
        reportDebug(`get_head_commit_subject empty subject (branch=${r.branch || '?'})`);
      } else {
        const input = document.getElementById('trigger-build-label');
        if (input && !input.value) input.value = r.subject;
      }
    }
  } catch (e) {
    reportDebug(`get_head_commit_subject threw: ${(e && e.message) || e}`);
  }
  try {
    const r = await pywebview.api.get_gyroflow_latest_tag_suggestion();
    if (r.ok) {
      document.getElementById('tag-major').value = String(r.major);
      document.getElementById('tag-minor').value = String(r.minor);
      document.getElementById('tag-patch').value = String(r.patch);
      updateTagPreview();
    } else {
      console.error('[prefillPublishView] tag suggestion err:', r.error);
    }
  } catch (e) {
    console.error('[prefillPublishView] tag suggestion threw:', e);
  }
}

// ---- Mode 2: Push tag ----

function updateTagPreview() {
  const maj = document.getElementById('tag-major').value || '0';
  const min = document.getElementById('tag-minor').value || '0';
  const pat = document.getElementById('tag-patch').value || '0';
  document.getElementById('tag-preview').textContent = `v${maj}.${min}.${pat}`;
}
['tag-major', 'tag-minor', 'tag-patch'].forEach(id => {
  document.getElementById(id)?.addEventListener('input', updateTagPreview);
});

document.getElementById('push-tag-btn')?.addEventListener('click', async () => {
  const maj = parseInt(document.getElementById('tag-major').value, 10);
  const min = parseInt(document.getElementById('tag-minor').value, 10);
  const pat = parseInt(document.getElementById('tag-patch').value, 10);
  const resultEl = document.getElementById('push-tag-result');
  if ([maj, min, pat].some(v => isNaN(v) || v < 0 || v > 999)) {
    resultEl.textContent = '✗ 版本号必须是 0-999 的数字';
    resultEl.className = 'text-sm text-red-600';
    return;
  }
  const uploadToConnect = iosUploadToConnectSelected();
  const iosAction = uploadToConnect ? 'iOS 编译后上传到 App Store Connect' : 'iOS 仅编译';
  if (!confirm(`确定创建并推送 tag v${maj}.${min}.${pat} 吗?\n${iosAction}`)) return;
  resultEl.textContent = '推送中...';
  resultEl.className = 'text-sm text-slate-600';
  try {
    const r = await pywebview.api.create_and_push_tag(maj, min, pat, uploadToConnect);
    if (r.ok) {
      resultEl.textContent = `✓ tag ${r.tag} 已创建 · ${iosAction}`;
      resultEl.className = 'text-sm text-emerald-600';
    } else {
      resultEl.textContent = `✗ 失败: ${r.error}`;
      resultEl.className = 'text-sm text-red-600';
    }
  } catch (e) {
    resultEl.textContent = `✗ 调用失败: ${e}`;
    resultEl.className = 'text-sm text-red-600';
  }
});

// ---- Mode 3: Select source + publish ----

const ACTION_HINTS = {
  manual_only: '上传所选 App/资源后加入手动版本列表,不会改变 auto_version',
  publish_and_push: '上传所选 App/资源后设为当前自动推送版本',
  switch_auto: '上传/校验所选 App/资源后把自动推送切换为此版本',
  hide_version: '从 policy.versions[] 白名单移除此版本,并按资源勾选项同步处理',
};

// Actions that keep the "recommended" flag meaningful (manual_only / publish_and_push / switch_auto).
// rollback / hide don't take a fresh recommended state, so hide the checkbox row there.
const RECOMMENDED_VISIBLE_ACTIONS = new Set(['manual_only', 'publish_and_push', 'switch_auto']);

function syncRecommendedVisibility(actionValue) {
  const row = document.getElementById('pub-recommended')?.closest('.mb-4');
  if (!row) return;
  row.classList.toggle('hidden', !RECOMMENDED_VISIBLE_ACTIONS.has(actionValue));
}

document.getElementById('pub-action')?.addEventListener('change', (e) => {
  document.getElementById('pub-action-hint').textContent = ACTION_HINTS[e.target.value] || '';
  syncRecommendedVisibility(e.target.value);
  clearReleasePlanOutcomeIfIdle();
  refreshReleasePlanChecklist();
});
// Trigger initial hint + recommended visibility
if (document.getElementById('pub-action')) {
  document.getElementById('pub-action-hint').textContent = ACTION_HINTS.manual_only;
  syncRecommendedVisibility('manual_only');
}

// Source type toggle (release | artifact)
document.querySelectorAll('.source-btn').forEach(btn => {
  btn.addEventListener('click', async () => {
    const source = btn.dataset.source;
    publishState.source = source;
    document.querySelectorAll('.source-btn').forEach(b => b.classList.toggle('active', b === btn));
    await loadSourceList(source);
  });
});

document.getElementById('reload-sources-btn')?.addEventListener('click', () => {
  if (publishState.source) loadSourceList(publishState.source);
});

async function loadSourceList(source) {
  const container = document.getElementById('source-list');
  publishState.selected = null;
  document.getElementById('execute-publish-btn').disabled = true;
  container.innerHTML = '<div class="p-3 text-xs text-slate-500">加载中...</div>';
  try {
    const [r] = await Promise.all([source === 'release'
      ? pywebview.api.list_releases()
      : source === 'artifact'
      ? pywebview.api.list_action_builds()
      : pywebview.api.list_policy_orphan_versions(), loadChangelogReuseMap()]);
    if (!r.ok) {
      container.innerHTML = `<div class="p-3 text-xs text-red-600">加载失败: ${escapeHtml(r.error)}</div>`;
      return;
    }
    const items = source === 'release' ? r.releases
                : source === 'artifact' ? r.builds
                : r.orphans;
    if (!items || !items.length) {
      const what = source === 'release' ? 'release'
                 : source === 'artifact' ? '最近 Action 构建'
                 : 'policy 残留';
      container.innerHTML = `<div class="p-3 text-xs text-slate-500">没有${what}</div>`;
      return;
    }
    container.innerHTML = items.map(item => {
      if (source === 'release') {
        const flag = item.draft ? '<span class="ml-2 text-amber-600">[draft]</span>'
                   : item.prerelease ? '<span class="ml-2 text-purple-600">[pre]</span>' : '';
        return `<div class="source-item" data-tag="${escapeHtml(item.tag)}" data-kind="release">
          <div class="font-mono">${escapeHtml(item.tag)}${flag}</div>
          <div class="text-xs text-slate-500">${escapeHtml(fmtRelativeTime(item.published_at))}</div>
        </div>`;
      } else if (source === 'artifact') {
        const ok = item.status === 'completed' && item.conclusion === 'success';
        const badge = ok ? 'text-emerald-600' : 'text-amber-600';
        const statusText = `${item.status}${item.conclusion ? ' · ' + item.conclusion : ''}`;
        return `<div class="source-item" data-run-id="${escapeHtml(item.run_id)}" data-run-number="${escapeHtml(item.run_number)}" data-kind="artifact">
          <div class="font-mono">run #${escapeHtml(item.run_number)}</div>
          <div class="text-xs text-slate-500">${escapeHtml(item.title || item.branch)} · <span class="${badge}">${escapeHtml(statusText)}</span></div>
        </div>`;
      } else {
        // orphan — policy.versions[] entry whose tag no longer exists on GitHub
        const autoBadge = item.is_auto_version
          ? '<span class="ml-2 text-red-600 text-xs">[当前 auto_version·禁用]</span>'
          : '';
        const tagLabel = item.tag || '(无 tag)';
        const channels = (item.channels || []).join(',') || '(空)';
        const disabled = item.is_auto_version ? 'opacity-50 pointer-events-none' : '';
        return `<div class="source-item ${disabled}" data-version="${escapeHtml(item.version)}" data-tag="${escapeHtml(item.tag || '')}" data-changelog="${escapeHtml(item.changelog || '')}" data-kind="orphan">
          <div class="font-mono">${escapeHtml(item.version)} <span class="text-slate-400">·</span> ${escapeHtml(tagLabel)}${autoBadge}</div>
          <div class="text-xs text-slate-500">channels: ${escapeHtml(channels)}</div>
        </div>`;
      }
    }).join('');
    // Click handler
    container.querySelectorAll('.source-item').forEach(it => {
      it.addEventListener('click', () => selectSourceItem(it, items));
    });
  } catch (e) {
    container.innerHTML = `<div class="p-3 text-xs text-red-600">调用失败: ${escapeHtml(e)}</div>`;
  }
}

// Final version is `${maj}.${min}.${pat}${suffix}` — matches what gets
// written to `policy.versions[].version` at publish time, so it's the
// correct key to look up against the cached changelog map.
function computeFinalVersion() {
  const maj = document.getElementById('pub-major')?.value || '0';
  const min = document.getElementById('pub-minor')?.value || '0';
  const pat = document.getElementById('pub-patch')?.value || '0';
  const suffix = document.getElementById('pub-suffix')?.textContent || '';
  return `${maj}.${min}.${pat}${suffix}`;
}

// Returns `{ changelog, changelogs }` for the given final version if it
// exists in the cached map; null otherwise. Called by selectSourceItem
// and by the "重新查找" button on the reuse indicator bar.
function resolveChangelogReuse(finalVersion) {
  if (!publishState.changelogReuseMap || !finalVersion) return null;
  const hit = publishState.changelogReuseMap[finalVersion];
  if (!hit || typeof hit !== 'object') return null;
  return {
    changelog: typeof hit.changelog === 'string' ? hit.changelog : '',
    changelogs: (hit.changelogs && typeof hit.changelogs === 'object') ? hit.changelogs : {},
  };
}

// Apply a reuse hit by handing a synthetic entry with `changelogs` /
// `changelog` fields to resetChangelogTabsFromEntry — that function
// already knows how to fill 9 tabs from the map or fall back to legacy
// `changelog`-only when the map is empty.
function applyChangelogReuseHit(hit) {
  resetChangelogTabsFromEntry({
    changelogs: hit.changelogs,
    changelog: hit.changelog,
  });
}

// Reconcile the indicator bar with `publishState.reuseSnapshotVersion`
// and the current final version. Three states:
//   1. No active reuse — bar hidden, "重新查找" button hidden.
//   2. Active reuse, final version still equals snapshot — bar visible,
//      "重新查找" hidden.
//   3. Active reuse but the version inputs drifted from snapshot —
//      bar still references the original snapshot, "重新查找" appears.
function updateChangelogReuseBar() {
  const bar = document.getElementById('pub-changelog-reuse-bar');
  if (!bar) return;
  const snapshot = publishState.reuseSnapshotVersion || '';
  if (!snapshot) {
    bar.classList.add('hidden');
    return;
  }
  bar.classList.remove('hidden');
  const verEl = document.getElementById('pub-changelog-reuse-version');
  if (verEl) verEl.textContent = snapshot;
  const relookupBtn = document.getElementById('pub-changelog-reuse-relookup-btn');
  if (relookupBtn) {
    const drifted = computeFinalVersion() !== snapshot;
    relookupBtn.classList.toggle('hidden', !drifted);
  }
}

function clearChangelogReuseWarning() {
  const el = document.getElementById('pub-changelog-reuse-warning');
  if (!el) return;
  el.textContent = '';
  el.classList.add('hidden');
}

function setChangelogReuseWarning(text) {
  const el = document.getElementById('pub-changelog-reuse-warning');
  if (!el) return;
  el.textContent = text;
  el.classList.remove('hidden');
}

// Strip any policy-supplied changelog fields off the current selection so
// resetChangelogTabsFromEntry walks the commit-name fallback (release body
// first line / artifact title). Orphan entries don't have body/title, so
// the tabs end up cleared — consistent with "no source-provided fallback
// available" for orphans.
function applyCommitNameFallback() {
  const sel = publishState.selected;
  if (!sel) {
    resetChangelogTabsFromEntry(null);
    return;
  }
  const fallbackEntry = { ...sel };
  delete fallbackEntry.changelog;
  delete fallbackEntry.changelogs;
  resetChangelogTabsFromEntry(fallbackEntry);
}

// "改回 commit 名" — drop the reuse hit and walk the commit-name fallback.
function revertChangelogReuse() {
  applyCommitNameFallback();
  publishState.reuseSnapshotVersion = '';
  clearChangelogReuseWarning();
  updateChangelogReuseBar();
}

// "按新版本号重新查找" — re-run the lookup against the current final
// version. Hit → swap tabs + update snapshot. Miss → revert to commit
// name + emit a non-blocking warning identifying the missing version.
function relookupChangelogReuse() {
  const finalVersion = computeFinalVersion();
  const hit = resolveChangelogReuse(finalVersion);
  if (hit) {
    applyChangelogReuseHit(hit);
    publishState.reuseSnapshotVersion = finalVersion;
    clearChangelogReuseWarning();
  } else {
    applyCommitNameFallback();
    publishState.reuseSnapshotVersion = '';
    setChangelogReuseWarning(`未在 policy.versions[] 找到 ${finalVersion}`);
  }
  updateChangelogReuseBar();
}

document.addEventListener('DOMContentLoaded', () => {
  document.getElementById('pub-changelog-reuse-revert-btn')
    ?.addEventListener('click', revertChangelogReuse);
  document.getElementById('pub-changelog-reuse-relookup-btn')
    ?.addEventListener('click', relookupChangelogReuse);
});

async function selectSourceItem(el, items) {
  document.querySelectorAll('.source-item').forEach(i => i.classList.remove('active'));
  el.classList.add('active');
  clearChangelogReuseWarning();
  const kind = el.dataset.kind;
  let entry;
  if (kind === 'release') {
    entry = items.find(x => x.tag === el.dataset.tag);
    publishState.selected = { kind: 'release', ...entry };
    // Auto-fill 3-number version from tag (strip 'v' + split by '.')
    const v = (entry.tag || '').replace(/^v/, '').split(/[-.]/);
    document.getElementById('pub-major').value = v[0] || '0';
    document.getElementById('pub-minor').value = v[1] || '0';
    document.getElementById('pub-patch').value = v[2] || '0';
    document.getElementById('pub-suffix').textContent = '';
    // Prefer reusing the previously-published changelog for this exact
    // final version (saves re-typing + LLM re-translate when the publisher
    // is doing a plugin-only re-release). Falls back to the commit-name
    // pre-fill (release body first line) when no match exists.
    const finalVersion = computeFinalVersion();
    const reuseHit = resolveChangelogReuse(finalVersion);
    if (reuseHit) {
      applyChangelogReuseHit(reuseHit);
      publishState.reuseSnapshotVersion = finalVersion;
    } else {
      resetChangelogTabsFromEntry(entry);
      publishState.reuseSnapshotVersion = '';
    }
  } else if (kind === 'artifact') {
    entry = items.find(x => String(x.run_id) === el.dataset.runId);
    const selected = { kind: 'artifact', ...entry };
    publishState.selected = selected;
    const suffix = `-ni.${entry.run_number}`;
    const publishedVersions = Object.keys(publishState.changelogReuseMap || {})
      .filter(version => /^\d+\.\d+\.\d+-ni\.\d+$/.test(version) && version.endsWith(suffix));
    let baseVersion;
    if (publishedVersions.length === 1) {
      baseVersion = publishedVersions[0].split('-')[0];
    } else {
      document.getElementById('execute-publish-btn').disabled = true;
      document.getElementById('execute-publish-result').textContent = '正在读取所选构建的版本号...';
      ['pub-major', 'pub-minor', 'pub-patch'].forEach(id => {
        document.getElementById(id).value = '';
      });
      document.getElementById('pub-suffix').textContent = suffix;
      document.getElementById('pub-final').textContent = '读取中...';
      clearChangelogTabs();
      publishState.reuseSnapshotVersion = '';
      updateChangelogReuseBar();
      try {
        const r = await pywebview.api.get_action_build_base_version(entry.head_sha);
        if (publishState.selected !== selected) return;
        if (!r.ok) throw new Error(r.error);
        baseVersion = r.version;
      } catch (e) {
        if (publishState.selected !== selected) return;
        publishState.selected = null;
        document.getElementById('pub-final').textContent = '读取失败';
        document.getElementById('execute-publish-result').textContent = `版本号读取失败，请重新选择构建重试：${e.message || e}`;
        refreshReleasePlanChecklist();
        return;
      }
    }
    const v = baseVersion.split('.');
    document.getElementById('pub-major').value = v[0];
    document.getElementById('pub-minor').value = v[1];
    document.getElementById('pub-patch').value = v[2];
    document.getElementById('pub-suffix').textContent = suffix;
    // Same reuse / fallback logic as the release branch — artifact final
    // versions follow the `<base>-ni.<run_number>` shape, so the lookup
    // key is still computeFinalVersion() with the suffix now applied.
    const finalVersion = computeFinalVersion();
    const reuseHit = resolveChangelogReuse(finalVersion);
    if (reuseHit) {
      applyChangelogReuseHit(reuseHit);
      publishState.reuseSnapshotVersion = finalVersion;
    } else {
      resetChangelogTabsFromEntry(entry);
      publishState.reuseSnapshotVersion = '';
    }
  } else if (kind === 'orphan') {
    entry = items.find(x => x.version === el.dataset.version);
    publishState.selected = { kind: 'orphan', ...entry };
    // Auto-fill version digits from entry.version (e.g. "1.6.3-ni.5")
    const v = String(entry.version || '').split(/[-.]/);
    document.getElementById('pub-major').value = v[0] || '0';
    document.getElementById('pub-minor').value = v[1] || '0';
    document.getElementById('pub-patch').value = v[2] || '0';
    document.getElementById('pub-suffix').textContent = '';
    // Orphan entries may carry a full `changelogs` map from a previous
    // multi-language publish; resetChangelogTabsFromEntry handles both
    // the map case and the legacy single-string fallback.
    resetChangelogTabsFromEntry(entry);
    // Treat orphan as a reuse hit so the indicator bar reveals what
    // the changelog was loaded from (consistent UX with release /
    // artifact reuse).
    publishState.reuseSnapshotVersion = entry.version || '';
    // Force action=hide_version (the only sensible op for an orphan entry)
    const actionSel = document.getElementById('pub-action');
    actionSel.value = 'hide_version';
    actionSel.dispatchEvent(new Event('change'));
  }
  if (kind !== 'orphan' && !publishState.changelogReuseMap) {
    setChangelogReuseWarning('历史更新说明加载失败，请刷新版本列表后重试。');
  }
  updateFinalVersion();
  updateChangelogReuseBar();
  document.getElementById('execute-publish-btn').disabled = false;
  document.getElementById('execute-publish-result').textContent = '';
  releasePlanState.lastResult = '';
  releasePlanState.lastAction = '';
  refreshReleasePlanChecklist();
}

function updateFinalVersion() {
  const maj = document.getElementById('pub-major').value || '0';
  const min = document.getElementById('pub-minor').value || '0';
  const pat = document.getElementById('pub-patch').value || '0';
  const suffix = document.getElementById('pub-suffix').textContent || '';
  document.getElementById('pub-final').textContent = `${maj}.${min}.${pat}${suffix}`;
  // Reuse bar surfaces a "重新查找" control as soon as the final version
  // drifts off the snapshot — update on every input edit so drift becomes
  // visible without waiting for a re-selection.
  updateChangelogReuseBar();
  clearReleasePlanOutcomeIfIdle();
  refreshReleasePlanChecklist();
}
['pub-major', 'pub-minor', 'pub-patch'].forEach(id => {
  document.getElementById(id)?.addEventListener('input', updateFinalVersion);
});

// ---- Pan123 sync progress polling ----

const pan123State = {
  token: null,
  pollHandle: null,
  startedAt: 0,
  logBuf: [],          // last N lines, capped
  stagedUntilPan123: false,
  releasePlan: false,
};

const PHASE_LABEL = {
  resolve: '解析',
  download: '下载',
  upload: '上传',
  finalize: '完成',
};

function pan123Show() {
  document.getElementById('pan123-progress-panel').classList.remove('hidden');
}

function pan123AppendLog(line) {
  pan123State.logBuf.push(line);
  if (pan123State.logBuf.length > 400) pan123State.logBuf = pan123State.logBuf.slice(-400);
  const el = document.getElementById('pan123-log');
  if (!el) return;
  el.textContent = pan123State.logBuf.join('\n');
  el.scrollTop = el.scrollHeight;
}

function pan123RenderProgress(evt) {
  const phase = String(evt.phase || '').trim();
  const phaseTxt = PHASE_LABEL[phase] || phase || '—';
  const label = String(evt.label || '').trim();
  const message = String(evt.message || '').trim();
  const cur = Number(evt.current);
  const tot = Number(evt.total);
  const mode = String(evt.mode || '').trim();

  document.getElementById('pan123-phase-line').textContent =
    `[${phaseTxt}] ${label ? label + ' · ' : ''}${message || '...'}`;

  const bar = document.getElementById('pan123-progress-bar');
  const meta = document.getElementById('pan123-progress-meta');
  if (mode === 'indeterminate' || !Number.isFinite(tot) || tot <= 0) {
    // Indeterminate stripe — we just keep current width
    meta.textContent = '进行中...';
  } else {
    const pct = Math.min(100, Math.max(0, Math.round((cur / tot) * 100)));
    bar.style.width = `${pct}%`;
    meta.textContent = `${cur}/${tot} (${pct}%)`;
  }
}

function pan123StopPolling() {
  if (pan123State.pollHandle) {
    clearInterval(pan123State.pollHandle);
    pan123State.pollHandle = null;
  }
  pan123State.token = null;
}

function pan123Reset() {
  pan123StopPolling();
  pan123State.logBuf = [];
  pan123State.startedAt = 0;
  document.getElementById('pan123-progress-panel').classList.add('hidden');
  document.getElementById('pan123-progress-bar').style.width = '0%';
  document.getElementById('pan123-phase-line').textContent = '等待启动...';
  document.getElementById('pan123-progress-meta').textContent = '';
  document.getElementById('pan123-elapsed').textContent = '';
  document.getElementById('pan123-log').textContent = '';
}

async function pan123StartPolling(token, opts = {}) {
  pan123Reset();
  pan123Show();
  // Two-phase commit hint: tell the operator manifest is staged and will
  // only be published after this upload completes successfully.
  if (opts.stagedUntilPan123) {
    const phaseEl = document.getElementById('pan123-phase-line');
    phaseEl.innerHTML =
      '<span class="text-amber-700">> manifest 等 pan123 完成才推送 (race-free 二阶段)</span>';
    pan123AppendLog('[stage] manifest is staged; will be pushed on pan123 success');
  }
  pan123State.stagedUntilPan123 = !!opts.stagedUntilPan123;
  pan123State.releasePlan = !!opts.releasePlan;
  pan123State.token = token;
  pan123State.startedAt = Date.now();
  pan123State.pollHandle = setInterval(async () => {
    if (!pan123State.token) { pan123StopPolling(); return; }
    let r;
    try {
      r = await pywebview.api.poll_publish_progress(pan123State.token);
    } catch (e) {
      pan123AppendLog(`[poll error] ${e}`);
      if (pan123State.releasePlan) {
        releasePlanState.running = false;
        releasePlanState.lastResult = 'error';
        setReleasePlanControlsLocked(false);
        refreshReleasePlanChecklist();
      }
      return;
    }
    if (!r || !r.ok) {
      pan123AppendLog(`[poll error] ${r?.error || 'unknown'}`);
      pan123StopPolling();
      if (pan123State.releasePlan) {
        releasePlanState.running = false;
        releasePlanState.lastResult = 'error';
        setReleasePlanControlsLocked(false);
        refreshReleasePlanChecklist();
      }
      return;
    }
    // Render events
    for (const evt of (r.events || [])) {
      const ts = new Date((evt.ts || Date.now() / 1000) * 1000).toLocaleTimeString();
      if (evt.type === 'progress') {
        pan123RenderProgress(evt);
        if (evt.phase || evt.message) {
          pan123AppendLog(`[${ts}] [${PHASE_LABEL[evt.phase] || evt.phase || '?'}] ${evt.label || ''} ${evt.message || ''}`.trim());
        }
      } else if (evt.type === 'log') {
        pan123AppendLog(`[${ts}] ${evt.message || ''}`);
      } else if (evt.type === 'status') {
        document.getElementById('pan123-phase-line').textContent = evt.message || '';
        pan123AppendLog(`[${ts}] STATUS: ${evt.message || ''}`);
      } else if (evt.type === 'success') {
        pan123AppendLog(`[${ts}] ✓ 同步完成`);
      } else if (evt.type === 'error') {
        pan123AppendLog(`[${ts}] ✗ 错误: ${evt.message || ''}`);
        if (evt.detail) pan123AppendLog(evt.detail);
      } else if (evt.type === 'finished') {
        pan123AppendLog(`[${ts}] ── finished ──`);
      }
    }
    // Update elapsed
    const sec = Math.floor((Date.now() - pan123State.startedAt) / 1000);
    document.getElementById('pan123-elapsed').textContent = `${sec}s`;

    if (r.finished) {
      pan123StopPolling();
      let finalLine;
      let resultLine;  // for the inline result span next to the button
      let alertMsg = null;
      if (r.task_ok) {
        await loadChangelogReuseMap();
        // Two-phase commit done — manifest push runs inside the runner
        // BEFORE finished=true, so summary.manifest_finalize_note is
        // set by the time we see this poll.
        const hookNote = (r.summary && r.summary.manifest_finalize_note) || '';
        const hookFailed = hookNote.toLowerCase().includes('failed');
        if (pan123State.stagedUntilPan123) {
          if (hookFailed) {
            finalLine = `✓ 同步完成 (${sec}s) · ⚠ manifest 已 upsert 但 deploy hook 失败: ${hookNote}`;
            resultLine = `✓ 123 上传完成 · ⚠ deploy hook 失败,manifest 已 upsert 但 CDN 可能未刷新`;
            alertMsg = `123 上传完成,但 deploy hook 失败:\n${hookNote}\n\n` +
                       `Vercel env 已更新,但客户端拉的 CDN manifest 可能仍是旧版,你可能要手动重新触发 deploy hook。`;
          } else {
            finalLine = `✓ 同步完成 (${sec}s) · manifest 已推送 · ${hookNote || 'cn 客户端将看到新版'}`;
            resultLine = `✓ 全部流程成功 · 123 已就绪 · manifest 已推送 (${sec}s)`;
            alertMsg = `✓ 发布完成!\n\n` +
                       `• 123 网盘已上传 (${sec}s)\n` +
                       `• manifest 已推送 · ${hookNote}\n` +
                       `• cn 客户端将立即看到新版`;
          }
        } else {
          finalLine = `✓ 同步完成 (${sec}s)`;
          resultLine = `✓ 123 同步完成 (${sec}s)`;
          alertMsg = `✓ 123 网盘同步完成 (${sec}s)`;
        }
      } else {
        finalLine = `✗ 失败: ${r.error || '未知错误'}`;
        if (pan123State.stagedUntilPan123) {
          finalLine += ' · ⚠ manifest 未推送 (策略保留旧版本)';
          resultLine = `✗ 123 同步失败 · manifest 未推送 (策略保留旧版本)`;
        } else {
          resultLine = `✗ 123 同步失败: ${r.error || '未知错误'}`;
        }
      }
      document.getElementById('pan123-phase-line').textContent = finalLine;
      if (pan123State.releasePlan) {
        releasePlanState.running = false;
        releasePlanState.lastResult = r.task_ok ? 'success' : 'error';
        setReleasePlanControlsLocked(false);
        refreshReleasePlanChecklist();
      }
      // Clear the "进行中..." mid-progress text once we're done.
      document.getElementById('pan123-progress-meta').textContent = '';
      if (r.task_ok) {
        document.getElementById('pan123-progress-bar').style.width = '100%';
      }
      // Update the inline result span next to the publish plan button.
      const resultEl = document.getElementById('execute-publish-result');
      if (resultEl) {
        resultEl.textContent = resultLine;
        resultEl.className = r.task_ok ? 'text-sm text-emerald-600' : 'text-sm text-red-600';
      }
      // Auto-refresh inventory after a successful sync — the new files
      // should now show up in the version list.
      if (r.task_ok) {
        setTimeout(() => loadPan123Inventory(), 500);
      }
      // Modal alert so the operator doesn't have to watch the panel —
      // many publishes take 5-30 minutes and they may switch tabs.
      if (alertMsg) {
        // Defer to next tick so the UI repaint of the success state
        // happens before the blocking alert dialog.
        setTimeout(() => alert(alertMsg), 50);
      }
    }
  }, 500);
}

document.getElementById('pan123-cancel-btn')?.addEventListener('click', async () => {
  if (!pan123State.token) return;
  if (!confirm('确定取消当前 123 同步任务?已上传的分片不会回滚。')) return;
  try {
    await pywebview.api.cancel_publish(pan123State.token);
    pan123AppendLog('[cancel] cancel signal sent');
  } catch (e) {
    pan123AppendLog(`[cancel error] ${e}`);
  }
});

// ---- Pan123 inventory scan ----

async function loadPan123Inventory() {
  const el = document.getElementById('pan123-inventory');
  el.classList.remove('italic');
  el.innerHTML = '<div class="text-slate-500">扫描中...</div>';
  try {
    const r = await pywebview.api.get_pan123_inventory();
    if (!r.ok) {
      el.innerHTML = `<div class="text-red-600">扫描失败: ${r.error}</div>`;
      return;
    }
    const items = r.items || [];
    if (!items.length) {
      el.innerHTML = '<div class="text-slate-500 italic">policy.versions[] 是空的</div>';
      return;
    }
    el.innerHTML = items.map(it => {
      const auto = it.is_auto_version
        ? '<span class="ml-2 px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">auto</span>'
        : '';
      let statusBadge, extraNote = '';
      if (it.no_tag) {
        statusBadge = '<span class="px-1.5 py-0.5 bg-slate-200 text-slate-700 rounded text-[10px]">无 tag · artifact 模式</span>';
        extraNote = '<div class="mt-1 text-amber-700">需手动跑 publish_pan123_release.py --app-source-mode=artifact 上传</div>';
      } else if (!it.exists) {
        statusBadge = '<span class="px-1.5 py-0.5 bg-red-100 text-red-700 rounded text-[10px]">目录不存在</span>';
      } else if (it.complete) {
        statusBadge = '<span class="px-1.5 py-0.5 bg-emerald-100 text-emerald-700 rounded text-[10px]">完整</span>';
      } else {
        statusBadge = `<span class="px-1.5 py-0.5 bg-amber-100 text-amber-700 rounded text-[10px]">缺 ${it.files_missing.length}/${it.files_present.length + it.files_missing.length}</span>`;
      }
      const missingList = (!it.no_tag && it.files_missing.length)
        ? `<div class="mt-1 text-amber-700">缺: ${it.files_missing.join(', ')}</div>`
        : '';
      const packageLine = renderPackageMetadata(it.packages);
      const tagDisplay = it.tag || '<span class="text-slate-400">(无 tag)</span>';
      return `<div class="px-3 py-2 mb-1 bg-white border border-slate-200 rounded">
        <div class="flex items-center justify-between">
          <span class="font-mono text-sm">${it.version} <span class="text-slate-400">·</span> ${tagDisplay}${auto}</span>
          ${statusBadge}
        </div>
        ${missingList}${extraNote}${packageLine}
      </div>`;
    }).join('');
  } catch (e) {
    el.innerHTML = `<div class="text-red-600">调用失败: ${e}</div>`;
  }
}

document.getElementById('pan123-inventory-refresh-btn')?.addEventListener('click', loadPan123Inventory);

// Execute publish action
document.getElementById('execute-publish-btn')?.addEventListener('click', async () => {
  if (!publishState.selected) return;
  const maj = document.getElementById('pub-major').value;
  const min = document.getElementById('pub-minor').value;
  const pat = document.getElementById('pub-patch').value;
  const suffix = document.getElementById('pub-suffix').textContent || '';
  // For orphan entries, use the original full version string from the policy
  // entry (it may contain pre-release/build suffix like `-ni.5` that the
  // 3-int form can't reconstruct). Without this, hide_version would diff
  // against a truncated key and leave the orphan in place.
  const version = publishState.selected.kind === 'orphan'
    ? publishState.selected.version
    : `${maj}.${min}.${pat}${suffix}`;
  const actionValue = document.getElementById('pub-action').value;
  // zh tab is required for actions that actually write release-notes
  // content to the policy entry:
  //   - manual_only / publish_and_push call _upsert_version_entry, which
  //     persists `changelog` + `changelogs`
  //   - switch_auto only flips channel membership + auto_version; it
  //     does NOT touch the changelog fields, so requiring zh would force
  //     the publisher to retype text that is never used
  //   - hide_version doesn't need a changelog either
  const ZH_REQUIRED_ACTIONS = new Set(['manual_only', 'publish_and_push']);
  const zhText = getZhChangelog();
  if (ZH_REQUIRED_ACTIONS.has(actionValue) && !zhText.trim()) {
    setActiveChangelogLang('zh');
    updateChangelogValidationHint();
    const resultEl = document.getElementById('execute-publish-result');
    if (resultEl) {
      resultEl.textContent = '✗ 中文 (zh) tab 为空,请先填写更新说明';
      resultEl.className = 'text-sm text-rose-600';
    }
    return;
  }
  const payload = {
    action: actionValue,
    source_kind: publishState.selected.kind,
    version,
    // Legacy `changelog` field for pre-i18n clients: prefer English when
    // the publisher filled it (international default), fall back to
    // Chinese which is always present as the required primary.
    changelog: getLegacyChangelog(),
    changelogs: collectChangelogsForPayload(),
    recommended: document.getElementById('pub-recommended').checked,
    run_id: publishState.selected.run_id,
    run_number: publishState.selected.run_number,
    tag: publishState.selected.tag,
    resources: releasePlanFields(),
  };
  const resultEl = document.getElementById('execute-publish-result');
  const useReleasePlan = releasePlanActionUsesPan123(payload.action)
    && publishState.selected.kind !== 'orphan';
  const scope = releasePlanScope(payload.action);
  payload.scope = scope;
  const sdkWillRun = releasePlanSdkWillRun(scope, payload.resources);
  const directActionNote = payload.action === 'hide_version'
    ? `Scope: ${scope.join(', ')}\n勾选的资源会同步隐藏; 未勾选的资源会保留。`
    : '此操作直接维护版本列表。';
  if (!confirm(`确定执行 "${payload.action}" 操作,版本 ${version}?\n\n` +
               (useReleasePlan
                 ? `Scope: ${scope.join(', ')}\n` +
                   `Lens: ${document.getElementById('plan-include-lens')?.checked ? (payload.resources.lens_tag || '(空)') : '(未选)'}\n` +
                   `Plugin: ${document.getElementById('plan-include-plugin')?.checked ? `${payload.resources.plugin_mode} ${payload.resources.plugin_tag || payload.resources.plugin_artifact_name || '(空)'}` : '(未选)'}\n` +
                   `SDK: ${sdkWillRun ? (payload.resources.sdk_base || '(空)') : '(未执行: 需选择 Lens 或 Plugin)'}\n\n` +
                   `123 完成前不会推送 manifest。`
                 : directActionNote))) return;
  resultEl.textContent = '执行中...';
  resultEl.className = 'text-sm text-slate-600';
  releasePlanState.running = useReleasePlan;
  releasePlanState.lastResult = '';
  releasePlanState.lastAction = payload.action;
  setReleasePlanControlsLocked(true);
  refreshReleasePlanChecklist();
  try {
    const r = useReleasePlan
      ? await pywebview.api.execute_release_plan(payload)
      : await pywebview.api.execute_app_action(payload);
    if (r.ok) {
      resultEl.textContent = `✓ ${r.message || '已执行'}`;
      resultEl.className = 'text-sm text-emerald-600';
      // Reload list for orphan cleanup so the removed entry disappears
      if (publishState.source === 'orphan') {
        loadSourceList('orphan');
        publishState.selected = null;
        document.getElementById('execute-publish-btn').disabled = true;
      }
      // Auto-start pan123 progress polling if backend kicked off a sync task
      if (r.pan123_task_token) {
        pan123StartPolling(r.pan123_task_token, {
          stagedUntilPan123: !!r.staged_until_pan123,
          releasePlan: useReleasePlan,
        });
      } else if (r.pan123_error) {
        // Two-phase commit: pan123 didn't start, so manifest also wasn't
        // pushed. Operator needs to fix creds and retry.
        resultEl.textContent +=
          ` · ⚠ manifest 未推送 (pan123 启动失败: ${r.pan123_error})`;
        releasePlanState.running = false;
        releasePlanState.lastResult = 'error';
        setReleasePlanControlsLocked(false);
        refreshReleasePlanChecklist();
      } else {
        await loadChangelogReuseMap();
        releasePlanState.running = false;
        releasePlanState.lastResult = (!useReleasePlan || r.deploy_hook) ? 'success' : '';
        setReleasePlanControlsLocked(false);
        refreshReleasePlanChecklist();
      }
    } else {
      resultEl.textContent = `✗ 失败: ${r.error}`;
      resultEl.className = 'text-sm text-red-600';
      releasePlanState.running = false;
      releasePlanState.lastResult = 'error';
      setReleasePlanControlsLocked(false);
      refreshReleasePlanChecklist();
    }
  } catch (e) {
    resultEl.textContent = `✗ 调用失败: ${e}`;
    resultEl.className = 'text-sm text-red-600';
    releasePlanState.running = false;
    releasePlanState.lastResult = 'error';
    setReleasePlanControlsLocked(false);
    refreshReleasePlanChecklist();
  }
});

// ---- Refresh button + auto-load ----

document.getElementById('refresh-btn').addEventListener('click', refreshDashboard);

// ---- Debug buttons ----

document.getElementById('ping-btn')?.addEventListener('click', async () => {
  try { logOutput('ping →', await pywebview.api.ping()); }
  catch (e) { logOutput('ping FAILED', String(e)); }
});
document.getElementById('config-btn')?.addEventListener('click', async () => {
  try { logOutput('config →', await pywebview.api.get_config()); }
  catch (e) { logOutput('get_config FAILED', String(e)); }
});
document.getElementById('policy-btn')?.addEventListener('click', async () => {
  try { logOutput('policy →', await pywebview.api.get_current_policy()); }
  catch (e) { logOutput('get_current_policy FAILED', String(e)); }
});

// ---- Resources orchestration ----

const resourcesState = {
  loaded: false,
};

function setInputValueIfPresent(id, value) {
  const el = document.getElementById(id);
  if (el) el.value = value;
}

function envFlagEnabled(value) {
  return ['1', 'true', 'yes', 'on'].includes(String(value || '').trim().toLowerCase());
}

async function loadResourcesState() {
  const statusEl = document.getElementById('resources-status');
  if (!statusEl) return;
  statusEl.textContent = '读取中...';
  statusEl.className = 'text-sm mb-4 text-slate-500';
  try {
    const r = await pywebview.api.get_resources_state();
    if (!r.ok) {
      statusEl.textContent = `失败: ${r.error}`;
      statusEl.className = 'text-sm mb-4 text-red-600';
      return;
    }
    const d = r.defaults || {};
    const cur = r.current || {};
    const lensHidden = envFlagEnabled(cur.NIYIEN_LENS_DISABLED);
    const pluginHidden = envFlagEnabled(cur.NIYIEN_PLUGINS_DISABLED);
    const sdkHidden = envFlagEnabled(cur.NIYIEN_SDK_DISABLED);
    setInputValueIfPresent('plan-lens-tag', lensHidden ? '' : cur.NIYIEN_LENS_DATA_TAG || d.lens_data_tag || '');
    setInputValueIfPresent('plan-plugin-tag', pluginHidden ? '' : cur.NIYIEN_PLUGINS_TAG || d.plugins_tag || '');
    setPlanPluginArtifactValue(
      pluginHidden ? '' : cur.NIYIEN_PLUGINS_ARTIFACT_NAME || d.plugins_artifact_name || '',
      pluginHidden ? '' : cur.NIYIEN_PLUGINS_RUN_ID || d.plugins_run_id || '',
    );
    setInputValueIfPresent('plan-sdk-base', sdkHidden ? '' : cur.NIYIEN_SDK_BASE || d.sdk_base || 'https://www.niyien.com/api/sdk/');
    const includeLens = document.getElementById('plan-include-lens');
    if (includeLens) includeLens.checked = !lensHidden;
    const includePlugin = document.getElementById('plan-include-plugin');
    if (includePlugin) includePlugin.checked = !pluginHidden;
    const includeSdk = document.getElementById('plan-include-sdk');
    if (includeSdk) includeSdk.checked = !sdkHidden;

    const curEl = document.getElementById('resources-current');
    if (curEl) {
      const entries = Object.entries(cur).filter(([_, v]) => v);
      if (!entries.length) {
        curEl.innerHTML = '<div class="text-slate-500">Vercel 上未设置任何 NIYIEN_* 资源变量</div>';
      } else {
        curEl.innerHTML = entries.map(([k, v]) =>
          `<div><span class="text-slate-500">${escapeHtml(k)}</span> = <span class="text-slate-800">${escapeHtml(v)}</span></div>`
        ).join('');
      }
    }
    statusEl.textContent = '已载入 publish_defaults · Vercel envs snapshot';
    statusEl.className = 'text-sm mb-4 text-slate-500';
    resourcesState.loaded = true;
    fillReleasePlanFieldsFromResourcesPayload(r);
    // Best-effort: when the publish-plan inputs are still empty after
    // pulling Vercel envs (typical first-publish on a fresh deploy),
    // fetch the upstream latest tags and fill the blanks. Avoids the
    // narrow-scope guard in _start_pan123_publish refusing to run.
    autoFillResourceTagsIfEmpty().catch(() => {});
  } catch (e) {
    statusEl.textContent = `调用失败: ${e}`;
    statusEl.className = 'text-sm mb-4 text-red-600';
  }
}

async function autoFillResourceTagsIfEmpty() {
  const lensEl = document.getElementById('plan-lens-tag');
  const pluginEl = document.getElementById('plan-plugin-tag');
  const sdkEl = document.getElementById('plan-sdk-base');
  const lensEmpty = lensEl && !lensEl.value.trim();
  // Plugin artifact mode has its own selectable list — only auto-fill
  // the release-mode plugin_tag input.
  const pluginEmpty = pluginEl
    && !pluginEl.value.trim()
    && (releasePlanState.pluginMode || 'release') === 'release';
  const sdkEmpty = sdkEl && !sdkEl.value.trim();
  if (!lensEmpty && !pluginEmpty && !sdkEmpty) return;
  try {
    const r = await pywebview.api.get_latest_resource_tags();
    if (!r || !r.ok) return;
    if (lensEmpty && r.lens_tag) {
      lensEl.value = r.lens_tag;
      lensEl.dispatchEvent(new Event('input', { bubbles: true }));
    }
    if (pluginEmpty && r.plugin_tag) {
      pluginEl.value = r.plugin_tag;
      pluginEl.dispatchEvent(new Event('input', { bubbles: true }));
    }
    if (sdkEmpty && r.sdk_base) {
      sdkEl.value = r.sdk_base;
      sdkEl.dispatchEvent(new Event('input', { bubbles: true }));
    }
    refreshReleasePlanChecklist();
  } catch (e) {
    console.warn('autoFillResourceTagsIfEmpty failed:', e);
  }
}

async function loadLatestLensTagForPlan() {
  const lensEl = document.getElementById('plan-lens-tag');
  const resultEl = document.getElementById('execute-publish-result');
  const button = document.getElementById('plan-lens-tag-refresh');
  if (!lensEl) return;
  const previousText = button?.textContent || '刷新';
  if (button) {
    button.disabled = true;
    button.textContent = '刷新中...';
  }
  if (resultEl) {
    resultEl.textContent = '正在读取最新 Lens/CameraDB Release...';
    resultEl.className = 'text-sm text-slate-600';
  }
  try {
    const r = await pywebview.api.get_latest_resource_tags();
    if (!r || !r.ok) {
      const message = r?.error || '读取最新 Lens/CameraDB Release 失败';
      if (resultEl) {
        resultEl.textContent = message;
        resultEl.className = 'text-sm text-red-600';
      }
      return;
    }
    if (!r.lens_tag) {
      if (resultEl) {
        resultEl.textContent = '未找到可用的 Lens/CameraDB Release';
        resultEl.className = 'text-sm text-amber-600';
      }
      return;
    }
    lensEl.value = r.lens_tag;
    lensEl.dispatchEvent(new Event('input', { bubbles: true }));
    refreshReleasePlanChecklist();
    if (resultEl) {
      resultEl.textContent = `已刷新 Lens/CameraDB Tag: ${r.lens_tag}`;
      resultEl.className = 'text-sm text-emerald-600';
    }
  } catch (e) {
    if (resultEl) {
      resultEl.textContent = `读取最新 Lens/CameraDB Release 失败: ${e}`;
      resultEl.className = 'text-sm text-red-600';
    }
  } finally {
    if (button) {
      button.disabled = false;
      button.textContent = previousText;
    }
  }
}

document.getElementById('resources-reload-btn')?.addEventListener('click', loadResourcesState);

// ---- Resources extras: plugin latest run + plugin/lens tag push ----

let resourcesExtrasInitialized = false;
async function initResourcesExtrasOnce() {
  if (resourcesExtrasInitialized) return;
  resourcesExtrasInitialized = true;
  // Plugin latest run
  try {
    const r = await pywebview.api.get_plugin_latest_run();
    const box = document.getElementById('plugin-run-status');
    const detail = document.getElementById('plugin-run-detail');
    if (r.ok && r.run) {
      box.classList.remove('hidden');
      const run = r.run;
      const title = run.title ? (run.title.length > 60 ? run.title.slice(0, 60) + '...' : run.title) : '(no title)';
      detail.innerHTML = `<span class="font-mono">run #${run.run_number}</span> · ${title} · <span class="text-slate-500">${fmtRelativeTime(run.created_at)}</span> · <a href="#" data-url="${run.html_url}" class="text-emerald-700 underline">在 GitHub 查看</a>`;
      detail.querySelector('a')?.addEventListener('click', (e) => {
        e.preventDefault();
        // pywebview doesn't open links natively; rely on default browser via window.open
        try { window.open(e.target.dataset.url, '_blank'); } catch (_) {}
      });
    }
  } catch (_) { /* silent — not critical */ }

  // Lens next tag suggestion
  try {
    const r = await pywebview.api.get_lens_next_tag_suggestion();
    if (r.ok) {
      document.getElementById('lens-tag-date').value = r.date || '';
      document.getElementById('lens-tag-suffix').value = String(r.suggested_n || 1);
      updateLensTagPreview();
    }
  } catch (_) { /* silent */ }

  // Plugin latest tag suggestion (patch + 1)
  try {
    const r = await pywebview.api.get_plugin_latest_tag_suggestion();
    if (r.ok) {
      document.getElementById('plugin-tag-major').value = String(r.major);
      document.getElementById('plugin-tag-minor').value = String(r.minor);
      document.getElementById('plugin-tag-patch').value = String(r.patch);
      updatePluginTagPreview();
    }
  } catch (_) { /* silent */ }

  // Plugin trigger build_label prefill (remote default branch HEAD subject)
  try {
    const r = await pywebview.api.get_plugin_head_commit_subject();
    if (r && r.ok && r.subject) {
      const input = document.getElementById('plugin-trigger-build-label');
      if (input && !input.value) input.value = r.subject;
    }
  } catch (_) { /* silent — not critical */ }

  // Repo hints (from config)
  try {
    const r = await pywebview.api.get_config_for_edit();
    if (r.ok) {
      const cfg = r.config;
      const pluginHint = document.getElementById('plugin-repo-hint');
      const lensHint = document.getElementById('lens-repo-hint');
      if (pluginHint) pluginHint.textContent = `${cfg.plugins_owner || '?'}/${cfg.plugins_repo || '?'}`;
      if (lensHint) lensHint.textContent = `${cfg.lens_data_owner || '?'}/${cfg.lens_data_repo || '?'}`;
    }
  } catch (_) { /* silent */ }
}

// Plugin tag preview + submit
function updatePluginTagPreview() {
  const maj = document.getElementById('plugin-tag-major').value || '0';
  const min = document.getElementById('plugin-tag-minor').value || '0';
  const pat = document.getElementById('plugin-tag-patch').value || '0';
  document.getElementById('plugin-tag-preview').textContent = `v${maj}.${min}.${pat}`;
}
['plugin-tag-major', 'plugin-tag-minor', 'plugin-tag-patch'].forEach(id => {
  document.getElementById(id)?.addEventListener('input', updatePluginTagPreview);
});

document.getElementById('create-plugin-tag-btn')?.addEventListener('click', async () => {
  const maj = parseInt(document.getElementById('plugin-tag-major').value, 10);
  const min = parseInt(document.getElementById('plugin-tag-minor').value, 10);
  const pat = parseInt(document.getElementById('plugin-tag-patch').value, 10);
  const resultEl = document.getElementById('plugin-tag-result');
  if ([maj, min, pat].some(v => isNaN(v) || v < 0 || v > 999)) {
    resultEl.textContent = '✗ 3 个数字都必须是 0-999';
    resultEl.className = 'mt-2 text-xs text-red-600';
    return;
  }
  const tag = `v${maj}.${min}.${pat}`;
  if (!confirm(`确定给 plugin 仓库打 tag ${tag}?会触发 workflow 自动 build + 创建 release。`)) return;
  resultEl.textContent = '推送中...';
  resultEl.className = 'mt-2 text-xs text-slate-600';
  try {
    const r = await pywebview.api.create_plugin_tag(maj, min, pat);
    if (r.ok) {
      resultEl.innerHTML = `✓ ${r.repo} tag <code class="bg-slate-100 px-1">${r.tag}</code> 已创建`;
      resultEl.className = 'mt-2 text-xs text-emerald-700';
    } else {
      resultEl.textContent = `✗ ${r.error}`;
      resultEl.className = 'mt-2 text-xs text-red-600';
    }
  } catch (e) {
    resultEl.textContent = `✗ ${e}`;
    resultEl.className = 'mt-2 text-xs text-red-600';
  }
});

document.getElementById('trigger-plugin-action-btn')?.addEventListener('click', async () => {
  const resultEl = document.getElementById('trigger-plugin-action-result');
  const label = document.getElementById('plugin-trigger-build-label').value.trim();
  resultEl.textContent = '触发中...';
  resultEl.className = 'mt-2 text-xs text-slate-600';
  try {
    const r = await pywebview.api.trigger_plugin_action_build(label);
    if (r.ok) {
      resultEl.textContent = `✓ ${r.owner}/${r.repo} @ ${r.branch} 已触发 · label=${r.label}`;
      resultEl.className = 'mt-2 text-xs text-emerald-700';
    } else {
      resultEl.textContent = `✗ ${r.error}`;
      resultEl.className = 'mt-2 text-xs text-red-600';
    }
  } catch (e) {
    resultEl.textContent = `✗ ${e}`;
    resultEl.className = 'mt-2 text-xs text-red-600';
  }
});

// Lens tag preview + submit
function updateLensTagPreview() {
  const date = document.getElementById('lens-tag-date').value || 'YYYYMMDD';
  const suffix = document.getElementById('lens-tag-suffix').value || '1';
  document.getElementById('lens-tag-preview').textContent = `data-v${date}.${suffix}`;
}
['lens-tag-date', 'lens-tag-suffix'].forEach(id => {
  document.getElementById(id)?.addEventListener('input', updateLensTagPreview);
});

document.getElementById('create-lens-tag-btn')?.addEventListener('click', async () => {
  const date = document.getElementById('lens-tag-date').value.trim();
  const suffix = parseInt(document.getElementById('lens-tag-suffix').value, 10);
  const resultEl = document.getElementById('lens-tag-result');
  if (!/^\d{8}$/.test(date)) {
    resultEl.textContent = '✗ 日期必须是 8 位数字 YYYYMMDD';
    resultEl.className = 'mt-2 text-xs text-red-600';
    return;
  }
  if (isNaN(suffix) || suffix < 1) {
    resultEl.textContent = '✗ 序号必须 ≥ 1';
    resultEl.className = 'mt-2 text-xs text-red-600';
    return;
  }
  const tag = `data-v${date}.${suffix}`;
  if (!confirm(`确定给 lens 仓库打 tag ${tag}?会触发 workflow 自动 build + 创建 release。`)) return;
  resultEl.textContent = '推送中...';
  resultEl.className = 'mt-2 text-xs text-slate-600';
  try {
    const r = await pywebview.api.create_lens_tag(date, suffix);
    if (r.ok) {
      resultEl.innerHTML = `✓ ${r.repo} tag <code class="bg-slate-100 px-1">${r.tag}</code> 已创建`;
      resultEl.className = 'mt-2 text-xs text-emerald-700';
    } else {
      resultEl.textContent = `✗ ${r.error}`;
      resultEl.className = 'mt-2 text-xs text-red-600';
    }
  } catch (e) {
    resultEl.textContent = `✗ ${e}`;
    resultEl.className = 'mt-2 text-xs text-red-600';
  }
});

// ---- Settings view ----

function getCfgValue(cfg, dotted) {
  if (!dotted.includes('.')) return cfg[dotted] ?? '';
  const [top, sub] = dotted.split('.', 2);
  return (cfg[top] && cfg[top][sub]) ?? '';
}

async function loadSettings() {
  const statusEl = document.getElementById('settings-status');
  statusEl.textContent = '读取中...';
  statusEl.className = 'text-sm mb-4 text-slate-500';
  try {
    const r = await pywebview.api.get_config_for_edit();
    if (!r.ok) {
      statusEl.textContent = `读取失败: ${r.error}`;
      statusEl.className = 'text-sm mb-4 text-red-600';
      return;
    }
    document.querySelectorAll('.cfg-input').forEach(el => {
      const key = el.dataset.cfgKey;
      el.value = String(getCfgValue(r.config, key) || '');
    });
    // Render read-only constants
    const constsEl = document.getElementById('settings-constants');
    constsEl.innerHTML = Object.entries(r.constants).map(([k, v]) =>
      `<div><span class="text-slate-500">${k}</span> = <span class="text-slate-800">${v || '(空)'}</span></div>`
    ).join('');
    statusEl.textContent = `来自 ${r.path}`;
    statusEl.className = 'text-sm mb-4 text-slate-500';
  } catch (e) {
    statusEl.textContent = `调用失败: ${e}`;
    statusEl.className = 'text-sm mb-4 text-red-600';
  }
}

async function saveSettings() {
  const statusEl = document.getElementById('settings-status');
  const partial = {};
  document.querySelectorAll('.cfg-input').forEach(el => {
    partial[el.dataset.cfgKey] = el.value;
  });
  statusEl.textContent = '保存中...';
  statusEl.className = 'text-sm mb-4 text-slate-500';
  try {
    const r = await pywebview.api.save_config(partial);
    if (r.ok) {
      statusEl.textContent = `已保存到 ${r.path}`;
      statusEl.className = 'text-sm mb-4 text-emerald-600';
    } else {
      statusEl.textContent = `保存失败: ${r.error}`;
      statusEl.className = 'text-sm mb-4 text-red-600';
    }
  } catch (e) {
    statusEl.textContent = `调用失败: ${e}`;
    statusEl.className = 'text-sm mb-4 text-red-600';
  }
}

document.getElementById('settings-reload-btn')?.addEventListener('click', loadSettings);
document.getElementById('settings-save-btn')?.addEventListener('click', saveSettings);

// One-time changelog archive migration (changelog-history-page change).
document.getElementById('migrate-changelog-btn')?.addEventListener('click', async () => {
  const btn = document.getElementById('migrate-changelog-btn');
  const statusEl = document.getElementById('migrate-changelog-status');
  btn.disabled = true;
  statusEl.textContent = '迁移中...';
  statusEl.className = 'text-sm text-slate-500';
  try {
    const r = await pywebview.api.migrate_changelog_archive();
    if (r.ok) {
      statusEl.textContent = `完成: 新增 ${r.added} 条, 跳过 ${r.skipped} 条`;
      statusEl.className = 'text-sm text-emerald-600';
    } else {
      statusEl.textContent = `失败: ${r.error}`;
      statusEl.className = 'text-sm text-red-600';
    }
  } catch (e) {
    statusEl.textContent = `调用失败: ${e}`;
    statusEl.className = 'text-sm text-red-600';
  } finally {
    btn.disabled = false;
  }
});

// Manual supported-camera list rebuild (control-center-supported-cameras).
document.getElementById('sync-cameras-btn')?.addEventListener('click', async () => {
  const btn = document.getElementById('sync-cameras-btn');
  const statusEl = document.getElementById('sync-cameras-status');
  btn.disabled = true;
  statusEl.textContent = '同步中...';
  statusEl.className = 'text-sm text-slate-500';
  try {
    const r = await pywebview.api.sync_supported_cameras_now();
    if (r.ok) {
      statusEl.textContent = r.changed
        ? `已同步: ${r.brands} 品牌 ${r.models} 机型 (${r.tag})`
        : `无变化: ${r.brands} 品牌 ${r.models} 机型 (${r.tag})`;
      statusEl.className = 'text-sm text-emerald-600';
    } else {
      statusEl.textContent = `失败: ${r.error}`;
      statusEl.className = 'text-sm text-red-600';
    }
  } catch (e) {
    statusEl.textContent = `调用失败: ${e}`;
    statusEl.className = 'text-sm text-red-600';
  } finally {
    btn.disabled = false;
  }
});

// Auto-load settings when switching to that view (first time only)
let settingsLoaded = false;
document.querySelector('[data-view="settings"].nav-btn')?.addEventListener('click', () => {
  if (!settingsLoaded) {
    settingsLoaded = true;
    loadSettings();
  }
});

// ---- Stats view ----

document.getElementById('stats-fetch-btn')?.addEventListener('click', async () => {
  const days = parseInt(document.getElementById('stats-days').value, 10) || 7;
  const event = document.getElementById('stats-event').value.trim();
  const status = document.getElementById('stats-status');
  const result = document.getElementById('stats-result');
  status.textContent = '查询中...';
  try {
    const r = await pywebview.api.fetch_stats(days, event);
    if (r.ok) {
      status.textContent = `成功 · days=${days}${event ? ' · event=' + event : ''}`;
      result.textContent = JSON.stringify(r.data, null, 2);
    } else {
      status.textContent = '失败';
      result.textContent = r.error;
    }
  } catch (e) {
    status.textContent = '调用失败';
    result.textContent = String(e);
  }
});

document.getElementById('rebuild-btn')?.addEventListener('click', async () => {
  const start = document.getElementById('rebuild-start').value;
  const end = document.getElementById('rebuild-end').value;
  const result = document.getElementById('rebuild-result');
  if (!start || !end) {
    result.textContent = '开始和结束日期都必须填';
    return;
  }
  if (!confirm(`确定触发 Rebuild ${start} 到 ${end}?这会重建 telemetry 统计聚合数据。`)) return;
  result.textContent = '执行中...';
  try {
    const r = await pywebview.api.trigger_rebuild(start, end);
    result.textContent = r.ok ? JSON.stringify(r.data, null, 2) : r.error;
  } catch (e) {
    result.textContent = String(e);
  }
});

// ---- Manifest preview modal ----

const MANIFEST_PREVIEW_COUNTRY_KEY = 'niyien-manifest-preview-country';
const MANIFEST_PREVIEW_PLATFORM_KEY = 'niyien-manifest-preview-platform';
const MANIFEST_PREVIEW_PLATFORMS = ['windows', 'macos', 'linux', 'android', 'ios'];

function currentHostManifestPlatform() {
  const platform = String(navigator.platform || '').toLowerCase();
  const ua = String(navigator.userAgent || '').toLowerCase();
  if (platform.includes('mac') || ua.includes('mac os')) return 'macos';
  if (ua.includes('android')) return 'android';
  if (platform.includes('linux') || ua.includes('linux')) return 'linux';
  if (platform.includes('iphone') || platform.includes('ipad') || ua.includes('iphone') || ua.includes('ipad')) return 'ios';
  return 'windows';
}

function savedManifestPlatform() {
  const value = localStorage.getItem(MANIFEST_PREVIEW_PLATFORM_KEY);
  return MANIFEST_PREVIEW_PLATFORMS.includes(value) ? value : '';
}

function openManifestModal() {
  const countryEl = document.getElementById('manifest-country');
  const platformEl = document.getElementById('manifest-platform');
  if (countryEl) {
    countryEl.value = localStorage.getItem(MANIFEST_PREVIEW_COUNTRY_KEY) || countryEl.value || 'CN';
  }
  if (platformEl) {
    platformEl.value = savedManifestPlatform() || currentHostManifestPlatform();
  }
  document.getElementById('manifest-modal').classList.remove('hidden');
}
function closeManifestModal() {
  document.getElementById('manifest-modal').classList.add('hidden');
}

document.getElementById('open-manifest-modal-btn')?.addEventListener('click', openManifestModal);
document.getElementById('close-manifest-modal-btn')?.addEventListener('click', closeManifestModal);

document.getElementById('manifest-fetch-btn')?.addEventListener('click', async () => {
  const country = document.getElementById('manifest-country').value.trim().toUpperCase() || 'CN';
  const platform = document.getElementById('manifest-platform').value;
  const status = document.getElementById('manifest-status');
  const result = document.getElementById('manifest-result');
  localStorage.setItem(MANIFEST_PREVIEW_COUNTRY_KEY, country);
  localStorage.setItem(MANIFEST_PREVIEW_PLATFORM_KEY, platform);
  status.textContent = '查询中...';
  try {
    const r = await pywebview.api.preview_manifest(country, platform);
    if (r.ok) {
      status.textContent = `${country} · ${platform}`;
      result.textContent = JSON.stringify(r.data, null, 2);
    } else {
      status.textContent = '失败';
      result.textContent = r.error;
    }
  } catch (e) {
    status.textContent = '调用失败';
    result.textContent = String(e);
  }
});

// ---- Hidden Management view (release-hidden-management capability) ----
//
// State model:
// - data: latest snapshot from list_hidden_view_data() (re-fetched on refresh / submit)
// - appSel: Set<string> — version IDs the operator wants to hide this submission
// - pluginToHide:   Set<string> — plugin keys (encoded) added to blacklist this submission
// - pluginToUnhide: Set<string> — plugin keys (encoded) removed from blacklist this submission
//
// Plugin keys are encoded as "release:<ref>" or "artifact:<run_id>" so they
// fit in a Set; they're decoded back to {kind, ref|run_id} objects on submit.
const hiddenState = {
  data: null,
  appSel: new Set(),
  pluginToHide: new Set(),
  pluginToUnhide: new Set(),
  loading: false,
};

function encodePluginKey(p) {
  if (!p || typeof p !== 'object') return '';
  if (p.kind === 'release') return `release:${p.ref || ''}`;
  if (p.kind === 'artifact') return `artifact:${p.run_id || 0}`;
  return '';
}

function decodePluginKey(key) {
  const idx = key.indexOf(':');
  if (idx < 0) return null;
  const kind = key.slice(0, idx);
  const rest = key.slice(idx + 1);
  if (kind === 'release') return { kind: 'release', ref: rest };
  if (kind === 'artifact') return { kind: 'artifact', run_id: parseInt(rest, 10) || 0 };
  return null;
}

function fmtChannels(channels) {
  if (!Array.isArray(channels) || !channels.length) return '';
  return channels.join(',');
}

function fmtPublishedDate(iso) {
  if (!iso) return '';
  // iso e.g. "2026-04-21T08:30:00Z" — strip to date.
  const m = String(iso).match(/^(\d{4}-\d{2}-\d{2})/);
  return m ? m[1] : '';
}

async function loadHiddenView() {
  if (hiddenState.loading) return;
  hiddenState.loading = true;
  const appList = document.getElementById('hidden-app-list');
  const pluginList = document.getElementById('hidden-plugin-list');
  const orphanWrap = document.getElementById('hidden-plugin-orphan-wrap');
  const result = document.getElementById('apply-hidden-result');
  appList.innerHTML = '<div class="p-3 text-xs text-slate-500">加载中...</div>';
  pluginList.innerHTML = '<div class="p-3 text-xs text-slate-500">加载中...</div>';
  orphanWrap.classList.add('hidden');
  result.textContent = '';
  try {
    const r = await pywebview.api.list_hidden_view_data();
    if (!r.ok) {
      appList.innerHTML = `<div class="p-3 text-xs text-red-600">加载失败: ${escapeHtml(r.error || '')}</div>`;
      pluginList.innerHTML = '';
      return;
    }
    hiddenState.data = r;
    // Reset selections on every load — operator starts fresh; pre-checked
    // plugin rows reflect server-side `hidden:true` state, not selection.
    hiddenState.appSel.clear();
    hiddenState.pluginToHide.clear();
    hiddenState.pluginToUnhide.clear();
    renderHiddenAppList();
    renderHiddenPluginList();
    refreshHiddenSubmitButton();
  } catch (e) {
    appList.innerHTML = `<div class="p-3 text-xs text-red-600">调用失败: ${escapeHtml(String(e))}</div>`;
    pluginList.innerHTML = '';
  } finally {
    hiddenState.loading = false;
  }
}

function renderHiddenAppList() {
  const list = document.getElementById('hidden-app-list');
  const data = hiddenState.data;
  if (!data || !data.app_versions || !data.app_versions.length) {
    list.innerHTML = '<div class="p-3 text-xs text-slate-500">policy.versions[] 为空</div>';
    return;
  }
  const auto = data.auto_version || '';
  list.innerHTML = data.app_versions.map(v => {
    const isAuto = v.version === auto;
    const checked = hiddenState.appSel.has(v.version);
    const channels = fmtChannels(v.channels);
    const date = fmtPublishedDate(v.published_at);
    const changelog = (v.changelog || '').split('\n')[0];
    const pluginInfo = v.plugin_run_id > 0
      ? `plugin run #${v.plugin_run_id}`
      : (v.plugin_tag ? `plugin ${v.plugin_tag}` : '(无 plugin)');
    return `
      <label class="flex items-start gap-3 px-3 py-2 border-b border-slate-100 hover:bg-slate-50 ${isAuto ? 'opacity-70' : ''}">
        <input type="checkbox" data-hidden-app="${escapeHtml(v.version)}"
               class="mt-1 h-4 w-4 rounded border-slate-300"
               ${isAuto ? 'disabled title="当前主推版本不可隐藏"' : ''}
               ${checked ? 'checked' : ''}>
        <div class="flex-1 min-w-0">
          <div class="text-sm font-mono">
            ${escapeHtml(v.version)}
            ${v.tag ? `<span class="text-slate-400 ml-1">·</span> <span class="text-slate-600">${escapeHtml(v.tag)}</span>` : ''}
            ${isAuto ? '<span class="ml-2 text-red-600 text-xs">[当前主推]</span>' : ''}
            ${channels ? `<span class="ml-2 text-xs text-slate-500">${escapeHtml(channels)}</span>` : ''}
          </div>
          <div class="text-xs text-slate-500 truncate">
            ${date ? `<span class="text-slate-600">${escapeHtml(date)}</span> · ` : ''}
            <span>${escapeHtml(pluginInfo)}</span>
            ${changelog ? ` · <span class="text-slate-500">${escapeHtml(changelog)}</span>` : ''}
          </div>
        </div>
      </label>`;
  }).join('');
  list.querySelectorAll('input[data-hidden-app]').forEach(cb => {
    cb.addEventListener('change', () => {
      const v = cb.dataset.hiddenApp;
      if (cb.checked) hiddenState.appSel.add(v);
      else hiddenState.appSel.delete(v);
      refreshHiddenSubmitButton();
    });
  });
}

function renderHiddenPluginList() {
  const list = document.getElementById('hidden-plugin-list');
  const orphanWrap = document.getElementById('hidden-plugin-orphan-wrap');
  const orphanList = document.getElementById('hidden-plugin-orphan-list');
  const data = hiddenState.data;
  const derived = (data && data.derived_plugins) || [];
  const orphans = (data && data.extra_hidden_plugins) || [];

  const renderRow = (p, opts = {}) => {
    const key = encodePluginKey(p);
    if (!key) return '';
    // Determine effective checked state:
    // - If currently hidden: checked unless operator put in unhide set
    // - If not currently hidden: unchecked unless operator put in hide set
    let checked = false;
    if (p.hidden) {
      checked = !hiddenState.pluginToUnhide.has(key);
    } else {
      checked = hiddenState.pluginToHide.has(key);
    }
    const label = p.kind === 'release'
      ? `release ${p.ref || '(空)'}`
      : (p.kind === 'artifact' ? `artifact run #${p.run_id}` : '未知');
    const usedBy = (p.used_by_app_versions || []).join(', ');
    const usedByText = usedBy ? `用于 app: ${usedBy}` : (opts.orphan ? '(无 app entry 引用 — 孤儿条目)' : '(未在 versions[] 中使用)');
    const hiddenBadge = p.hidden ? '<span class="ml-2 text-amber-700 text-xs">[已隐藏]</span>' : '';
    return `
      <label class="flex items-start gap-3 px-3 py-2 border-b ${opts.orphan ? 'border-amber-200' : 'border-slate-100'} hover:bg-slate-50">
        <input type="checkbox" data-hidden-plugin="${escapeHtml(key)}" data-was-hidden="${p.hidden ? '1' : '0'}"
               class="mt-1 h-4 w-4 rounded border-slate-300"
               ${checked ? 'checked' : ''}>
        <div class="flex-1 min-w-0">
          <div class="text-sm font-mono">${escapeHtml(label)}${hiddenBadge}</div>
          <div class="text-xs text-slate-500 truncate">${escapeHtml(usedByText)}</div>
        </div>
      </label>`;
  };

  if (!derived.length) {
    list.innerHTML = '<div class="p-3 text-xs text-slate-500">policy.versions[] 中无可派生的 plugin</div>';
  } else {
    list.innerHTML = derived.map(p => renderRow(p)).join('');
  }

  if (orphans.length) {
    orphanWrap.classList.remove('hidden');
    orphanList.innerHTML = orphans.map(p => renderRow(p, { orphan: true })).join('');
  } else {
    orphanWrap.classList.add('hidden');
    orphanList.innerHTML = '';
  }

  // Single delegated handler for both regular + orphan rows.
  document.querySelectorAll('input[data-hidden-plugin]').forEach(cb => {
    cb.addEventListener('change', () => {
      const key = cb.dataset.hiddenPlugin;
      const wasHidden = cb.dataset.wasHidden === '1';
      if (wasHidden) {
        // Toggling a pre-hidden row: checked = stay hidden (no-op),
        // unchecked = queue unhide.
        if (cb.checked) hiddenState.pluginToUnhide.delete(key);
        else hiddenState.pluginToUnhide.add(key);
      } else {
        // Toggling a non-hidden row: checked = queue hide,
        // unchecked = no-op.
        if (cb.checked) hiddenState.pluginToHide.add(key);
        else hiddenState.pluginToHide.delete(key);
      }
      refreshHiddenSubmitButton();
    });
  });
}

function refreshHiddenSubmitButton() {
  const btn = document.getElementById('apply-hidden-btn');
  const total = hiddenState.appSel.size + hiddenState.pluginToHide.size + hiddenState.pluginToUnhide.size;
  btn.disabled = total === 0;
  const parts = [];
  if (hiddenState.appSel.size) parts.push(`隐藏 ${hiddenState.appSel.size} 个 app`);
  if (hiddenState.pluginToHide.size) parts.push(`隐藏 ${hiddenState.pluginToHide.size} 个 plugin`);
  if (hiddenState.pluginToUnhide.size) parts.push(`恢复 ${hiddenState.pluginToUnhide.size} 个 plugin`);
  btn.textContent = total === 0 ? '提交' : `提交 (${parts.join(' · ')})`;
}

// Bulk select / invert / refresh wiring.
document.getElementById('hidden-app-select-all')?.addEventListener('click', () => {
  // Excludes disabled (auto_version) checkboxes per spec.
  document.querySelectorAll('#hidden-app-list input[data-hidden-app]:not([disabled])').forEach(cb => {
    cb.checked = true;
    hiddenState.appSel.add(cb.dataset.hiddenApp);
  });
  refreshHiddenSubmitButton();
});

document.getElementById('hidden-app-invert')?.addEventListener('click', () => {
  document.querySelectorAll('#hidden-app-list input[data-hidden-app]:not([disabled])').forEach(cb => {
    cb.checked = !cb.checked;
    if (cb.checked) hiddenState.appSel.add(cb.dataset.hiddenApp);
    else hiddenState.appSel.delete(cb.dataset.hiddenApp);
  });
  refreshHiddenSubmitButton();
});

document.getElementById('hidden-app-refresh')?.addEventListener('click', () => loadHiddenView());

document.getElementById('hidden-plugin-select-all')?.addEventListener('click', () => {
  document.querySelectorAll('input[data-hidden-plugin]').forEach(cb => {
    if (cb.checked) return;
    cb.checked = true;
    cb.dispatchEvent(new Event('change'));
  });
});

document.getElementById('hidden-plugin-invert')?.addEventListener('click', () => {
  document.querySelectorAll('input[data-hidden-plugin]').forEach(cb => {
    cb.checked = !cb.checked;
    cb.dispatchEvent(new Event('change'));
  });
});

document.getElementById('hidden-plugin-refresh')?.addEventListener('click', () => loadHiddenView());

document.getElementById('cancel-hidden-btn')?.addEventListener('click', () => {
  // Re-render restores pre-checked state for hidden plugins and clears
  // operator selections for app rows. Equivalent to a refresh without
  // re-fetching from the server.
  hiddenState.appSel.clear();
  hiddenState.pluginToHide.clear();
  hiddenState.pluginToUnhide.clear();
  if (hiddenState.data) {
    renderHiddenAppList();
    renderHiddenPluginList();
  }
  refreshHiddenSubmitButton();
  document.getElementById('apply-hidden-result').textContent = '';
});

document.getElementById('apply-hidden-btn')?.addEventListener('click', async () => {
  const btn = document.getElementById('apply-hidden-btn');
  const result = document.getElementById('apply-hidden-result');
  const payload = {
    app_versions_to_hide: Array.from(hiddenState.appSel),
    plugin_keys_to_hide: Array.from(hiddenState.pluginToHide).map(decodePluginKey).filter(Boolean),
    plugin_keys_to_unhide: Array.from(hiddenState.pluginToUnhide).map(decodePluginKey).filter(Boolean),
  };
  btn.disabled = true;
  result.textContent = '提交中...';
  result.className = 'text-sm text-slate-600 flex-1';
  try {
    const r = await pywebview.api.apply_hidden_changes(payload);
    if (r.ok) {
      result.textContent = r.summary || '已提交';
      result.className = 'text-sm text-emerald-700 flex-1';
      // Re-fetch to reflect server state (e.g. promoted entries, dispatch result).
      await loadHiddenView();
      result.textContent = (r.summary || '已提交') + ' · 列表已刷新';
      result.className = 'text-sm text-emerald-700 flex-1';
    } else {
      result.textContent = `失败: ${r.error || '(未知错误)'}`;
      result.className = 'text-sm text-red-600 flex-1';
      btn.disabled = false;
    }
  } catch (e) {
    result.textContent = `调用失败: ${String(e)}`;
    result.className = 'text-sm text-red-600 flex-1';
    btn.disabled = false;
  }
});

// ---- CamCore Release view ----

async function loadCamCoreView() {
  const verEl = document.getElementById('cc-online-ver');
  const metaEl = document.getElementById('cc-online-meta');
  const panStatusEl = document.getElementById('cc-pan123-status');
  const panMetaEl = document.getElementById('cc-pan123-meta');
  const ghStatusEl = document.getElementById('cc-gh-status');
  const runSel = document.getElementById('cc-run-select');
  if (!verEl) return;

  metaEl.textContent = '刷新中...';
  try {
    const r = await pywebview.api.get_camcore_state();
    if (!r.ok) {
      metaEl.textContent = `加载失败: ${r.error || '未知错误'}`;
      return;
    }
    const inst = r.installer || null;
    if (inst && inst.version) {
      verEl.textContent = `v${inst.version}`;
      const plats = Object.keys(inst.platforms || {});
      metaEl.textContent = plats.length ? plats.join(' · ') : (inst.release_tag || '');
      ghStatusEl.textContent = inst.github_tag || inst.release_tag || '-';
    } else {
      verEl.textContent = '未配置';
      metaEl.textContent = r.errors?.vercel || '尚未写入 CAMCORE_RELEASE_POLICY_JSON';
      ghStatusEl.textContent = '-';
    }

    const p123 = r.pan123 || {};
    if (p123.checked && p123.exists) {
      const names = (p123.files || []).map(f => f.name);
      panStatusEl.textContent = r.cn_pan123_enabled ? `已启用 (${names.length} 文件)` : `已上传 (${names.length} 文件 · 未切流)`;
      panMetaEl.textContent = `${p123.folder}: ${names.join(', ') || '(空)'}`;
    } else if (p123.checked) {
      panStatusEl.textContent = '未上传';
      panMetaEl.textContent = `目录 ${p123.folder || '-'} 不存在`;
    } else {
      panStatusEl.textContent = '-';
      panMetaEl.textContent = p123.error || '无 123 目录信息';
    }

    const runs = r.runs || [];
    if (!runs.length) {
      runSel.innerHTML = `<option value="">${escapeHtml(r.errors?.github || '暂无构建记录')}</option>`;
    } else {
      runSel.innerHTML = runs.map(run => {
        const badge = run.conclusion === 'success' ? '✓' : (run.status === 'in_progress' ? '⏳' : (run.conclusion || run.status));
        const label = `${badge} #${run.run_number || run.id} (${run.head_sha}) · ${fmtRelativeTime(run.created_at)} · ${run.display_title}`;
        return `<option value="${escapeHtml(run.id)}">${escapeHtml(label)}</option>`;
      }).join('');
    }
  } catch (e) {
    metaEl.textContent = `调用失败: ${String(e)}`;
  }
}

document.getElementById('camcore-refresh-btn')?.addEventListener('click', () => loadCamCoreView());

document.getElementById('cc-trigger-btn')?.addEventListener('click', async () => {
  const btn = document.getElementById('cc-trigger-btn');
  const st = document.getElementById('cc-trigger-status');
  const plat = document.getElementById('cc-build-platform')?.value || 'all';
  btn.disabled = true;
  st.textContent = '触发中...';
  try {
    const r = await pywebview.api.trigger_camcore_build(plat, 'universal-apple-darwin');
    st.textContent = r.ok ? `已触发 (${plat})，稍候点「刷新状态」查看进度` : `失败: ${r.error}`;
  } catch (e) {
    st.textContent = `调用失败: ${String(e)}`;
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('cc-publish-btn')?.addEventListener('click', async () => {
  const btn = document.getElementById('cc-publish-btn');
  const st = document.getElementById('cc-publish-status');
  const out = document.getElementById('cc-publish-output');
  const runId = document.getElementById('cc-run-select')?.value || '';
  const version = document.getElementById('cc-version-input')?.value?.trim() || '';
  const uploadPan123 = !!document.getElementById('cc-opt-pan123')?.checked;
  const publishGithub = !!document.getElementById('cc-opt-github')?.checked;
  if (!runId) {
    st.textContent = '请先选择一个已完成的 Actions Run';
    return;
  }
  if (ccPubState.token) {
    st.textContent = '已有 CamCore 发布在进行';
    return;
  }
  btn.disabled = true;
  st.textContent = '启动发布任务...';
  out.classList.add('hidden');
  try {
    const r = await pywebview.api.publish_camcore_release(runId, version, uploadPan123, publishGithub);
    if (r.ok && r.token) {
      st.textContent = '发布中，进度见下方';
      ccPubStartPolling(r.token);
    } else {
      st.textContent = `发布失败: ${r.error || '未知错误'}`;
      btn.disabled = false;
    }
  } catch (e) {
    st.textContent = `调用失败: ${String(e)}`;
    btn.disabled = false;
  }
});

// ---- CamCore publish progress (TASKS + poll_publish_progress, like the 123 sync panel) ----

const ccPubState = { token: null, pollHandle: null, startedAt: 0, logBuf: [] };

const CC_PHASE_LABEL = { download: '下载', github: 'GitHub', pan123: '123 云盘' };

function ccPubAppendLog(line) {
  ccPubState.logBuf.push(line);
  if (ccPubState.logBuf.length > 600) ccPubState.logBuf = ccPubState.logBuf.slice(-600);
  const el = document.getElementById('cc-log');
  if (!el) return;
  el.textContent = ccPubState.logBuf.join('\n');
  el.scrollTop = el.scrollHeight;
}

function ccPubRenderProgress(evt) {
  const phase = String(evt.phase || '');
  const label = String(evt.label || '');
  const cur = Number(evt.current);
  const tot = Number(evt.total);
  const bar = document.getElementById('cc-progress-bar');
  const meta = document.getElementById('cc-progress-meta');
  const head = `[${CC_PHASE_LABEL[phase] || phase || '—'}] ${label}`.trim();
  if (Number.isFinite(cur) && Number.isFinite(tot) && tot > 0) {
    const pct = Math.min(100, Math.max(0, Math.round((cur / tot) * 100)));
    bar.style.width = `${pct}%`;
    meta.textContent = `${head} · ${evt.message || ''} (${pct}%)`;
  } else {
    meta.textContent = `${head} · ${evt.message || '进行中...'}`;
  }
}

function ccPubStopPolling() {
  if (ccPubState.pollHandle) {
    clearInterval(ccPubState.pollHandle);
    ccPubState.pollHandle = null;
  }
  ccPubState.token = null;
}

function ccPubStartPolling(token) {
  ccPubStopPolling();
  ccPubState.logBuf = [];
  ccPubState.token = token;
  ccPubState.startedAt = Date.now();
  document.getElementById('cc-progress-panel').classList.remove('hidden');
  document.getElementById('cc-progress-bar').style.width = '0%';
  document.getElementById('cc-phase-line').textContent = '等待启动...';
  document.getElementById('cc-progress-meta').textContent = '';
  document.getElementById('cc-elapsed').textContent = '';
  document.getElementById('cc-log').textContent = '';
  document.getElementById('cc-cancel-btn').disabled = false;

  let polling = false;
  ccPubState.pollHandle = setInterval(async () => {
    if (!ccPubState.token || polling) return;
    polling = true;
    try {
      let r;
      try {
        r = await pywebview.api.poll_publish_progress(ccPubState.token);
      } catch (e) {
        ccPubAppendLog(`[poll error] ${e}`);
        return;
      }
      if (!r || !r.ok) {
        ccPubAppendLog(`[poll error] ${r?.error || 'unknown'}`);
        ccPubFinish({ task_ok: false, error: r?.error || '进度查询失败' });
        return;
      }
      for (const evt of (r.events || [])) {
        const ts = new Date((evt.ts || Date.now() / 1000) * 1000).toLocaleTimeString();
        if (evt.type === 'progress') {
          ccPubRenderProgress(evt);
        } else if (evt.type === 'log') {
          ccPubAppendLog(`[${ts}] ${evt.message || ''}`);
        } else if (evt.type === 'status') {
          document.getElementById('cc-phase-line').textContent = evt.message || '';
          document.getElementById('cc-progress-bar').style.width = '0%';
          document.getElementById('cc-progress-meta').textContent = '';
          ccPubAppendLog(`[${ts}] ── ${evt.message || ''} ──`);
        } else if (evt.type === 'error') {
          ccPubAppendLog(`[${ts}] ✗ 错误: ${evt.message || ''}`);
          if (evt.detail) ccPubAppendLog(evt.detail);
        } else if (evt.type === 'success') {
          ccPubAppendLog(`[${ts}] ✓ 发布完成`);
        }
      }
      const sec = Math.floor((Date.now() - ccPubState.startedAt) / 1000);
      document.getElementById('cc-elapsed').textContent = `${sec}s`;
      if (r.finished) ccPubFinish(r);
    } finally {
      polling = false;
    }
  }, 500);
}

async function ccPubFinish(r) {
  ccPubStopPolling();
  const sec = Math.floor((Date.now() - ccPubState.startedAt) / 1000);
  const st = document.getElementById('cc-publish-status');
  const out = document.getElementById('cc-publish-output');
  document.getElementById('cc-publish-btn').disabled = false;
  document.getElementById('cc-cancel-btn').disabled = true;
  let alertMsg;
  if (r.task_ok) {
    const s = r.summary || {};
    document.getElementById('cc-progress-bar').style.width = '100%';
    document.getElementById('cc-phase-line').textContent = `✓ 发布完成 v${s.version || '?'} (${sec}s)`;
    document.getElementById('cc-progress-meta').textContent = '';
    st.textContent = `发布完成: v${s.version || '?'} · ${s.deploy_note || ''}`;
    out.textContent = JSON.stringify(s, null, 2);
    out.classList.remove('hidden');
    alertMsg = `✓ CamCore v${s.version || '?'} 发布完成 (${sec}s)\n\n` +
               `• GitHub: ${s.github_release_url ? '已上传' : '跳过'}\n` +
               `• 123 云盘: ${s.pan123_uploaded ? '已上传 ' + (s.cn_tag || '') : '跳过'}\n` +
               `• 官网: ${s.deploy_note || ''}`;
    await loadCamCoreView();
  } else {
    const err = r.error || '未知错误';
    document.getElementById('cc-phase-line').textContent = `✗ 失败: ${err}`;
    st.textContent = `发布失败: ${err}`;
    alertMsg = `✗ CamCore 发布失败 (${sec}s)\n\n${err}\n\n详情见日志。`;
  }
  setTimeout(() => alert(alertMsg), 50);
}

document.getElementById('cc-cancel-btn')?.addEventListener('click', async () => {
  if (!ccPubState.token) return;
  if (!confirm('确定取消当前 CamCore 发布?\n更新官网之前取消，官网下载信息不变；已上传的文件保留，重新发布会覆盖。')) return;
  try {
    const r = await pywebview.api.cancel_publish(ccPubState.token);
    ccPubAppendLog(`[cancel] ${r?.message || r?.error || 'sent'}`);
  } catch (e) {
    ccPubAppendLog(`[cancel error] ${e}`);
  }
});

// ---- Boot ----

(async () => {
  try {
    await waitForApi();
    refreshDashboard();
  } catch (e) {
    setConn(false, `${e.message}`);
  }
})();
