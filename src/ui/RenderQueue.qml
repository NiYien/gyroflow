// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2022 Adrian <adrian.eddy at gmail>

import QtQuick
import QtQuick.Controls as QQC
import QtQuick.Dialogs as QQD

import "components/"
import "Util.js" as Util;

Item {
    id: root;

    property alias dt: dt;
    property alias isDragging: lv.isDragging;
    property bool shown: false;
    readonly property bool importBusy: window.mobilePhotoPickerBusy || loader.active || r3dSeqLoader.waiting || r3dSeqLoader.queue.length > 0;
    function loadMobileDemoProject(url): bool {
        if (importBusy || render_queue.status === "active") return false;
        // The bundled project provides complete export settings before any video is open.
        const jobId = render_queue.add_file(url.toString(), "", JSON.stringify({ output: {} }));
        if (jobId <= 0) return false;
        loader.pendingJobs[jobId] = true;
        loader.updateStatus();
        return true;
    }
    function requestMobileFiles(): void {
        if (Qt.platform.os === "android") requestMobileDirectPicker(true, function(urls) { dt.loadFiles(urls); }, "video");
        else videoSourcePicker.openFiles(function(urls) { dt.loadFiles(urls); }, mobileAddFilesDialog);
    }
    function requestMobilePhotos(): void {
        if (Qt.platform.os === "ios") videoSourcePicker.openPhotos(function(urls) { dt.loadFiles(urls); });
    }
    readonly property var mobileVideoExtensions: fileDialog.extensions
    function requestMobileFolder(): void { mobileAddFolderAction.clicked(); }
    property var mobileFolderLocationCallback: null;
    function requestMobileDirectPicker(files, callback, kind = "video"): void {
        const labels = { files: files, title: files ? qsTranslate("MobileWorkspace", "Choose files") : qsTranslate("MobileWorkspace", "Choose folders"),
            cancel: qsTranslate("MobileWorkspace", "Cancel"), up: qsTranslate("MobileFolderPicker", "Up one level"),
            select: files ? qsTranslate("MobileFolderPicker", "Add %1 files") : qsTranslate("MobileFolderPicker", "Add this folder"),
            loading: qsTranslate("MobileWorkspace", "Reading…"), empty: qsTranslate("MobileFolderPicker", files ? "No matching files" : "No subfolders"),
            error: qsTranslate("MobileFolderPicker", "Unable to read this folder. Choose the location again."), dark: style === "dark",
            videoThumbnails: kind === "video",
            suffixes: kind === "gyro" ? ["_mix.bin"] : mobileVideoExtensions.map(extension => "." + extension) };
        window.pendingPickerCallback = callback;
        if (!filesystem.open_native_picker(files ? 3 : 2, files, JSON.stringify(labels))) {
            window.pendingPickerCallback = null;
            messageBox(Modal.Warning, labels.error, [{ text: qsTr("Ok") }]);
        }
    }
    function requestMobileFolderLocation(callback, direct = false): void {
        if (direct && Qt.platform.os === "android") {
            requestMobileDirectPicker(false, function(urls) { if (urls && urls.length) callback(urls[0].toString()); });
            return;
        }
        mobileFolderLocationCallback = callback;
        window.openPicker(1, false, function(urls) { root.acceptMobileFolderLocation(urls); }, mobileFolderLocationDialog);
    }
    function acceptMobileFolderLocation(urls): void {
        const callback = mobileFolderLocationCallback;
        mobileFolderLocationCallback = null;
        if (!urls || !urls.length || !callback) return;
        filesystem.folder_access_granted(urls[0]);
        Qt.callLater(filesystem.save_allowed_folders);
        callback(urls[0].toString());
    }
    function requestMobileGyroFiles(): void {
        if (Qt.platform.os === "android") { requestMobileDirectPicker(true, function(urls) { root.addMobileGyroUrls(urls); }, "gyro"); return; }
        window.openPicker(0, true, function(urls) { root.addMobileGyroUrls(urls); }, mobileGyroFilesDialog);
    }
    function addMobileGyroUrls(urls): void {
        let added = 0;
        for (const url of urls || []) {
            if (filesystem.is_dir(url)) added += render_queue.add_gyro_folder(url.toString());
            else if (render_queue.is_gyro_mix_file(url.toString())) { render_queue.add_gyro_file(url.toString()); added++; }
        }
        if (!added && urls && urls.length) messageBox(Modal.Info, qsTr("No supported files were found in the selection."), [{ text: qsTr("Ok") }]);
    }
    Connections {
        target: render_queue;
        enabled: window.useMobileWorkspace;
        function onDeep_match_probe_changed(job_id, probe, total, tier, gyro_filename): void {
            if (window.mobileUI && window.mobileUI.deepJobId === job_id)
                window.mobileUI.deepStage = qsTr("Search stage %1 of %2").arg(probe).arg(total);
        }
        function onDeep_match_chunk_changed(job_id, chunk, total): void {
            if (window.mobileUI && window.mobileUI.deepJobId === job_id)
                window.mobileUI.deepStage = qsTr("Scanning segment %1 of %2").arg(chunk).arg(total);
        }
        function onDeep_match_finished(job_id, success, error_kind, offset_ms): void {
            if (!window.mobileUI || window.mobileUI.deepJobId !== job_id) return;
            if (success) {
                root.matchDirty = true;
                window.deepMatchStabilizePending = true;
                root.matchVersion++;
            }
            window.mobileUI.deepFinished(job_id, success, error_kind, offset_ms);
        }
    }
    readonly property bool lightTheme: style === "light"

    // Session-scoped choice applied to all remaining convert_format errors in the current batch
    // (simple-mode only). Cleared on queue_finished / clear so the next batch re-asks.
    property string pendingConvertFormatChoice: ""
    // A convert_format modal is currently open for this batch (simple-mode only). Parallel renders
    // make several jobs raise convert_format within a few ms, before the user can pick — this latch
    // keeps only the first one showing a dialog. Cleared when the choice is applied (applyConvert-
    // FormatChoice) or the queue is cleared; deliberately NOT cleared on queue_finished, because the
    // modal outlives the batch (a batch of all-unsupported clips finishes before the user answers).
    property bool convertFormatModalActive: false
    // Job ids that hit convert_format while the modal was already open (choice still empty). The
    // single choice is applied to every one of them, since their error_string won't change again to
    // re-trigger the auto-apply branch. Reset alongside the latch.
    property var pendingConvertFormatJobs: []

    // Apply the user's single convert_format choice to the whole batch: remember it for jobs that
    // fail later (auto-apply branch) and requeue every job that already failed while the modal was up.
    // set_pixel_format restarts the queue if it already finished, so late answers still take effect.
    // Each requeue goes through its OWN arrow closure: Qt.callLater() collapses repeated calls that
    // share the same function reference into a single call with the last arguments, so passing
    // `render_queue.set_pixel_format` directly here would requeue only the last job and leave the
    // rest stuck. Distinct closures are distinct functions and are not merged.
    function applyConvertFormatChoice(choice: string): void {
        root.pendingConvertFormatChoice = choice;
        const jobs = root.pendingConvertFormatJobs;
        root.pendingConvertFormatJobs = [];
        root.convertFormatModalActive = false;
        for (let i = 0; i < jobs.length; ++i) {
            const jid = jobs[i];
            Qt.callLater(() => render_queue.set_pixel_format(jid, choice));
        }
    }

    // Clear ALL per-batch convert_format state. Only the explicit "Clear render queue" action calls
    // this: a normal batch end (queue_finished) keeps the latch and collected jobs alive so a modal
    // answered after the queue finished can still requeue them.
    function resetConvertFormatBatchState(): void {
        root.pendingConvertFormatChoice = "";
        root.convertFormatModalActive = false;
        root.pendingConvertFormatJobs = [];
    }

    // Per-url image-sequence metadata pending injection into add_file's
    // additional_data, keyed by a normalized form of the %0Nd pattern url.
    // Populated while scanning dropped folders, consumed (and deleted) in add()'s
    // per-url loop.
    property var pendingSequenceMeta: ({})
    // Normalize a url for use as a pendingSequenceMeta key. The pattern url is
    // stored from Rust JSON with percent-encoded non-ASCII (e.g. CJK folder
    // names) but reaches add()'s loop after list<url> coercion has decoded it,
    // so the raw strings differ. decodeURIComponent fully decodes both forms to
    // the same canonical string.
    function seqKey(u: var): string {
        try { return decodeURIComponent(u.toString()); } catch (e) { return u.toString(); }
    }

    function ensureExternalSdkForQueue(urls, continuation) {
        const sdkUrl = render_queue.first_file_requiring_external_sdk(JSON.stringify(urls.map(u => u.toString())));
        if (!sdkUrl) return true;

        window.videoArea.promptExternalSdkInstall(sdkUrl, function(_) {
            Qt.callLater(continuation);
        });
        return false;
    }

    Connections {
        target: render_queue;
        // Only the session-scoped choice is cleared when the batch finishes, so the next batch
        // re-asks. The latch and collected job ids are deliberately NOT cleared here: when a whole
        // batch of unsupported clips fails, active renders reach zero and the queue "finishes"
        // before the user answers the still-open modal — its jobs must survive until
        // applyConvertFormatChoice requeues them (set_pixel_format restarts the stopped queue).
        function onQueue_finished(): void { root.pendingConvertFormatChoice = ""; }
        // plugin-only-export-gate: one aggregated notice per video-export
        // start instead of a cascade of per-job ffmpeg codec errors.
        function onPlugin_only_skipped(count: int): void {
            window.messageBox(Modal.Info,
                qsTr("%1 video(s) cannot be exported directly. Use \"%2\" instead.")
                    .arg(count).arg(qsTr("Stabilize (or use with plugins)")),
                [{ text: qsTr("Ok"), accent: true }]);
        }
    }

    // --- Batch gyro match state ---
    property var gyroFilesInfo: []
    // Keep the full pool for stored indices; failed imports stay out of the UI.
    readonly property var visibleGyroFilesInfo: gyroFilesInfo.filter(info => !info.error)
    readonly property var darkGyroColors:  ["#76baed", "#70e574", "#f6a00b", "#e87de8", "#ed7676", "#5ce0d8"]
    readonly property var lightGyroColors: ["#2f78b6", "#2d8c4d", "#ad6a00", "#9b55b7", "#c55d5d", "#1f8f9f"]
    readonly property var gyroColors: lightTheme ? lightGyroColors : darkGyroColors
    readonly property color gyroTimeTextColor: lightTheme ? "#17324d" : "#ffffff"
    readonly property color matchedStatusColor: lightTheme ? "#256c3f" : "#70e574"
    readonly property color manualStatusColor: lightTheme ? "#9a5f00" : "#f0c040"
    readonly property color calibrationStatusColor: lightTheme ? "#1f6fa8" : "#76baed"
    readonly property color deepMatchStatusColor: lightTheme ? "#6a3fa8" : "#b88ef0"
    readonly property color skippedStatusColor: lightTheme ? "#5b6470" : "#888888"
    // plugin-only-export-gate: "Plugin only" filename tag.
    readonly property color pluginOnlyBadgeColor: lightTheme ? "#9a5f00" : "#e0a860"
    readonly property color finishedStatusColor: lightTheme ? "#2a8a4c" : "#70e574"
    readonly property color errorStatusColor: lightTheme ? "#d16b6b" : "#ed7676"
    readonly property color pendingSyncStatusColor: lightTheme ? "#5b6470" : "#9aa3ad"
    readonly property color queueOutlineColor: lightTheme ? "#1f111111" : "#70ffffff"
    readonly property real matchedGyroOpacity: lightTheme ? 0.28 : 0.30
    readonly property real unmatchedGyroOpacity: lightTheme ? 0.18 : 0.15
    property bool hasGyroFiles: visibleGyroFilesInfo.length > 0
    property int pairingGyroIndex: -1
    property string pairingGyroFilename: ""
    property string matchWarning: ""
    property bool _queueLayoutPending: false
    // [T14] Global matchExecuted flag: whether matching has run.
    property bool matchExecuted: false
    // A match is stale after new raw inputs or gyro file changes.
    property bool matchDirty: true
    // Auto-match in-flight flag (moved up from the removed standalone "Auto match" button).
    property bool matching: false
    function trackPendingFile(jobId: int, url: string): void {
        if (jobId <= 0) return;
        // Project imports keep their saved assignment; raw inputs need a fresh match.
        loader.pendingJobs[jobId] = {
            rematch: !filesystem.get_filename(url).toLowerCase().endsWith(".gyroflow")
        };
    }
    // Simple-mode match-then-sync orchestration: "" | "sync" | "export" | "review".
    // Set by beginMatchThenSync(); dispatched / cleared on match completion.
    // "review" runs the match pass alone and then prompts the user to verify
    // the assigned lens numbers instead of dispatching sync/export.
    property string pendingAction: ""
    // Tracks a batch autosync we kicked off so we can clear window.syncDirty when it settles.
    property bool _batchSyncInFlight: false

    // Record gyro files as needing a match, then run Auto match. The completion hook
    // (onMatch_apply_finished) dispatches the pending action once matching settles.
    function beginMatchThenSync(action): void {
        root.pendingAction = action;
        root.runAutoMatch();
    }
    function dispatchMatchedAction(action): void {
        if (action === "review") {
            if (window.useMobileWorkspace && window.mobileUI) { window.mobileUI.showPanel("settings"); return; }
            messageBox(Modal.Info, qsTr("Check the lens number on each video in the queue. Right-click to change it, then stabilize."), [ { text: qsTr("Ok") } ]);
        } else if (action === "sync") {
            window.runSimpleBatchSync();
        } else if (action === "export") {
            window.runSimpleBatchExport();
        }
    }
    function deepMatchLensMismatchLines(): var {
        let mismatches = [];
        try { mismatches = JSON.parse(render_queue.get_deep_match_lens_mismatches_json()); } catch (e) { }
        return mismatches.map(function(item) {
            return item.filename + ": L" + (item.probe_lens_index + 1) + " → L" + (item.assigned_lens_index + 1);
        });
    }
    // Run the batch gyro match. Moved from the removed standalone "Auto match" button
    // (beginMatch) so beginMatchThenSync can drive it directly from the queue root.
    function runAutoMatch(): void {
        root.matching = true;
        root.matchWarning = "";
        render_queue.auto_rotate = window.batchState ? window.batchState.autoRotate : false;
        loader.text = qsTr("Matching...");
        loader.active = true;
        matchTimer.start();
    }
    // Called by App.qml right before it starts a batch autosync so we can observe completion.
    function notifyBatchSyncStarted(): void {
        root._batchSyncInFlight = true;
    }
    // [T19] Match version counter. Incrementing it forces delegate bindings to re-evaluate.
    property int matchVersion: 0
    // [batch-match-gate-sync-dispatch] Whether the most recent Auto match left
    // zero videos matched to an external gyro file (the guide-modal / dispatch-
    // abort condition). Re-evaluated on matchVersion bumps (match completion).
    // Drives the gyro column back to unmatched-preview mode so the loaded gyro
    // data stays visible when nothing matched, instead of the column going blank.
    property bool matchAllNoGyro: { root.matchVersion; return render_queue.match_all_no_gyro(); }
    property int syncStatusVersion: 0
    property string lastBatchSyncPromptKind: "none"
    // ── Batch selection ──
    // CheckBox column is always visible on every row. Tap a checkbox (mouse or touch)
    // to toggle selection; drag across checkboxes with mouse button held to add a range.
    // Touch drag is intentionally NOT hooked into drag-select — it scrolls the list instead.
    property var selectedJobs: ({})
    property int selectedCount: Object.keys(selectedJobs).length
    property int primarySelectedJobId: 0
    property int _lastClickedIndex: -1
    property bool _dragSelecting: false
    property int _dragSelectStartIndex: -1
    property bool _dragSelectAddMode: true
    property var _dragSelectSnapshot: ({})
    property real _dragSelectViewY: -1
    // Touch: long-press in the checkbox column arms a selection-drag mode that the
    // touch DragHandler then takes over. ListView.interactive is suspended while
    // active so the Flickable does not steal the gesture.
    property bool _touchSelectActive: false

    function jobIdAtModelIndex(modelIndex) {
        return render_queue.get_job_id_at_model_index(modelIndex);
    }

    function selectedJobsWithRange(baseSelection, fromIndex, toIndex, addMode) {
        let s = Object.assign({}, baseSelection);
        const from = Math.min(fromIndex, toIndex);
        const to = Math.max(fromIndex, toIndex);
        for (let i = from; i <= to; i++) {
            const jobId = jobIdAtModelIndex(i);
            if (!jobId) continue;
            if (addMode) s[jobId] = true;
            else delete s[jobId];
        }
        return s;
    }

    function setSelectedJobs(newSelectedJobs, primaryJobId) {
        selectedJobs = newSelectedJobs;
        if (primaryJobId !== undefined && newSelectedJobs[primaryJobId]) {
            primarySelectedJobId = primaryJobId;
            return;
        }
        if (primarySelectedJobId && newSelectedJobs[primarySelectedJobId]) {
            return;
        }
        primarySelectedJobId = 0;
        for (let i = 0; i < lv.count; i++) {
            const jobId = jobIdAtModelIndex(i);
            if (jobId && newSelectedJobs[jobId]) {
                primarySelectedJobId = jobId;
                return;
            }
        }
    }

    function getPrimarySelectedJobId() {
        if (primarySelectedJobId && selectedJobs[primarySelectedJobId]) {
            return primarySelectedJobId;
        }
        for (let i = 0; i < lv.count; i++) {
            const jobId = jobIdAtModelIndex(i);
            if (jobId && selectedJobs[jobId]) return jobId;
        }
        return 0;
    }

    function toggleJobSelection(jobId) {
        let s = Object.assign({}, selectedJobs);
        if (s[jobId]) delete s[jobId];
        else s[jobId] = true;
        setSelectedJobs(s, s[jobId] ? jobId : undefined);
    }
    function handleSelectionClick(jobId, modelIndex, modifiers) {
        // Excel-style anchor: Shift+click extends from the last plain click without moving
        // the anchor; only a plain click resets the anchor for subsequent ranges.
        if ((modifiers & Qt.ShiftModifier) && _lastClickedIndex >= 0) {
            setSelectedJobs(selectedJobsWithRange(selectedJobs, _lastClickedIndex, modelIndex, true), jobId);
            return;
        }
        toggleJobSelection(jobId);
        _lastClickedIndex = modelIndex;
    }
    function selectAllJobs() {
        let s = {};
        let firstJobId = 0;
        for (let i = 0; i < lv.count; i++) {
            const jobId = jobIdAtModelIndex(i);
            if (jobId) {
                s[jobId] = true;
                if (!firstJobId) firstJobId = jobId;
            }
        }
        setSelectedJobs(s, firstJobId);
    }
    function deselectAllJobs() { setSelectedJobs({}); }
    function beginDragSelection(startIndex, addMode) {
        _dragSelecting = true;
        _dragSelectStartIndex = startIndex;
        _dragSelectAddMode = addMode;
        _dragSelectSnapshot = Object.assign({}, selectedJobs);
        _dragSelectViewY = -1;
        _lastClickedIndex = startIndex;
    }
    function updateDragSelectionAtContentY(contentY) {
        if (!_dragSelecting || _dragSelectStartIndex < 0) return;
        const idx = lv.indexAt(1, contentY);
        if (idx < 0) return;
        const s = idx === _dragSelectStartIndex
            ? Object.assign({}, _dragSelectSnapshot)
            : selectedJobsWithRange(_dragSelectSnapshot, _dragSelectStartIndex, idx, _dragSelectAddMode);
        setSelectedJobs(s, jobIdAtModelIndex(_dragSelectStartIndex));
    }
    function updateDragSelectionFromViewY(viewY) {
        if (!_dragSelecting || _dragSelectStartIndex < 0 || viewY < 0) return;
        _dragSelectViewY = viewY;
        updateDragSelectionAtContentY(lv.contentY + viewY);
    }
    function endDragSelection() {
        _dragSelecting = false;
        _dragSelectStartIndex = -1;
        _dragSelectSnapshot = ({});
        _dragSelectViewY = -1;
    }

    // [queue-gyro-column] 左列宽度，有陀螺仪时展开
    property real gyroColumnWidth: hasGyroFiles ? 65 * dpiScale : 0
    Ease on gyroColumnWidth { }

    // [queue-gyro-column] Time span across all gyro files, cached on
    // onGyro_files_changed. Used to switch the formatGyroTime format between
    // intraday (HH:mm:ss) and multi-day (MM-dd HH:mm). 0 means single item or
    // missing data; treated as intraday.
    property real gyroTimeSpanMs: 0

    // [queue-gyro-column] Format gyro file creation time. Switches to
    // MM-dd HH:mm when the gyro pool spans more than 12 hours.
    function formatGyroTime(gyroIndex) {
        if (gyroIndex < 0 || gyroIndex >= gyroFilesInfo.length) return "";
        var ms = gyroFilesInfo[gyroIndex].created_at_ms;
        if (ms === null || ms === undefined) return "??:??:??";
        var d = new Date(ms);
        if (gyroTimeSpanMs > 12 * 3600000) {
            return Qt.formatDateTime(d, "MM-dd HH:mm");
        }
        return Qt.formatTime(d, "HH:mm:ss");
    }
    function withAlpha(color, alpha) {
        return Qt.rgba(color.r, color.g, color.b, alpha);
    }
    property bool allGyroParsed: {
        if (gyroFilesInfo.length === 0) return false;
        for (let i = 0; i < gyroFilesInfo.length; i++) {
            if (!gyroFilesInfo[i].parsed) return false;
        }
        return true;
    }
    function requestQueueLayout(): void {
        if (_queueLayoutPending) {
            return;
        }
        _queueLayoutPending = true;
        Qt.callLater(function() {
            _queueLayoutPending = false;
            if (lv && lv.forceLayout) {
                lv.forceLayout();
            }
        });
    }
    // Deep gyro match (render-queue-deep-gyro-match): single job × one pool
    // gyro file, whole-file coarse offset search. Synchronous backend refusal
    // (another deep match pending / queue active) never opens the progress
    // modal, so give immediate feedback here instead.
    // lensIdx: user-confirmed probe lens group (-1 = no injection).
    function startDeepMatch(jobId: int, gyroIdx: int, videoName: string, lensIdx: int): void {
        // start_deep_gyro_match returns "ok" on success, otherwise a reason
        // code for the synchronous refusal; gyro load failures still arrive
        // asynchronously via deep_match_finished. gyroIdx -1 = pool-wide
        // search over every parsed gyro file (deep-match-gyro-pool-prelocate).
        const poolMode = gyroIdx < 0;
        const res = poolMode ? render_queue.start_deep_gyro_match_all(jobId, lensIdx)
                             : render_queue.start_deep_gyro_match(jobId, gyroIdx, lensIdx);
        if (res !== "ok") {
            let msg = qsTr("Cannot start deep match while the queue is busy.");
            if (res === "deep_match_in_flight")
                msg = qsTr("Another deep match is already running. Please wait for it to finish.");
            else if (res === "gyro_missing")
                msg = poolMode ? qsTr("No gyro data files are available to search.")
                               : qsTr("This gyro file is no longer available.");
            else if (res === "gyro_not_ready")
                msg = qsTr("The gyro data is still being parsed. Please try again shortly.");
            else if (res === "job_missing")
                msg = qsTr("This job is no longer in the render queue.");
            else if (res === "image_stabilization")
                msg = qsTranslate("App", "In-camera stabilization was on when these videos were recorded, so they cannot be stabilized. Turn off stabilization in the camera and on the lens, then record again.");
            messageBox(Modal.Warning, msg, [{ text: qsTr("Ok") }]);
            return;
        }
        const gyroName = (!poolMode && gyroIdx < gyroFilesInfo.length) ? gyroFilesInfo[gyroIdx].filename : "";
        if (window.useMobileWorkspace && window.mobileUI) {
            window.mobileUI.deepStarted(jobId);
            return;
        }
        const dlg = deepMatchDialogComponent.createObject(window, {
            "jobId": jobId,
            "videoName": videoName,
            "gyroName": gyroName,
            "poolMode": poolMode
        });
        if (dlg) dlg.opened = true;
    }
    // Pre-flight gate (deep-match-builtin-gyro-bare-lens): bare manual-lens
    // jobs (no lens identity, no video focal length, bare camera matrix)
    // confirm a lens group before the probe so it runs with a real camera
    // matrix instead of the 0.8*width default.
    function maybeStartDeepMatch(jobId: int, gyroIdx: int, videoName: string): void {
        // Same-day soft intercept (simple-mode-workflow-guidance): one deep
        // search per shooting day is enough — the learned clock shift lets the
        // main stabilize action auto-match the rest. Soft by design: the user
        // can always proceed (re-searching a mis-matched clip is legitimate).
        if (render_queue.deep_match_redundant_for_job(jobId)) {
            messageBox(Modal.Info, qsTr("This day's footage has already been deep-searched; clips from the same day are matched automatically."), [
                { text: qsTr("Stabilize now"), accent: true, clicked: function() { if (window.useMobileWorkspace && window.mobileUI) window.mobileUI.startAction("sync"); else window.runPluginStabilizeFlow(); } },
                { text: qsTr("Deep search anyway"), clicked: function() { root.proceedDeepMatch(jobId, gyroIdx, videoName); } },
            ]);
            return;
        }
        proceedDeepMatch(jobId, gyroIdx, videoName);
    }
    // Original pre-flight body of maybeStartDeepMatch — reached directly when
    // no same-day hint applies, or via [Deep search anyway] bypassing it.
    function proceedDeepMatch(jobId: int, gyroIdx: int, videoName: string): void {
        let res = { state: "ok" };
        try { res = JSON.parse(render_queue.deep_match_needs_lens_choice(jobId)); } catch (e) { }
        if (res.state === "needs_choice") {
            const dlg = deepMatchLensChoiceComponent.createObject(window, {
                "jobId": jobId,
                "gyroIdx": gyroIdx,
                "videoName": videoName,
                "reason": res.reason || "bare",
                "groups": res.groups || [],
                "preselect": (res.preselect !== undefined && res.preselect !== null) ? res.preselect : -1
            });
            if (dlg) dlg.opened = true;
            return;
        }
        if (res.state === "no_groups") {
            messageBox(Modal.Info, qsTr("No lens group focal lengths are configured. Set them in \"%1\" first.").arg(qsTranslate("App", "Sensor && Lens").replace("&&", "&")), [{ text: qsTr("Ok") }]);
            return;
        }
        startDeepMatch(jobId, gyroIdx, videoName, -1);
    }
    // Lens-group confirmation modal for deep matches, two modes by reason:
    // "bare" lists the focal-configured groups (labels mirror lensSlotLabel
    // incl. the anamorphic suffix), ordered and preselected by lens number;
    // "anamorphic" lists the resolvable anamorphic groups (focal optional)
    // plus a "spherical lens" escape entry that starts the probe without
    // injection. Cancel starts nothing; the choice is probe-scoped and
    // never persisted.
    Component {
        id: deepMatchLensChoiceComponent;
        Modal {
            id: lensChoiceDialog;
            property int jobId: -1;
            property int gyroIdx: -1;
            property string videoName: "";
            property string reason: "bare";
            property var groups: [];
            property int preselect: -1;
            iconType: Modal.Question;
            text: reason === "anamorphic" ? qsTr("Was this video shot with an anamorphic lens? Pick its lens group, or pick spherical to continue. (The correct choice makes deep match much more accurate.)")
                                          : qsTr("Which lens group was this video shot with? (The correct lens group makes deep match much more accurate.)");
            buttons: [qsTr("Ok"), qsTr("Cancel")];
            accentButton: 0;
            function groupLabel(g): string {
                let anamorphic = "";
                try {
                    const cfgs = JSON.parse(controller.lens_group_config || "[]");
                    const cfg = cfgs[g.index] || {};
                    if (cfg.anamorphic_enabled) {
                        if (cfg.preset_id) {
                            anamorphic = " · " + cfg.preset_id;
                        } else if (cfg.squeeze_ratio && cfg.squeeze_ratio > 1.0) {
                            const dir = (cfg.squeeze_direction === "vertical") ? "V" : "H";
                            anamorphic = " · " + (+cfg.squeeze_ratio).toFixed(2).replace(/\.?0+$/, "") + "x-" + dir;
                        }
                    }
                } catch (e) { }
                // Anamorphic-mode groups may have no manual focal (telemetry
                // fills it in) — drop the "mm" segment instead of "NaNmm".
                const focalPart = (g.focal !== null && g.focal !== undefined) ? " " + (+g.focal).toFixed(1) + "mm" : "";
                return "L" + (g.index + 1) + focalPart + anamorphic;
            }
            ComboBox {
                id: lensChoiceCombo;
                width: 250 * dpiScale;
                anchors.horizontalCenter: parent.horizontalCenter;
                model: {
                    const labels = lensChoiceDialog.groups.map(g => lensChoiceDialog.groupLabel(g));
                    if (lensChoiceDialog.reason === "anamorphic")
                        labels.push(qsTr("Spherical lens (not anamorphic)"));
                    return labels;
                }
                Component.onCompleted: {
                    for (let i = 0; i < lensChoiceDialog.groups.length; ++i) {
                        if (lensChoiceDialog.groups[i].index === lensChoiceDialog.preselect) {
                            currentIndex = i;
                            break;
                        }
                    }
                }
            }
            onClicked: (idx) => {
                if (idx === 0) {
                    // The escape entry (index past the groups) maps to no
                    // injection, identical to the no-dialog pass-through.
                    const g = lensChoiceCombo.currentIndex < lensChoiceDialog.groups.length
                              ? lensChoiceDialog.groups[lensChoiceCombo.currentIndex] : null;
                    root.startDeepMatch(lensChoiceDialog.jobId, lensChoiceDialog.gyroIdx, lensChoiceDialog.videoName, g ? g.index : -1);
                }
                lensChoiceDialog.close();
            }
        }
    }
    // Modal progress dialog for a running deep match. Root-scoped (not inside
    // the delegate) so root.startDeepMatch can resolve the component id.
    // Cancel requests the abort; the dialog only closes when the backend
    // confirms via deep_match_finished. Success switches this dialog in place
    // to a success state (offset + Ok) instead of closing silently. Failures
    // close this dialog and show a plain-language messageBox instead of
    // mutating it in place — Modal only applies iconType when it becomes
    // visible, so an in-place Info → Warning switch would keep the stale icon.
    Component {
        id: deepMatchDialogComponent;
        Modal {
            id: deepMatchDialog;
            property int jobId: -1;
            property string videoName: "";
            property string gyroName: "";
            // Set on acceptance: the dialog switches to its success state and
            // presents a single [Done] button. Acceptance only records the
            // anchor and marks the batch dirty; distribution happens on the
            // next main Export action (which matches first, then syncs).
            property bool succeeded: false;
            // Current scan segment (1-based) and plan size, mirrored from
            // deep_match_chunk_changed. The modal presents segment-local
            // progress (bar and ETA) derived from the composed signal — a
            // whole-run view assumes every segment will be scanned, but an
            // accepted chunk short-circuits the rest, which crawls the bar
            // and overestimates the remaining time by up to chunk_count times.
            property int dmChunk: 1;
            property int dmTotal: 1;
            // Pool-wide search: current probe (1-based), plan size and tier,
            // mirrored from deep_match_probe_changed. Single-probe (manual)
            // runs stay at 1/1 and show no candidate line.
            property bool poolMode: false;
            property int dmProbe: 1;
            property int dmProbeTotal: 1;
            property int dmTier: 3;
            function updateProgressText(): void {
                if (deepMatchDialog.succeeded) return;
                // Modal body is at most 3 lines: title / "video · gyro" / merged progress
                // (render-queue-deep-gyro-match spec, no arrow-like typographic chars).
                let t = qsTr("Deep matching gyro data...") + "\n" + deepMatchDialog.videoName;
                if (deepMatchDialog.gyroName !== "")
                    t += " · " + deepMatchDialog.gyroName;
                let parts = [];
                if (deepMatchDialog.dmProbeTotal > 1) {
                    const tierLabel = deepMatchDialog.dmTier === 3 ? qsTr("full scan") : qsTr("timestamp guess");
                    parts.push(qsTr("Candidate %1 of %2 (%3)").arg(deepMatchDialog.dmProbe).arg(deepMatchDialog.dmProbeTotal).arg(tierLabel));
                }
                if (deepMatchDialog.dmTotal > 1)
                    parts.push(qsTr("Segment %1 of %2").arg(deepMatchDialog.dmChunk).arg(deepMatchDialog.dmTotal));
                if (parts.length > 0)
                    t += "\n" + parts.join(" · ");
                deepMatchDialog.text = t;
            }
            iconType: Modal.Info;
            text: qsTr("Deep matching gyro data...") + "\n" + videoName + (gyroName !== "" ? " · " + gyroName : "");
            buttons: [qsTr("Cancel")];
            onClicked: (index, dontShowAgain) => {
                if (deepMatchDialog.succeeded) {
                    // Acquire and distribute stay decoupled: acceptance only
                    // records the anchor and marks the batch dirty. The two
                    // continuation buttons close the dialog and hand off to
                    // the shared window-level flows — distribution happens
                    // inside the triggered main action (match first, then
                    // sync/render), exactly as if the bottom-bar button was
                    // pressed. In Manual edit mode the third button runs a
                    // match-only pass ("review") so the user can verify the
                    // assigned lens numbers before stabilizing; otherwise
                    // [Later] just closes.
                    deepMatchDialog.close();
                    if (index === 0)      window.runPluginStabilizeFlow();
                    else if (index === 1) window.runStabilizedBatchExport();
                    else if (index === 2 && controller.lens_group_manual_edit) root.beginMatchThenSync("review");
                    return;
                }
                // Request cancellation; the dialog closes when
                // deep_match_finished(cancelled) arrives.
                render_queue.cancel_deep_gyro_match(jobId);
            }
            Component.onCompleted: {
                const l = deepMatchDialog.addLoader();
                l.visible = true;
                l.active = true;
                // progress stays -1 (busy spinner) while the gyro file is
                // parsed in the background; the first deep_match_progress
                // signal switches it to a determinate bar.
            }
            Connections {
                target: render_queue;
                function onDeep_match_progress(job_id: int, progress: real): void {
                    if (job_id !== deepMatchDialog.jobId || !deepMatchDialog.loader) return;
                    // The signal carries the composed whole-run progress; the
                    // modal shows the current segment's sweep instead (one
                    // 0→100% per segment, paired with the ordinal text), so
                    // both the bar and the ETA reflect this segment only.
                    // Composition is probe-major: peel the probe layer first,
                    // then the chunk layer (single-probe runs reduce to the
                    // pre-change math).
                    const perProbe = progress * deepMatchDialog.dmProbeTotal - (deepMatchDialog.dmProbe - 1);
                    const segP = perProbe * deepMatchDialog.dmTotal - (deepMatchDialog.dmChunk - 1);
                    deepMatchDialog.loader.progress = Math.max(0, Math.min(1, segP));
                }
                // Pool-wide search: candidate ordinal + tier + filename, fired
                // alongside every chunk launch (idempotent between probes).
                function onDeep_match_probe_changed(job_id: int, probe: int, total: int, tier: int, gyro_filename: string): void {
                    if (job_id !== deepMatchDialog.jobId) return;
                    const probeChanged = Math.max(1, probe) !== deepMatchDialog.dmProbe;
                    deepMatchDialog.dmProbe = Math.max(1, probe);
                    deepMatchDialog.dmProbeTotal = Math.max(1, total);
                    deepMatchDialog.dmTier = tier;
                    if (gyro_filename !== "")
                        deepMatchDialog.gyroName = gyro_filename;
                    if (probeChanged && deepMatchDialog.loader) {
                        // New candidate: restart the ETA clock (chunk changes
                        // do that too, but a probe switch may keep chunk=1).
                        deepMatchDialog.loader.etaStartTime = Date.now();
                    }
                    deepMatchDialog.updateProgressText();
                }
                // Chunked scan: long gyro files are searched in segments —
                // surface the segment ordinal so a multi-segment run doesn't
                // read as stuck. Single-segment runs keep the plain text.
                function onDeep_match_chunk_changed(job_id: int, chunk: int, total: int): void {
                    if (job_id !== deepMatchDialog.jobId) return;
                    deepMatchDialog.dmChunk = Math.max(1, chunk);
                    deepMatchDialog.dmTotal = Math.max(1, total);
                    if (deepMatchDialog.loader) {
                        // Restart the ETA clock at each segment boundary so the
                        // estimate reflects this segment only (a hit ends the run
                        // early, so cross-segment extrapolation is meaningless).
                        deepMatchDialog.loader.etaStartTime = Date.now();
                    }
                    deepMatchDialog.updateProgressText();
                }
                function onDeep_match_finished(job_id: int, success: bool, error_kind: string, offset_ms: real): void {
                    if (job_id !== deepMatchDialog.jobId) return;
                    if (success) {
                        // Success must be explicitly visible (spec): keep the
                        // modal open, show the found offset, switch to [Ok].
                        if (deepMatchDialog.loader) {
                            deepMatchDialog.loader.active = false;
                            deepMatchDialog.loader.visible = false;
                        }
                        deepMatchDialog.text = qsTr("Deep match succeeded (offset %1 s). Clips from the same day will be matched automatically.").arg((offset_ms / 1000).toFixed(3));
                        // manual-lens-pending-match-review: in Manual edit mode the
                        // third button becomes a match-only "review" trigger so lens
                        // numbers land on the queue rows before the user stabilizes.
                        deepMatchDialog.buttons = [qsTr("Stabilize (or use with plugins)"), qsTr("Export stabilized video"), controller.lens_group_manual_edit ? qsTr("Review lens numbers") : qsTr("Later")];
                        deepMatchDialog.succeeded = true;
                        // Deep match does not go through onGyro_files_changed, so
                        // mark the batch dirty here. The next main Export action
                        // then re-matches (distributing the recorded anchors) and
                        // syncs/renders.
                        root.matchDirty = true;
                        // play-hint-after-deep-match: nothing is distributed yet,
                        // so playback of an affected clip gets a one-line hint
                        // until a batch sync settles or the queue is cleared.
                        window.deepMatchStabilizePending = true;
                        return;
                    }
                    deepMatchDialog.close();
                    if (error_kind === "cancelled") return;
                    if (error_kind === "low_motion" || error_kind === "not_in_range") {
                        // The verdict remains available in logs, but neither
                        // branch can prove which recording/setup issue caused
                        // the miss. Keep one stable troubleshooting order.
                        messageBox(Modal.Warning, qsTr("No match found. Possible reasons:\n1. Not enough camera motion in the video; try another video.\n2. The gyro data does not cover the video's recording time.\n3. In-camera or lens stabilization was not turned off.\n4. The mounting position is incorrect.\n\nPlease check and try again."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "image_stabilization") {
                        messageBox(Modal.Warning, qsTranslate("App", "In-camera stabilization was on when these videos were recorded, so they cannot be stabilized. Turn off stabilization in the camera and on the lens, then record again."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "probe_not_run") {
                        messageBox(Modal.Warning, qsTr("Deep match could not run."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "video_open_failed") {
                        messageBox(Modal.Error, qsTr("Unable to open the video for deep matching. Please select the video again."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "video_decode_failed") {
                        messageBox(Modal.Error, qsTr("Unable to decode the video for deep matching. Please try another video."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "video_frame_conversion_failed") {
                        messageBox(Modal.Error, qsTr("Unable to convert video frames for deep matching. Please try another video."), [{ text: qsTr("Ok") }]);
                    } else if (error_kind === "video_no_frames") {
                        messageBox(Modal.Warning, qsTr("No usable video frames were found in the deep-match analysis windows. Please try another video."), [{ text: qsTr("Ok") }]);
                    } else {
                        messageBox(Modal.Error, qsTr("Failed to load the gyro file."), [{ text: qsTr("Ok") }]);
                    }
                }
            }
        }
    }
    onWidthChanged: requestQueueLayout();
    onShownChanged: requestQueueLayout();

    Connections {
        target: render_queue;
        function onGyro_files_changed(): void {
            let infos = [];
            for (let i = 0; i < render_queue.get_gyro_file_count(); i++) {
                infos.push(JSON.parse(render_queue.get_gyro_file_info_json(i)));
            }
            root.gyroFilesInfo = infos;
            // [T14] Reset matchExecuted when gyro files are cleared.
            if (!root.hasGyroFiles) root.matchExecuted = false;
            // Any gyro file add/remove/replace invalidates the prior match.
            root.matchDirty = true;
            // Drop any in-flight match-then-sync dispatch so it cannot fire stale.
            root.pendingAction = "";
            // Recompute gyro time span (max - min of created_at_ms). Items
            // without created_at are skipped; if fewer than 2 valid items
            // remain, span stays 0 (intraday format applies).
            let minMs = Number.POSITIVE_INFINITY;
            let maxMs = Number.NEGATIVE_INFINITY;
            let validCount = 0;
            for (let j = 0; j < infos.length; j++) {
                let ms = infos[j].created_at_ms;
                if (ms === null || ms === undefined) continue;
                if (ms < minMs) minMs = ms;
                if (ms > maxMs) maxMs = ms;
                validCount++;
            }
            root.gyroTimeSpanMs = validCount >= 2 ? (maxMs - minMs) : 0;
            // Gyro file changes don't reorder the video queue — only video
            // batch loads (sort_jobs_by_filename) and match (sort_jobs_by_created_at) do.
            root.requestQueueLayout();
        }
        function onMatch_results_changed(): void {
            // [T14] Update the global matchExecuted flag.
            root.matchExecuted = render_queue.has_match_results();
            // [T19] Increment the version counter to refresh delegate bindings without rebuilding delegates.
            root.matchVersion++;
            // [T22] Only reset the matching state here; match_apply_finished closes the overlay.
            root.matching = false;
            root.requestQueueLayout();
            // Check unmatched items.
            Qt.callLater(function() {
                let unmatchedCount = 0;
                for (let i = 0; i < lv.count; i++) {
                    const queueItem = render_queue.queue[i];
                    if (!queueItem || queueItem.job_id === undefined) {
                        continue;
                    }
                    let status = JSON.parse(render_queue.get_match_status_json(queueItem.job_id));
                    if (status.status === "Unmatched" || status.status === "NoCreationTime") {
                        unmatchedCount++;
                    }
                }
                if (unmatchedCount > 0) {
                    root.matchWarning = window.useMobileWorkspace
                        ? qsTranslate("MobileWorkspace", "No match found. Try a video with more camera motion, and check the gyro recording, in-camera stabilization and mounting position.")
                        : qsTr("%1 video(s) not matched. Right-click a video with clear camera motion and select \"Deep match with gyro\".").arg(unmatchedCount);
                }
            });
        }
        // [T22] Close the overlay after matching and data loading have both finished.
        function onMatch_apply_finished(): void {
            loader.active = false;
            root.matchVersion++;
            root.requestQueueLayout();
            // Match just settled: inputs are now current.
            root.matchDirty = false;
            // Dispatch any pending match-then-sync action queued by beginMatchThenSync().
            if (root.pendingAction !== "") {
                const action = root.pendingAction;
                root.pendingAction = "";
                // [batch-match-gate-sync-dispatch] Abort the dispatch when no video
                // matched an external gyro file. match_all_no_gyro() is the same
                // determination that pops the "Could not establish time sync" guide
                // modal, so the abort fires in lockstep with the guide. The previous
                // has_match_results() gate only meant "a match ran" (always true after
                // Auto match), so the dispatch leaked through and sync/export ran while
                // the guide was showing. A built-in-gyro clip that did not match an
                // external file counts as no-match here (it lacks a lens-group number).
                // The guide is already shown by Rust and the jobs remain Queued, so the
                // user can right-click -> Deep match.
                if (render_queue.match_all_no_gyro()) {
                    return;
                }
                // A fresh match invalidates any prior sync.
                window.syncDirty = true;
                // A deep-match lens choice only controls the probe matrix. When
                // automatic assignment later picks a visually different group,
                // stop before sync/export so the user sees the exact transition.
                const mismatchLines = root.deepMatchLensMismatchLines();
                if (mismatchLines.length > 0) {
                    const text = mismatchLines.join("\n") + "\n\n"
                        + (window.useMobileWorkspace ? qsTranslate("MobileWorkspace", "Global settings") + " → " + qsTranslate("App", "Sensor && Lens").replace("&&", "&")
                            : qsTr("Check the lens number on each video in the queue. Right-click to change it, then stabilize."));
                    const buttons = action === "review"
                        ? [ { text: qsTr("Ok") } ]
                        : [
                            { text: qsTr("Review lens numbers"), accent: true, clicked: function() { if (window.useMobileWorkspace && window.mobileUI) window.mobileUI.showPanel("settings"); } },
                            { text: qsTranslate("App", "Continue"), clicked: function() { root.dispatchMatchedAction(action); } }
                        ];
                    messageBox(Modal.Warning, text, buttons);
                    return;
                }
                root.dispatchMatchedAction(action);
            }
        }
        function onBatch_sync_status_changed(): void {
            root.syncStatusVersion++;
            root.requestQueueLayout();
            const kind = render_queue.get_batch_sync_prompt_kind();
            if (kind === "none") {
                root.lastBatchSyncPromptKind = "none";
                // "none" after a sync we started = all green / settled clean: sync is now current.
                if (root._batchSyncInFlight) {
                    root._batchSyncInFlight = false;
                    window.syncDirty = false;
                    // play-hint-after-deep-match: the stabilize step landed.
                    window.deepMatchStabilizePending = false;
                }
                return;
            }
            if (kind === root.lastBatchSyncPromptKind) {
                return;
            }
            root.lastBatchSyncPromptKind = kind;
            if (kind === "repair") {
                messageBox(Modal.Question, qsTr("Some videos could not be reliably synchronized. Try to repair them automatically?"), [
                    { text: qsTr("Repair"), accent: true, clicked: () => render_queue.confirm_batch_sync_repair() },
                    { text: qsTr("Skip"), clicked: () => render_queue.skip_batch_sync_repair() }
                ]);
            } else if (kind === "verification_warning") {
                root._batchSyncInFlight = false;
                window.syncDirty = false;
                window.deepMatchStabilizePending = false;
            } else if (kind === "all_yellow") {
                // Replaced the old 3-section calibration-video guide (2026-06-12
                // UX feedback): deep match is now the primary recovery path
                // when no usable time-sync data exists.
                // Terminal: sync ran (even if poor) — clear the dirty flag.
                root._batchSyncInFlight = false;
                window.syncDirty = false;
                // play-hint-after-deep-match: terminal state, paired with syncDirty.
                window.deepMatchStabilizePending = false;
                messageBox(Modal.Warning, window.useMobileWorkspace
                    ? qsTranslate("MobileWorkspace", "No match found. Try a video with more camera motion, and check the gyro recording, in-camera stabilization and mounting position.")
                    : qsTr("Could not establish time sync. Right-click a video with clear camera motion and select \"Deep match with gyro\"."), [
                    { text: qsTr("Ok") }
                ]);
            } else if (kind === "finished_with_yellow") {
                // Terminal after repair rounds: clear the dirty flag.
                root._batchSyncInFlight = false;
                window.syncDirty = false;
                // play-hint-after-deep-match: terminal state, paired with syncDirty.
                window.deepMatchStabilizePending = false;
                messageBox(Modal.Warning, qsTr("Some videos are still not reliably synchronized after repair."), [
                    { text: qsTr("Ok") }
                ]);
            }
        }
        function onProcessing_done(job_id, by_preset): void {
            root.matchVersion++;
        }
        function onPairing_mode_changed(): void {
            if (!render_queue.is_in_pairing_mode()) {
                root.pairingGyroIndex = -1;
                root.pairingGyroFilename = "";
            }
        }
    }
    Connections {
        target: window
        function onIsSimpleModeChanged(): void {
            root.requestQueueLayout();
        }
    }
    opacity: shown? 1 : 0;
    visible: opacity > 0 && !window.useMobileWorkspace;
    anchors.bottomMargin: (shown? 10 : 30) * dpiScale;
    anchors.topMargin: (shown? 10 : -20) * dpiScale;
    Ease on opacity { }
    Ease on anchors.bottomMargin { }
    Ease on anchors.topMargin { }

    Rectangle {
        color: styleBackground2
        anchors.fill: parent;
        radius: 5 * dpiScale;
        border.width: 1;
        border.color: styleVideoBorderColor;
    }

    // Consume pointer events over the render-queue panel so clicks, right-clicks, hover and
    // wheel gestures do not leak to the video preview / timeline underneath.
    MouseArea {
        anchors.fill: parent;
        preventStealing: true;
        acceptedButtons: Qt.AllButtons;
        hoverEnabled: true;
        onWheel: (wheel) => { wheel.accepted = true; }
        onPressed: (mouse) => { mouse.accepted = true; }
        onPositionChanged: (mouse) => { mouse.accepted = true; }
        onReleased: (mouse) => { mouse.accepted = true; }
    }

    BasicText {
        id: titleText;
        y: 12 * dpiScale;
        x: 5 * dpiScale;
        text: qsTr("Render queue");
        font.pixelSize: 15 * dpiScale;
        font.bold: true;
    }

    // Mobile: compact add buttons live in the otherwise-empty title row.
    // A dedicated 42dpi band below the progress row (the original
    // mobileAddArea) cost a full queue row of vertical space on phones.
    Row {
        id: titleAddButtons;
        visible: window.isMobileLayout;
        anchors.right: closeBtn.left;
        anchors.rightMargin: 8 * dpiScale;
        y: 5 * dpiScale;
        spacing: 8 * dpiScale;
        Button {
            id: mobileAddFilesAction;
            text: qsTr("Add files");
            iconName: "plus";
            height: 26 * dpiScale;
            font.pixelSize: 11 * dpiScale;
            leftPadding: 8 * dpiScale;
            rightPadding: 8 * dpiScale;
            topPadding: 2 * dpiScale;
            bottomPadding: 2 * dpiScale;
            icon.width: 13 * dpiScale;
            icon.height: 13 * dpiScale;
            onClicked: {
                videoSourcePicker.open(Qt.platform.os, function(urls) {
                    dt.loadFiles(urls);
                }, mobileAddFilesDialog);
            }
        }
        Button {
            id: mobileAddFolderAction;
            text: qsTr("Add folder");
            iconName: "folder";
            height: 26 * dpiScale;
            font.pixelSize: 11 * dpiScale;
            leftPadding: 8 * dpiScale;
            rightPadding: 8 * dpiScale;
            topPadding: 2 * dpiScale;
            bottomPadding: 2 * dpiScale;
            icon.width: 13 * dpiScale;
            icon.height: 13 * dpiScale;
            onClicked: {
                window.openPicker(1, false, function(urls) {
                    // The folder picker returns a tree URI (e.g.
                    // content://.../tree/primary%3ADCIM). Register the
                    // access grant, then hand it to the queue's
                    // loadFiles pipeline below - is_dir/folder scanning
                    // handle content:// trees natively.
                    console.log("[AddFolder] picker returned urls.length=" + (urls ? urls.length : "null"));
                    if (!urls || !urls.length) return;
                    const folderUrl = urls[0];
                    console.log("[AddFolder] folderUrl=" + folderUrl);
                    try {
                        filesystem.folder_access_granted(folderUrl);
                        Qt.callLater(filesystem.save_allowed_folders);
                        console.log("[AddFolder] folder_access_granted ok");
                    } catch (e) {
                        console.log("[AddFolder] folder_access_granted FAILED:", e);
                        return;
                    }
                    // Hand the folder url straight to the queue's loadFiles
                    // handler — the single path that scans gyro files,
                    // collapses image sequences (consecutive frames -> one
                    // %0Nd job), resolves their frame rate, and enqueues
                    // videos + crm proxies. Expanding the folder inline here
                    // broke once list_video_files_in_folder began returning
                    // structured objects instead of plain url strings.
                    try {
                        dt.loadFiles([folderUrl]);
                        console.log("[AddFolder] dt.loadFiles dispatched folder " + folderUrl);
                    } catch (e) {
                        console.log("[AddFolder] dt.loadFiles FAILED:", e);
                    }
                }, mobileAddFolderDialog);
            }
        }
    }

    LinkButton {
        id: closeBtn;
        anchors.right: parent.right;
        width: 34 * dpiScale;
        height: 34 * dpiScale;
        textColor: styleTextColor;
        iconName: "close";
        leftPadding: 0;
        rightPadding: 0;
        topPadding: 10 * dpiScale;
        onClicked: root.shown = false;
    }

    Hr { width: parent.width - 10 * dpiScale; y: 35 * dpiScale; color: "#fff"; opacity: 0.3; }

    FileDialog {
        id: mobileAddFilesDialog;
        title: qsTr("Choose files")
        nameFilters: Qt.platform.os == "android"? undefined : [qsTr("Video files") + " (*." + fileDialog.extensions.concat(fileDialog.extensions.map(x => x.toUpperCase())).join(" *.") + ")"];
        type: "video";
        fileMode: FileDialog.OpenFiles;
        onAccepted: {
            // On Android the JNI bridge (urls_opened -> pendingPickerCallback)
            // delivers the picked URIs because Qt 6.7.3's SAF parser fails on
            // MIUI; suppress this branch to avoid duplicate dispatch on
            // non-MIUI Android (where both paths fire).
            if (Qt.platform.os === "android") return;
            dt.loadFiles(selectedFiles);
        }
        onRejected: { if (Qt.platform.os === "android") window.pendingPickerCallback = null; }
    }

    QQD.FolderDialog {
        id: mobileAddFolderDialog;
        title: qsTr("Choose folder")
        onAccepted: {
            if (Qt.platform.os === "android") return; // urls_opened handles it
            filesystem.folder_access_granted(selectedFolder);
            Qt.callLater(filesystem.save_allowed_folders);
            dt.loadFiles([selectedFolder]);
        }
        onRejected: { if (Qt.platform.os === "android") window.pendingPickerCallback = null; }
    }

    QQD.FolderDialog {
        id: mobileFolderLocationDialog;
        title: qsTr("Choose folder")
        onAccepted: if (Qt.platform.os !== "android") root.acceptMobileFolderLocation([selectedFolder]);
        onRejected: { root.mobileFolderLocationCallback = null; if (Qt.platform.os === "android") window.pendingPickerCallback = null; }
    }
    FileDialog {
        id: mobileGyroFilesDialog;
        title: qsTranslate("MobileWorkspace", "Add gyroscope data")
        fileMode: FileDialog.OpenFiles;
        nameFilters: [qsTranslate("MobileWorkspace", "Gyroscope data") + " (*_mix.bin)"];
        type: "motion-data";
        onAccepted: if (Qt.platform.os !== "android") root.addMobileGyroUrls(selectedFiles);
        onRejected: if (Qt.platform.os === "android") window.pendingPickerCallback = null;
    }

    Row {
        id: progressRow;
        y: (window.isMobileLayout? 44 : 55) * dpiScale;
        spacing: 10 * dpiScale;
        x: 10 * dpiScale;
        Column {
            id: topCol;
            spacing: 5 * dpiScale;
            width: parent.parent.width - x - mainBtn.width - 3 * parent.spacing;
            property bool queueProgressUsesJobs: render_queue.queue_progress_uses_jobs;
            property real progress: render_queue.queue_progress;
            property real estimatedRemainingMs: render_queue.estimated_remaining_ms;
            property string queueStatus: render_queue.status;
            property real remainingBaseMs: -1;
            property double remainingBaseTimestamp: 0;
            onProgressChanged: updateTimes();
            onQueueProgressUsesJobsChanged: updateTimes();
            onEstimatedRemainingMsChanged: refreshRemainingEstimate();
            onQueueStatusChanged: refreshRemainingEstimate();
            Component.onCompleted: {
                refreshRemainingEstimate();
            }
            function formatRemainingMs(ms: real): string {
                return ms <= 0? qsTr("0s") : Util.timeToStr(ms / 1000.0);
            }
            function refreshRemainingEstimate(): void {
                const estimate = render_queue.estimated_remaining_ms;
                if (queueStatus == "active" && estimate >= 0) {
                    remainingBaseMs = estimate;
                    remainingBaseTimestamp = Date.now();
                } else {
                    remainingBaseMs = -1;
                    remainingBaseTimestamp = 0;
                }
                updateTimes();
            }
            function currentRemainingMs(): real {
                if (queueStatus != "active" || remainingBaseMs < 0) {
                    return -1;
                }
                return Math.max(1000, remainingBaseMs - (Date.now() - remainingBaseTimestamp));
            }
            function updateTimes(): void {
                const queueActive = queueStatus == "active";
                const progressFrame = queueProgressUsesJobs ? 0 : render_queue.current_frame;
                const endTimestamp = queueProgressUsesJobs ? Date.now() : render_queue.end_timestamp;
                const times = Util.calculateTimesAndFps(progress, progressFrame, render_queue.start_timestamp, endTimestamp);
                if (queueActive && progress >= 0.0 && progress < 1.0) {
                    if (times !== false) {
                        totalTime.elapsed = times[0];
                        if (!queueProgressUsesJobs && times.length > 2) {
                            totalTime.fps = times[2];
                        } else if (queueProgressUsesJobs) {
                            totalTime.fps = 0;
                        }
                    } else {
                        totalTime.elapsed = "---";
                        if (queueProgressUsesJobs) totalTime.fps = 0;
                    }
                    window.reportProgress(progress, "queue");
                } else {
                    window.reportProgress(-1, "queue");
                    totalTime.elapsed = "---";
                    if (queueProgressUsesJobs) totalTime.fps = 0;
                }
                const remainingMs = currentRemainingMs();
                totalTime.remaining = remainingMs >= 0
                    ? formatRemainingMs(remainingMs)
                    : (times !== false && times.length > 1 && progress < 1.0 ? times[1] : (progress >= 1.0? formatRemainingMs(0) : "---"));
            }
            Timer {
                interval: 1000;
                repeat: true;
                running: topCol.queueStatus == "active" && topCol.remainingBaseMs >= 0;
                onTriggered: topCol.updateTimes();
            }

            Item {
                width: parent.width;
                height: (twoLines? 35 : 20) * dpiScale;
                id: totalTime;
                property string elapsed: "---";
                property string remaining: "---";
                property real fps: 0;
                property string fpsText: topCol.queueProgressUsesJobs ? "" : (topCol.progress > 0? qsTr(" @ %1fps").arg(fps.toFixed(1)) : "");
                onWidthChanged: Qt.callLater(totalTime.updateLayout);
                property bool twoLines: false;
                function updateLayout(): void {
                    const totalTextSize = progressText1.width + progressText2.width + progressText3.width + 25 * dpiScale;
                    twoLines = totalTextSize > totalTime.width;
                }

                BasicText {
                    id: progressText1;
                    leftPadding: 0;
                    text: qsTr("Elapsed: %1").arg("<b>" + totalTime.elapsed + "</b>");
                    onWidthChanged: Qt.callLater(totalTime.updateLayout);
                }
                BasicText {
                    id: progressText2;
                    leftPadding: 0;
                    anchors.horizontalCenter: parent.horizontalCenter;
                    textFormat: Text.RichText;
                    text: topCol.queueProgressUsesJobs
                        ? `<b>${(topCol.progress*100).toFixed(2)}%</b> <small>(${render_queue.queue_done_jobs}/${render_queue.queue_total_jobs})</small>`
                        : `<b>${(topCol.progress*100).toFixed(2)}%</b> <small>(${render_queue.current_frame}/${render_queue.total_frames}${totalTime.fpsText})</small>`;
                    y: totalTime.twoLines? progressText1.height + 5 * dpiScale : 0;
                    onWidthChanged: Qt.callLater(totalTime.updateLayout);
                }
                BasicText {
                    id: progressText3;
                    leftPadding: 0;
                    anchors.right: parent.right;
                    text: qsTr("Remaining: %1").arg("<b>" + totalTime.remaining + "</b>");
                    onWidthChanged: Qt.callLater(totalTime.updateLayout);
                }
            }
            QQC.ProgressBar {
                id: pb;
                width: parent.width;
                value: topCol.progress;
            }
        }
        Connections {
            target: render_queue;
            function onAdded(job_id: real): void {
                // Only a successful new raw-file enqueue invalidates the previous match.
                // Edits, presets, rejected duplicates and failed loads do not enter here
                // with a pending raw-file marker.
                if (loader.pendingJobs[job_id] && loader.pendingJobs[job_id].rematch) {
                    root.matchDirty = true;
                }
                delete loader.pendingJobs[job_id];
                // Sort the queue by filename whenever a job actually lands
                // in the model (q.push happens here, not at add_file return).
                // dt.add and r3dSeqLoader can't sort synchronously because
                // add_file is async — the queue is still empty at that point.
                render_queue.sort_jobs_by_filename();
                if (r3dSeqLoader.waiting && r3dSeqLoader.waitingJobId === job_id) {
                    r3dSeqLoader.waiting = false;
                    r3dSeqLoader.waitingJobId = 0;
                    r3dSeqLoader.loadNext();
                }
                loader.updateStatus();
                root.checkBatchDrain();
            }
            function onAdd_skipped(job_id: real, filename: string, reason: string): void {
                // The job was not enqueued (unreadable VideoInfo, or a
                // duplicate of an already-queued input), so add_file emits
                // this instead of added/error. Clear the pending entry
                // (otherwise the loader spinner leaks) and collect the
                // filename for an aggregate notice when the batch drains.
                delete loader.pendingJobs[job_id];
                if (reason === "duplicate") loader.duplicateFiles.push(filename);
                else loader.skippedFiles.push(filename);
                if (r3dSeqLoader.waiting && r3dSeqLoader.waitingJobId === job_id) {
                    r3dSeqLoader.waiting = false;
                    r3dSeqLoader.waitingJobId = 0;
                    r3dSeqLoader.loadNext();
                }
                loader.updateStatus();
                root.checkBatchDrain();
            }
            function onError(job_id: real, text: string, arg: string, callback: string): void {
                if (job_id == render_queue.main_job_id || loader.pendingJobs[job_id]) {
                    if (text.startsWith("access_denied:")) {
                        // macOS TCC: denied output folder — guide to Settings, not a raw error.
                        window.showAccessDeniedDialog(text.substring(14), true);
                    } else {
                        text = getReadableError(qsTr(text).arg(arg));
                        if (text) {
                            // if (text.includes("failed to decode picture"))
                            //     window.advanced.gpudecode.checked = false;
                            messageBox(Modal.Error, text, [ { "text": qsTr("Ok"), clicked: window[callback] } ]);
                        }
                    }
                }
                delete loader.pendingJobs[job_id];
                if (r3dSeqLoader.waiting && r3dSeqLoader.waitingJobId === job_id) {
                    r3dSeqLoader.waiting = false;
                    r3dSeqLoader.waitingJobId = 0;
                    r3dSeqLoader.loadNext();
                }
                loader.updateStatus();
                root.checkBatchDrain();
            }
            function onRender_progress(job_id: real, progress: real, frame: int, total_frames: int, finished: bool, start_time: real, is_conversion: bool): void {
                if (job_id == render_queue.main_job_id) {
                    window.videoArea.videoLoader.active = !finished;
                    window.videoArea.videoLoader.currentFrame = frame;
                    window.videoArea.videoLoader.totalFrames = total_frames;
                    window.videoArea.videoLoader.additional = "";
                    window.videoArea.videoLoader.text = window.videoArea.videoLoader.active? (is_conversion? qsTr("Converting to %1 %2...").arg(window.advanced.r3dConvertFormat.currentText) : qsTr("Rendering %1...")) : "";
                    window.videoArea.videoLoader.progress = window.videoArea.videoLoader.active? progress : -1;
                    window.videoArea.videoLoader.cancelable = true;
                    window.videoArea.videoLoader.startTime = start_time;

                    if (total_frames > 0 && finished) {
                        render_queue.main_job_id = 0;
                        const folder = render_queue.get_job_output_folder(job_id);
                        const filename = render_queue.get_job_output_filename(job_id);
                        let options = [];
                        if (Qt.platform.os != "ios" && !(window.exportSettings.exportTrimsSeparately.checked && window.videoArea.timeline.trimRanges.length > 1)) {
                            options.push({ text: qsTr("Open rendered file"), clicked: () => filesystem.open_file_externally(filesystem.get_file_url(folder, filename, false)) });
                        }
                        if (Qt.platform.os != "android" && Qt.platform.os != "ios") {
                            options.push({ text: qsTr("Open file location"), clicked: () => filesystem.open_file_externally(folder) });
                        }
                        options.push({ text: qsTr("Ok") });

                        messageBox(Modal.Success, qsTr("Rendering completed. The file was written to: %1.").arg("<br><b>" + filesystem.display_folder_filename(folder, filename) + "</b>"), options);
                    }
                }
            }
            function onConvert_format(job_id: real, format: string, supported: string, candidate: string): void {
                if (job_id == render_queue.main_job_id) {
                    let buttons = supported.split(",").map(f => ({
                        text: f,
                        accent: f.toLowerCase() == candidate,
                        clicked: () => {
                            render_queue.set_pixel_format(job_id, f);
                            render_queue.render_job(job_id);
                        }
                    }));
                    buttons.push({
                        text: qsTr("Render using CPU"),
                        accent: candidate == '',
                        clicked: () => {
                            render_queue.set_pixel_format(job_id, "cpu");
                            render_queue.render_job(job_id);
                        }
                    });
                    buttons.push({
                        text: qsTr("Cancel"),
                        clicked: () => {
                            // Cancel the export entirely: drop the main-preview job
                            // so the app returns to its pre-export state.
                            render_queue.remove(job_id);
                            render_queue.main_job_id = 0;
                        }
                    });

                    messageBox(Modal.Question, qsTr("GPU encoder doesn't support the pixel format %1.").arg(format), buttons);
                }
                delete loader.pendingJobs[job_id];
                loader.updateStatus();
            }
            function onEncoder_initialized(job_id: real, encoder_name: string): void {

            }
            function onRequest_close(): void {
                main_window.closeConfirmed = true;
                Qt.callLater(Qt.quit);
            }
        }

        Button {
            id: mainBtn;
            accent: true;
            visible: !window.isSimpleMode;
            property string status: render_queue.status;
            property var statuses: ({
                "stopped": [qsTr("Start exporting"), "play",  styleAccentColor, "start"],
                "paused":  [qsTr("Resume"),          "play",  "#70e574",        "resume"],
                "active":  [qsTr("Pause"),           "pause", "#f6a00b",        "pause"],
            })
            text: statuses[status][0];
            iconName: statuses[status][1];
            accentColor: statuses[status][2];
            icon.width: 15 * dpiScale;
            icon.height: 15 * dpiScale;
            height: 28 * dpiScale;
            leftPadding: 8 * dpiScale;
            rightPadding: 8 * dpiScale;
            topPadding: 3 * dpiScale;
            bottomPadding: 3 * dpiScale;
            font.pixelSize: 12 * dpiScale;
            anchors.verticalCenter: parent.verticalCenter;
            Component.onCompleted: contentItem.children[1].elide = Text.ElideNone;
            clip: true;
            Ease on implicitWidth { }
            Behavior on accentColor { ColorAnimation { duration: 700; easing.type: Easing.OutExpo; } }
            onClicked: {
                if (status === "stopped" && (render_queue.export_project === 0 || render_queue.export_project === 4) && render_queue.has_crm_proxy_jobs()) {
                    window.showCanonCrmProjectOnlyMessage();
                    return;
                }
                if (status === "stopped") {
                    window.runQueueOutputAction(function() { render_queue.start(); });
                } else {
                    render_queue[statuses[status][3]]();
                }
            }
        }
    }

    Item {
        id: gyroFilesPanel;
        objectName: "queueGyroFiles";
        x: 10 * dpiScale;
        anchors.top: progressRow.bottom;
        anchors.topMargin: visible ? 5 * dpiScale : 0;
        width: parent.width - 20 * dpiScale;
        visible: root.visibleGyroFilesInfo.length > 0;
        height: visible ? gyroSummary.height + gyroFileList.height : 0;
        property bool expanded: false;
        readonly property var counts: {
            let pending = 0;
            for (const info of root.visibleGyroFilesInfo) {
                if (!info.parsed) pending++;
            }
            return { pending: pending };
        }
        onVisibleChanged: if (!visible) expanded = false;

        QQC.ItemDelegate {
            id: gyroSummary;
            objectName: "queueGyroSummary";
            width: parent.width;
            height: summaryColumn.implicitHeight + 16 * dpiScale;
            leftPadding: 10 * dpiScale;
            rightPadding: 10 * dpiScale;
            topPadding: 8 * dpiScale;
            bottomPadding: 8 * dpiScale;
            text: qsTranslate("MobileWorkspace", "Gyroscope data") + " · " + root.visibleGyroFilesInfo.length;
            contentItem: Column {
                id: summaryColumn;
                spacing: 4 * dpiScale;
                BasicText {
                    width: parent.width;
                    leftPadding: 0;
                    textFormat: Text.PlainText;
                    text: (gyroFilesPanel.expanded ? "▾  " : "▸  ") + gyroSummary.text;
                    font.bold: true;
                    elide: Text.ElideRight;
                }
                BasicText {
                    width: parent.width;
                    leftPadding: 0;
                    visible: text.length > 0;
                    textFormat: Text.PlainText;
                    text: {
                        let parts = [];
                        if (gyroFilesPanel.counts.pending) parts.push(qsTranslate("MobileWorkspace", "Reading…") + " (" + gyroFilesPanel.counts.pending + ")");
                        return parts.join(" · ");
                    }
                    color: styleTextColor;
                    wrapMode: Text.Wrap;
                }
            }
            background: Rectangle {
                color: styleButtonColor;
                opacity: gyroSummary.hovered || gyroSummary.activeFocus ? 0.6 : 0.3;
                radius: 4 * dpiScale;
            }
            onClicked: gyroFilesPanel.expanded = !gyroFilesPanel.expanded;
        }

        ListView {
            id: gyroFileList;
            objectName: "queueGyroFileList";
            y: gyroSummary.height;
            width: parent.width;
            height: gyroFilesPanel.visible && gyroFilesPanel.expanded ? Math.min(contentHeight, 180 * dpiScale, root.height * 0.25) : 0;
            visible: height > 0;
            clip: true;
            boundsBehavior: Flickable.StopAtBounds;
            model: root.visibleGyroFilesInfo;
            QQC.ScrollIndicator.vertical: QQC.ScrollIndicator { }
            delegate: Item {
                required property var modelData;
                required property int index;
                width: gyroFileList.width;
                height: 32 * dpiScale;
                Rectangle {
                    x: 10 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    width: 4 * dpiScale;
                    height: 16 * dpiScale;
                    radius: 2 * dpiScale;
                    color: root.gyroColors[root.gyroFilesInfo.indexOf(root.visibleGyroFilesInfo[index]) % root.gyroColors.length];
                }
                BasicText {
                    x: 22 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    width: Math.max(0, gyroFileState.x - x - 10 * dpiScale);
                    leftPadding: 0;
                    textFormat: Text.PlainText;
                    text: modelData.filename || "";
                    elide: Text.ElideMiddle;
                }
                BasicText {
                    id: gyroFileState;
                    anchors.right: parent.right;
                    anchors.rightMargin: 10 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    width: Math.min(implicitWidth, parent.width * 0.5);
                    leftPadding: 0;
                    textFormat: Text.PlainText;
                    text: !modelData.parsed ? qsTranslate("MobileWorkspace", "Reading…")
                        : modelData.duration_ms > 0 ? Util.timeToStr(modelData.duration_ms / 1000) : "—";
                    color: styleTextColor;
                    elide: Text.ElideRight;
                }
                MouseArea {
                    anchors.fill: parent;
                    acceptedButtons: Qt.NoButton;
                    hoverEnabled: true;
                    ToolTip {
                        visible: parent.containsMouse;
                        text: (modelData.path || modelData.filename || "") + "\n" + gyroFileState.text;
                    }
                }
            }
        }
    }

    // T7: Pairing mode banner
    Rectangle {
        id: pairingBanner;
        x: 10 * dpiScale;
        anchors.top: gyroFilesPanel.bottom;
        anchors.topMargin: 5 * dpiScale;
        width: parent.width - 20 * dpiScale;
        height: 0;
        visible: height > 0;
        clip: true;
        Ease on height { }
        color: styleAccentColor;
        radius: 4 * dpiScale;
        Row {
            anchors.centerIn: parent;
            spacing: 8 * dpiScale;
            BasicText {
                text: qsTr("Pairing: %1 — Click a video to pair").arg("<b>" + root.pairingGyroFilename + "</b>");
                color: styleTextColorOnAccent;
                font.pixelSize: 12 * dpiScale;
                anchors.verticalCenter: parent.verticalCenter;
            }
            LinkButton {
                text: qsTr("Cancel");
                textColor: styleTextColorOnAccent;
                font.pixelSize: 12 * dpiScale;
                anchors.verticalCenter: parent.verticalCenter;
                onClicked: {
                    render_queue.exit_pairing_mode();
                    root.pairingGyroIndex = -1;
                    root.pairingGyroFilename = "";
                }
            }
        }
    }

    // T10: Match warning message
    Rectangle {
        id: matchWarningBar;
        x: 10 * dpiScale;
        anchors.top: pairingBanner.bottom;
        anchors.topMargin: root.matchWarning.length > 0 ? 5 * dpiScale : 0;
        width: parent.width - 20 * dpiScale;
        height: root.matchWarning.length > 0 ? 28 * dpiScale : 0;
        visible: height > 0;
        clip: true;
        Ease on height { }
        color: "#40f6a00b";
        border.color: "#f6a00b";
        border.width: 1;
        radius: 4 * dpiScale;
        Row {
            anchors.centerIn: parent;
            spacing: 8 * dpiScale;
            BasicText {
                text: root.matchWarning;
                color: "#f6a00b";
                font.pixelSize: 12 * dpiScale;
                anchors.verticalCenter: parent.verticalCenter;
            }
            LinkButton {
                text: "✕";
                textColor: "#f6a00b";
                font.pixelSize: 12 * dpiScale;
                anchors.verticalCenter: parent.verticalCenter;
                onClicked: root.matchWarning = "";
            }
        }
    }

    ListView {
        id: lv;
        anchors.left: parent.left;
        anchors.leftMargin: 10 * dpiScale;
        anchors.right: parent.right;
        anchors.rightMargin: 10 * dpiScale;
        anchors.top: matchWarningBar.bottom;
        anchors.topMargin: 5 * dpiScale;
        anchors.bottom: multiSelectBar.visible ? multiSelectBar.top : parent.bottom;
        anchors.bottomMargin: multiSelectBar.visible ? 5 * dpiScale : (window.isMobileLayout? 10 : 30) * dpiScale;
        clip: true;
        model: render_queue.queue;
        // [queue-lifecycle T1] Historical restore timer and save connections were removed.
        // [T20] Spacing is handled inside delegates so same-gyro color bars can stay continuous.
        spacing: 0;
        onCountChanged: root.requestQueueLayout();
        onContentYChanged: root.updateDragSelectionFromViewY(root._dragSelectViewY);
        QQC.ScrollIndicator.vertical: QQC.ScrollIndicator { }

        // Autoscroll while drag-selecting: when the cursor / finger nears the top or
        // bottom edge of the visible region, advance contentY so the selection range
        // can extend past the viewport. onContentYChanged then re-runs the selection
        // recompute against the updated viewport, no extra wiring needed.
        Timer {
            id: autoScrollTimer;
            interval: 16;
            repeat: true;
            running: root._dragSelecting;
            onTriggered: {
                if (root._dragSelectViewY < 0) return;
                const edge = 40 * dpiScale;
                const speed = 6 * dpiScale;
                if (root._dragSelectViewY < edge) {
                    lv.contentY = Math.max(lv.originY, lv.contentY - speed);
                } else if (root._dragSelectViewY > lv.height - edge) {
                    const maxY = Math.max(lv.originY, lv.contentHeight - lv.height + lv.originY);
                    lv.contentY = Math.min(maxY, lv.contentY + speed);
                }
            }
        }

        // [queue-lifecycle T3] Manual drag-reorder state was removed.
        property bool isDragging: false  // Kept as a constant for external references in VideoArea.qml.
        delegate: Item {
            // https://doc.qt.io/qt-6/qtquick-tutorials-dynamicview-dynamicview3-example.html
            // [T20] Inner spacing: no spacing inside a matched gyro group, 5px otherwise.
            property real delegateSpacing: (dlg.isMatched && dlg.sameGyroAsNext) ? 0 : 5 * dpiScale
            property bool showProgressColumn: !window.isMobileLayout && !dlg.isFinished && !dlg.isSkipped
            property real progressColumnWidth: showProgressColumn ? Math.max(200 * dpiScale, progressText.implicitWidth, time.implicitWidth) : 0
            property real progressColumnGap: 10 * dpiScale
            property real trailingControlsWidth: btnsRow.width + (showProgressColumn ? progressColumnWidth + progressColumnGap : 0)
            property real textRightLimit: Math.max(0, innerItm.width - trailingControlsWidth)
            // simple-mode-ux-overhaul: basicTextSize grows from 12 to 14, so bump the minimum
            // content height to keep stab/lens/gyro rows from clipping when text overflows.
            property real delegateContentHeight: Math.max(
                (window.isSimpleMode && !window.isMobileLayout ? 86 : 70) * dpiScale,
                Math.max(textColumn.implicitHeight, textColumn.childrenRect.height, textColumn.height) + 20 * dpiScale,
                showProgressColumn ? Math.max(progressColumn.implicitHeight, progressColumn.childrenRect.height, progressColumn.height) + 20 * dpiScale : 0,
                btnsRow.height + 20 * dpiScale
            )
            implicitHeight: delegateContentHeight + 2*innerItm.y + messageAreaParent.height + delegateSpacing;
            height: implicitHeight;
            onImplicitHeightChanged: root.requestQueueLayout();
            onWidthChanged: root.requestQueueLayout();
            width: parent? parent.width : 0;
            id: dlg;
            property int jobId: job_id;
            property bool isSelected: !!root.selectedJobs[job_id];
            property var displayParams: { root.matchVersion; try { return JSON.parse(render_queue.get_job_display_params(job_id)); } catch(e) { return {}; } }
            property real progress: current_frame / total_frames;
            property bool isFinished: current_frame >= total_frames && total_frames > 0;
            property bool isError: error_string.length > 0 && !isQuestion && !isInfo;
            property bool isInfo: error_string == "uses_cpu";
            property bool isQuestion: error_string.startsWith("convert_format:") || error_string.startsWith("file_exists:");
            // queue-optical-analysis: the render worker analyzes the job before the export
            property bool isAnalyzing: processing_phase === "optical";
            property bool isProcessing: (processing_progress > 0.0 && processing_progress < 1.0) || isAnalyzing;
            property real shownProcessingProgress: isAnalyzing ? optical_progress : processing_progress;
            property bool isSkipped: skip_reason.length > 0;
            property string skipReason: skip_reason;
            // plugin-only-export-gate: static per-job flag (derived from the
            // filename at add time), drives the "Plugin only" badge.
            property bool pluginOnly: render_queue.is_job_plugin_only(job_id);
            property string errorString: error_string;
            property real basicTextSize: (window.isMobileLayout? 10 : (window.isSimpleMode ? 14 : 12)) * dpiScale;
            property var syncStatus: { try { return sync_status ? JSON.parse(sync_status) : { color: "none" }; } catch(e) { return { color: "none" }; } }
            property string syncColor: syncStatus.color || "none"
            property bool syncDonePending: syncColor === "done_pending"
            property bool hasSyncStatus: syncColor === "green" || syncColor === "yellow" || syncDonePending
            property bool isInProgress: (!isFinished && !isError && !isSkipped && !isQuestion && total_frames > 0) && (current_frame > 0 || isProcessing || syncDonePending);
            property bool canStopProgress: isInProgress && !syncDonePending
            property bool canResetStatus: isError || isFinished || isQuestion || isSkipped
            function isDonePendingJob(id) {
                root.syncStatusVersion;
                try {
                    const status = JSON.parse(render_queue.get_batch_sync_status_json(id));
                    return (status.color || "none") === "done_pending";
                } catch(e) {
                    return false;
                }
            }

            // T5: Match status for this delegate.
            // [T19] matchVersion forces re-evaluation when match results change.
            property var matchStatus: { root.matchVersion; return root.hasGyroFiles ? JSON.parse(render_queue.get_match_status_json(job_id)) : ({status: "none"}); }
            property string matchState: matchStatus.status || "none"
            property int matchGyroIndex: matchStatus.gyro_index !== undefined && matchStatus.gyro_index !== null ? matchStatus.gyro_index : -1
            property color matchColor: matchGyroIndex >= 0 ? root.gyroColors[matchGyroIndex % root.gyroColors.length] : "transparent"
            property string gyroFilename: matchStatus.gyro_filename || ""
            property int manualGyroIndex: { root.matchVersion; return render_queue.get_manual_pair_gyro_index(job_id); }
            // Deep gyro match: -1 when the job has no accepted deep match.
            property int deepMatchGyroIndex: { root.matchVersion; return root.hasGyroFiles ? render_queue.get_deep_match_gyro_index(job_id) : -1; }
            // [queue-gyro-column T8, T14] Dual display mode: matched vs. unmatched.
            // isMatched follows the global matchExecuted flag, EXCEPT when the last
            // match produced zero external-file matches (matchAllNoGyro): then stay
            // in unmatched-preview mode so the gyro column keeps showing each loaded
            // gyro file (color + time) and right-click pairing still works. Without
            // this, matchExecuted=true (a match ran) flips every row to matched mode
            // where matchGyroIndex=-1 ⇒ the whole column renders blank.
            // [batch-match-gate-sync-dispatch]
            property bool isMatched: root.matchExecuted && !root.matchAllNoGyro
            property int unmatchedGyroIndex: index < root.visibleGyroFilesInfo.length ? root.gyroFilesInfo.indexOf(root.visibleGyroFilesInfo[index]) : -1
            property int displayGyroIndex: isMatched ? matchGyroIndex : unmatchedGyroIndex
            property color statusAccentColor: isSkipped ? root.skippedStatusColor
                : hasSyncStatus ? (syncColor === "green" ? root.finishedStatusColor : (syncDonePending ? root.pendingSyncStatusColor : root.manualStatusColor))
                : isFinished ? root.finishedStatusColor
                : isError ? root.errorStatusColor
                : isQuestion ? styleAccentColor
                : "transparent"
            // [T15] Adjacent same-gyro state is computed in Rust to avoid QML binding timing issues.
            // [T22] Read sameGyro state from a cache built after matching.
            property bool sameGyroAsPrev: { root.matchVersion; return root.matchExecuted && render_queue.get_cached_same_gyro_prev(job_id); }
            property bool sameGyroAsNext: { root.matchVersion; return root.matchExecuted && render_queue.get_cached_same_gyro_next(job_id); }
            onProgressChanged: {
                const times = Util.calculateTimesAndFps(progress, current_frame, start_timestamp);
                if (times !== false) {
                    time.elapsed = times[0];
                    time.remaining = times[1];
                    if (times.length > 2) time.fps = times[2];
                    if (start_timestamp_frame > 0 && start_timestamp2 > 0) {
                        const progress2 = (current_frame - start_timestamp_frame) / (total_frames - start_timestamp_frame);
                        const avgTimes = Util.calculateTimesAndFps(progress2, current_frame - start_timestamp_frame, start_timestamp2);
                        if (avgTimes !== false) {
                            time.remaining = avgTimes[1];
                            if (avgTimes.length > 2) time.fps = avgTimes[2];
                        }
                    }
                } else {
                    time.elapsed = "";
                }
            }
            onErrorStringChanged: {
                if (job_id == render_queue.main_job_id && error_string == "uses_cpu") {
                    window.videoArea.videoLoader.infoMessage.type = InfoMessage.Warning;
                    window.videoArea.videoLoader.infoMessage.text = window.getReadableError(error_string);
                    window.videoArea.videoLoader.infoMessage.show = true;
                }
            }

            // [queue-lifecycle T3] Drag-reorder support was removed.
            // T7: Lower opacity for already-paired items when in pairing mode.
            opacity: (root.pairingGyroIndex >= 0 && dlg.matchState === "Matched" ? 0.5 : 1);
            Ease on opacity { }

            ContextMenuMouseArea {
                id: rowContextArea;
                // Do not cover the checkbox column. A parent MouseArea that anchors.fills
                // the row would grab pointer events away from the checkbox column's
                // DragHandler / TapHandler. Anchoring left to checkboxCol.right gives the
                // checkbox column an independent hit region.
                anchors.fill: undefined;
                anchors.left: checkboxCol.right;
                anchors.right: parent.right;
                anchors.top: parent.top;
                anchors.bottom: parent.bottom;
                acceptedButtons: Qt.LeftButton | Qt.RightButton;
                hoverEnabled: true;
                onContextMenu: (isHold, x, y) => contextMenu.popup(dlg, x, y)

                // Mobile single-finger long-press → context menu. The
                // ContextMenuMouseArea's internal TapHandler can't see this
                // event because acceptedButtons above includes LeftButton, so
                // the outer MouseArea grabs single-touch first. We drive a
                // manual timer from the MouseArea's own onPressed/onReleased
                // here. Gated to mobile so desktop input keeps the existing
                // onContextMenu (right-click) path untouched.
                property real _lpStartX: 0;
                property real _lpStartY: 0;
                Timer {
                    id: rowLongPressTimer;
                    interval: 600;
                    onTriggered: {
                        // The list may have stolen the touch grab (delivered as
                        // onCanceled) or still be scrolling; never pop the menu
                        // mid-scroll.
                        if (lv.moving || lv.dragging) return;
                        contextMenu.popup(dlg, rowContextArea._lpStartX, rowContextArea._lpStartY);
                    }
                }

                onPressed: (mouse) => {
                    // Pairing mode is triggered on press (not click) so it fires before
                    // any potential drag-reorder swallows the gesture.
                    if (root.pairingGyroIndex >= 0 && mouse.button === Qt.LeftButton) {
                        render_queue.manual_set_calibration_pair(job_id, root.pairingGyroIndex);
                        render_queue.exit_pairing_mode();
                        root.pairingGyroIndex = -1;
                        root.pairingGyroFilename = "";
                        return;
                    }
                    if (Qt.platform.os === "android" || Qt.platform.os === "ios") {
                        rowContextArea._lpStartX = mouse.x;
                        rowContextArea._lpStartY = mouse.y;
                        rowLongPressTimer.restart();
                    }
                }
                onReleased: rowLongPressTimer.stop();
                // Grab-steal by the ListView's Flickable is delivered as
                // onCanceled (not onReleased), after which no positionChanged
                // arrives either — without this the timer keeps running and
                // pops the menu mid-scroll.
                onCanceled: rowLongPressTimer.stop();
                onPositionChanged: (mouse) => {
                    if (!rowLongPressTimer.running) return;
                    const dx = mouse.x - rowContextArea._lpStartX;
                    const dy = mouse.y - rowContextArea._lpStartY;
                    if (dx*dx + dy*dy > 18*18) rowLongPressTimer.stop();
                }
                onClicked: (mouse) => {
                    // Selection on the row body mirrors the checkbox column:
                    //   plain click  → toggle
                    //   Shift+click  → range select anchored at the last plain click
                    //   Ctrl+click   → toggle (explicit alias)
                    // Use onClicked instead of onPressed: a drag suppresses onClicked,
                    // so starting a drag does not first toggle the anchor row. (Drag
                    // itself is only wired in the checkbox column.)
                    if (mouse.button !== Qt.LeftButton) return;
                    if (root.pairingGyroIndex >= 0) return;
                    root.handleSelectionClick(job_id, index, mouse.modifiers);
                }
            }
            Component {
                id: gyroPairActionComponent;
                Action {
                    property int gyroIdx: -1
                }
            }

            // simple-mode-ux-overhaul Part 11: dynamically-popped Menu for the
            // "Change lens group" Action. Created on demand (Action.onTriggered)
            // and popped via Menu.popup(); destroys itself on close.
            Component {
                id: changeLensGroupPopupComponent;
                Menu {
                    id: lensPopup;
                    width: 300 * dpiScale;
                    function lensSlotLabel(idx: int): string {
                        try {
                            const cfgs = JSON.parse(controller.lens_group_config || "[]");
                            const stats = JSON.parse(controller.lens_group_status || "[]");
                            const cfg = cfgs[idx] || {};
                            const stat = stats[idx] || {};
                            const ov = (dlg.displayParams && typeof dlg.displayParams.lens_index_override === "number") ? dlg.displayParams.lens_index_override : -1;
                            let prefix = "";
                            const isOverridden = (ov === idx);
                            const isTelemetryUsed = !!stat.used;
                            if (isTelemetryUsed && isOverridden) prefix = "●★ ";
                            else if (isOverridden) prefix = "★ ";
                            else if (isTelemetryUsed) prefix = "● ";
                            let focal = "";
                            if (cfg.focal_length_mm && cfg.focal_length_mm > 0) {
                                focal = " " + (+cfg.focal_length_mm).toFixed(1) + "mm";
                            } else if (stat.has_auto_focus && stat.auto_focus_length_mm > 0) {
                                focal = " " + (+stat.auto_focus_length_mm).toFixed(1) + "mm";
                            }
                            let anamorphic = "";
                            if (cfg.anamorphic_enabled) {
                                if (cfg.preset_id) {
                                    anamorphic = " · " + (cfg.preset_id);
                                } else if (cfg.squeeze_ratio && cfg.squeeze_ratio > 1.0) {
                                    const dir = (cfg.squeeze_direction === "vertical") ? "V" : "H";
                                    anamorphic = " · " + (+cfg.squeeze_ratio).toFixed(2).replace(/\.?0+$/, "") + "x-" + dir;
                                }
                            }
                            return prefix + "L" + (idx + 1) + focal + anamorphic;
                        } catch (e) {
                            return "L" + (idx + 1);
                        }
                    }
                    Component.onCompleted: {
                        for (let i = 0; i < 6; ++i) {
                            const action = gyroPairActionComponent.createObject(lensPopup, {
                                text: lensSlotLabel(i),
                                gyroIdx: i
                            });
                            if (!action) continue;
                            action.triggered.connect(function() {
                                const ids = (root.selectedCount > 1 && root.selectedJobs[job_id])
                                    ? Object.keys(root.selectedJobs).map(Number)
                                    : [job_id];
                                render_queue.set_job_lens_index_override(
                                    JSON.stringify(ids),
                                    JSON.stringify(action.gyroIdx)
                                );
                                root.matchVersion++;
                            });
                            lensPopup.addAction(action);
                        }
                    }
                    onClosed: lensPopup.destroy(500);
                }
            }

            // simple-mode-ux-overhaul: framerate input modal for the
            // "Change framerate" context menu action. Mirrors the old Stabilization-
            // panel batch field (0 = unchanged); writes via batch_update_params so
            // single-job and multi-select share the same path.
            Component {
                id: framerateDialogComponent;
                Modal {
                    id: framerateDialog;
                    property var jobIds: [];
                    property real initialValue: 0;
                    iconType: Modal.Question;
                    text: qsTr("Frame rate (0=unchanged)");
                    buttons: [qsTr("OK"), qsTr("Cancel")];
                    accentButton: 0;
                    NumberField {
                        id: framerateDialogField;
                        width: 200 * dpiScale;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        value: framerateDialog.initialValue > 0 ? framerateDialog.initialValue : 0;
                        defaultValue: 0;
                        from: 0; to: 240;
                        unit: "fps";
                        precision: 3;
                    }
                    onClicked: (idx, dontShowAgain) => {
                        if (idx === 0) {
                            const v = framerateDialogField.value;
                            // 0 = "unchanged" — match App.qml::applyBatchParams behavior.
                            if (v > 0) {
                                const params = { framerate: v };
                                render_queue.batch_update_params(
                                    JSON.stringify(framerateDialog.jobIds),
                                    JSON.stringify(params)
                                );
                                // Kick the queue display refresh the same way
                                // batchUpdate does in App.qml.
                                root.matchVersion++;
                            }
                        }
                        framerateDialog.close();
                    }
                }
            }

            // focal-length-user-override: focal length input modal for the
            // "Change focal length" context menu action (Manual edit OFF only).
            // Writes the job-level focal override via set_job_focal_length_override;
            // Cancel is a strict no-op. Mirrors framerateDialogComponent above.
            Component {
                id: focalLengthDialogComponent;
                Modal {
                    id: focalLengthDialog;
                    property var jobIds: [];
                    property real initialValue: 0;
                    iconType: Modal.Question;
                    text: qsTr("Focal length (mm)");
                    buttons: [qsTr("OK"), qsTr("Cancel")];
                    accentButton: 0;
                    NumberField {
                        id: focalLengthDialogField;
                        width: 200 * dpiScale;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        value: focalLengthDialog.initialValue > 0 ? focalLengthDialog.initialValue : 0;
                        defaultValue: 0;
                        from: 0; to: 1200;
                        unit: "mm";
                        precision: 1;
                    }
                    onClicked: (idx, dontShowAgain) => {
                        if (idx === 0) {
                            const v = focalLengthDialogField.value;
                            // Below MANUAL_FOCAL_LENGTH_MIN_MM (5mm) the Rust side
                            // rejects the value as a placeholder; skip the call so
                            // an untouched dialog stays a no-op.
                            if (v >= 5) {
                                render_queue.set_job_focal_length_override(
                                    JSON.stringify(focalLengthDialog.jobIds),
                                    v
                                );
                                root.matchVersion++;
                            }
                        }
                        focalLengthDialog.close();
                    }
                }
            }

            Menu {
                id: contextMenu;
                font.pixelSize: 11.5 * dpiScale;
                // Hidden in simple mode: right-click single-job render bypasses the
                // guided bottom-bar stabilize flow. Menu.MenuItem instead of a bare
                // Action because Action lacks the `visible` property.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    icon.name: "video";
                    text: qsTr("Render now");
                    visible: !window.isSimpleMode;
                    height: visible ? implicitHeight : 0;
                    enabled: !isFinished && !isInProgress;
                    onTriggered: {
                        // [queue-render-skip] Skipped 状态先重置再渲染
                        if (isSkipped) render_queue.reset_job(job_id);
                        render_queue.render_job(job_id);
                    }
                }
                Action {
                    iconName: "play";
                    text: qsTr("Play");
                    enabled: !isInProgress;
                    onTriggered: {
                        // Part B fix E: also mark this job as selected so
                        // LensGroupConfig.batchScope kicks in and the
                        // per-job hint + "Apply globally" button appear in
                        // the main view editor.
                        root.setSelectedJobs({ [job_id]: true }, job_id);
                        const data = render_queue.get_gyroflow_data(job_id);
                        if (data) {
                            window.videoArea.loadGyroflowData(JSON.parse(data), job_id);
                        }
                        root.shown = false;
                    }
                }
                // [queue-lifecycle T3] Manual "Move up" / "Move down" actions were removed.
                // [simple-mode-default-match-then-sync 10.2] The combined "Stop"/"Reset status"
                // Action was removed: per-job stop/restart now lives in the in-row btnsRow
                // controls, and a global reset-all lives next to the Clear render queue button.
                // simple-mode-ux-overhaul: per-job framerate override.
                // Replaces the Stabilization-panel batch-only field — now works for
                // single jobs too, and the dialog gets reused for multi-select.
                Action {
                    text: qsTr("Change framerate");
                    enabled: !isInProgress;
                    onTriggered: {
                        const ids = (root.selectedCount > 1 && root.selectedJobs[job_id])
                            ? Object.keys(root.selectedJobs).map(Number)
                            : [job_id];
                        const initial = (dlg.displayParams && dlg.displayParams.framerate) || 0;
                        const dialog = framerateDialogComponent.createObject(window, {
                            "jobIds": ids,
                            "initialValue": initial
                        });
                        if (dialog) dialog.opened = true;
                    }
                }
                // simple-mode-ux-overhaul: per-job lens index override, Manual edit ONLY.
                // Use the Menu's own styled MenuItem so it matches the sibling Action
                // items: a bare QQC.MenuItem skips the Menu delegate and renders the
                // Controls default indicator column (leading blank space). MenuItem keeps
                // the `visible` property a bare Action lacks. Disabled for Calibration jobs.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    text: qsTr("Change lens group");
                    visible: controller.lens_group_manual_edit;
                    height: visible ? implicitHeight : 0;
                    enabled: !isInProgress && dlg.matchState !== "CalibrationPair";
                    onTriggered: {
                        const popup = changeLensGroupPopupComponent.createObject(window);
                        if (popup) popup.popup();
                    }
                }
                // focal-length-user-override: per-job focal override, Manual edit
                // OFF only (mutually exclusive with "Change lens group" above).
                // Metadata focal lengths can be wrong (user-set focal in camera,
                // lens reporting bad data) — this is the correction entry point.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    text: qsTr("Change focal length");
                    visible: !controller.lens_group_manual_edit;
                    height: visible ? implicitHeight : 0;
                    enabled: !isInProgress && dlg.matchState !== "CalibrationPair";
                    onTriggered: {
                        const ids = (root.selectedCount > 1 && root.selectedJobs[job_id])
                            ? Object.keys(root.selectedJobs).map(Number)
                            : [job_id];
                        const hasOverride = dlg.displayParams
                            && typeof dlg.displayParams.focal_length_override === "number";
                        const initial = hasOverride
                            ? dlg.displayParams.focal_length_override
                            : ((dlg.displayParams && dlg.displayParams.focal_length) || 0);
                        const dialog = focalLengthDialogComponent.createObject(window, {
                            "jobIds": ids,
                            "initialValue": initial
                        });
                        if (dialog) dialog.opened = true;
                    }
                }
                // focal-length-user-override: "Restore auto focal length" — only
                // rendered while a focal override exists on this job.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    text: qsTr("Restore auto focal length");
                    visible: !controller.lens_group_manual_edit
                        && dlg.displayParams
                        && typeof dlg.displayParams.focal_length_override === "number";
                    height: visible ? implicitHeight : 0;
                    enabled: !isInProgress && dlg.matchState !== "CalibrationPair";
                    onTriggered: {
                        const ids = (root.selectedCount > 1 && root.selectedJobs[job_id])
                            ? Object.keys(root.selectedJobs).map(Number)
                            : [job_id];
                        render_queue.clear_job_focal_length_override(JSON.stringify(ids));
                        root.matchVersion++;
                    }
                }
                // focal-length-user-override: "Restore auto lens group" — clears
                // lens_index_override back to the telemetry-derived group. Fills
                // the clear entry the Change-lens-group menu never had.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    text: qsTr("Restore auto lens group");
                    visible: controller.lens_group_manual_edit
                        && dlg.displayParams
                        && typeof dlg.displayParams.lens_index_override === "number";
                    height: visible ? implicitHeight : 0;
                    enabled: !isInProgress && dlg.matchState !== "CalibrationPair";
                    onTriggered: {
                        const ids = (root.selectedCount > 1 && root.selectedJobs[job_id])
                            ? Object.keys(root.selectedJobs).map(Number)
                            : [job_id];
                        render_queue.set_job_lens_index_override(JSON.stringify(ids), "null");
                        root.matchVersion++;
                    }
                }
                // [simple-mode-default-match-then-sync 10.1] The "Pair with Gyro" manual-pairing
                // sub-menu was removed (matching is automatic via the main action plus deep match).
                // gyroPairActionComponent is intentionally kept — it is still used by
                // deepMatchSubMenu below.
                // Deep gyro match sub-menu (render-queue-deep-gyro-match): single
                // job × one pool gyro file, whole-file coarse offset search.
                // Mirrors the T14 dynamic-Action pattern above.
                Menu {
                    id: deepMatchSubMenu;
                    title: qsTr("Deep match with gyro");
                    enabled: root.hasGyroFiles && root.allGyroParsed && !isInProgress && dlg.matchState !== "CalibrationPair";
                    width: 300 * dpiScale;
                    // Pool-wide search (deep-match-gyro-pool-prelocate):
                    // timestamp-prelocated probe plan over every pool file,
                    // stopping on the first accepted hit. gyroIdx -1 routes
                    // maybeStartDeepMatch/startDeepMatch into the pool entry.
                    Action {
                        text: qsTr("Search all gyro data");
                        onTriggered: root.maybeStartDeepMatch(job_id, -1, input_filename);
                    }
                    property var dynamicGyroActions: []
                    function clearDynamicGyroActions(): void {
                        for (let i = 0; i < dynamicGyroActions.length; ++i) {
                            const action = dynamicGyroActions[i];
                            if (action) {
                                deepMatchSubMenu.removeAction(action);
                                action.destroy();
                            }
                        }
                        dynamicGyroActions = [];
                    }
                    onAboutToShow: {
                        clearDynamicGyroActions();
                        let actions = [];
                        // Add items for each gyro file
                        for (let i = 0; i < root.gyroFilesInfo.length; i++) {
                            const info = root.gyroFilesInfo[i];
                            if (info.error) continue;
                            const label = info.filename + (info.duration_ms ? " (" + (info.duration_ms / 1000).toFixed(1) + "s)" : "");
                            const action = gyroPairActionComponent.createObject(deepMatchSubMenu, {
                                text: label,
                                gyroIdx: i
                            });
                            if (!action)
                                continue;
                            action.triggered.connect(function() {
                                root.maybeStartDeepMatch(job_id, action.gyroIdx, input_filename);
                            });
                            deepMatchSubMenu.addAction(action);
                            actions.push(action);
                        }
                        dynamicGyroActions = actions;
                    }
                    onClosed: clearDynamicGyroActions()
                    Component.onDestruction: clearDynamicGyroActions()
                }
                // [queue-pair-ux] Re-added unpair entry; only for manually paired jobs.
                // Uses Menu.MenuItem (not a bare Action) because it needs `visible` to
                // dynamically show/hide based on whether the job is manually paired.
                // Also shown for deep-matched jobs: unpair_video clears the
                // DeepMatched registry entry along with the gyro data.
                Menu.MenuItem {
                    parentMenu: contextMenu;
                    text: qsTr("Unpair gyro");
                    visible: dlg.manualGyroIndex >= 0 || dlg.deepMatchGyroIndex >= 0;
                    height: visible ? implicitHeight : 0;
                    enabled: !isInProgress;
                    onTriggered: render_queue.unpair_video(job_id);
                }
            }

            Rectangle {
                anchors.fill: parent;
                color: styleBackground2;
                opacity: 0.2;
                radius: 5 * dpiScale;
                border.width: window.isMobileLayout && !statusBg.shown? 1 * dpiScale : 0;
                border.color: root.queueOutlineColor;
            }
            // Always-visible selection column. TapHandler handles tap (both mouse and touch);
            // DragHandler is restricted to PointerDevice.Mouse so touch drags fall through to
            // the ListView's Flickable and scroll the list instead of hijacking into drag-select.
            Item {
                id: checkboxCol;
                width: 32 * dpiScale;
                anchors.left: parent.left;
                anchors.top: parent.top;
                anchors.bottom: parent.bottom;
                z: 10;

                CheckBox {
                    anchors.verticalCenter: parent.verticalCenter;
                    anchors.horizontalCenter: parent.horizontalCenter;
                    checked: dlg.isSelected;
                    // Input goes through TapHandler/DragHandler; checkbox is a visual indicator only
                    enabled: false;
                    opacity: 1.0;
                    scale: 0.85;
                }

                // Mouse: split by Shift modifier. acceptedModifiers filters which keyboard
                // state each handler accepts; only the matching one fires per click. Each
                // is restricted to PointerDevice.Mouse so touch input does not get split.
                // gesturePolicy defaults to DragThreshold, so press-then-drag yields the
                // grab to the sibling DragHandler.
                TapHandler {
                    acceptedDevices: PointerDevice.Mouse;
                    acceptedModifiers: Qt.NoModifier;
                    onTapped: root.handleSelectionClick(dlg.jobId, index, 0);
                }
                TapHandler {
                    acceptedDevices: PointerDevice.Mouse;
                    acceptedModifiers: Qt.ShiftModifier;
                    onTapped: root.handleSelectionClick(dlg.jobId, index, Qt.ShiftModifier);
                }
                TapHandler {
                    acceptedDevices: PointerDevice.Mouse;
                    acceptedModifiers: Qt.ControlModifier;
                    onTapped: root.handleSelectionClick(dlg.jobId, index, 0);
                }
                // Touch path: Qt 6.7's TapHandler.onLongPressed is cancelled by
                // tiny finger jitter on Android (DragThreshold ~10px) and almost
                // never fires, so we replace it with a MouseArea + manual Timer.
                // The MouseArea also handles cross-row drag selection because it
                // keeps the touch grab through the whole press→release sequence
                // regardless of finger position; on mobile the sibling
                // touchDragSelectHandler would compete for the grab so we disable
                // it (see its enabled binding below). Desktop mouse still routes
                // through the Mouse-restricted TapHandlers above.
                MouseArea {
                    id: touchSelectArea;
                    anchors.fill: parent;
                    enabled: Qt.platform.os === "android" || Qt.platform.os === "ios";
                    property real _pressX: 0;
                    property real _pressY: 0;
                    Timer {
                        id: armMultiSelectTimer;
                        interval: 600;
                        onTriggered: {
                            // Never arm multi-select mid-scroll (grab-steal by the
                            // Flickable is delivered as onCanceled, see below).
                            if (lv.moving || lv.dragging) return;
                            root.beginDragSelection(index, !dlg.isSelected);
                            root._touchSelectActive = true;
                            lv.interactive = false;
                        }
                    }
                    onPressed: (mouse) => {
                        touchSelectArea._pressX = mouse.x;
                        touchSelectArea._pressY = mouse.y;
                        armMultiSelectTimer.restart();
                    }
                    onReleased: {
                        armMultiSelectTimer.stop();
                        if (root._touchSelectActive) {
                            root.endDragSelection();
                            root._touchSelectActive = false;
                            lv.interactive = true;
                        }
                    }
                    // Grab-steal (list scroll) or system gesture cancels the press
                    // without onReleased; mirror its cleanup so the timer never
                    // fires post-steal and lv.interactive can't get stuck false.
                    onCanceled: {
                        armMultiSelectTimer.stop();
                        if (root._touchSelectActive) {
                            root.endDragSelection();
                            root._touchSelectActive = false;
                            lv.interactive = true;
                        }
                    }
                    onClicked: (mouse) => {
                        // Short tap (timer didn't fire because user released before 600ms):
                        // toggle row selection. After arm + drag we already cleared
                        // _touchSelectActive in onReleased above, so guard against the
                        // post-release onClicked re-toggling.
                        if (root._dragSelecting) return;
                        root.handleSelectionClick(dlg.jobId, index, 0);
                    }
                    onPositionChanged: (mouse) => {
                        if (root._touchSelectActive) {
                            // Post-arm: paint selection across rows. mouse.x/y is local
                            // to this MouseArea; map to lv content for the row hit-test
                            // and to lv viewport for the autoscroll edge logic.
                            const contentPt = touchSelectArea.mapToItem(lv.contentItem, mouse.x, mouse.y);
                            const viewPt = touchSelectArea.mapToItem(lv, mouse.x, mouse.y);
                            root._dragSelectViewY = viewPt.y;
                            root.updateDragSelectionAtContentY(contentPt.y);
                            return;
                        }
                        if (!armMultiSelectTimer.running) return;
                        const dx = mouse.x - touchSelectArea._pressX;
                        const dy = mouse.y - touchSelectArea._pressY;
                        if (dx*dx + dy*dy > 18*18) armMultiSelectTimer.stop();
                    }
                }

                // Touch laser-brush. Disabled until the long-press arms it, otherwise it
                // would compete with the ListView Flickable for normal scroll gestures.
                DragHandler {
                    id: touchDragSelectHandler;
                    acceptedDevices: PointerDevice.TouchScreen;
                    // On mobile the sibling MouseArea (touchSelectArea) owns the
                    // touch grab and runs the cross-row paint loop itself; this
                    // handler is for desktop touchscreens (e.g. touch laptops)
                    // where the mouse-restricted TapHandlers won't fire.
                    enabled: root._touchSelectActive
                          && Qt.platform.os !== "android"
                          && Qt.platform.os !== "ios";
                    target: null;
                    onActiveChanged: {
                        if (!active) {
                            root.endDragSelection();
                            root._touchSelectActive = false;
                            lv.interactive = true;
                        }
                    }
                    onCentroidChanged: {
                        if (!active) return;
                        const contentPt = touchDragSelectHandler.parent.mapToItem(lv.contentItem, centroid.position.x, centroid.position.y);
                        const viewPt = touchDragSelectHandler.parent.mapToItem(lv, centroid.position.x, centroid.position.y);
                        root._dragSelectViewY = viewPt.y;
                        root.updateDragSelectionAtContentY(contentPt.y);
                    }
                }

                DragHandler {
                    id: dragSelectHandler;
                    acceptedDevices: PointerDevice.Mouse;
                    target: null;
                    // iOS Photos-style "laser brush", driven entirely by cursor position:
                    //   - Drag activation records the anchor row, snapshots the selection and
                    //     picks a paint mode (add / remove) based on the anchor's prior state.
                    //     It does NOT toggle the anchor — TapHandler handles short clicks,
                    //     and leaving the anchor untouched lets reverse-drag back to the anchor
                    //     fully restore the original selection (including the anchor itself).
                    //   - Each centroid change rebuilds selection from snapshot:
                    //       idx === startIndex → no rows painted (selection == snapshot)
                    //       idx !== startIndex → [min,max] painted with paint mode (anchor included)
                    //   Dragging forward paints outward; dragging back to the anchor fully
                    //   reverses; crossing the anchor paints the other side.
                    onActiveChanged: {
                        if (active) {
                            root.beginDragSelection(index, !dlg.isSelected);
                        } else {
                            root.endDragSelection();
                        }
                    }
                    onCentroidChanged: {
                        if (!active) return;
                        const contentPt = dragSelectHandler.parent.mapToItem(lv.contentItem, centroid.position.x, centroid.position.y);
                        const viewPt = dragSelectHandler.parent.mapToItem(lv, centroid.position.x, centroid.position.y);
                        root._dragSelectViewY = viewPt.y;
                        root.updateDragSelectionAtContentY(contentPt.y);
                    }
                }
            }
            // [queue-gyro-column] 左列 gyro 区域（从 gyroColorBar 改造而来）
            // [queue-gyro-column T8] 双模式：已匹配时按 matchGyroIndex 对齐，未匹配时按行 index 填入
            Item {
                id: gyroArea;
                visible: width > 0;
                width: root.gyroColumnWidth;
                anchors.left: checkboxCol.right;
                anchors.top: parent.top;
                // [T22] 颜色条填满整个 delegate 高度（含 spacing 区域），
                // 同组时 delegateSpacing=0 自然无间隙，不同组时 spacing 区域也着色避免视觉断裂
                anchors.bottom: parent.bottom;
                Ease on width { }

                // 颜色背景（半透明），独立 Rectangle 避免影响文字 opacity
                // [queue-gyro-column T8] 已匹配用 matchColor/0.3，未匹配用 gyroColors[unmatchedGyroIndex]/0.15
                Rectangle {
                    id: gyroFill;
                    anchors.fill: parent;
                    property color baseColor: {
                        if (dlg.isMatched) return dlg.matchColor;
                        if (dlg.unmatchedGyroIndex >= 0) return root.gyroColors[dlg.unmatchedGyroIndex % root.gyroColors.length];
                        return "transparent";
                    }
                    color: baseColor;
                    opacity: {
                        if (dlg.isMatched) return root.matchedGyroOpacity;
                        if (dlg.unmatchedGyroIndex >= 0) return root.unmatchedGyroOpacity;
                        return 0;
                    }
                    radius: (dlg.isMatched && (dlg.sameGyroAsPrev || dlg.sameGyroAsNext)) ? 0 : 3 * dpiScale;
                    border.width: (root.lightTheme && baseColor.a > 0) ? 1 * dpiScale : 0;
                    border.color: root.withAlpha(baseColor, dlg.isMatched ? 0.40 : 0.32);
                    Ease on opacity { }
                }

                // [queue-gyro-column T8+T10] 时间文字叠加，置顶对齐
                // 已匹配: 仅组内第一行显示（!sameGyroAsPrev）
                // 未匹配: 每行都显示（每个 gyro 独占一行）
                BasicText {
                    id: gyroTimeText;
                    anchors.top: parent.top;
                    anchors.topMargin: 4 * dpiScale;
                    anchors.horizontalCenter: parent.horizontalCenter;
                    visible: root.hasGyroFiles && dlg.displayGyroIndex >= 0
                             && (dlg.isMatched ? (dlg.matchGyroIndex >= 0 && !dlg.sameGyroAsPrev) : true);
                    text: root.formatGyroTime(dlg.displayGyroIndex);
                    color: root.gyroTimeTextColor;
                    font.pixelSize: 11 * dpiScale;
                    font.bold: true;
                    leftPadding: 0;
                }

                // [T20] 断开分隔条已移至 gyroArea 外部的 separatorCol

                // T6: Tooltip showing gyro filename and time range
                MouseArea {
                    anchors.fill: parent;
                    hoverEnabled: true;
                    acceptedButtons: Qt.LeftButton | Qt.RightButton;
                    // T11: Right-click to enter pairing mode
                    onClicked: (mouse) => {
                        if (mouse.button === Qt.RightButton && dlg.displayGyroIndex >= 0) {
                            let gIdx = dlg.displayGyroIndex;
                            root.pairingGyroIndex = gIdx;
                            root.pairingGyroFilename = dlg.isMatched ? dlg.gyroFilename
                                : (gIdx < root.gyroFilesInfo.length ? root.gyroFilesInfo[gIdx].filename : "");
                            render_queue.enter_pairing_mode(gIdx);
                        }
                    }
                    ToolTip {
                        text: {
                            if (dlg.isMatched) {
                                return dlg.gyroFilename + (dlg.matchStatus.gyro_start_ms !== undefined ? "\n" + (dlg.matchStatus.gyro_start_ms / 1000).toFixed(1) + "s - " + (dlg.matchStatus.gyro_end_ms / 1000).toFixed(1) + "s" : "");
                            } else if (dlg.unmatchedGyroIndex >= 0 && dlg.unmatchedGyroIndex < root.gyroFilesInfo.length) {
                                return root.gyroFilesInfo[dlg.unmatchedGyroIndex].filename;
                            }
                            return "";
                        }
                        visible: parent.containsMouse && text.length > 0;
                    }
                }
            }
            // [T20] 隔离列：gyroArea 和视频列之间，未匹配时显示斜线纹理
            Item {
                id: separatorCol;
                property bool shouldShow: root.hasGyroFiles && !dlg.isMatched && dlg.unmatchedGyroIndex >= 0;
                visible: shouldShow;
                width: visible ? 12 * dpiScale : 0;
                anchors.left: gyroArea.right;
                anchors.top: parent.top;
                anchors.bottom: parent.bottom;
                clip: true;
                // 斜线纹理背景
                Repeater {
                    model: Math.ceil(separatorCol.height / (6 * dpiScale)) + 1
                    Rectangle {
                        x: 0;
                        y: index * 6 * dpiScale;
                        width: separatorCol.width;
                        height: 3 * dpiScale;
                        color: styleTextColor;
                        opacity: index % 2 === 0 ? 0.15 : 0;
                    }
                }
            }
            Item {
                height: parent.height;
                width: ipb.value * parent.width;
                clip: true;
                visible: opacity > 0;
                opacity: window.isMobileLayout && !statusBg.shown? 1 : 0;
                Ease on opacity { }
                Rectangle {
                    width: parent.parent.width;
                    height: parent.height;
                    radius: 5 * dpiScale;
                    color: root.finishedStatusColor;
                    opacity: root.lightTheme ? 0.22 : 0.35;
                }
            }
            Rectangle {
                id: statusBg;
                anchors.fill: parent;
                color: root.withAlpha(border.color, root.lightTheme ? 0.12 : 0.19);
                radius: 5 * dpiScale;
                opacity: shown? 0.8 : 0;
                Ease on opacity { }
                property bool shown: isFinished || isError || isQuestion || isSkipped || dlg.hasSyncStatus;
                visible: opacity > 0;
                border.color: dlg.statusAccentColor;
                border.width: 1;
            }

            Component {
                id: messageAreaComponent;
                Item {
                    height: messageAreaCol.height + 20 * dpiScale;
                    Hr { y: 2; color: statusBg.border.color; opacity: 0.2; }

                    Column {
                        id: messageAreaCol;
                        width: parent.width;
                        spacing: 10 * dpiScale;
                        y: 10 * dpiScale;

                        BasicText {
                            id: messageAreaText;
                            textFormat: Text.RichText;
                            width: parent.width;
                            wrapMode: Text.WordWrap;
                            leftPadding: 0;
                            font.pixelSize: basicTextSize;
                        }
                        Flow {
                            id: messageBtns;
                            visible: btns.model.length > 0;
                            spacing: 5 * dpiScale;
                            width: parent.width;
                            property string errorString: error_string;
                            onErrorStringChanged: {
                                const text = window.getReadableError(errorString).replace(/\n/g, "<br>");
                                messageAreaText.text = text? text : qsTr("Missing required components.");

                                if (errorString.startsWith("convert_format:")) {
                                    const params = errorString.split(":")[1].split(";");
                                    const candidate = params[2];
                                    const supported = params[1].split(",");

                                    // Simple-mode path: single modal per batch, then auto-apply to the rest
                                    if (window.isSimpleMode) {
                                        // Main-preview export: onConvert_format already raises its own
                                        // modal (with Cancel) for this job — don't stack the batch modal
                                        // on top of it or collect it into the batch latch.
                                        if (job_id == render_queue.main_job_id) {
                                            btns.model = [];
                                            return;
                                        }
                                        // Choice already made earlier in this batch: apply it here too.
                                        if (root.pendingConvertFormatChoice !== "") {
                                            // If that chosen format was itself rejected by the device, the retry
                                            // that produced this very error dropped it from `supported`. Don't
                                            // re-apply a doomed format forever — promote the batch choice to CPU,
                                            // which always works.
                                            if (root.pendingConvertFormatChoice !== "cpu" && supported.indexOf(root.pendingConvertFormatChoice) < 0)
                                                root.pendingConvertFormatChoice = "cpu";
                                            // Own closure per job so Qt.callLater doesn't merge several jobs that
                                            // auto-apply in the same event loop into a single (last-only) call.
                                            const jid = job_id;
                                            const ch = root.pendingConvertFormatChoice;
                                            Qt.callLater(() => render_queue.set_pixel_format(jid, ch));
                                            btns.model = [];
                                            messageAreaText.text = qsTr("Applying pixel format: %1").arg(ch);
                                            return;
                                        }
                                        // A modal for an earlier job is still open and unanswered: don't stack
                                        // another dialog. Remember this job so the single choice reaches it,
                                        // since its error_string won't change again to re-run this handler.
                                        if (root.convertFormatModalActive) {
                                            if (root.pendingConvertFormatJobs.indexOf(job_id) < 0)
                                                root.pendingConvertFormatJobs = root.pendingConvertFormatJobs.concat([job_id]);
                                            btns.model = [];
                                            messageAreaText.text = qsTr("Waiting for pixel format selection…");
                                            return;
                                        }
                                        // First job to hit convert_format in this batch: open the one modal
                                        // and start collecting jobs that fail while it's up.
                                        root.convertFormatModalActive = true;
                                        root.pendingConvertFormatJobs = [job_id];
                                        let modalBtns = supported.map(f => ({
                                            text: f,
                                            accent: f.toLowerCase() == candidate,
                                            clicked: () => { root.applyConvertFormatChoice(f); }
                                        }));
                                        modalBtns.push({
                                            text: qsTr("Render using CPU"),
                                            accent: candidate == '',
                                            clicked: () => { root.applyConvertFormatChoice("cpu"); }
                                        });
                                        modalBtns.push({
                                            text: qsTr("Cancel"),
                                            clicked: () => {
                                                // Cancel the whole export step: stop() first so its
                                                // cancel_flag keeps in-flight jobs from raising a new
                                                // convert_format after the latch is reset below.
                                                render_queue.stop();
                                                const jobs = root.pendingConvertFormatJobs;
                                                root.resetConvertFormatBatchState();
                                                for (let i = 0; i < jobs.length; ++i) {
                                                    // Back to Queued so the next export re-schedules
                                                    // them (start() only picks Queued; prepare_* leaves
                                                    // Error jobs alone). The stopped queue keeps them
                                                    // from re-rendering right away. Own closure per job:
                                                    // Qt.callLater merges repeated calls that share the
                                                    // same function reference.
                                                    const jid = jobs[i];
                                                    Qt.callLater(() => render_queue.reset_job(jid));
                                                }
                                            }
                                        });
                                        messageBox(Modal.Question,
                                            qsTr("Selected encoder does not support the source pixel format.\nChoose a target pixel format or render on CPU.\nThis choice applies to all remaining jobs in this batch."),
                                            modalBtns);
                                        btns.model = [];
                                        messageAreaText.text = qsTr("Waiting for pixel format selection…");
                                        return;
                                    }

                                    // Full-mode path: original inline buttons, one decision per job
                                    let buttons = supported.map(f => ({
                                        text: f,
                                        accent: f.toLowerCase() == candidate,
                                        clicked: () => { render_queue.set_pixel_format(job_id, f); }
                                    }));
                                    buttons.push({
                                        text: qsTr("Render using CPU"),
                                        accent: candidate == '',
                                        clicked: () => { render_queue.set_pixel_format(job_id, "cpu"); }
                                    });
                                    btns.model = buttons;
                                } else if (errorString.startsWith("file_exists:")) {
                                    const data = JSON.parse(errorString.substring(12));
                                    switch (render_queue.overwrite_mode) {
                                        case 1: Qt.callLater(render_queue.reset_job, job_id); btns.model = []; break; // Overwrite
                                        case 2: Qt.callLater(render_queue.set_job_output_filename, job_id, window.renameOutput(data.filename, data.folder), false); btns.model = []; break; // Rename
                                        case 3: Qt.callLater(render_queue.set_error_string, job_id, qsTr("Output file already exists.")); btns.model = []; break; // Skip
                                        default:
                                            btns.model = [
                                                { text: qsTr("Yes"),    clicked: () => { render_queue.reset_job(job_id); }, accent: true },
                                                { text: qsTr("Rename"), clicked: () => { render_queue.set_job_output_filename(job_id, window.renameOutput(data.filename, data.folder), true); } },
                                                { text: qsTr("No"),     clicked: () => { render_queue.set_error_string(job_id, qsTr("Output file already exists.")); btns.model = []; } },
                                            ];
                                        break;
                                    }
                                }
                            }
                            Repeater {
                                id: btns;
                                model: []
                                Button {
                                    text: modelData.text;
                                    height: 25 * dpiScale;
                                    accent: modelData.accent || false;
                                    leftPadding: 12 * dpiScale;
                                    rightPadding: 12 * dpiScale;
                                    font.pixelSize: 12 * dpiScale;
                                    onClicked: modelData.clicked();
                                }
                            }
                        }
                    }
                }
            }
            Item {
                id: messageAreaParent;
                visible: height > 0;
                anchors.bottom: parent.bottom;
                width: parent.width - 2*x;
                x: 15 * dpiScale;
                height: messageArea.active? messageArea.height : 0;
                Ease on height { }
                Loader {
                    id: messageArea;
                    active: (isError || isQuestion || isInfo) && !isFinished;
                    sourceComponent: messageAreaComponent;
                    width: parent.width;
                }
                clip: true;
            }
            // Selection highlight
            Rectangle {
                anchors.fill: innerItm;
                color: dlg.isSelected ? styleAccentColor : "transparent";
                opacity: 0.1;
                radius: 5 * dpiScale;
            }
            Item {
                id: innerItm;
                // [T20] x accounts for optional multi-select column, gyro column and separator
                x: 5 * dpiScale + checkboxCol.width + gyroArea.width + separatorCol.width;
                width: parent.width - x - 5 * dpiScale;
                height: dlg.delegateContentHeight;
                Image {
                    x: 5 * dpiScale;
                    source: thumbnail_url
                    fillMode: Image.PreserveAspectCrop
                    width: 50 * dpiScale;
                    height: 50 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    Rectangle {
                        anchors.fill: parent;
                        anchors.margins: -1 * dpiScale;
                        color: "transparent";
                        radius: 5 * dpiScale;
                        anchors.verticalCenter: parent.verticalCenter;
                        border.width: 1 * dpiScale;
                        border.color: styleVideoBorderColor
                    }
                    QQC.BusyIndicator { anchors.centerIn: parent; visible: !thumbnail_url; scale: 0.5; running: visible; }
                }

                Column {
                    id: textColumn;
                    x: 55 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    spacing: 3 * dpiScale;
                    width: Math.max(1 * dpiScale, dlg.textRightLimit - x - 10 * dpiScale);
                    height: childrenRect.height;
                    BasicText {
                        // Append the source video full duration (e.g. "5.3s") after the
                        // filename. duration_ms is 0 until the video info is known.
                        // plugin-only-export-gate: sources that cannot be video-exported
                        // carry a "Plugin only" tag from the moment they are added.
                        text: input_filename + (duration_ms > 0 ? " <small>(" + (duration_ms / 1000).toFixed(1) + "s)</small>" : "")
                            + (dlg.pluginOnly ? " <small><font color=\"" + root.pluginOnlyBadgeColor + "\">" + qsTr("Plugin only") + "</font></small>" : "");
                        font.bold: true;
                        font.pixelSize: 14 * dpiScale;
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                    }
                    BasicText {
                        visible: window.isMobileLayout;
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                        font.pixelSize: basicTextSize;
                        property string remainingText: statusBg.shown? "---" : time.remaining;
                        property string eta: remainingText != "---"? (", " + qsTr("ETA %1").arg(remainingText)) : "";
                        text: syncDonePending ? qsTr("Sync complete: %1").arg("<b>100.00%</b>")
                            : isProcessing? (dlg.isAnalyzing ? qsTr("Analyzing: %1") : qsTr("Synchronizing: %1")).arg(`<b>${(dlg.shownProcessingProgress*100).toFixed(2)}%</b>`)
                                          : qsTr("Rendering: %1").arg(`<b>${(dlg.progress*100).toFixed(2)}%</b> <small>(${current_frame}/${total_frames}${time.fpsText}${eta})</small>`);
                    }
                    BasicText {
                        // simple-mode-ux-overhaul: simple mode hides the output path
                        // (users have already configured it via Render queue output path).
                        visible: !window.isSimpleMode;
                        text: qsTr("Save to: %1").arg("<b>" + display_output_path + "</b>");
                        font.pixelSize: basicTextSize;
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                    }
                    // Aligned display params. Flow wraps when Full mode narrows the queue panel.
                    Flow {
                        spacing: 10 * dpiScale;
                        width: parent.width;
                        height: visible ? implicitHeight : 0;
                        BasicText {
                            text: qsTranslate("Stabilization", "Smoothness") + " <b>" + ((dlg.displayParams.smoothness || 0.5) * 100).toFixed(0) + "%</b>";
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            text: qsTranslate("Stabilization", "Lock horizon") + " " + ((dlg.displayParams.horizon_lock_amount || 0) > 0 ? "✓" : "✗");
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            text: qsTranslate("Stabilization", "Auto rotate") + " " + (dlg.displayParams.auto_rotate ? "✓" : "✗");
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            property string zm: dlg.displayParams.zoom_mode || "none";
                            text: (zm === "static" ? qsTranslate("Popup", "Static zoom") : zm === "dynamic" ? qsTranslate("Popup", "Dynamic zooming") : qsTranslate("Popup", "No zooming"));
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            visible: (dlg.displayParams.framerate || 0) > 0;
                            // simple-mode-ux-overhaul: integer fps shows no decimals, non-integer
                            // shows 2-digit precision with trailing zeros trimmed (59.94 / 23.98 / 60).
                            text: {
                                const fps = dlg.displayParams.framerate || 0;
                                if (fps === 0) return "";
                                if (fps % 1 === 0) return "<b>" + fps.toFixed(0) + "fps</b>";
                                return "<b>" + fps.toFixed(2).replace(/\.?0+$/, "") + "fps</b>";
                            }
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            // simple-mode-ux-overhaul: in Manual edit mode, the focal
                            // length slot becomes a "Manual: L<n>" tag where n is the
                            // effective lens group (per-job override > telemetry).
                            // manual-lens-pending-match-review: -1 sentinel = no lens
                            // number known yet (no override, no telemetry lens_index) —
                            // shown as "Pending match" instead of a misleading L1.
                            property bool isManualMode: controller.lens_group_manual_edit;
                            property int effectiveLensIdx: {
                                if (dlg.displayParams && typeof dlg.displayParams.lens_index_override === "number")
                                    return dlg.displayParams.lens_index_override;
                                if (dlg.displayParams && typeof dlg.displayParams.lens_index_effective === "number")
                                    return dlg.displayParams.lens_index_effective;
                                return -1;
                            }
                            // focal-length-user-override: a job-level focal override
                            // is shown with the user-overridden star marker instead
                            // of the metadata focal.
                            property bool hasFocalOverride: dlg.displayParams
                                && typeof dlg.displayParams.focal_length_override === "number";
                            visible: isManualMode
                                || hasFocalOverride
                                || ((dlg.displayParams.focal_length || 0) > 0
                                    && (dlg.displayParams.lens_group_display_mode || "auto") === "auto");
                            text: isManualMode
                                ? "<b>" + qsTr("Manual") + ": " + (effectiveLensIdx >= 0 ? "L" + (effectiveLensIdx + 1) : qsTr("Pending match")) + "</b>"
                                : hasFocalOverride
                                    ? "<b>★" + dlg.displayParams.focal_length_override.toFixed(0) + "mm</b>"
                                    : "<b>" + (dlg.displayParams.focal_length || 0).toFixed(0) + "mm</b>";
                            font.pixelSize: basicTextSize;
                        }
                    }
                    Flow {
                        // simple-mode-ux-overhaul: drop the Mode/Lens/Focal/Anamorphic
                        // row entirely in Manual edit mode — the "Manual mode" tag in
                        // the row above conveys what the user needs to know.
                        visible: !controller.lens_group_manual_edit
                            && (dlg.displayParams.lens_group_display_mode || "auto") !== "auto";
                        width: parent.width;
                        height: visible ? implicitHeight : 0;
                        spacing: 10 * dpiScale;

                        BasicText {
                            text: qsTr("Mode") + " <b>" + ((dlg.displayParams.lens_group_display_mode || "auto") === "local" ? qsTr("Local") : qsTr("Global")) + "</b>";
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            visible: (dlg.displayParams.lens_group_display_number || 0) > 0;
                            text: qsTr("Lens") + " <b>L" + (dlg.displayParams.lens_group_display_number || 0) + "</b>";
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            visible: (dlg.displayParams.lens_group_display_focal_length || 0) > 0;
                            text: qsTr("Focal") + " <b>" + (dlg.displayParams.lens_group_display_focal_length || 0).toFixed(0) + "mm</b>";
                            font.pixelSize: basicTextSize;
                        }
                        BasicText {
                            visible: (dlg.displayParams.lens_group_display_ratio || 0) > 0;
                            text: qsTr("Anamorphic") + " <b>" + (dlg.displayParams.lens_group_display_ratio || 0).toFixed(2) + "x" + (dlg.displayParams.lens_group_display_direction ? ("-" + dlg.displayParams.lens_group_display_direction) : "") + "</b>";
                            font.pixelSize: basicTextSize;
                        }
                    }
                    // T5+T6: Match status annotation with gyro filename.
                    // simple-mode-ux-overhaul: in Simple mode the auto-Matched branch stays
                    // hidden (users don't need developer-facing detected_source), but the
                    // manual-pair branch is now shown so users can see the gyro file they
                    // explicitly paired. Calibration branch stays visible too.
                    BasicText {
                        // Deep match takes precedence over the manual / matched /
                        // calibration branches (it supersedes a manual pair backend-side).
                        property bool isCalibrationBranch: dlg.matchState !== "none" && dlg.matchState !== "Unmatched" && dlg.matchState !== "NoCreationTime" && dlg.matchState !== "Matched" && dlg.manualGyroIndex < 0 && dlg.deepMatchGyroIndex < 0;
                        visible: root.hasGyroFiles
                            && (dlg.deepMatchGyroIndex >= 0 || dlg.manualGyroIndex >= 0 || (dlg.matchState !== "none" && dlg.matchState !== "Unmatched" && dlg.matchState !== "NoCreationTime"))
                            && (!window.isSimpleMode || isCalibrationBranch || dlg.manualGyroIndex >= 0 || dlg.deepMatchGyroIndex >= 0);
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                        color: dlg.deepMatchGyroIndex >= 0 ? root.deepMatchStatusColor
                            : dlg.manualGyroIndex >= 0 ? root.manualStatusColor
                            : dlg.matchState === "Matched" ? root.matchedStatusColor
                            : root.calibrationStatusColor;
                        font.pixelSize: basicTextSize;
                        font.bold: true;
                        text: dlg.deepMatchGyroIndex >= 0
                            ? qsTr("Deep") + " ⚡ " + (dlg.deepMatchGyroIndex < root.gyroFilesInfo.length ? root.gyroFilesInfo[dlg.deepMatchGyroIndex].filename : "")
                            : dlg.manualGyroIndex >= 0
                            ? qsTr("Manual") + " ⚡ " + (dlg.manualGyroIndex >= 0 && dlg.manualGyroIndex < root.gyroFilesInfo.length ? root.gyroFilesInfo[dlg.manualGyroIndex].filename : "")
                            : dlg.matchState === "Matched"
                                ? "✓ " + dlg.gyroFilename + (dlg.matchStatus.detected_source ? " (" + dlg.matchStatus.detected_source + ")" : "")
                                : qsTr("Calibration") + " · " + dlg.gyroFilename;
                    }
                    BasicText {
                        visible: dlg.hasSyncStatus;
                        text: dlg.syncColor === "green" ? (dlg.syncStatus.verification_warning ? qsTr("Sync complete") : qsTr("Sync confirmed"))
                            : dlg.syncDonePending ? qsTr("Sync complete")
                            : qsTr("Sync not confirmed");
                        color: dlg.syncColor === "green" ? root.finishedStatusColor
                            : dlg.syncDonePending ? root.pendingSyncStatusColor
                            : root.manualStatusColor;
                        font.pixelSize: basicTextSize;
                        font.bold: true;
                    }
                    // [queue-render-skip] Show skip reason.
                    // in-camera-stabilization-gate: the stabilization branch is shown even
                    // when the row also carries a matched gyro file. The clip is skipped
                    // either way, so hiding the reason would leave a row that looks ready
                    // but never processes.
                    BasicText {
                        visible: dlg.isSkipped;
                        text: dlg.skipReason === "no_gyro" ? qsTr("Skipped - no gyro data")
                            : dlg.skipReason === "calibration" ? qsTr("Skipped - calibration pair")
                            : dlg.skipReason === "plugin_only" ? qsTr("Plugin only - video export skipped")
                            : dlg.skipReason === "image_stabilization" ? qsTr("Skipped - in-camera stabilization is on")
                            : dlg.skipReason === "lens_data" ? qsTr("Skipped - incomplete lens data")
                            : "";
                        color: root.skippedStatusColor;
                        font.pixelSize: basicTextSize;
                        font.bold: true;
                    }
                    // queue-optical-analysis: an experimental feature the job could not use. Stays after it finished
                    BasicText {
                        visible: optical_notice.length > 0;
                        text: visible ? window.getReadableError(optical_notice) : "";
                        color: root.skippedStatusColor;
                        font.pixelSize: basicTextSize;
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                    }
                }

                Column {
                    id: progressColumn;
                    anchors.right: btnsRow.left;
                    anchors.rightMargin: dlg.progressColumnGap;
                    spacing: 6 * dpiScale;
                    width: dlg.progressColumnWidth;
                    height: childrenRect.height;
                    anchors.verticalCenter: parent.verticalCenter;
                    // [T19] Hide progress/time information after completion or skip.
                    visible: dlg.showProgressColumn;

                    BasicText {
                        id: progressText;
                        leftPadding: 0;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        horizontalAlignment: Text.AlignHCenter;
                        textFormat: Text.RichText;
                        text: syncDonePending ? "<b>100.00%</b>" :
                                            isProcessing? `<b>${(dlg.shownProcessingProgress*100).toFixed(2)}%</b>` :
                                            `<b>${(dlg.progress*100).toFixed(2)}%</b> <small>(${current_frame}/${total_frames}${time.fpsText})</small>`;
                    }
                    QQC.ProgressBar {
                        id: ipb;
                        width: 200 * dpiScale;
                        value: syncDonePending ? 1.0 : isProcessing? dlg.shownProcessingProgress : current_frame / total_frames;
                    }
                    BasicText {
                        id: time;
                        property string elapsed: "---";
                        property string remaining: "---";
                        property real fps: 0;
                        property string fpsText: dlg.progress > 0? qsTr(" @ %1fps").arg(fps.toFixed(1)) : "";
                        leftPadding: 0;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        horizontalAlignment: Text.AlignHCenter;
                        text: syncDonePending ? qsTr("Sync complete")
                                          : isProcessing? (dlg.isAnalyzing ? qsTr("Analyzing...") : qsTr("Synchronizing..."))
                                          : qsTr("Elapsed: %1. Remaining: %2").arg("<b>" + elapsed + "</b>").arg("<b>" + (statusBg.shown? "---" : remaining) + "</b>");
                    }
                }

                Item {
                    id: btnsRow;
                    anchors.right: parent.right;
                    anchors.verticalCenter: parent.verticalCenter;
                    width: btnsRowInner.width;
                    height: btnsRowInner.height;
                    Ease on width { }

                    component IconButton: LinkButton {
                        width: 30 * dpiScale;
                        height: 30 * dpiScale;
                        textColor: styleAccentColor;
                        icon.width: 15 * dpiScale;
                        icon.height: 15 * dpiScale;
                        leftPadding: 0;
                        rightPadding: 0;
                        font.underline: false;
                        font.bold: true;
                        Ease on opacity { duration: 300; }
                        opacity: pressed? 0.8 : 1;
                    }

                    Row {
                        id: btnsRowInner;
                        IconButton {
                            visible: dlg.isFinished && Qt.platform.os != "ios";
                            iconName: "play";
                            icon.width: 25 * dpiScale;
                            icon.height: 25 * dpiScale;
                            tooltip: qsTr("Open rendered file");
                            onClicked: filesystem.open_file_externally(filesystem.get_file_url(output_folder, output_filename, false));
                        }
                        IconButton {
                            visible: dlg.isFinished && Qt.platform.os != "android" && Qt.platform.os != "ios";
                            iconName: "folder";
                            tooltip: qsTr("Open file location");
                            onClicked: filesystem.open_file_externally(output_folder);
                        }
                        // [simple-mode-default-match-then-sync 11.2] Per-row stop control for
                        // an in-progress job. Cancels only this job (Rust stop_job), leaving
                        // other in-progress jobs running.
                        IconButton {
                            visible: dlg.canStopProgress;
                            iconName: "pause";
                            tooltip: qsTr("Stop");
                            onClicked: render_queue.stop_job(job_id);
                        }
                        // [simple-mode-default-match-then-sync 11.3] Per-row restart control,
                        // shown only for jobs the user stopped via the control above
                        // (skip_reason == "user_stopped"). Re-renders from frame 0: reset_job
                        // clears the Skipped state back to Queued, then render_job starts it.
                        IconButton {
                            visible: dlg.isSkipped && dlg.skipReason === "user_stopped";
                            iconName: "video";
                            tooltip: qsTr("Render now");
                            onClicked: {
                                render_queue.reset_job(job_id);
                                render_queue.render_job(job_id);
                            }
                        }
                        IconButton {
                            tooltip: qsTr("Remove");
                            textColor: "#f67575"
                            iconName: dlg.isFinished? "close" : "bin";
                            onClicked: render_queue.remove(job_id);
                        }
                    }
                }
            }
            clip: true;
        }
        highlight: Item { }
    }

    // Multi-select toolbar — shown whenever at least one job is selected.
    // "Done" applies the current batch-edit params to all selected jobs and clears the selection.
    Row {
        id: multiSelectBar;
        visible: root.selectedCount > 0;
        anchors.horizontalCenter: parent.horizontalCenter;
        anchors.bottom: parent.bottom;
        anchors.bottomMargin: 30 * dpiScale;
        spacing: 10 * dpiScale;

        BasicText {
            text: qsTr("Selected: %1").arg(root.selectedCount);
            color: styleAccentColor;
            font.pixelSize: 12 * dpiScale;
            font.bold: true;
            anchors.verticalCenter: parent.verticalCenter;
            leftPadding: 0;
        }
        LinkButton {
            text: qsTr("Select all");
            font.pixelSize: 12 * dpiScale;
            anchors.verticalCenter: parent.verticalCenter;
            onClicked: root.selectAllJobs();
        }
        LinkButton {
            text: qsTr("Deselect");
            font.pixelSize: 12 * dpiScale;
            anchors.verticalCenter: parent.verticalCenter;
            onClicked: root.deselectAllJobs();
        }
        LinkButton {
            text: qsTr("Done");
            font.pixelSize: 12 * dpiScale;
            anchors.verticalCenter: parent.verticalCenter;
            onClicked: {
                if (typeof window !== "undefined" && window.applyBatchParams) {
                    window.applyBatchParams();
                }
                root.deselectAllJobs();
            }
        }
    }

    // [simple-mode-default-match-then-sync 6.5] The standalone "Auto match" button (and
    // its containing topGyroButtons Row) was removed: matching now runs implicitly via the
    // simple-mode main export buttons (beginMatchThenSync -> runAutoMatch).

    // [queue-gyro-column] 旧的 batchEditPanel 和 gyroButtonRow 已删除

    // [queue-gyro-column] 空状态拖拽提示
    BasicText {
        visible: lv.count === 0 && !window.isMobileLayout;
        text: qsTr("Drop video files or gyroscope data here");
        anchors.centerIn: lv;
        color: styleTextColor;
        opacity: 0.5;
        font.pixelSize: 18 * dpiScale;
        leftPadding: 0;
    }

    DropTarget {
        id: dt;
        color: styleBackground2;
        anchors.margins: 0 * dpiScale;
        anchors.topMargin: lv.y;
        extensions: fileDialog.extensions;
        acceptedFilenameSuffixes: ["_mix.bin", ".rdc", ".rdm"];
        acceptAnyMatchingUrl: true;
        visible: !lv.isDragging;
        function prepareBatchAdditionalData(additional: var): var {
            if (!additional || !additional.output) return additional;

            // Batch-added jobs derive output size and bitrate from their own
            // source video (per-source fallback in render_queue::add_file).
            // Only the explicit preserve checkbox carries panel values across
            // sources — the panel reflects the main-preview video, not the
            // files being enqueued. Gated on isPreserveActive so a ghost
            // checkbox value in settings never exempts Simple mode.
            if (!window.exportSettings.isPreserveActive()) {
                delete additional.output.output_width;
                delete additional.output.output_height;
                delete additional.output.bitrate;
            }
            return additional;
        }
        function add(outFolder: string, urls: list<url>, crmProxyGyroByProxyArg: var): void {
            let crmProxyGyroByProxy = crmProxyGyroByProxyArg || {};
            try {
                const filteredJson = render_queue.filter_paired_gyroflow_siblings(
                    JSON.stringify(urls.map(u => u.toString())),
                    JSON.stringify(fileDialog.extensions)
                );
                urls = JSON.parse(filteredJson);
            } catch (e) {
                console.log("filter_paired_gyroflow_siblings failed:", e);
            }
            if (!urls.length) return;
            try {
                const crmCount = urls.filter(u => filesystem.get_filename(u).toLowerCase().endsWith(".crm")).length;
                const pairs = JSON.parse(render_queue.crm_proxy_pairs(JSON.stringify(urls.map(u => u.toString()))));
                if (!controller.supports_native_crm() && crmCount > 0 && pairs.length !== crmCount) {
                    const proxySet = {};
                    const pairedCrmUrls = {};
                    for (const pair of pairs) {
                        proxySet[pair.proxy_url] = true;
                        pairedCrmUrls[pair.crm_url] = true;
                    }
                    urls = urls.filter(u => !filesystem.get_filename(u).toLowerCase().endsWith(".crm") || pairedCrmUrls[u.toString()]);
                    const firstVideoUrl = render_queue.first_renderable_video_file(
                        JSON.stringify(urls.map(u => u.toString())),
                        JSON.stringify(fileDialog.extensions)
                    );
                    if (!firstVideoUrl) {
                        messageBox(Modal.Error, qsTr("Canon CRM files must be loaded together with a same-name proxy video."), [ { text: qsTr("Ok") } ]);
                        return;
                    }
                }
                for (const pair of pairs) {
                    if (!controller.supports_native_crm()) crmProxyGyroByProxy[pair.proxy_url] = pair.crm_url;
                }
                try {
                    const filteredJson = render_queue.filter_raw_proxy_siblings(
                        JSON.stringify(urls.map(u => u.toString())),
                        JSON.stringify(fileDialog.extensions)
                    );
                    urls = JSON.parse(filteredJson);
                } catch (e) {
                    console.log("filter_raw_proxy_siblings failed:", e);
                }
                if (!controller.supports_native_crm()) urls = urls.filter(u => !filesystem.get_filename(u).toLowerCase().endsWith(".crm"));
            } catch (e) {
                console.log("crm_proxy_pairs failed:", e);
            }
            if (!urls.length) return;

            try {
                const filteredJson = render_queue.filter_r3d_spanned_parts(
                    JSON.stringify(urls.map(u => u.toString()))
                );
                urls = JSON.parse(filteredJson);
            } catch (e) {
                console.log("filter_r3d_spanned_parts failed:", e);
            }
            if (!urls.length) return;

            try {
                const jsonlPairs = JSON.parse(render_queue.jsonl_video_pairs(
                    JSON.stringify(urls.map(u => u.toString())),
                    JSON.stringify(fileDialog.extensions)
                ));
                for (const pair of jsonlPairs) {
                    crmProxyGyroByProxy[pair.video_url] = pair.jsonl_url;
                }
            } catch (e) {
                console.log("jsonl_video_pairs failed:", e);
            }
            urls = urls.filter(u => !filesystem.get_filename(u).toLowerCase().endsWith(".jsonl"));
            if (!urls.length) return;

            let foldersWithoutAccess = [];
            let additional = prepareBatchAdditionalData(window.getAdditionalProjectData());
            const deferIosPhotoOutput = window.deferIosPhotoQueueOutputCheck(urls);
            if (!outFolder) {
                if (isSandboxed && !deferIosPhotoOutput && (Qt.platform.os === "android" || Qt.platform.os === "ios")) {
                    const sourceFolders = [...new Set(urls.map(url => filesystem.get_folder(url).toString()))];
                    foldersWithoutAccess = sourceFolders.filter(folder => !filesystem.can_create_file(folder, "check.tmp"));
                }
                // Direct folder imports can already be writable. Only request
                // an output grant when source access is actually missing.
                if (Qt.platform.os === "android" && foldersWithoutAccess.length > 0) {
                    const fixed = window.exportSettings ? window.exportSettings.queueFixedOutputPath : "";
                    if (fixed && filesystem.can_create_file(fixed, "check.tmp")) {
                        add(fixed, urls, crmProxyGyroByProxy);
                        return;
                    }
                    window.outputFile.selectFolder("", function(folder_url) {
                        if (window.exportSettings) {
                            window.exportSettings.queueFixedOutputPath = folder_url;
                            window.exportSettings.queueOutputMode = 1;
                        }
                        filesystem.folder_access_granted(folder_url);
                        Qt.callLater(filesystem.save_allowed_folders);
                        add(folder_url, urls, crmProxyGyroByProxy);
                    });
                    return;
                }
                delete additional.output.output_folder;
                delete additional.output.output_filename;
                if (isSandboxed && !deferIosPhotoOutput && Qt.platform.os !== "android" && Qt.platform.os !== "ios") {
                    for (const url of urls) {
                        const folder = filesystem.get_folder(url);
                        if (!foldersWithoutAccess.includes(folder) && !filesystem.can_create_file(folder, "check.tmp")) {
                            foldersWithoutAccess.push(folder);
                        }
                    }
                }
            } else {
                additional.output.output_folder = outFolder;
                delete additional.output.output_filename;
                if (isSandboxed && !deferIosPhotoOutput) {
                    if (!foldersWithoutAccess.includes(outFolder) && !filesystem.can_create_file(outFolder, "check.tmp")) {
                        foldersWithoutAccess.push(outFolder);
                    }
                }
            }
            if (foldersWithoutAccess.length > 0) {
                if (Qt.platform.os === "android" || Qt.platform.os === "ios") {
                    messageBox(Modal.Info, qsTr("Please confirm the output folder"), [
                        { text: qsTr("Choose folder"), clicked: function() {
                            window.outputFile.selectFolder(foldersWithoutAccess[0], function(selected) {
                                add(selected, urls, crmProxyGyroByProxy);
                            });
                        } }
                    ]);
                    return;
                }
                console.log("Folders without write access:", foldersWithoutAccess);
                let remaining = foldersWithoutAccess.length;
                for (const folder of foldersWithoutAccess) {
                    remaining--;
                    let el = messageBox(Modal.Info, Qt.platform.os === "ios"
                        ? qsTr("Please confirm the output folder")
                        : qsTr("Due to file access restrictions, you need to select the destination folder manually.\nClick Ok and select the destination folder."), [
                        { text: Qt.platform.os === "ios" ? qsTr("Choose folder") : qsTr("Ok"), clicked: () => {
                            outputFile.selectFolder(folder, function(_) { if (!remaining) add(outFolder, urls, crmProxyGyroByProxy); });
                        }},
                    ], undefined, Text.AutoText, "file-access-restriction");
                    if (!el) { // Don't show again triggered
                        outputFile.selectFolder(folder, function(_) { if (!remaining) add(outFolder, urls, crmProxyGyroByProxy); });
                    }
                }
                return;
            }
            let urlsReady = [];
            let urlsRequiringSdk = [];
            for (const url of urls) {
                if (controller.check_external_sdk(filesystem.get_filename(url))) {
                    urlsRequiringSdk.push(url);
                } else {
                    urlsReady.push(url);
                }
            }
            if (urlsRequiringSdk.length > 0) {
                if (urlsReady.length > 0) {
                    add(outFolder, urlsReady, crmProxyGyroByProxy);
                }
                root.ensureExternalSdkForQueue(urlsRequiringSdk, function() { add(outFolder, urlsRequiringSdk, crmProxyGyroByProxy); });
                return;
            }
            // Keep the base additional_data as an object so per-url image
            // sequence metadata can be merged in below; stringify a shared copy
            // for the r3d/nev sequential path (sequences never go there).
            const additionalObj = additional;
            additional = JSON.stringify(additionalObj);

            // Natural sort the URLs
            const ne = str => str.toString().replace(/\d+/g, n => n.padStart(8, "0"));
            const nc = (a,b) => ne(a).localeCompare(ne(b));
            urls.sort(nc);

            // RED RAW files must be loaded sequentially (REDline SDK doesn't support concurrent decoding)
            const redRawUrls = urls.filter(u => {
                const lower = u.toString().toLowerCase();
                return lower.endsWith(".r3d") || lower.endsWith(".nev");
            });
            const otherUrls = urls.filter(u => {
                const lower = u.toString().toLowerCase();
                return !lower.endsWith(".r3d") && !lower.endsWith(".nev");
            });
            for (const url of otherUrls) {
                // Inject per-url image-sequence metadata (folder-scanned dng
                // patterns) so a whole sequence loads as one job. Plain files
                // keep the unmodified shared additional_data.
                const seqMeta = root.pendingSequenceMeta[root.seqKey(url)];
                let perUrlAdditional = additional;
                if (seqMeta) {
                    perUrlAdditional = JSON.stringify(Object.assign({}, additionalObj, { image_sequence: seqMeta }));
                    delete root.pendingSequenceMeta[root.seqKey(url)];
                }
                const job_id = render_queue.add_file(url.toString(), crmProxyGyroByProxy[url.toString()] || "", perUrlAdditional);
                if (window.useMobileWorkspace) window.rememberMobileDefaults(job_id, url.toString());
                root.trackPendingFile(job_id, url.toString());
            }
            if (otherUrls.length > 0) loader.updateStatus();
            if (redRawUrls.length > 0) {
                r3dSeqLoader.startSequential(redRawUrls, additional, crmProxyGyroByProxy);
            }
            // Filename sorting happens in onAdded (per-job, after q.push).
            // add_file returns synchronously but the actual model insertion is
            // queued, so sorting here would always be a no-op.
        }
        onLoadFiles: (urls) => {
            const inputCount = urls.length;
            console.log("[queue_drop:drop] urls=" + inputCount);
            if (!inputCount) {
                console.log("[queue_drop:drop] reason=no_urls");
                return;
            }
            // [queue-pair-ux T4] 分类文件：_mix.bin 为陀螺仪文件，无扩展名尝试作为文件夹，其他为视频
            try {
                let urlStrings = [];
                for (const url of urls) urlStrings.push(url.toString());
                urls = JSON.parse(render_queue.filter_supported_drop_items(
                    JSON.stringify(urlStrings),
                    JSON.stringify(fileDialog.extensions)
                ));
            } catch (e) {
                console.log("filter_supported_drop_items failed:", e);
            }
            try {
                urls = JSON.parse(render_queue.filter_non_source_inputs(
                    JSON.stringify(urls.map(u => u.toString()))
                ));
            } catch (e) {
                console.log("filter_non_source_inputs failed:", e);
            }
            console.log("[queue_drop:filter] input=" + inputCount + " filtered=" + urls.length);
            if (!urls.length) {
                console.log("[queue_drop:drop] reason=filtered_empty");
                return;
            }
            let videoUrls = [];
            let jsonlUrls = [];
            // Gyro files registered during this drop; used to tell "nothing
            // usable in the selection" (prompt) apart from "gyro-only
            // selection" (legitimate silent path) when no videos were found.
            let gyroFilesAdded = 0;
            // Image sequences found while scanning dropped folders that still
            // need a user-provided frame rate (no telemetry fps). Resolved via
            // a chained prompt before add() runs (see resolveFpsPromptsThen).
            let pendingFpsPrompts = [];
            for (const url of urls) {
                const fname = filesystem.get_filename(url).toLowerCase();
                if (render_queue.is_gyro_mix_file(url.toString())) {
                    render_queue.add_gyro_file(url.toString());
                    gyroFilesAdded += 1;
                } else if (fname.endsWith(".crm")) {
                    videoUrls.push(url);
                } else if (fname.endsWith(".bin")) {
                    continue;
                } else if (filesystem.is_dir(url)) {
                    // Native directory check (covers folders with dots in their
                    // name like `Footage.2024`, as well as RED `.RDC`/`.RDM`
                    // bundles). Let Rust recursively scan for gyro _mix.bin
                    // files AND video files (max depth 3, max 600 videos,
                    // filtered by fileDialog.extensions, excluding files whose
                    // stem ends with the configured output suffix, e.g.
                    // _stabilized).
                    gyroFilesAdded += render_queue.add_gyro_folder(url.toString());
                    try {
                        const jsonStr = render_queue.list_video_files_in_folder(
                            url.toString(),
                            JSON.stringify(fileDialog.extensions)
                        );
                        const more = JSON.parse(jsonStr);
                        // list_video_files_in_folder now returns objects (not
                        // plain strings). Plain files come first, image-sequence
                        // entries (consecutively-numbered frames merged into one
                        // %0Nd pattern) come last. For sequences, resolve the fps
                        // and remember the image_sequence metadata keyed by the
                        // pattern url so add() can inject it per-url later.
                        for (const entry of more) {
                            if (entry && entry.is_sequence) {
                                videoUrls.push(entry.url);
                                let seqFps = 0;
                                try { seqFps = controller.get_image_sequence_fps(entry.first_frame_url); } catch (e) { seqFps = 0; }
                                if (seqFps > 0) {
                                    root.pendingSequenceMeta[root.seqKey(entry.url)] = { fps: seqFps, start: entry.image_sequence_start, frame_count: entry.frame_count, first_frame_url: entry.first_frame_url };
                                } else {
                                    // No telemetry fps: defer to a frame-rate prompt (chained later).
                                    root.pendingSequenceMeta[root.seqKey(entry.url)] = { fps: 0, start: entry.image_sequence_start, frame_count: entry.frame_count, first_frame_url: entry.first_frame_url };
                                    pendingFpsPrompts.push({ url: entry.url.toString(), key: root.seqKey(entry.url), first_frame_url: entry.first_frame_url });
                                }
                            } else if (entry && entry.url !== undefined) {
                                videoUrls.push(entry.url);
                            } else {
                                // Defensive: tolerate legacy string return shape.
                                videoUrls.push(entry);
                            }
                        }
                    } catch (e) {
                        console.log("list_video_files_in_folder failed:", e);
                    }
                    try {
                        const crmJsonStr = render_queue.list_crm_proxy_files_in_folder(
                            url.toString(),
                            JSON.stringify(fileDialog.extensions)
                        );
                        const crmMore = JSON.parse(crmJsonStr);
                        for (const v of crmMore) {
                            if (!videoUrls.map(x => x.toString()).includes(v)) videoUrls.push(v);
                        }
                    } catch (e) {
                        console.log("list_crm_proxy_files_in_folder failed:", e);
                    }
                    try {
                        const jsonlStr = render_queue.list_jsonl_files_in_folder(url.toString());
                        const jsonlMore = JSON.parse(jsonlStr);
                        for (const j of jsonlMore) {
                            jsonlUrls.push(j);
                        }
                    } catch (e) {
                        console.log("list_jsonl_files_in_folder failed:", e);
                    }
                } else if (fname.endsWith(".jsonl")) {
                    jsonlUrls.push(url);
                } else {
                    videoUrls.push(url);
                }
            }
            if (!videoUrls.length) {
                console.log("[queue_drop:drop] reason=no_video_urls filtered=" + urls.length + " gyroAdded=" + gyroFilesAdded);
                if (!gyroFilesAdded) {
                    // Nothing usable at all (e.g. an empty or unsupported-only
                    // folder): tell the user instead of silently doing nothing.
                    messageBox(Modal.Info, qsTr("No supported files were found in the selection."), [ { text: qsTr("Ok") } ]);
                }
                return;
            }
            console.log("[queue_drop:queue] queued=" + videoUrls.length);
            const proceed = () => {
                if (!videoUrls.length) {
                    // All sequence fps prompts were cancelled.
                    console.log("[queue_drop:drop] reason=all_sequences_cancelled");
                    return;
                }
                const submitUrls = jsonlUrls.length ? videoUrls.concat(jsonlUrls) : videoUrls;
                const firstVideoUrl = render_queue.first_renderable_video_file(
                    JSON.stringify(videoUrls.map(u => u.toString())),
                    JSON.stringify(fileDialog.extensions)
                );
                if (!firstVideoUrl) {
                    add("", submitUrls);
                } else {
                    // [queue-batch-streamline T4] 使用 Export 设置的默认路径，跳过弹窗
                    let outFolder = "";
                    if (window.exportSettings && window.exportSettings.queueOutputMode === 1) {
                        const fixedPath = window.exportSettings.queueFixedOutputPath;
                        if (fixedPath) {
                            outFolder = fixedPath;
                        } else if (!window.deferIosPhotoQueueOutputCheck(videoUrls)) {
                            window.outputFile.selectFolder("", function(folder_url) {
                                if (window.exportSettings) {
                                    window.exportSettings.queueFixedOutputPath = folder_url;
                                }
                                add(folder_url, submitUrls);
                            });
                            return;
                        }
                    }
                    add(outFolder, submitUrls);
                }
            };
            // Sequences without telemetry fps need a frame-rate prompt. Chain
            // the prompts (Cancel drops that sequence from the queue), then run
            // the rest of the pipeline. With no pending prompts this is fully
            // synchronous and behaves exactly as before.
            const resolveFpsPromptsThen = (i, done) => {
                if (i >= pendingFpsPrompts.length) { done(); return; }
                const item = pendingFpsPrompts[i];
                const dlg = messageBox(Modal.Info, qsTr("Image sequence has been detected.\nPlease provide frame rate: "), [
                    { text: qsTr("Ok"), accent: true, clicked: function() {
                        const fps = dlg.mainColumn.children[1].value;
                        settings.setValue("imageSequenceFps", fps);
                        const meta = root.pendingSequenceMeta[item.key];
                        if (meta) meta.fps = fps;
                        resolveFpsPromptsThen(i + 1, done);
                    } },
                    { text: qsTr("Cancel"), clicked: function() {
                        // Drop this sequence: forget its meta and remove it from the queue.
                        delete root.pendingSequenceMeta[item.key];
                        videoUrls = videoUrls.filter(u => u.toString() !== item.url);
                        resolveFpsPromptsThen(i + 1, done);
                    } },
                ]);
                const nf = Qt.createComponent("components/NumberField.qml").createObject(dlg.mainColumn, { precision: 3, unit: "fps", value: +settings.value("imageSequenceFps", "30") });
                nf.anchors.horizontalCenter = dlg.mainColumn.horizontalCenter;
            };
            resolveFpsPromptsThen(0, proceed);
        }
    }

    LinkButton {
        visible: !isMobile;
        anchors.left: parent.left;
        anchors.bottom: parent.bottom;
        anchors.margins: 5 * dpiScale;
        leftPadding: 5 * dpiScale; rightPadding: 5 * dpiScale;
        property int currentOption: 0;
        property var options: [
            QT_TRANSLATE_NOOP("Popup", "Do nothing"),
            QT_TRANSLATE_NOOP("Popup", "Shut down the computer"),
            QT_TRANSLATE_NOOP("Popup", "Restart the computer"),
            QT_TRANSLATE_NOOP("Popup", "Sleep"),
            QT_TRANSLATE_NOOP("Popup", "Hibernate"),
            QT_TRANSLATE_NOOP("Popup", "Logout"),
            QT_TRANSLATE_NOOP("Popup", "Close Gyroflow")
        ];
        text: qsTr("When rendering is finished: %1").arg(qsTranslate("Popup", options[currentOption])).trim();
        onClicked: if (p0.visible) { p0.close(); } else { p0.open(); }
        onCurrentOptionChanged: render_queue.when_done = currentOption;
        Popup {
            id: p0;
            model: parent.options;
            currentIndex: parent.currentOption;
            width: maxItemWidth + 10 * dpiScale;
            x: parent.width - width;
            y: itemHeight;
            itemHeight: 25 * dpiScale;
            font.pixelSize: 11 * dpiScale;
            onClicked: i => parent.currentOption = i;
        }
    }
    LinkButton {
        id: queueSettings;
        anchors.right: parent.right;
        anchors.bottom: parent.bottom;
        anchors.margins: 5 * dpiScale;
        leftPadding: 5 * dpiScale; rightPadding: 5 * dpiScale;
        visible: !window.isSimpleMode;
        text: qsTr("Queue settings");
        onClicked: if (queueSettingsMenu.visible) { queueSettingsMenu.dismiss(); } else { queueSettingsMenu.popup(queueSettings, 0, height); }

        function setParallelRenders(v: int, menuItem: Menu): void {
            v = Math.min(6, Math.max(v, 1));

            render_queue.parallel_renders = v;
            // [parallel-default-3] Bumped default from 1 to 3; use a new setting key
            // so legacy stored values don't override the new default on upgrade
            settings.setValue("parallelRenders_v2", v);

            if (!menuItem || typeof menuItem.count !== "number") return;
            for (let i = 0; i < menuItem.count; ++i) {
                const item = menuItem.itemAt(i);
                const action = menuItem.actionAt(i);
                if (item && action && item instanceof QQC.MenuItem) {
                    action.checked = i == v - 1;
                }
            }
        }
        function setOverwriteAction(v: int, menuItem: Menu): void {
            v = Math.min(3, Math.max(v, 0));

            render_queue.overwrite_mode = v;
            settings.setValue("defaultOverwriteAction", v);

            if (!menuItem || typeof menuItem.count !== "number") return;
            for (let i = 0, j = 0; i < menuItem.count; ++i) {
                const item = menuItem.itemAt(i);
                const action = menuItem.actionAt(i);
                if (item && action && item instanceof QQC.MenuItem) {
                    action.checked = j == v;
                    j++;
                }
            }
        }
        function setExportMode(v: int, menuItem: Menu): void {
            v = Math.min(4, Math.max(v, 0));

            render_queue.export_project = v;
            settings.setValue("exportMode", v);

            if (!menuItem || typeof menuItem.count !== "number") return;
            for (let i = 0; i < menuItem.count; ++i) {
                const item = menuItem.itemAt(i);
                const action = menuItem.actionAt(i);
                if (item && action && item instanceof QQC.MenuItem) {
                    action.checked = i == v;
                }
            }
        }

        Menu {
            id: queueSettingsMenu;
            Menu {
                id: parallelRendersMenu;
                title: qsTr("Number of parallel renders");
                Action { text: "1"; onTriggered: queueSettings.setParallelRenders(1, parallelRendersMenu);  }
                Action { text: "2"; onTriggered: queueSettings.setParallelRenders(2, parallelRendersMenu);  }
                Action { text: "3"; onTriggered: queueSettings.setParallelRenders(3, parallelRendersMenu);  }
                Action { text: "4"; onTriggered: queueSettings.setParallelRenders(4, parallelRendersMenu);  }
                Action { text: "5"; onTriggered: queueSettings.setParallelRenders(5, parallelRendersMenu);  }
                Action { text: "6"; onTriggered: queueSettings.setParallelRenders(6, parallelRendersMenu);  }
                Component.onCompleted: queueSettings.setParallelRenders(+settings.value("parallelRenders_v2", 3), parallelRendersMenu);
            }
            Menu {
                id: overwriteActionMenu;
                title: qsTr("Default overwrite action");
                Action { text: qsTr("Ask");            onTriggered: queueSettings.setOverwriteAction(0, overwriteActionMenu); }
                QQC.MenuSeparator { verticalPadding: 5 * dpiScale; }
                Action { text: qsTr("Overwrite file"); onTriggered: queueSettings.setOverwriteAction(1, overwriteActionMenu); }
                Action { text: qsTr("Rename file");    onTriggered: queueSettings.setOverwriteAction(2, overwriteActionMenu); }
                Action { text: qsTr("Skip file");      onTriggered: queueSettings.setOverwriteAction(3, overwriteActionMenu); }
                // Simple mode always uses silent overwrite (1) and must NOT read the Full-mode
                // QSettings "defaultOverwriteAction" — otherwise the RenderQueue loader
                // overwrites App.qml's Component.onCompleted setting and the "file exists"
                // inline prompt reappears for Simple users.
                Component.onCompleted: {
                    if (window && window.isSimpleMode) {
                        render_queue.overwrite_mode = 1;
                        for (let i = 0; i < overwriteActionMenu.count; ++i) {
                            const action = overwriteActionMenu.actionAt(i);
                            if (action) action.checked = false;
                        }
                    } else {
                        queueSettings.setOverwriteAction(+settings.value("defaultOverwriteAction", 0), overwriteActionMenu);
                    }
                }
            }
            Menu {
                id: exportModeMenu;
                title: qsTr("Export mode");
                Action { text: qsTr("Stabilized video");                               onTriggered: queueSettings.setExportMode(0, exportModeMenu); }
                Action { text: qsTr("Project file");                                   onTriggered: queueSettings.setExportMode(1, exportModeMenu); }
                Action { text: qsTr("Project file (including gyro data)");             onTriggered: queueSettings.setExportMode(2, exportModeMenu); }
                Action { text: qsTr("Project file (including processed gyro data)");   onTriggered: queueSettings.setExportMode(3, exportModeMenu); }
                Action { text: qsTr("Stabilized video + Project file with gyro data"); onTriggered: queueSettings.setExportMode(4, exportModeMenu); }
                Component.onCompleted: queueSettings.setExportMode(+settings.value("exportMode", 0), exportModeMenu);
            }
            QQC.MenuSeparator { verticalPadding: 5 * dpiScale; }
            Action { checked: settings.value("showQueueWhenAdding", true); text: qsTr("Show queue when adding an item"); onTriggered: { checked = !checked; settings.setValue("showQueueWhenAdding", checked); } }
            Action { text: qsTr("Clear render queue"); onTriggered: {
                // Shared post-clear cleanup so the two branches cannot drift. When a
                // render is in progress the queue can only be emptied by stopping it
                // first (stop_and_clear), which interrupts the running job; otherwise
                // a plain clear() empties it. Either path also clears loaded gyro
                // files and the session deep-match learned clock shift (Rust side).
                var finishClear = function(stopFirst) {
                    if (stopFirst)
                        render_queue.stop_and_clear();
                    else
                        render_queue.clear();
                    // [queue-lifecycle T5] 清空队列时同时清空陀螺仪和 match 警告
                    render_queue.clear_gyro_files();
                    root.matchWarning = "";
                    root.resetConvertFormatBatchState();
                    // play-hint-after-deep-match: the batch is gone, so the
                    // pending-stabilize hint has nothing left to point at.
                    window.deepMatchStabilizePending = false;
                };
                if (render_queue.status === "active") {
                    messageBox(Modal.Warning, qsTr("A render is in progress. Clearing the queue will stop the whole queue and interrupt the running job. Stop and clear?"), [
                        { text: qsTr("Stop and clear"), clicked: function() { finishClear(true); } },
                        { text: qsTr("Cancel"), accent: true },
                    ]);
                } else {
                    messageBox(Modal.Warning, qsTr("Are you sure you want to remove all items from the render queue?"), [
                        { text: qsTr("Yes"), clicked: function() { finishClear(false); } },
                        { text: qsTr("No"), accent: true },
                    ]);
                }
            } }
        }
    }

    // [T22] 匹配延迟 Timer，放在 root 级别避免 Button 嵌套问题
    Timer {
        id: matchTimer;
        interval: 100;
        onTriggered: {
            render_queue.auto_rotate = window.batchState ? window.batchState.autoRotate : false;
            render_queue.batch_match_gyro();
        }
    }

    // R3D sequential loader: loads R3D files one at a time to avoid RED SDK concurrent crash.
    // Tracks waitingJobId so duplicate added signals (e.g. default preset apply_preset) or
    // unrelated non-R3D jobs cannot advance the queue prematurely.
    QtObject {
        id: r3dSeqLoader;
        property var queue: []
        property string additional: ""
        property var gyroByVideo: ({})
        property bool waiting: false
        property real waitingJobId: 0
        function startSequential(urls: list<url>, additionalData: string, gyroByVideoArg: var): void {
            if (waiting && waitingJobId > 0) {
                queue = queue.concat([...urls]);
                additional = additionalData;
                const extraGyro = gyroByVideoArg || {};
                gyroByVideo = Object.assign({}, gyroByVideo, extraGyro);
                return;
            }
            queue = [...urls];
            additional = additionalData;
            gyroByVideo = gyroByVideoArg || {};
            waiting = false;
            waitingJobId = 0;
            loadNext();
        }
        function loadNext(): void {
            if (queue.length === 0) {
                // Filename sort happens in onAdded for each R3D added.
                return;
            }
            const url = queue.shift();
            const job_id = render_queue.add_file(url.toString(), gyroByVideo[url.toString()] || "", additional);
            if (window.useMobileWorkspace) window.rememberMobileDefaults(job_id, url.toString());
            if (job_id > 0) {
                waiting = true;
                waitingJobId = job_id;
                root.trackPendingFile(job_id, url.toString());
                loader.updateStatus();
            } else Qt.callLater(loadNext);
        }
    }

    LoaderOverlay {
        id: loader;
        active: false;
        property var pendingJobs: ({});
        // Filenames of jobs that opened but produced no usable VideoInfo
        // (add_skipped). Reported once as an aggregate notice when the current
        // batch drains, then cleared.
        property var skippedFiles: [];
        // Filenames skipped because the same input is already in the queue
        // (add_skipped with reason "duplicate"); separate notice wording.
        property var duplicateFiles: [];
        function updateStatus(): void { active = Object.keys(pendingJobs).length > 0; }
    }

    // When the current batch drains (no more pending jobs), surface a single
    // aggregate notice if any files were skipped, then reset the list. Called
    // from onAdded / onError / onAdd_skipped so the last job — whatever its
    // outcome — triggers the notice exactly once.
    function checkBatchDrain(): void {
        if (Object.keys(loader.pendingJobs).length > 0) return;
        if (loader.skippedFiles.length > 0) {
            const n = loader.skippedFiles.length;
            loader.skippedFiles = [];
            messageBox(Modal.Warning, qsTr("%1 files could not be read and were skipped.").arg(n), [{ text: qsTr("Ok") }]);
        }
        if (loader.duplicateFiles.length > 0) {
            const n = loader.duplicateFiles.length;
            loader.duplicateFiles = [];
            messageBox(Modal.Info, qsTr("%1 file(s) are already in the render queue.").arg(n), [{ text: qsTr("Ok") }]);
        }
    }
}
