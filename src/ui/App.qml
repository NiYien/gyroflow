// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

import QtQuick
import QtQuick.Window
import QtQuick.Controls as QQC
import QtQuick.Dialogs

import "."
import "components/"
import "menu/" as Menu
import "mobile/" as Mobile
import "mobile/MobileLogic.js" as MobileLogic
import "Util.js" as Util
import "menu/device_timezones.js" as DeviceTimezones

Rectangle {
    id: window;
    visible: true
    color: styleBackground;
    anchors.fill: parent;

    property QtObject controller: main_controller;
    property var appUpdateDialog: null;
    property var appUpdateProgressBar: null;
    property string appUpdateReadyMessage: "";
    // [update-deferral] While the first-launch onboarding (language picker + tutorial) is
    // active, the automatic update prompt is held here and shown once onboarding ends, so it
    // never pops up over the picker or the tutorial. Manual "check for updates" is unaffected.
    property var pendingAutoUpdate: null;
    property bool onboardingActive: false;

    // Linux exposes Resolve/OpenFX only; Adobe remains a Windows/macOS integration.
    // Host detection must not hide the installer when its target directory is absent.
    readonly property bool nlePluginsSupported: Qt.platform.os === "windows" || Qt.platform.os === "osx" || Qt.platform.os === "linux";

    // Simple mode is session-scoped: always starts true, never persisted to QSettings.
    property bool isSimpleMode: true;
    readonly property bool useMobileWorkspace: (isMobile || (typeof mobileUiTest !== "undefined" && mobileUiTest)) && isSimpleMode;
    property alias mobileUI: mobileWorkspaceLoader.item;
    property bool mobileSettingsReady: false;
    property bool mobileWorkspaceCreated: false;
    readonly property bool mobilePhotoPickerBusy: videoSourcePicker.busy;
    property var mobilePendingParams: ({});
    property var mobileDefaultJobs: ({});
    readonly property bool mobileAutoRotateAvailable: !!(simpleStab && simpleStab.isSenseFlow);
    onUseMobileWorkspaceChanged: {
        if (useMobileWorkspace) Qt.callLater(attachMobileWorkspace);
        else if (mobileWorkspaceCreated) {
            mobileSettingsReady = false;
            videoArea.vid.pause();
            videoArea.parent = videoAreaCol;
            videoArea.x = 0;
            videoArea.y = 0;
            videoArea.width = Qt.binding(() => videoAreaCol.width);
            videoArea.height = Qt.binding(() => videoAreaCol.height - (videoArea.fullScreen || isMobileLayout ? 0 : exportbar.height));
            simpleSensorLensSection.locked = false;
            Qt.callLater(reparentSimplePanels);
            Qt.callLater(window.isLandscapeChanged);
        }
    }

    function attachMobileWorkspace(): void {
        if (!useMobileWorkspace || !mobileUI) return;
        videoArea.parent = mobileUI.previewHost;
        videoArea.width = Qt.binding(() => mobileUI.previewHost.width);
        videoArea.height = Qt.binding(() => mobileUI.previewHost.height);
        simpleSensorLensSection.locked = true;
        pushToEnd(simpleSensorLensSection, mobileUI.settingsContent);
        if (window.motionData) {
            window.motionData.moveExperimentalControls(mobileUI.experimentalContent);
            window.motionData.moveTranslationControls(mobileUI.translationContent);
        }
        mobileSettingsReady = true;
    }
    function openMobilePreview(jobId: int): void {
        if (!mobileUI || videoArea.queueEditLoading || controller.video_loading_in_progress) return;
        const data = render_queue.get_gyroflow_data(jobId);
        if (!data) { mobileUI.notify(qsTr("This video is still loading.")); return; }
        const snapshot = MobileLogic.previewSnapshot(JSON.parse(data));
        videoArea.vid.pause();
        videoArea.loadGyroflowData(snapshot, jobId);
        Qt.callLater(mobileUI.previewLoaded);
    }
    function setMobileComparison(stable: bool): void {
        videoArea.fovOverviewBtn.checked = false;
        videoArea.stabEnabledBtn.checked = stable;
        videoArea.vid.forceRedraw();
    }
    function clearMobileQueue(): void { clearQueueAction.clicked(); }
    function resetMobilePairing(): void { resetPairingAction.clicked(); }
    function openMobileOutput(jobId: int): void {
        filesystem.open_file_externally(render_queue.get_mobile_output_url(jobId));
    }
    function shareMobileOutput(jobId: int): bool {
        const url = render_queue.get_mobile_output_url(jobId);
        return ui_tools.share_mobile_file(url);
    }
    function saveMobileOutputToFolder(jobId: int): void {
        outputFile.selectFolder("", function(folder) {
            if (!render_queue.retry_mobile_delivery(jobId, folder) && mobileUI)
                mobileUI.notify(qsTranslate("MobileWorkspace", "The output file is unavailable. Check the output folder."));
        });
    }
    function importMobileFiles(urls: var, autoplay: bool): void {
        if (!urls || !urls.length || !videoArea.queue) return;
        if (mobileUI && !mobileUI.inputsAllowed()) return;
        if (mobileUI && autoplay && urls.length === 1) mobileUI.pendingOpenUrl = urls[0].toString();
        videoArea.queue.dt.loadFiles(urls);
    }
    function rememberMobileDefaults(jobId: int, sourceUrl: string): void {
        if (!useMobileWorkspace || jobId <= 0 || filesystem.get_filename(sourceUrl).toLowerCase().endsWith(".gyroflow")) return;
        mobileDefaultJobs[jobId] = mobileGlobalParams();
    }
    Connections {
        target: render_queue;
        function onProcessing_done(job_id, by_preset): void {
            if (!window.useMobileWorkspace || !window.mobileDefaultJobs[job_id]) return;
            const params = window.mobileGlobalParams();
            delete window.mobileDefaultJobs[job_id];
            render_queue.batch_update_params(JSON.stringify([job_id]), JSON.stringify(params));
        }
    }
    function mobileGlobalParams(): var {
        return { smoothness: batchState.smoothness / 100,
            horizon_lock_amount: batchState.horizonLock ? batchState.horizonLockAmount : 0,
            zoom_mode: ["none", "dynamic", "static"][batchState.zoomMode],
            lens_correction: batchState.lensCorrection };
    }
    function flushMobileSettings(): void {
        if (!useMobileWorkspace || !mobileSettingsReady) return;
        const params = mobilePendingParams;
        mobilePendingParams = {};
        if (!Object.keys(params).length) return;
        const ids = JSON.parse(render_queue.get_all_video_job_ids_json());
        if (ids.length) render_queue.batch_update_params(JSON.stringify(ids), JSON.stringify(params));
        if (params.smoothness !== undefined) controller.set_smoothing_param("smoothness", params.smoothness);
        if (params.horizon_lock_amount !== undefined) controller.set_horizon_lock(params.horizon_lock_amount, 0, false, 0, false, 5, 500, 1, Infinity);
        if (params.zoom_mode !== undefined) controller.adaptive_zoom = params.zoom_mode === "none" ? 0 : params.zoom_mode === "static" ? -1 : 4;
        if (params.lens_correction !== undefined) controller.lens_correction_amount = params.lens_correction * 100;
        if (params.auto_rotate !== undefined) {
            render_queue.auto_rotate = params.auto_rotate;
            if (ids.length) {
                render_queue.set_batch_auto_rotate(JSON.stringify(ids), params.auto_rotate);
                if (render_queue.has_match_results()) render_queue.reapply_batch_auto_rotate(JSON.stringify(ids));
            }
        }
        if (videoArea.queue) videoArea.queue.matchVersion++;
    }
    // Simple-mode batch sync dirty flag (window-level because the AI sync toggle lives in
    // SimpleStabilization.qml). true = never synced / inputs changed since last sync.
    property bool syncDirty: true;
    // project-save-button: true = the main preview holds edits that are not in any
    // saved project file yet. Set by controller.request_recompute (the broadest
    // "a parameter changed" signal available - it covers lens / stabilization /
    // gyro / sync params but deliberately not export settings, which never trigger
    // a recompute). Cleared on a successful project export and once a video load
    // has fully settled. Runtime-only, never persisted. There is no value-level
    // comparison: reverting a parameter by hand does NOT clear the flag.
    property bool projectDirty: false;
    // [project-save-button] Clearing the flag must be deferred by one event loop
    // turn. Every clear trigger is followed synchronously by at least one
    // request_recompute: controller.rs emits message() and then request_recompute()
    // inside the same export-finished closure, and a video load applies the default
    // preset from within onTelemetry_loaded. Clearing inline would be undone
    // microseconds later and the button would never go grey. Passing a stable named
    // function to Qt.callLater also collapses the burst of clear requests that a
    // single load produces into one.
    function clearProjectDirty(): void { window.projectDirty = false; }
    function deferClearProjectDirty(): void { Qt.callLater(window.clearProjectDirty); }
    // play-hint-after-deep-match: set on deep match success, cleared when a batch
    // sync settles (the three syncDirty=false terminal sites in RenderQueue.qml)
    // or the queue is cleared. Runtime-only, never persisted. While set, playback
    // of a clip the stabilize step would still change shows a one-line hint.
    property bool deepMatchStabilizePending: false;
    // Android multi-pick callback. Set by a Button.onClicked just before opening
    // a FileDialog/FolderDialog; invoked by Connections.onUrls_opened (and the
    // single-URI Connections.onUrl_opened for parity) with the picked URL list.
    // Cleared after invocation. null -> default route (main viewer batch).
    property var pendingPickerCallback: null;
    // Last URL an Android picker returned, handed back as EXTRA_INITIAL_URI so the
    // next picker opens where the user left off. Session-only by design: it is not
    // a QSettings alias, so it needs no settings-whitelist entry.
    property string lastPickerUrl: "";
    // Opens the platform picker. On Android this bypasses Qt's FileDialog so the
    // intent can be aimed at DocumentsUI explicitly - some ROMs (HyperOS) reroute
    // the implicit ACTION_OPEN_DOCUMENT to their own picker, which declares
    // screenOrientation="behind", inherits this app's forced landscape and lays
    // out at roughly three rows per screen. Falls back to the supplied QML dialog
    // whenever there is no native path (every desktop platform, or a launch
    // failure on Android); the fallback delivers through the same urls_opened
    // bridge, so the callback stays valid either way.
    // mode: 0 = files, 1 = folder tree.
    function openPicker(mode, allowMultiple, callback, fallbackDialog, initialUrl) {
        if (Qt.platform.os === "android") {
            window.pendingPickerCallback = callback;
            if (filesystem.open_native_picker(mode, allowMultiple, initialUrl || window.lastPickerUrl)) return;
        }
        if (fallbackDialog.open2) fallbackDialog.open2(); else fallbackDialog.open();
    }
    function openMainFileDialog(): void {
        if (useMobileWorkspace && videoArea.queue) { videoArea.queue.requestMobileFiles(); return; }
        // Routes the picked batch into videoArea.loadMultipleFiles, matching the
        // desktop "Open" UX.
        videoSourcePicker.open(Qt.platform.os, function(urls) {
            videoArea.loadMultipleFiles(urls, false);
        }, fileDialog);
    }
    function deferIosPhotoQueueOutputCheck(urls: var): bool {
        if (window.exportSettings && window.exportSettings.mobileSaveToGallery) return true;
        return iosQueueOutputPolicy.deferAddTimeOutputCheck(urls);
    }
    function applySimpleModeDefaults(): void {
        // Force the sync overlays off when returning from Full mode. Cold start no
        // longer relies on this: StabilizationParams::default() has both off, and the
        // Synchronization.qml checkboxes no longer write `true` on construction. What
        // remains is the Full -> Simple transition, where a checkbox the user ticked in
        // Full mode must not follow them into Simple mode (the panel holding it is
        // hidden there, so they would have no way to turn it back off).
        controller.show_detected_features = false;
        controller.show_optical_flow = false;
    }
    // Hidden helper used by pushToEnd() to force re-ordering by transient detach.
    // Setting parent to the same value is a no-op (children stay in place); detaching
    // first guarantees the next attach appends to the end of the new parent's children.
    Item { id: reparentOrphanage; width: 0; height: 0; visible: false; enabled: false; }
    function pushToEnd(item, target): void {
        if (!item || !target) return;
        item.parent = reparentOrphanage;
        item.parent = target;
    }
    // Mobile Simple mode reparents the 4 Simple sections into 2 tabs (regardless of orientation).
    // Desktop keeps them in simpleModeContainer.
    function reparentSimplePanels(): void {
        if (!simpleVideoInfoSection || !simpleModeContainer) return;
        if (useMobileWorkspace) { Qt.callLater(attachMobileWorkspace); return; }
        if (window.motionData) {
            window.motionData.moveExperimentalControls(isSimpleMode ? simpleExperimentalContent : null);
            window.motionData.moveTranslationControls(isSimpleMode ? simpleTranslationContent : null);
        }
        const useTabs = isMobileLayout && isSimpleMode;
        const tab1 = useTabs ? simpleVideoGyroTab.inner : simpleModeContainer;
        const tab2 = useTabs ? simpleStabSettingsTab.inner : simpleModeContainer;
        pushToEnd(simpleVideoInfoSection,  tab1);
        pushToEnd(simpleVideoInfoHr,       tab1);
        pushToEnd(simpleSensorLensSection, tab1);
        pushToEnd(simpleSensorLensHr,      tab1);
        pushToEnd(simpleStabSection,       tab2);
        pushToEnd(simpleStabHr,            tab2);
        pushToEnd(simpleExperimentalSection, tab2);
        pushToEnd(simpleExperimentalHr,      tab2);
        pushToEnd(simpleSettingsSection,   tab2);
        if (useTabs) {
            // Push per-tab Full-mode LinkButtons to the end after sections are placed.
            pushToEnd(videoGyroFullModeBtn,   simpleVideoGyroTab.inner);
            pushToEnd(stabSettingsFullModeBtn, simpleStabSettingsTab.inner);
        } else {
            // Push desktop Simple's bottom toggle back to the end of simpleModeContainer.
            pushToEnd(simpleContainerFullModeBtnSpacerTop,    simpleModeContainer);
            pushToEnd(simpleContainerFullModeBtn,             simpleModeContainer);
            pushToEnd(simpleContainerFullModeBtnSpacerBottom, simpleModeContainer);
        }
        // Mobile Simple sticky bottom bar: move the two Simple buttons (Auto-sync / Export) into
        // a Column on the left and queueBtn on the right. Desktop reverts to its original
        // placement: two buttons in simpleExportBtnRow (Row) and queueBtn in renderBtnRow.
        // queueBtn.anchors.right must be toggled because Rectangle requires explicit anchors,
        // while Row auto-layouts its children.
        if (simpleAutoSyncBtn && simpleExportStabilizedBtn && queueBtn) {
            if (useTabs) {
                // Use pushToEnd (orphan→target) to force-reset positioner state,
                // then explicitly reset x and re-bind width via Qt.binding so a
                // stale Row-positioner x or stale width from a prior parent does
                // not survive the reparent (root cause of the mobile→desktop→mobile
                // layout corruption).
                pushToEnd(simpleAutoSyncBtn,         mobileSimpleExportBtnCol);
                pushToEnd(simpleExportStabilizedBtn, mobileSimpleExportBtnCol);
                simpleAutoSyncBtn.x = 0;
                simpleExportStabilizedBtn.x = 0;
                simpleAutoSyncBtn.width         = Qt.binding(function() { return mobileSimpleExportBtnCol.width; });
                simpleExportStabilizedBtn.width = Qt.binding(function() { return mobileSimpleExportBtnCol.width; });
                // Clear Rectangle-style anchors BEFORE reparenting into a Column,
                // so the Column positioner takes over without anchor warnings.
                queueBtn.anchors.right       = undefined;
                queueBtn.anchors.rightMargin = 0;
                pushToEnd(resetPairingBtn,  mobileQueueBtnCol);  // top of Column
                pushToEnd(clearQueueBtn,    mobileQueueBtnCol);
                pushToEnd(saveProjectBtn,   mobileQueueBtnCol);
                pushToEnd(queueBtn,         mobileQueueBtnCol);  // bottom of Column
                resetPairingBtn.x = 0;
                clearQueueBtn.x = 0;
                saveProjectBtn.x = 0;
                queueBtn.x = 0;
            } else {
                queueBtn.anchors.right       = undefined;
                queueBtn.anchors.rightMargin = 0;
                pushToEnd(simpleAutoSyncBtn,         simpleExportBtnRow);
                pushToEnd(simpleExportStabilizedBtn, simpleExportBtnRow);
                simpleAutoSyncBtn.width         = Qt.binding(function() { return simpleAutoSyncBtn.implicitWidth; });
                simpleExportStabilizedBtn.width = Qt.binding(function() { return simpleExportStabilizedBtn.implicitWidth; });
                // Clear the positions left by the mobile Column before desktop layout.
                simpleAutoSyncBtn.y = 0;
                simpleExportStabilizedBtn.y = 0;
                // Restore original child order in renderBtnRow:
                // resetPairingBtn, clearQueueBtn, saveProjectBtn, queueBtn.
                pushToEnd(resetPairingBtn, renderBtnRow);
                pushToEnd(clearQueueBtn,   renderBtnRow);
                pushToEnd(saveProjectBtn,  renderBtnRow);
                pushToEnd(queueBtn,        renderBtnRow);
            }
        }
        Qt.callLater(() => {
            if (tabs) tabs.updateHeights();
            if (simpleTabs) simpleTabs.updateHeights();
        });
    }
    onIsSimpleModeChanged: {
        render_queue.simple_mode = isSimpleMode;
        // [parallel-mode] Simple forces 3; Full honors user setting (defaults to 3)
        render_queue.parallel_renders = isSimpleMode ? 3 : +settings.value("parallelRenders_v2", 3);
        // [simple-overwrite] Simple forces silent overwrite (1); Full honors user setting
        render_queue.overwrite_mode = isSimpleMode ? 1 : +settings.value("defaultOverwriteAction", 0);
        if (isSimpleMode) applySimpleModeDefaults();
        reparentSimplePanels();
        // [tutorial] The overlay only knows simple-mode anchors; if the user
        // switches to full mode mid-tour, close it cleanly (treated as seen).
        if (!isSimpleMode && tutorialOverlay && tutorialOverlay.active) tutorialOverlay.skip();
    }

    function _isSenseFlow(s) { return (s || "").indexOf("SenseFlow") >= 0; }
    property bool isNiYienDevice: {
        if (controller.device_connected) return true;
        if (_isSenseFlow(videoArea.detectedCamera)) return true;
        if (window.motionData && _isSenseFlow(window.motionData.detectedFormat)) return true;
        if (window.batchState && _isSenseFlow(window.batchState.detectedSource)) return true;
        if (window.videoArea && window.videoArea.queue && window.videoArea.queue.gyroFilesInfo) {
            for (const info of window.videoArea.queue.gyroFilesInfo) {
                if (_isSenseFlow(info.detected_source)) return true;
            }
        }
        return false;
    }

    Component {
        id: appUpdateProgressBarComponent;
        QQC.ProgressBar {
            from: 0;
            to: 1;
            value: 0;
            indeterminate: true;
            visible: true;
            width: parent? parent.width : 240 * dpiScale;
        }
    }
    Component {
        id: appUpdateOptionComponent;
        Rectangle {
            id: updateOption;
            property string channelTitle: "";
            property string versionText: "";
            property string changelogText: "";
            property bool changelogTruncated: false;
            property bool stable: false;
            signal installClicked();

            width: parent ? parent.width : 360 * dpiScale;
            height: optionRow.height + 20 * dpiScale;
            color: styleBackground;
            border.width: 1 * dpiScale;
            border.color: stylePopupBorder;
            radius: 5 * dpiScale;

            Row {
                id: optionRow;
                x: 12 * dpiScale;
                y: 10 * dpiScale;
                width: parent.width - 2 * x;
                height: Math.max(optionText.implicitHeight, updateButton.height);
                spacing: 12 * dpiScale;

                Column {
                    id: optionText;
                    width: Math.max(120 * dpiScale, optionRow.width - updateButton.width - optionRow.spacing);
                    spacing: 5 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;

                    BasicText {
                        width: parent.width;
                        text: updateOption.channelTitle;
                        font.pixelSize: 14 * dpiScale;
                        font.bold: true;
                        wrapMode: Text.WordWrap;
                    }
                    BasicText {
                        width: parent.width;
                        text: qsTr("Version: %1").arg(updateOption.versionText);
                        font.pixelSize: 12 * dpiScale;
                        wrapMode: Text.WordWrap;
                    }
                    Flickable {
                        // Aggregated notes can span several versions; scroll
                        // inside the card so the Update button stays in view.
                        id: changelogFlick;
                        visible: updateOption.changelogText.length > 0;
                        width: parent.width;
                        height: Math.min(changelogTextItem.implicitHeight, 220 * dpiScale);
                        contentWidth: width;
                        contentHeight: changelogTextItem.implicitHeight;
                        boundsBehavior: Flickable.StopAtBounds;
                        clip: true;
                        QQC.ScrollBar.vertical: QQC.ScrollBar { }
                        BasicText {
                            id: changelogTextItem;
                            width: changelogFlick.width;
                            text: updateOption.changelogText;
                            textFormat: Text.MarkdownText;
                            font.pixelSize: 12 * dpiScale;
                            wrapMode: Text.WordWrap;
                        }
                    }
                    BasicText {
                        visible: updateOption.changelogTruncated;
                        width: parent.width;
                        // Pass the app UI language so the history page opens
                        // in the same language (it falls back to English).
                        text: "<a href=\"https://niyien.com/changelog/?lang=" + encodeURIComponent(settings.value("lang", "en")) + "\">" + qsTr("See the full update history for earlier versions") + "</a>";
                        textFormat: Text.StyledText;
                        font.pixelSize: 12 * dpiScale;
                        wrapMode: Text.WordWrap;
                    }
                }
                Button {
                    id: updateButton;
                    text: qsTranslate("NlePlugins", "Update");
                    accent: updateOption.stable;
                    width: Math.max(64 * dpiScale, implicitWidth);
                    anchors.verticalCenter: parent.verticalCenter;
                    onClicked: updateOption.installClicked();
                }
            }
        }
    }

    property bool isLandscape: width > height;
    onIsLandscapeChanged: {
        if (useMobileWorkspace) return;
        if (isLandscape) {
            // Landscape layout
            leftPanel.y = 0;
            rightPanel.x = Qt.binding(() => (window.isMobileLayout || window.isSimpleMode ? 0 : leftPanel.width) + videoAreaCol.width);
            rightPanel.y = 0;
            videoAreaCol.x = Qt.binding(() => (videoArea.fullScreen || window.isMobileLayout || window.isSimpleMode ? 0 : leftPanel.width));
            videoAreaCol.width = Qt.binding(() => mainLayout.width - (videoArea.fullScreen? 0 : (window.isMobileLayout || window.isSimpleMode ? 0 : leftPanel.width) + rightPanel.width));
            videoAreaCol.height = Qt.binding(() => mainLayout.height);
            leftPanel.fixedWidth = 0;
            rightPanel.fixedWidth = 0;
        } else {
            // Portrait layout
            videoAreaCol.y = 0;
            videoAreaCol.x = 0;
            videoAreaCol.width = Qt.binding(() => window.width);
            videoAreaCol.height = Qt.binding(() => window.height * (videoArea.fullScreen? 1 : (window.isMobileLayout? (window.videoArea.vid.loaded && window.videoArea.vid.height > window.videoArea.vid.width? 0.6 : 0.4) : 0.5)));
            leftPanel.fixedWidth = Qt.binding(() => window.width * 0.4);
            rightPanel.fixedWidth = Qt.binding(() => window.width * (window.isMobileLayout? 1.0 : 0.6));
            leftPanel.y = Qt.binding(() => videoAreaCol.height);
            rightPanel.x = Qt.binding(() => window.isMobileLayout? 0 : leftPanel.width);
            rightPanel.y = Qt.binding(() => videoAreaCol.height);
        }
    }
    // property bool isMobileLayout: width < (1500 * dpiScale);
    property bool isMobileLayout: useMobileWorkspace || (((isMobile && screenSize < 7.0) || forceMobileLayout) && !forceDesktopLayout);
    onIsMobileLayoutChanged: {
        if (isMobileLayout) {
            vidInfo      .parent = inputsTab.inner;
            vidInfoHr    .parent = inputsTab.inner;
            lensProfile  .parent = inputsTab.inner;
            lensProfileHr.parent = inputsTab.inner;
            motionData   .parent = inputsTab.inner;

            sync    .parent = paramsTab.inner;
            syncHr  .parent = paramsTab.inner;
            stab    .parent = paramsTab.inner;
            stabHr  .parent = paramsTab.inner;
            advanced.parent = paramsTab.inner;
            advancedHr.parent = paramsTab.inner;
            nlePlugins.parent = paramsTab.inner;

            outputPathLabel.parent = exportTab.inner;
            renderBtnRow   .parent = exportTab.inner;
            exportSettings .parent = exportTab.inner;
        } else {
            vidInfo      .parent = leftPanel.col;
            vidInfoHr    .parent = leftPanel.col;
            lensProfile  .parent = leftPanel.col;
            lensProfileHr.parent = leftPanel.col;
            motionData   .parent = leftPanel.col;

            sync          .parent = fullModeCol;
            syncHr        .parent = fullModeCol;
            stab          .parent = fullModeCol;
            stabHr        .parent = fullModeCol;
            exportSettings.parent = fullModeCol;
            exportHr      .parent = fullModeCol;
            advanced      .parent = fullModeCol;
            advancedHr    .parent = fullModeCol;
            nlePlugins    .parent = fullModeCol;

            outputPathLabel.parent = exportbar;
            renderBtnRow   .parent = exportbar;
        }
        // Push per-tab "← Simple mode" LinkButtons to the end of each Full-mode tab.
        if (isMobileLayout) {
            pushToEnd(inputsExitToSimpleBtn, inputsTab.inner);
            pushToEnd(paramsExitToSimpleBtn, paramsTab.inner);
            pushToEnd(exportExitToSimpleBtn, exportTab.inner);
        }
        reparentSimplePanels();
        if (isMobileLayout && simpleTabs) simpleTabs.currentIndex = 0;
    }
    property alias vidInfo: vidInfo.item;
    property alias videoArea: videoArea;
    property alias motionData: motionData.item;
    property alias simpleMounting: simpleMounting.item;
    // Project rotation parked by VideoArea when a .gyroflow loads before the
    // mounting selector's async loader is ready; consumed in its onCompleted.
    property var pendingMountingRotation: null;
    property alias lensProfile: lensProfile.item;
    property alias outputFile: outputFile;
    property alias sync: sync.item;
    property alias stab: stab.item;
    property alias exportSettings: exportSettings.item;
    property alias advanced: advanced.item;
    property alias renderBtn: renderBtn;
    property QtObject batchState: batchState;

    readonly property bool wasModified: window.videoArea.vid.loaded;
    property bool isDialogOpened: false;
    property bool lensGroupPanelActive: false;

    function parseLensGroupStatus(): var {
        try {
            const parsed = JSON.parse(controller.lens_group_status || "[]");
            return Array.isArray(parsed) ? parsed : [];
        } catch (e) {
            console.warn("parseLensGroupStatus error:", e);
            return [];
        }
    }
    function updateLensGroupPanelState(): void {
        const statuses = parseLensGroupStatus();
        let hasLensGroupConfig = false;
        try {
            const configs = JSON.parse(controller.lens_group_config || "[]");
            hasLensGroupConfig = Array.isArray(configs) && configs.length > 0;
        } catch (e) {
            console.warn("parseLensGroupConfig error:", e);
        }
        lensGroupPanelActive = statuses.some(status => status.used) || hasLensGroupConfig;
    }

    // ── Task 5: Batch editing state for render queue ──
    QtObject {
        id: batchState;
        property bool active: false;
        property string smoothingMethod: "";
        property real smoothness: 50;
        property bool horizonLock: false;
        property bool autoRotate: false;
        property string detectedSource: "";
        property real horizonLockAmount: 100;  // 0-100
        property int zoomMode: 1;    // 0=none, 1=dynamic, 2=static
        property real lensCorrection: 1.0;     // 0.0-1.0
        property real framerate: 0;            // 0=don't override
        // Session-only display state for batch rolling shutter; never persisted
        // to settings and never pushed by scheduleApplyBatchParams.
        property real rollingShutterMs: 0;
        property bool hasRollingShutter: false;

        onSmoothnessChanged: window.scheduleApplyBatchParams("smoothness")
        onHorizonLockChanged: window.scheduleApplyBatchParams("horizon_lock_amount")
        onHorizonLockAmountChanged: window.scheduleApplyBatchParams("horizon_lock_amount")
        onZoomModeChanged: window.scheduleApplyBatchParams("zoom_mode")
        onLensCorrectionChanged: window.scheduleApplyBatchParams("lens_correction")
        onAutoRotateChanged: if (window.useMobileWorkspace) window.scheduleApplyBatchParams("auto_rotate")
        onFramerateChanged: window.scheduleApplyBatchParams()
    }

    property bool _batchApplySuppressed: false
    property bool _batchShutterModalOpen: false
    property bool _pendingBatchHorizonMethodSwitch: false

    Timer {
        id: batchApplyTimer;
        interval: 0;
        repeat: false;
        onTriggered: window.applyBatchParams();
    }


    property bool _queueBatchActive: useMobileWorkspace || (videoArea.queue
        && videoArea.queue.shown
        && (videoArea.queue.selectedCount > 0
            || (window.isSimpleMode && render_queue.has_video_jobs)))

    // Narrow version of _queueBatchActive: only true when the user has an
    // explicit selection. Used by simple-mode peer panels' opacity/enabled
    // bindings so they fade only when the user is selection-batch-editing,
    // not just because the queue happens to be non-empty.
    property bool _selectionDrivenBatch: !useMobileWorkspace && videoArea.queue
        && videoArea.queue.shown
        && videoArea.queue.selectedCount > 0

    on_QueueBatchActiveChanged: {
        batchState.active = _queueBatchActive;
        if (_queueBatchActive) {
            loadBatchParams();
        } else {
            batchState.detectedSource = "";
            batchState.rollingShutterMs = 0;
            batchState.hasRollingShutter = false;
        }
    }

    Connections {
        target: (videoArea.queue && batchState.active) ? videoArea.queue : null
        function onSelectedJobsChanged() { window.loadBatchParams(); }
    }
    Connections {
        target: (window.isSimpleMode && videoArea.queue) ? render_queue : null
        function onQueue_changed() {
            // Simple-mode-only: when the queue changes (job added/removed) and nothing
            // is selected, refresh the panel from the new first video job so the
            // user's next adjustment uses a sane starting value.
            if (videoArea.queue && videoArea.queue.selectedCount === 0
                && render_queue.has_video_jobs) {
                window.loadBatchParams();
            }
        }
    }
    Connections {
        target: controller
        function onLens_group_status_changed(): void { window.updateLensGroupPanelState(); }
    }
    Connections {
        target: render_queue
        function onGyro_files_changed(): void {
            controller.refresh_lens_group_status();
            window.updateLensGroupPanelState();
        }
        function onMatch_apply_finished(): void {
            controller.refresh_lens_group_status();
            window.updateLensGroupPanelState();
        }
        function onQueue_cleared(): void {
            // Fresh-start semantics: clearing the queue drops export panel
            // leftovers from the previous batch. The explicit preserve
            // checkbox is a deliberate cross-video preference and is exempt —
            // but only in Full mode (isPreserveActive), so a ghost checkbox
            // value in settings cannot block the reset in Simple mode.
            if (window.exportSettings && !window.exportSettings.isPreserveActive()) {
                window.exportSettings.resetToSourceDefaults();
            }
            batchState.rollingShutterMs = 0;
            batchState.hasRollingShutter = false;
        }
        function onOutput_folder_required(intent: string, job_id: real): void {
            iosQueueOutputPolicy.resolveOutputFolder(function() {
                render_queue.finish_output_folder_request(true);
                if (intent === "render_job") render_queue.render_job(job_id);
                else if (intent === "resume") render_queue.resume();
                else render_queue.start();
            }, function() {
                render_queue.finish_output_folder_request(false);
            });
        }
        function onOutput_folder_missing(folder: string): void {
            window.showMissingOutputFolder(folder);
        }
    }

    function loadBatchParams() {
        if (useMobileWorkspace) return;
        if (!videoArea.queue) return;
        const keys = Object.keys(videoArea.queue.selectedJobs);
        let primaryJobId = 0;
        if (keys.length > 0) {
            primaryJobId = videoArea.queue.getPrimarySelectedJobId();
        } else if (window.isSimpleMode && render_queue.has_video_jobs) {
            // Simple-mode no-selection fallback: read params from the first video job
            // so the panel reflects something instead of stale state. Subsequent edits
            // will flatten every job to the new value (per spec).
            try {
                const ids = JSON.parse(render_queue.get_all_video_job_ids_json());
                primaryJobId = ids.length > 0 ? ids[0] : 0;
            } catch(e) {
                console.log("loadBatchParams: get_all_video_job_ids_json parse error:", e);
                primaryJobId = 0;
            }
        }
        if (!primaryJobId) {
            batchState.detectedSource = "";
            batchState.rollingShutterMs = 0;
            batchState.hasRollingShutter = false;
            return;
        }
        _batchApplySuppressed = true;
        _pendingBatchHorizonMethodSwitch = false;
        try {
            const p = JSON.parse(render_queue.get_job_display_params(primaryJobId));
            batchState.smoothingMethod = p.smoothing_method || "";
            // Absent stabilization keys mean "unknown" (reference-form or missing
            // project_data — see queue-display-params-reference-form): keep the
            // current batchState values so the panel mirror never pushes
            // substituted defaults into the comboboxes (and from there into the
            // main preview when batchState.active is false).
            if (p.smoothness !== undefined) batchState.smoothness = p.smoothness * 100;
            if (p.horizon_lock_amount !== undefined) {
                batchState.horizonLock = (p.horizon_lock_amount || 0) > 0;
                batchState.horizonLockAmount = p.horizon_lock_amount || 0;
            }
            batchState.autoRotate = !!p.auto_rotate;
            if (p.zoom_mode !== undefined) {
                const zm = p.zoom_mode || "dynamic";
                batchState.zoomMode = zm === "static" ? 2 : zm === "dynamic" ? 1 : 0;
            }
            if (p.lens_correction !== undefined) batchState.lensCorrection = p.lens_correction;
            batchState.framerate = (p.fps_scale !== undefined && p.fps_scale !== null)
                ? (p.framerate || 0)
                : 0;
            if (typeof p.frame_readout_time === "number" && isFinite(p.frame_readout_time)) {
                batchState.rollingShutterMs = Math.abs(p.frame_readout_time);
                batchState.hasRollingShutter = true;
            } else {
                batchState.rollingShutterMs = 0;
                batchState.hasRollingShutter = false;
            }
            batchState.detectedSource = p.detected_source || "";
            syncBatchToStabPanel();
        } catch(e) {
            console.log("loadBatchParams error:", e);
        } finally {
            _batchApplySuppressed = false;
        }
    }

    function scheduleApplyBatchParams(field) {
        if (useMobileWorkspace) {
            if (!mobileSettingsReady || !field || _batchApplySuppressed) return;
            const values = mobileGlobalParams();
            values.auto_rotate = batchState.autoRotate;
            if (values[field] !== undefined) mobilePendingParams = Object.assign({}, mobilePendingParams, { [field]: values[field] });
            batchApplyTimer.restart();
            return;
        }
        if (_batchApplySuppressed || !videoArea.queue) return;
        const hasSelection = videoArea.queue.selectedCount > 0;
        const hasSimpleGlobalTarget = window.isSimpleMode && render_queue.has_video_jobs;
        if (!hasSelection && !hasSimpleGlobalTarget) return;
        if (!batchState.active && !hasSimpleGlobalTarget) return;
        if (field === "smoothness") {
            _pendingBatchHorizonMethodSwitch = false;
        } else if (field === "horizon_lock_amount") {
            if (batchState.horizonLock && batchState.smoothingMethod === "Optimal path") {
                _pendingBatchHorizonMethodSwitch = true;
            } else if (!batchState.horizonLock) {
                _pendingBatchHorizonMethodSwitch = false;
            }
        }
        batchApplyTimer.restart();
    }

    function batchParamJobIds() {
        const selected = Object.keys(videoArea.queue.selectedJobs).map(Number);
        return selected.length || !window.isSimpleMode ? selected : JSON.parse(render_queue.get_all_video_job_ids_json());
    }

    function applyBatchSmoothingMethod(name) {
        const ids = batchParamJobIds();
        const editing = render_queue.editing_job_id;
        const updatePreview = ids.includes(editing) && videoArea.vid.loaded && !videoArea.queueEditLoading;
        const wasClean = updatePreview && videoArea.editingBaselineSnapshot
            && videoArea.editingBaselineSnapshot === videoArea.currentEditingSnapshot();
        render_queue.batch_update_params(JSON.stringify(ids), JSON.stringify({ smoothing_method: name }));
        if (updatePreview) {
            // A later preview save includes the method along with the user's other edits.
            const project = JSON.parse(render_queue.get_gyroflow_data(editing) || "{}");
            if (project.stabilization && project.stabilization.method === name) {
                window.stab.restoreBatchPreviewMethod(project.stabilization);
                if (wasClean) videoArea.captureEditingBaseline();
            }
        }
        loadBatchParams();
    }

    function applyBatchRollingShutter(ids, targetMs) {
        if (!videoArea.queue || render_queue.status === "active") return;
        const jobIds = Array.isArray(ids) ? ids : batchParamJobIds();
        if (jobIds.length === 0) return;
        const ms = Math.max(0.0, Math.min(1000.0, Number(targetMs) || 0.0));
        const editing = render_queue.editing_job_id;
        const updatePreview = jobIds.includes(editing) && videoArea.vid.loaded && !videoArea.queueEditLoading;
        const wasClean = updatePreview && videoArea.editingBaselineSnapshot
            && videoArea.editingBaselineSnapshot === videoArea.currentEditingSnapshot();
        render_queue.batch_update_params(JSON.stringify(jobIds), JSON.stringify({ frame_readout_time: ms }));
        videoArea.queue.matchVersion++;
        if (updatePreview) {
            controller.frame_readout_time = ms;
            if (window.stab && typeof window.stab.syncSingleShutterFromPreview === "function") {
                window.stab.syncSingleShutterFromPreview(ms);
            }
            if (simpleStab && typeof simpleStab.syncSingleShutterFromPreview === "function") {
                simpleStab.syncSingleShutterFromPreview(ms);
            }
            if (wasClean) videoArea.captureEditingBaseline();
        }
        loadBatchParams();
    }

    function requestBatchRollingShutter(targetMs, onRevert) {
        if (_batchShutterModalOpen) return;
        const revert = () => { if (onRevert) onRevert(); };
        if (useMobileWorkspace || !videoArea.queue || render_queue.status === "active") {
            revert();
            return;
        }
        const ids = batchParamJobIds();
        if (ids.length === 0) {
            revert();
            return;
        }
        const clampedMs = Math.max(0.0, Math.min(1000.0, Number(targetMs) || 0.0));
        // Only prompt when editing multiple videos; a single target job applies directly.
        if (ids.length === 1) {
            applyBatchRollingShutter(ids, clampedMs);
            return;
        }
        const msg = clampedMs <= 0.0001
            ? qsTr("Disable rolling shutter correction (0 ms) for %1 video(s) in the queue?\nThis only applies to the current queue and resets to default after clearing the queue or restarting.").arg(ids.length)
            : qsTr("Set rolling shutter readout time to %1 ms for %2 video(s) in the queue?\nThis only applies to the current queue and resets to default after clearing the queue or restarting.").arg(clampedMs.toFixed(2)).arg(ids.length);

        _batchShutterModalOpen = true;
        let settled = false;
        const modal = messageBox(Modal.Warning, msg, [
            {
                text: qsTr("Apply"),
                accent: true,
                clicked: () => {
                    if (settled) return;
                    settled = true;
                    _batchShutterModalOpen = false;
                    applyBatchRollingShutter(ids, clampedMs);
                }
            },
            {
                text: qsTr("Cancel"),
                clicked: () => {
                    if (settled) return;
                    settled = true;
                    _batchShutterModalOpen = false;
                    revert();
                }
            }
        ]);
        if (!modal) {
            _batchShutterModalOpen = false;
            revert();
            return;
        }
        modal.onOpenedChanged.connect(() => {
            if (!modal.opened && !settled) {
                settled = true;
                _batchShutterModalOpen = false;
                revert();
            }
        });
    }

    function applyBatchParams() {
        if (useMobileWorkspace) { flushMobileSettings(); return; }
        if (!videoArea.queue) return;
        const horizonLockAmount = batchState.horizonLock ? batchState.horizonLockAmount : 0;
        let params = {};
        if (!_pendingBatchHorizonMethodSwitch) {
            params.smoothness = batchState.smoothness / 100.0;
        }
        params.horizon_lock_amount = horizonLockAmount;
        const modes = ["none", "dynamic", "static"];
        params.zoom_mode = modes[batchState.zoomMode];
        params.lens_correction = batchState.lensCorrection;
        if (batchState.framerate > 0) params.framerate = batchState.framerate;

        const effectiveJobIds = batchParamJobIds();
        if (effectiveJobIds.length === 0) return;
        const editing = render_queue.editing_job_id;
        const updatePreview = horizonLockAmount > 0
            && effectiveJobIds.includes(editing)
            && videoArea.vid.loaded
            && !videoArea.queueEditLoading;
        const wasClean = updatePreview && videoArea.editingBaselineSnapshot
            && videoArea.editingBaselineSnapshot === videoArea.currentEditingSnapshot();
        render_queue.auto_rotate = batchState.autoRotate;
        render_queue.set_batch_auto_rotate(JSON.stringify(effectiveJobIds), batchState.autoRotate);
        render_queue.batch_update_params(JSON.stringify(effectiveJobIds), JSON.stringify(params));
        if (horizonLockAmount > 0 || !batchState.horizonLock) {
            _pendingBatchHorizonMethodSwitch = false;
        }
        if (horizonLockAmount > 0) {
            if (updatePreview) {
                const project = JSON.parse(render_queue.get_gyroflow_data(editing) || "{}");
                if (project.stabilization && project.stabilization.method === "Default"
                    && window.stab && window.stab.smoothingMethodId === 4) {
                    window.stab.restoreBatchPreviewMethod(project.stabilization);
                    if (wasClean) videoArea.captureEditingBaseline();
                }
            }
            if (batchState.smoothingMethod === "Optimal path") {
                loadBatchParams();
            }
        }
        videoArea.queue.matchVersion++;
    }

    function syncBatchToStabPanel() {
        // Full mode: Stabilization.qml
        if (window.stab) {
            if (batchState.active) window.stab.batchSmoothnessSlider.setValueFromBackend(batchState.smoothness / 100.0);
            else window.stab.displaySmoothingParam("smoothness", batchState.smoothness / 100.0);
            if (batchState.horizonLock) window.stab.horizonSlider.value = batchState.horizonLockAmount;
            window.stab.horizonCb.checked = batchState.horizonLock;
            window.stab.croppingMode.currentIndex = batchState.zoomMode;
            window.stab.correctionAmount.value = batchState.lensCorrection;
            if (window.stab.batchFramerateField) window.stab.batchFramerateField.value = batchState.framerate;
            if (batchState.active && typeof window.stab.syncBatchRollingShutter === "function") {
                window.stab.syncBatchRollingShutter(batchState.rollingShutterMs);
            }
        }
        // Simple mode: SimpleStabilization.qml
        if (simpleStab) {
            simpleStab.smoothnessSlider.setValueFromBackend(batchState.smoothness / 100.0);
            if (batchState.horizonLock) simpleStab.horizonSlider.value = batchState.horizonLockAmount;
            simpleStab.horizonCb.checked = batchState.horizonLock;
            simpleStab._syncingBatchAutoRotate = true;
            simpleStab.autoRotateCb.checked = batchState.autoRotate;
            simpleStab._syncingBatchAutoRotate = false;
            simpleStab.croppingMode.currentIndex = batchState.zoomMode;
            simpleStab.lensCorrectionToggle.checked = batchState.lensCorrection >= 0.5;
            if (simpleStab.batchFramerateField) simpleStab.batchFramerateField.value = batchState.framerate;
            if (batchState.active && typeof simpleStab.syncBatchRollingShutter === "function") {
                simpleStab.syncBatchRollingShutter(batchState.rollingShutterMs);
            }
        }
    }

    // ── Task 8: Sync control changes back to batchState ──
    // Full mode: Stabilization.qml smoothness (via signal)
    Connections {
        target: (!window.useMobileWorkspace && window.stab && batchState.active) ? window.stab : null;
        function onSmoothnessChanged(value) { batchState.smoothness = value * 100; }  // signal emits 0-1, batchState uses 0-100
    }
    // Full mode: horizonCb
    Connections {
        target: (!window.useMobileWorkspace && window.stab && batchState.active) ? window.stab.horizonCb.cb : null;
        function onCheckedChanged() { batchState.horizonLock = target.checked; }
    }
    // Full mode: croppingMode
    Connections {
        target: (!window.useMobileWorkspace && window.stab && batchState.active) ? window.stab.croppingMode : null;
        function onCurrentIndexChanged() { batchState.zoomMode = target.currentIndex; }
    }
    // Simple mode: smoothnessSlider
    Connections {
        target: (!window.useMobileWorkspace && simpleStab && batchState.active) ? simpleStab.smoothnessSlider : null;
        function onValueChanged() { batchState.smoothness = target.value * 100.0; }
    }
    // Simple mode: horizonCb
    Connections {
        target: (!window.useMobileWorkspace && simpleStab && batchState.active) ? simpleStab.horizonCb.cb : null;
        function onCheckedChanged() { batchState.horizonLock = target.checked; }
    }
    // Simple mode: croppingMode
    Connections {
        target: (!window.useMobileWorkspace && simpleStab && batchState.active) ? simpleStab.croppingMode : null;
        function onCurrentIndexChanged() { batchState.zoomMode = target.currentIndex; }
    }
    // Full mode: horizonSlider → horizonLockAmount
    Connections {
        target: (!window.useMobileWorkspace && window.stab && batchState.active) ? window.stab.horizonSlider : null;
        function onValueChanged() { batchState.horizonLockAmount = target.value; }
    }
    // Full mode: correctionAmount → lensCorrection
    Connections {
        target: (!window.useMobileWorkspace && window.stab && batchState.active) ? window.stab.correctionAmount : null;
        function onValueChanged() { batchState.lensCorrection = target.value; }
    }
    // Simple mode: horizonSlider → horizonLockAmount
    Connections {
        target: (!window.useMobileWorkspace && simpleStab && batchState.active) ? simpleStab.horizonSlider : null;
        function onValueChanged() { batchState.horizonLockAmount = target.value; }
    }
    // Simple mode: lensCorrectionToggle → lensCorrection
    Connections {
        target: (!window.useMobileWorkspace && simpleStab && batchState.active) ? simpleStab.lensCorrectionToggle : null;
        function onCheckedChanged() { batchState.lensCorrection = target.checked ? 1.0 : 0.0; }
    }

    VideoSourcePicker {
        id: videoSourcePicker
        hostObject: window
        filesystemObject: filesystem
        questionType: Modal.Question
        errorType: Modal.Error
    }

    IosQueueOutputPolicy {
        id: iosQueueOutputPolicy
        platformOs: Qt.platform.os
        filesystemObject: filesystem
        renderQueueObject: render_queue
        outputFileObject: outputFile
        exportSettingsObject: window.exportSettings
    }

    FileDialog {
        id: fileDialog;
        property var extensions: [ "mp4", "mov", "mts", "m2ts", "mxf", "mkv", "webm", "insv", "gyroflow", "png", "jpg", "exr", "dng", "braw", "r3d", "nev", "crm" ];
        property var motionDataExtensions: window.motionData ? window.motionData.extensions : [];
        function selectableExtensions(): var {
            let result = [];
            let seen = {};
            for (const ext of extensions.concat(motionDataExtensions || [])) {
                const normalized = ext.toString().replace(/^\./, "").toLowerCase();
                if (!seen[normalized]) {
                    seen[normalized] = true;
                    result.push(normalized);
                }
            }
            return result;
        }
        function selectableNameFilterExtensions(): var {
            const exts = selectableExtensions();
            return exts.concat(exts.map(x => x.toUpperCase()));
        }

        title: qsTr("Choose a video or motion data file")
        nameFilters: Qt.platform.os == "android"? undefined : [qsTr("Supported files") + " (*." + selectableNameFilterExtensions().join(" *.") + ")"];
        type: "video";
        fileMode: FileDialog.OpenFiles;
        onAccepted: {
            // On Android we rely on the JNI bridge (urls_opened) to deliver the
            // picked URIs because Qt 6.7.3's SAF parser fails on MIUI and we
            // dispatch every result through MainActivity.onActivityResult anyway;
            // letting onAccepted also fire on non-MIUI would double-load.
            if (Qt.platform.os === "android") return;
            videoArea.loadMultipleFiles(selectedFiles, false);
        }
        onRejected: { if (Qt.platform.os === "android") window.pendingPickerCallback = null; }
    }

    property string pendingLoadPreset: loadPresetOnStart;
    property url pendingOpenFileOrg: openFileOnStart;
    property url pendingOpenFile: pendingOpenFileOrg;
    onPendingOpenFileOrgChanged: { pendingOpenFile = pendingOpenFileOrg; onItemLoaded(); }
    Connections {
        target: filesystem;
        function onUrl_opened(url: url): void {
            // Single-URL path: VIEW/SEND intents OR Android single-pick. If a picker
            // callback is pending, route the URL through it (as a 1-item list);
            // otherwise default to opening in the main viewer (existing behavior).
            const cb = window.pendingPickerCallback;
            if (cb) {
                window.pendingPickerCallback = null;
                cb([url]);
                return;
            }
            pendingOpenFileOrg = "";
            pendingOpenFileOrg = url;
        }
        function onUrls_opened(urls: list<string>): void {
            const cb = window.pendingPickerCallback;
            window.pendingPickerCallback = null;
            const urlList = urls.map(u => Qt.url(u));
            if (urlList.length === 0) return;
            // Remember where this pick came from so the next picker starts there.
            window.lastPickerUrl = urls[0];
            if (cb) { cb(urlList); return; }
            // No active picker callback (unexpected timing, e.g. the callback
            // was cleared by a spurious dialog reject). SAF folder tree URIs
            // must never reach the main-preview player - MDK cannot open them
            // - so route them to the render queue's folder pipeline instead,
            // same as dropping a folder onto the queue.
            const isTree = u => { const s = u.toString(); return s.startsWith("content://") && s.includes("/tree/") && !s.includes("/document/"); };
            const treeUrls = urlList.filter(isTree);
            const fileUrls = urlList.filter(u => !isTree(u));
            if (treeUrls.length > 0) {
                console.warn("onUrls_opened: no picker callback, routing " + treeUrls.length + " tree URI(s) to the render queue");
                if (videoArea.queue) {
                    Qt.callLater(function() { if (window.useMobileWorkspace) window.importMobileFiles(treeUrls, false); else videoArea.queue.dt.loadFiles(treeUrls); });
                }
            }
            if (fileUrls.length > 0) {
                // Default to main-viewer batch load, matching desktop "Open"
                // multi-select UX.
                videoArea.loadMultipleFiles(fileUrls, false);
            }
        }
        function onPicker_cancelled(): void {
            // Natively launched pickers have no QML dialog, so this replaces the
            // onRejected handler that would otherwise clear the callback. Leaving
            // it set would let the next VIEW/SEND intent be routed through it.
            window.pendingPickerCallback = null;
        }
    }
    function onItemLoaded(): void {
        // window.advanced is required too: VideoArea.loadFile dereferences
        // window.advanced.defaultSuffix unconditionally in its non-calibrator
        // tail — starting the --open load before the Advanced panel's async
        // loader finishes throws a TypeError that aborts the output-file
        // setup mid-function (seen twice in incidents log).
        if (window.vidInfo && window.stab && window.exportSettings && window.sync && window.motionData && window.advanced && pendingOpenFile.toString()) {
            pendingFileLoadTimer.start();
        }
        tabs.updateHeights();
    }
    Timer {
        id: pendingFileLoadTimer;
        interval: 250;
        running: false;
        onTriggered: {
            if (pendingOpenFile.toString()) {
                if (window.useMobileWorkspace) window.importMobileFiles([pendingOpenFile], true);
                else videoArea.loadFile(pendingOpenFile);
                pendingOpenFile = "";
            }
        }
    }
    Timer {
        id: devicePollTimer;
        interval: 100;
        repeat: true;
        running: true;
        onTriggered: controller.poll_device_events();
    }

    Item {
        id: mainLayout;
        visible: !window.useMobileWorkspace;
        width: parent.width;
        height: parent.height - y;

        SidePanel {
            id: leftPanel;
            direction: SidePanel.HandleRight;
            topPadding: gflogo.height;
            visible: !videoArea.fullScreen && !isMobileLayout && !window.isSimpleMode;
            maxWidth: parent.width - rightPanel.width - 50 * dpiScale;
            implicitWidth: settings.value("leftPanelSize", defaultWidth);
            onWidthChanged: settings.setValue("leftPanelSize", width);
            Column {
                width: parent.width;
                parent: leftPanel;
                id: gflogo;

                Item {
                    width: parent.width;
                    height: children[0].height * 1.5;
                    Image {
                        source: "qrc:/resources/logo" + (style === "dark"? "_white" : "_black") + ".svg"
                        sourceSize.width: Math.min(300 * dpiScale, parent.width * 0.9);
                        anchors.centerIn: parent;
                    }
                }
                Hr { }
            }

            ItemLoader { id: vidInfo; sourceComponent: Component {
                Menu.VideoInformation {
                    onSelectFileRequest: window.openMainFileDialog();
                }
            } }
            Hr { id: vidInfoHr; }
            ItemLoader { id: lensProfile; sourceComponent: Component {
                Menu.LensProfile { }
            } }
            Hr { id: lensProfileHr; }
            ItemLoader { id: motionData; sourceComponent: Component {
                Menu.MotionData { }
            } onLoaded: Qt.callLater(window.reparentSimplePanels); }
        }

        Column {
            id: videoAreaCol;
            y: 0;
            x: videoArea.fullScreen? 0 : leftPanel.width;
            width: parent? parent.width - (videoArea.fullScreen? 0 : leftPanel.width + rightPanel.width) : 0;
            height: parent? parent.height : 0;
            VideoArea {
                id: videoArea;
                height: parent.height - (videoArea.fullScreen || isMobileLayout? 0 : exportbar.height);
                vidInfo: vidInfo.item;
            }

            // Bottom bar
            Rectangle {
                id: exportbar;
                width: parent.width;
                height: window.isSimpleMode ? Math.max(60 * dpiScale, simpleExportBtnRow.implicitHeight + 24 * dpiScale) : 60 * dpiScale;
                color: styleBackground2;
                visible: !isMobileLayout;

                Hr { width: parent.width; }

                Label {
                    x: 10 * dpiScale;
                    id: outputPathLabel;
                    visible: !window.isSimpleMode;
                    anchors.verticalCenter: (isMobileLayout? undefined : parent.verticalCenter);
                    anchors.verticalCenterOffset: -1 * dpiScale;
                    text: qsTr("Output path:");
                    position: isMobileLayout? Label.TopPosition : Label.LeftPosition;
                    width: parent.width - (isMobileLayout? 0 : renderBtnRow.width + 10 * dpiScale) - 2*x;
                    OutputPathField {
                        id: outputFile;
                        syncMobileOutput: Qt.platform.os === "android" || Qt.platform.os === "ios";
                        onFolderUrlChanged: {
                            // The parent label is only hidden in Simple mode, so this
                            // handler still fires there on programmatic setFolder calls —
                            // gate on isPreservePathActive to keep Simple mode from
                            // overwriting a path explicitly preserved in Full mode.
                            if (exportSettings.item.isPreservePathActive()) {
                                const outputFolder = folderUrl.toString();
                                if (outputFolder) settings.setValue("preservedOutputPath", outputFolder);
                            }
                        }
                    }
                }

                // [simple-mode] Bottom two-button row: Auto sync (export .gyroflow with gyro data) + Export stabilized video
                // Both act on the entire render queue — same scope as the old RenderQueue top-right Start button
                Flow {
                    id: simpleExportBtnRow;
                    visible: window.isSimpleMode;
                    width: window.isSimpleMode && !isMobileLayout
                        ? Math.min(simpleAutoSyncBtn.width + simpleExportStabilizedBtn.width + spacing,
                            parent.width - renderBtnRow.width - 24 * dpiScale) : 0;
                    anchors.verticalCenter: parent.verticalCenter;
                    anchors.horizontalCenter: parent.horizontalCenter;
                    anchors.horizontalCenterOffset: -(renderBtnRow.width + spacing) / 2;
                    spacing: 10 * dpiScale;
                    property int queueRowCount: 0;
                    function refreshQueueRowCount(): void {
                        queueRowCount = render_queue.queue.rowCount();
                    }
                    Connections {
                        target: render_queue;
                        function onQueue_changed(): void {
                            simpleExportBtnRow.refreshQueueRowCount();
                        }
                        function onMatch_apply_finished(): void {
                            simpleExportBtnRow.refreshQueueRowCount();
                        }
                    }
                    Component.onCompleted: refreshQueueRowCount();
                    Button {
                        id: simpleAutoSyncBtn;
                        objectName: "simpleAutoSyncButton";
                        text: qsTr("Stabilize (or use with plugins)");
                        // Peer-level accent style: both export buttons share the same blue accent.
                        accent: true;
                        iconName: "spinner";
                        height: 36 * dpiScale;
                        leftPadding: 16 * dpiScale;
                        rightPadding: 16 * dpiScale;
                        // Stretch full-width inside the mobile sticky bar's Column.
                        // Gate on stable layout flags rather than dynamic `parent` reference,
                        // so the binding reliably re-evaluates after theme/mode toggles.
                        width: (window.isMobileLayout && window.isSimpleMode) ? mobileSimpleExportBtnCol.width : implicitWidth;
                        // Queue path: only when the render queue panel is open AND has pending jobs,
                        // run the queue with export_project=2 so each job performs autosync and writes
                        // a .gyroflow project file — no video encode. Uses the queue's built-in
                        // parallel_renders for concurrency. On the main canvas (panel collapsed, e.g.
                        // after right-click Edit on a job) the button falls back to single-video sync,
                        // matching simpleExportStabilizedBtn's batch-path predicate below.
                        readonly property bool _queueMode: videoArea.queue && videoArea.queue.shown && simpleExportBtnRow.queueRowCount > 0;
                        readonly property bool _hasGyroFiles: videoArea.queue ? videoArea.queue.hasGyroFiles : false;
                        // Gate on video presence only: enabled whenever the queue has video jobs
                        // (or a single video is loaded), regardless of gyro readiness. Empty queue /
                        // no video disables; runtime-busy guards (render active / sync running) kept.
                        enabled: _queueMode
                            ? (render_queue.status !== "active" && simpleExportBtnRow.queueRowCount > 0)
                            : (window.videoArea.vid.loaded && !controller.sync_in_progress);
                        // Full decision tree lives in window.runPluginStabilizeFlow() —
                        // shared with the deep-match success dialog and the same-day
                        // deep-search soft-intercept dialog.
                        onClicked: window.runPluginStabilizeFlow();
                    }
                    Button {
                        id: simpleExportStabilizedBtn;
                        objectName: "simpleExportStabilizedButton";
                        // [simple-mode] Dual-path Export:
                        //   - render_queue active     → Stop
                        //   - queue panel open + jobs → batch start (entire queue)
                        //   - else (main canvas)      → single video; if no sync points, run
                        //                                autosync first then auto-continue the render
                        text: render_queue.status === "active" ? qsTr("Stop") : qsTr("Export stabilized video");
                        accent: true;
                        iconName: render_queue.status === "active" ? "close" : "video";
                        height: 36 * dpiScale;
                        leftPadding: 16 * dpiScale;
                        rightPadding: 16 * dpiScale;
                        // Stretch full-width inside the mobile sticky bar's Column.
                        // Gate on stable layout flags rather than dynamic `parent` reference,
                        // so the binding reliably re-evaluates after theme/mode toggles.
                        width: (window.isMobileLayout && window.isSimpleMode) ? mobileSimpleExportBtnCol.width : implicitWidth;
                        // Gate on video presence only: enabled while rendering (acts as Stop), or
                        // when the queue has video jobs, or a single video is loaded. Gyro readiness
                        // no longer gates the button; missing gyro is handled at click time below.
                        enabled: render_queue.status === "active"
                              || (videoArea.queue && videoArea.queue.shown && simpleExportBtnRow.queueRowCount > 0)
                              || window.videoArea.vid.loaded;

                        // Set when we kicked off autosync and are waiting to resume render.
                        property bool pendingRenderAfterSync: false;

                        function doSingleRender(): void {
                            if (window.isCanonCrmWorkflow()) {
                                window.showCanonCrmProjectOnlyMessage();
                                return;
                            }
                            window.videoArea.vid.pause();
                            renderBtn.isAddToQueue = false;
                            renderBtn.tempIsAddToQueue = false;
                            renderBtn.allowFile = false;
                            renderBtn.allowLens = false;
                            // Already auto-synced (or sync not applicable) — skip the Full-mode
                            // "no sync points" warning that would otherwise block the silent flow.
                            renderBtn.allowSync = true;
                            render_queue.export_project = 0;
                            renderBtn.render();
                        }

                        Connections {
                            target: controller;
                            function onSync_in_progress_changed(): void {
                                if (simpleExportStabilizedBtn.pendingRenderAfterSync && !controller.sync_in_progress) {
                                    simpleExportStabilizedBtn.pendingRenderAfterSync = false;
                                    // Defer one tick so sync's own tail-callbacks settle first
                                    Qt.callLater(simpleExportStabilizedBtn.doSingleRender);
                                }
                            }
                        }

                        onClicked: {
                            if (render_queue.status === "active") {
                                render_queue.stop();
                                if (videoArea.queue) videoArea.queue.pendingConvertFormatChoice = "";
                                return;
                            }
                            // No-gyro prompt + batch branch live in
                            // window.runStabilizedBatchExport() — shared with the
                            // deep-match success dialog. Returns true when consumed.
                            if (window.runStabilizedBatchExport()) return;
                            // Single-video path — auto-sync first if needed, then render
                            if (!window.videoArea.vid.loaded) return;
                            if (!window.singleVideoOutputFolderGatePasses()) return;
                            const md = motionData.item;
                            const vi = vidInfo.item;
                            // Require filename match (same as Full mode Line ~624): motionData may
                            // be left over from a previous video after the user loads a new one.
                            const syncedByMd = md && vi && md.filename == vi.filename
                                && (md.hasAccurateTimestamps || (md.hasQuaternions && md.integrationMethod === 0));
                            const hasSync = controller.offsets_model.rowCount() > 0 || syncedByMd;
                            if ((md && md.pureOpticalEnabled) || hasSync) {
                                simpleExportStabilizedBtn.doSingleRender();
                            } else if (window.sync && !controller.sync_in_progress) {
                                // Short-circuit runAutosync's early-return paths (no lens_loaded pops
                                // a "Continue without lens?" dialog; cancelling it won't fire
                                // sync_in_progress_changed and pendingRenderAfterSync would leak).
                                if (!controller.lens_loaded) {
                                    simpleExportStabilizedBtn.doSingleRender();
                                } else {
                                    simpleExportStabilizedBtn.pendingRenderAfterSync = true;
                                    window.sync.runAutosync();
                                }
                            }
                        }
                    }
                }

                Row {
                    id: renderBtnRow;
                    anchors.right: (isMobileLayout? undefined : parent.right);
                    anchors.rightMargin: 5 * dpiScale;
                    spacing: 5 * dpiScale;
                    anchors.verticalCenter: (isMobileLayout? undefined : parent.verticalCenter);
                    anchors.horizontalCenter: (isMobileLayout? parent.horizontalCenter : undefined);
                    anchors.horizontalCenterOffset: (queueBtn.width + spacing) / 2;
                    SplitButton {
                        id: renderBtn;
                        visible: !window.isSimpleMode;
                        btn.accent: true;
                        text: {
                            if (addQueueDelayed) {
                                return qsTr("Added to queue");
                            } else if (isAddToQueue) {
                                return render_queue.editing_job_id > 0? qsTr("Save") : qsTr("Add to render queue");
                            } else {
                                return qsTr("Export");
                            }
                        }
                        iconName: addQueueDelayed ? "confirmed" : "video";
                        isDown: isMobileLayout;
                        property bool tempIsAddToQueue: false;
                        property bool isAddToQueue: false;
                        property bool allowFile: false;
                        property bool allowLens: false;
                        property bool allowSync: false;
                        onIsAddToQueueChanged: updateModel();
                        enabled: window.videoArea.vid.loaded && outputFile.filename.length > 3;

                        property bool enabled2: window.videoArea.vid.loaded && exportSettings.item && exportSettings.item.canExport && !videoArea.videoLoader.active;
                        onEnabled2Changed: et.start();
                        Timer { id: et; interval: 200; onTriggered: renderBtn.btn.enabled = renderBtn.enabled2; }

                        property bool addQueueDelayed: false;
                        Timer {
                            id: delayAddQueue;
                            interval: 2000;
                            onTriggered:  {
                                renderBtn.addQueueDelayed = false;
                                renderBtn.btn.enabled = renderBtn.enabled2;
                            }
                        }

                        function updateModel(): void {
                            let m = [
                                ["export",        isAddToQueue? QT_TRANSLATE_NOOP("Popup", "Export") : (render_queue.editing_job_id > 0? QT_TRANSLATE_NOOP("Popup", "Save") : QT_TRANSLATE_NOOP("Popup", "Add to render queue"))],
                                ["create_preset", QT_TRANSLATE_NOOP("Popup", "Create settings preset")],
                                ["apply_all",     QT_TRANSLATE_NOOP("Popup", "Apply selected settings to all items in the render queue")],
                                ["export_proj:WithGyroData", QT_TRANSLATE_NOOP("Popup", "Export project file (including gyro data)")],
                                ["export_proj:Simple",       QT_TRANSLATE_NOOP("Popup", "Export project file")]
                            ];
                            if (controller.project_file_url) m.push(["save", QT_TRANSLATE_NOOP("Popup", "Save project file")]);
                            model   = m.map(x => x[1]);
                            actions = m.map(x => x[0]);
                        }

                        model: [];
                        property list<string> actions: [];

                        Connections {
                            target: controller;
                            function onProject_file_url_changed(): void { renderBtn.updateModel(); }
                        }
                        Connections {
                            target: render_queue;
                            function onQueue_changed(): void { renderBtn.updateModel(); }
                        }
                        Component.onCompleted: updateModel();

                        function render(): void {
                            if (window.isCanonCrmWorkflow()) {
                                window.showCanonCrmProjectOnlyMessage();
                                return;
                            }
                            if (!isAddToQueue && !tempIsAddToQueue && !window.singleVideoOutputFolderGatePasses()) return;
                            const fname = vidInfo.item.filename.toLowerCase();
                            // plugin-only-export-gate: single source of truth for "ffmpeg cannot
                            // encode this". Do NOT inline extension literals in this branch --
                            // the queue path and this path drifted apart once already (.braw/.dng
                            // were blocked here but sailed through the queue into ffmpeg). The
                            // helper covers .braw/.dng unconditionally and .r3d/.nev unless a
                            // sibling same-name .mov keeps the legacy redirect-and-render path.
                            if (render_queue.is_plugin_only_video(window.videoArea.loadedFileUrl.toString())) {
                                messageBox(Modal.Info, qsTr("This format is not available for rendering.\nThe recommended workflow is to export project file and use one of [video editor plugins] (%1).").replace(/\[(.*?)\]/, '<a href="https://gyroflow.xyz/download#plugins"><font color="' + styleTextColor + '">$1</font></a>').arg("DaVinci Resolve, Adobe Premiere/Ae, Final Cut Pro"), [
                                    { text: qsTr("Ok"), accent: true }
                                ]);
                                return;
                            }
                            if (!controller.lens_loaded && !allowLens) {
                                messageBox(Modal.Warning, qsTr("Lens profile is not loaded, your result will be incorrect. Are you sure you want to render this file?"), [
                                    { text: qsTr("Yes"), clicked: () => { allowLens = true; renderBtn.render(); }},
                                    { text: qsTr("No"), accent: true },
                                ]);
                                return;
                            }
                            const usesQuats = ((motionData.item.hasQuaternions && motionData.item.integrationMethod === 0) || motionData.item.hasAccurateTimestamps) && motionData.item.filename == vidInfo.item.filename;
                            if (!motionData.item.pureOpticalEnabled && !usesQuats && controller.offsets_model.rowCount() == 0 && !allowSync) {
                                messageBox(Modal.Warning, qsTr("There are no sync points present, your result will be incorrect. Are you sure you want to render this file?"), [
                                    { text: qsTr("Yes"), clicked: () => { allowSync = true; renderBtn.render(); }},
                                    { text: qsTr("No"), accent: true },
                                ]);
                                return;
                            }
                            const exists = filesystem.exists_in_folder(outputFile.folderUrl, outputFile.filename.replace("_%05d", "_00001"));
                            if (!window.exportSettings.mobileSaveToGallery && (exists || render_queue.file_exists_in_folder(outputFile.folderUrl, outputFile.filename)) && !allowFile) {
                                function overwrite() {
                                    allowFile = true;
                                    renderBtn.render();
                                }
                                function rename() {
                                    outputFile.setFilename(window.renameOutput(outputFile.filename, outputFile.folderUrl));
                                    renderBtn.render();
                                }

                                // [overwrite-mode] Full mode keeps the original prompt unless the user is
                                // explicitly adding to queue; Simple mode is opted in as a whole so its
                                // one-shot flow stays silent (onIsSimpleModeChanged forces overwrite_mode=1).
                                const silentOverwriteOk = window.isSimpleMode || renderBtn.isAddToQueue || renderBtn.tempIsAddToQueue;
                                if (silentOverwriteOk && render_queue.overwrite_mode === 1) {
                                    overwrite();
                                    if (renderBtn.isAddToQueue || renderBtn.tempIsAddToQueue)
                                        showNotification(Modal.Info, qsTr("Added to queue") + ", " + qsTr("file %1 will be overwritten").arg(outputFile.filename))
                                } else if (silentOverwriteOk && render_queue.overwrite_mode === 2) {
                                    rename();
                                    if (renderBtn.isAddToQueue || renderBtn.tempIsAddToQueue)
                                        showNotification(Modal.Info, qsTr("Added to queue") + ", " + qsTr("file will be rendered to %1").arg(outputFile.filename))
                                } else {
                                    messageBox(Modal.Question, qsTr("Output file already exists, do you want to overwrite it?"), [
                                        { text: qsTr("Yes"), clicked: overwrite },
                                        { text: qsTr("Rename"), clicked: rename },
                                        { text: qsTr("No"), accent: true },
                                    ]);
                                }

                                return;
                            }

                            if (fname.endsWith('.r3d') && controller.find_redline()) {
                                messageBox(Modal.Info, qsTr("Gyroflow will use REDline to convert .R3D to ProRes before stabilizing in order to export from Gyroflow directly.\nIf you want to work on RAW data instead, export project file (Ctrl+S) and use one of [video editor plugins] (%1).").replace(/\[(.*?)\]/, '<a href="https://gyroflow.xyz/download#plugins"><font color="' + styleTextColor + '">$1</font></a>').arg("DaVinci Resolve, Final Cut Pro"), [
                                    { text: qsTr("Ok"), accent: true }
                                ], undefined, Text.StyledText, "r3d-conversion" );
                            }

                            const encoder = render_queue.get_default_encoder(window.exportSettings.outCodec, window.exportSettings.outGpu);
                            if ((encoder + "").endsWith("_amf") && window.exportSettings.effectiveBitrate > 100) {
                                messageBox(Modal.Info, qsTr("Some AMD GPU encoders have a bug where it limits the bitrate to 20 Mbps, if the target bitrate is greater than 100 Mbps.\n\n" +
                                                            "Please check the file bitrate after rendering and if you're affected by this bug, you can either:\n" +
                                                            "- Set output bitrate to less than 100 Mbps\n" +
                                                            "- Use \"Custom encoder options\": `-rc cqp -qp_i 28 -qp_p 28`"), [
                                    { text: qsTr("Ok") },
                                ], undefined, Text.MarkdownText, "amd-bitrate-warning");
                            }

                            videoArea.vid.grabToImage(function(result) {
                                if (isSandboxed && !window.exportSettings.mobileSaveToGallery && (!outputFile.folderUrl.toString() || !filesystem.can_create_file(outputFile.folderUrl, outputFile.filename))) {
                                    let el = messageBox(Modal.Info, Qt.platform.os === "ios"
                                        ? qsTr("Please confirm the output folder")
                                        : qsTr("Due to file access restrictions, you need to select the destination folder manually.\nClick Ok and select the destination folder."), [
                                        { text: Qt.platform.os === "ios" ? qsTr("Choose folder") : qsTr("Ok"), clicked: () => {
                                            outputFile.selectFolder(outputFile.folderUrl, function(_) { renderBtn.btn.clicked(); });
                                        }},
                                    ], undefined, Text.AutoText, "file-access-restriction");
                                    if (!el) { // Don't show again triggered
                                        outputFile.selectFolder(outputFile.folderUrl, function(_) { renderBtn.btn.clicked(); });
                                    }
                                    return;
                                }
                                if (isMobile) {
                                    messageBox(Modal.Info, qsTr("Keep this app in the foreground and don't lock the screen.\nDue to limitations of the system video encoders, rendering in the background is not supported."), [
                                        { text: qsTr("Ok") },
                                    ], undefined, Text.AutoText, "keep-in-foreground");
                                }

                                const job_id = render_queue.add(window.getAdditionalProjectDataJson(), controller.image_to_b64(result.image));
                                // A rejected addition returns an ID without a queue entry.
                                if (!render_queue.get_job_output_filename(job_id)) {
                                    renderBtn.tempIsAddToQueue = false;
                                    return;
                                }
                                // Saving preserves a completed stabilization; exporting must requeue this job.
                                if (!renderBtn.isAddToQueue && !renderBtn.tempIsAddToQueue) {
                                    // add() clears the preview's job ID; keep it for subsequent exports.
                                    render_queue.editing_job_id = job_id;
                                    videoArea.captureEditingBaseline();
                                    render_queue.reset_job(job_id);
                                }
                                if (renderBtn.isAddToQueue || renderBtn.tempIsAddToQueue || render_queue.get_active_render_count() >= render_queue.parallel_renders) {
                                    // Add to queue
                                    renderBtn.addQueueDelayed = true;
                                    renderBtn.btn.enabled = false;
                                    delayAddQueue.start();

                                    if (render_queue.get_active_render_count() >= render_queue.parallel_renders) {
                                        render_queue.start();
                                    }

                                    if (+settings.value("showQueueWhenAdding", "1"))
                                        videoArea.queue.shown = true;
                                } else {
                                    // Export now
                                    render_queue.main_job_id = job_id;
                                    render_queue.render_job(job_id);
                                }
                                renderBtn.tempIsAddToQueue = false;
                            }, Qt.size(50 * dpiScale * videoArea.vid.parent.ratio, 50 * dpiScale));
                        }
                        btn.onClicked: {
                            allowFile = false;
                            allowLens = false;
                            allowSync = false;
                            window.videoArea.vid.pause();
                            render();
                        }
                        popup.onClicked: (index) => {
                            const action = actions[index];
                            switch (action) {
                                case "export": // Add to render queue or Export
                                    renderBtn.isAddToQueue = !renderBtn.isAddToQueue;
                                    popup.close();
                                    renderBtn.btn.clicked();
                                break;
                                case "create_preset": // Create preset
                                case "apply_all": // Apply settings to render queue
                                    const el = Qt.createComponent("SettingsSelector.qml").createObject(window, { type: index == 1? "preset" : "apply" });
                                    el.opened = true;
                                    el.onApply.connect((obj) => {
                                        const allData = JSON.parse(controller.export_gyroflow_data("Simple", window.getAdditionalProjectData()));
                                        let finalData = el.getFilteredObject(allData, obj);

                                        if (finalData.hasOwnProperty("output")) {
                                            finalData.output.output_filename = ""; // Don't modify filenames, only target folder
                                        }
                                        if (obj.synchronization && obj.synchronization.do_autosync) {
                                            finalData.synchronization.do_autosync = true;
                                        }
                                        if (action == "create_preset") { // Preset
                                            if (obj.save_type == "file") {
                                                presetFileDialog.presetData = finalData;
                                                presetFileDialog.open2();
                                            } else if (obj.save_type == "default") {
                                                finalData.name = "Default preset";
                                                const saved_to = controller.export_preset("", finalData, obj.save_type, "");
                                                showNotification(Modal.Info, qsTr("Preset saved to %1").arg("<b>" + saved_to + "</b>"))
                                            } else {
                                                const dlg = messageBox(Modal.Info, qsTr("Enter the name for the preset: "), [
                                                    { text: qsTr("Ok"), accent: true, clicked: function() {
                                                        let name = dlg.mainColumn.children[1].text;
                                                        if (!name) {
                                                            messageBox(Modal.Error, qsTr("Name cannot be empty."), [ { text: qsTr("Ok") } ]);
                                                            return false;
                                                        }
                                                        finalData.name = name;
                                                        const saved_to = controller.export_preset("", finalData, obj.save_type, name);
                                                        showNotification(Modal.Info, qsTr("Preset saved to %1").arg("<b>" + saved_to + "</b>"))
                                                    } },
                                                    { text: qsTr("Cancel") },
                                                ]);
                                                const tf = Qt.createComponent("components/TextField.qml").createObject(dlg.mainColumn, { });
                                                tf.anchors.horizontalCenter = dlg.mainColumn.horizontalCenter;
                                                tf.focus = true;
                                            }
                                        } else { // Apply
                                            render_queue.apply_to_all(JSON.stringify(finalData), window.getAdditionalProjectDataJson(), 0);
                                        }
                                    });
                                break;
                                case "export_proj:WithGyroData":
                                case "export_proj:Simple":
                                    window.saveProject(action.substring(12));
                                break;
                                case "save": window.saveProject(""); break;
                            }
                        }
                    }
                    // [simple-mode-default-match-then-sync 12.1] Reset-all ("Reset pairing")
                    // shortcut, placed immediately left of clearQueueBtn. Resets every video
                    // job's render/sync status after a confirmation, without removing jobs or
                    // clearing gyro files/pairings. Follows the same reparent rules as
                    // clearQueueBtn (see reparentSimplePanels).
                    Item {
                        id: resetPairingBtn;
                        width: Math.max(36 * dpiScale, resetPairingAction.implicitWidth);
                        height: Math.max(44 * dpiScale, resetPairingAction.implicitHeight);
                        // Mobile Simple reparents this into mobileQueueBtnCol (Column),
                        // where verticalCenter anchors are ignored by the positioner.
                        anchors.verticalCenter: (window.isMobileLayout && window.isSimpleMode) ? undefined : parent.verticalCenter;
                        visible: videoArea.queue.shown;
                        LinkButton {
                            id: resetPairingAction;
                            anchors.centerIn: parent;
                            leftPadding: 8 * dpiScale;
                            rightPadding: 8 * dpiScale;
                            icon.width: 22 * dpiScale;
                            icon.height: 22 * dpiScale;
                            iconName: "undo";
                            tooltip: qsTr("Reset pairing");
                            onClicked: {
                                messageBox(Modal.Warning, qsTr("Are you sure you want to reset the status of all jobs?"), [
                                    { text: qsTr("Yes"), clicked: function() {
                                        let ids = [];
                                        try { ids = JSON.parse(render_queue.get_all_video_job_ids_json()); } catch(e) { ids = []; }
                                        for (let i = 0; i < ids.length; ++i) {
                                            render_queue.reset_job(ids[i]);
                                        }
                                        // simple-mode-reexport: clear all pairing registries so every
                                        // pairing label (deep match, regular match, manual) disappears,
                                        // returning the queue to the just-loaded, unmatched state. Loaded
                                        // gyro files and embedded gyro are kept (registries only).
                                        render_queue.reset_all_video_pairings();
                                        // Resetting clears each job's synced motion, so the pipeline must be
                                        // marked dirty — otherwise the next Export/Sync click dead-ends:
                                        // matchDirty is false (no re-match) and batch_motion_ready() is false
                                        // (nothing to render). Marking dirty routes the next click through
                                        // beginMatchThenSync (re-match -> sync/render).
                                        if (videoArea.queue) videoArea.queue.matchDirty = true;
                                        window.syncDirty = true;
                                        // Bump matchVersion so delegate bindings re-read get_match_status_json
                                        // and drop the now-cleared pairing labels immediately.
                                        if (videoArea.queue) videoArea.queue.matchVersion++;
                                    }},
                                    { text: qsTr("No"), accent: true },
                                ]);
                            }
                        }
                    }
                    // [clear-queue] Clear render queue shortcut — visible only when the queue panel is open
                    Item {
                        id: clearQueueBtn;
                        width: Math.max(36 * dpiScale, clearQueueAction.implicitWidth);
                        height: Math.max(44 * dpiScale, clearQueueAction.implicitHeight);
                        // Mobile Simple reparents this into mobileQueueBtnCol (Column),
                        // where verticalCenter anchors are ignored by the positioner.
                        anchors.verticalCenter: (window.isMobileLayout && window.isSimpleMode) ? undefined : parent.verticalCenter;
                        visible: videoArea.queue.shown;
                        LinkButton {
                            id: clearQueueAction;
                            anchors.centerIn: parent;
                            leftPadding: 8 * dpiScale;
                            rightPadding: 8 * dpiScale;
                            icon.width: 22 * dpiScale;
                            icon.height: 22 * dpiScale;
                            iconName: "bin";
                            tooltip: qsTr("Clear render queue");
                            onClicked: {
                                messageBox(Modal.Warning, qsTr("Are you sure you want to remove all items from the render queue?"), [
                                    { text: qsTr("Yes"), clicked: function() {
                                        render_queue.clear();
                                        render_queue.clear_gyro_files();
                                        if (videoArea.queue) videoArea.queue.pendingConvertFormatChoice = "";
                                    }},
                                    { text: qsTr("No"), accent: true },
                                ]);
                            }
                        }
                    }
                    // [project-save-button] Save the current project. Complementary to
                    // resetPairingBtn / clearQueueBtn above (which are visible only while
                    // the queue panel is open): this one shows in the main preview state,
                    // so the bottom bar never carries both sets at once.
                    // Clicking is exactly Ctrl+S / Cmd+S - no second save semantic.
                    Item {
                        id: saveProjectBtn;
                        // Include the button's full hit area at fractional UI scales.
                        width: Math.max(44 * dpiScale, saveProjectAction.implicitWidth);
                        height: Math.max(44 * dpiScale, saveProjectAction.implicitHeight);
                        // Mobile Simple reparents this into mobileQueueBtnCol (Column),
                        // where verticalCenter anchors are ignored by the positioner.
                        anchors.verticalCenter: (window.isMobileLayout && window.isSimpleMode) ? undefined : parent.verticalCenter;
                        visible: !videoArea.queue.shown;
                        LinkButton {
                            id: saveProjectAction;
                            anchors.centerIn: parent;
                            // save.svg bakes in a wide dead margin: its glyph spans
                            // 7690..32490 of a 42100 viewBox (58.9% fill), while queue.svg
                            // fills 76.9% of its own. Rendered at the same icon size the
                            // save glyph comes out ~23% smaller, so it is scaled up here to
                            // land at the same optical size as the queue icon next to it.
                            // Padding shrinks to match so the button still fits its Item.
                            leftPadding: 6 * dpiScale;
                            rightPadding: 6 * dpiScale;
                            icon.width: 36 * dpiScale;
                            icon.height: 36 * dpiScale;
                            iconName: "save";
                            // Reuse the string already translated for the Export
                            // split-button menu item (QT_TRANSLATE_NOOP("Popup", ...)
                            // at the updateModel above) - same action, same wording,
                            // and all 22 languages already carry it.
                            tooltip: qsTranslate("Popup", "Save project file");
                            enabled: window.projectDirty && window.videoArea.vid.loaded;
                            // LinkButton derives from QQC.Button, whose disabled state only
                            // dims the background rectangle - the icon keeps full opacity.
                            // Dim the whole item explicitly so "no unsaved changes" reads as
                            // greyed out rather than as an identical, silently dead button.
                            opacity: enabled ? 1.0 : 0.35;
                            onClicked: window.saveProject("");
                        }
                    }
                    // [queue-gyro-column T12] 渲染队列入口按钮：增大图标 + 数量角标 + 移动端暗色主题增强
                    Item {
                        id: queueBtn;
                        width: Math.max(44 * dpiScale, queueAction.implicitWidth);
                        height: Math.max(44 * dpiScale, queueAction.implicitHeight);
                        // Mobile Simple reparents this into mobileQueueBtnCol (Column),
                        // where verticalCenter anchors are ignored by the positioner.
                        anchors.verticalCenter: (window.isMobileLayout && window.isSimpleMode) ? undefined : parent.verticalCenter;
                        // [T17] 移除了移动端圆形背景 Rectangle
                        LinkButton {
                            id: queueAction;
                            anchors.centerIn: parent;
                            leftPadding: 10 * dpiScale;
                            rightPadding: 10 * dpiScale;
                            icon.width: 30 * dpiScale;
                            icon.height: 30 * dpiScale;
                            iconName: "queue";
                            tooltip: qsTr("Render queue");
                            onClicked: videoArea.queue.shown = !videoArea.queue.shown;
                        }
                        // [queue-gyro-column] 待处理数量角标
                        property int queueItemCount: 0
                        Connections {
                            target: render_queue;
                            function onQueue_changed(): void {
                                queueBtn.queueItemCount = render_queue.queue.rowCount();
                            }
                        }
                        Rectangle {
                            visible: queueBtn.queueItemCount > 0;
                            anchors.right: parent.right;
                            anchors.top: parent.top;
                            anchors.rightMargin: 2 * dpiScale;
                            anchors.topMargin: 2 * dpiScale;
                            width: Math.max(16 * dpiScale, badgeText.contentWidth + 8 * dpiScale);
                            height: 16 * dpiScale;
                            radius: 8 * dpiScale;
                            color: styleAccentColor;
                            BasicText {
                                id: badgeText;
                                anchors.centerIn: parent;
                                text: queueBtn.queueItemCount;
                                color: "#ffffff";
                                font.pixelSize: 10 * dpiScale;
                                font.bold: true;
                                leftPadding: 0;
                            }
                        }
                    }
                }
            }
        }

        SidePanel {
            id: rightPanel;
            visible: !videoArea.fullScreen;
            x: leftPanel.width + videoAreaCol.width;
            direction: SidePanel.HandleLeft;
            maxWidth: parent.width - leftPanel.width - 50 * dpiScale;
            implicitWidth: settings.value("rightPanelSize", defaultWidth);
            onWidthChanged: settings.setValue("rightPanelSize", width);
            // Mobile uses sibling Tabs (tabs / simpleTabs) for both Simple and Full, so col is desktop-only.
            col.visible: !isMobileLayout;

            Tabs {
                id: tabs;
                Component.onCompleted: { parent = rightPanel; currentIndex = 0; }
                visible: isMobileLayout && !window.isSimpleMode;
                tabs: [QT_TRANSLATE_NOOP("Tabs", "Inputs"), QT_TRANSLATE_NOOP("Tabs", "Parameters"), QT_TRANSLATE_NOOP("Tabs", "Export")];
                tabsIcons: ["video", "settings", "save"];
                tabsIconsSize: [20, 24, 24];

                TabColumn { id: inputsTab; parentHeight: rightPanel.height;
                    LinkButton {
                        id: inputsExitToSimpleBtn;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        text: qsTr("← Simple mode");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = true;
                    }
                }
                TabColumn { id: paramsTab; parentHeight: rightPanel.height;
                    LinkButton {
                        id: paramsExitToSimpleBtn;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        text: qsTr("← Simple mode");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = true;
                    }
                }
                TabColumn { id: exportTab; parentHeight: rightPanel.height; inner.spacing: 10 * dpiScale;
                    LinkButton {
                        id: exportExitToSimpleBtn;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        text: qsTr("← Simple mode");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = true;
                    }
                }
            }

            // Mobile Simple sticky bottom bar. Hosts two stacked buttons (Auto-sync / Export)
            // on the left and queueBtn on the right. Children are re-parented in by reparentSimplePanels()
            // so both Tabs share the same actions.
            Rectangle {
                id: mobileSimpleExportBar;
                Component.onCompleted: { parent = rightPanel; }
                // Visual breathing room between the action buttons and the
                // bottom edge of the app area (the OS already reserves the
                // gesture / nav bar separately via the non-Fullscreen theme).
                property real safeAreaBottom: visible ? 16 * dpiScale : 0;
                // Total vertical space this bar occupies (height + bottom margin) for layout sizing.
                property real totalSpace: height + safeAreaBottom;
                anchors.bottom: parent.bottom;
                anchors.bottomMargin: safeAreaBottom;
                width: parent.width;
                height: visible ? Math.max(108 * dpiScale,
                    mobileSimpleExportBtnCol.height + 24 * dpiScale,
                    mobileQueueBtnCol.height + 24 * dpiScale) : 0;
                visible: isMobileLayout && window.isSimpleMode;
                color: styleBackground2;
                z: 100;
                Hr { width: parent.width; }
                Column {
                    id: mobileSimpleExportBtnCol;
                    // Reserve room on the right for queueBtn (48dp) + 36dp inter-margin.
                    anchors.left: parent.left;
                    anchors.leftMargin: 20 * dpiScale;
                    anchors.right: parent.right;
                    anchors.rightMargin: 84 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    spacing: 12 * dpiScale;
                }
                // Right-side Column hosting clearQueueBtn (top, conditional) and
                // queueBtn (bottom, always). Both are reparented in by reparentSimplePanels()
                // when entering mobile Simple mode. verticalCenter-anchored so the pair is
                // visually centered as a group when both buttons are visible.
                Column {
                    id: mobileQueueBtnCol;
                    anchors.right: parent.right;
                    anchors.rightMargin: 20 * dpiScale;
                    anchors.verticalCenter: parent.verticalCenter;
                    spacing: 4 * dpiScale;
                }
            }

            // Mobile Simple: 2-tab layout (any orientation). Sections reparented into these tabs by reparentSimplePanels().
            Tabs {
                id: simpleTabs;
                Component.onCompleted: { parent = rightPanel; currentIndex = 0; }
                visible: isMobileLayout && window.isSimpleMode;
                tabs: [QT_TRANSLATE_NOOP("Tabs", "Video && Gyro"), QT_TRANSLATE_NOOP("Tabs", "Stabilize && Settings")];
                tabsIcons: ["video", "gyroflow"];
                tabsIconsSize: [20, 24];

                TabColumn { id: simpleVideoGyroTab; parentHeight: rightPanel.height - mobileSimpleExportBar.totalSpace;
                    LinkButton {
                        id: videoGyroFullModeBtn;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        visible: controller.full_mode_enabled();
                        text: qsTr("Full mode →");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = false;
                    }
                }
                TabColumn { id: simpleStabSettingsTab; parentHeight: rightPanel.height - mobileSimpleExportBar.totalSpace;
                    LinkButton {
                        id: stabSettingsFullModeBtn;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        visible: controller.full_mode_enabled();
                        text: qsTr("Full mode →");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = false;
                    }
                }
            }

            // ── Batch Banner (Full mode) ──
            Rectangle {
                id: batchBanner;
                visible: batchState.active && !window.isSimpleMode;
                width: parent.width;
                height: visible ? 40 * dpiScale : 0;
                color: styleAccentColor;
                radius: 4 * dpiScale;
                Ease on height { }

                Row {
                    anchors.centerIn: parent;
                    spacing: 10 * dpiScale;
                    BasicText {
                        text: qsTr("Batch settings (%1)").arg(
                            videoArea.queue ? videoArea.queue.selectedCount : 0)
                        color: "#ffffff";
                        font.bold: true;
                        font.pixelSize: 13 * dpiScale;
                        anchors.verticalCenter: parent.verticalCenter;
                        leftPadding: 0;
                    }
                    Button {
                        text: qsTr("Apply");
                        accent: true;
                        height: 30 * dpiScale;
                        leftPadding: 16 * dpiScale;
                        rightPadding: 16 * dpiScale;
                        onClicked: window.applyBatchParams();
                    }
                    Button {
                        text: qsTr("Exit");
                        height: 30 * dpiScale;
                        leftPadding: 16 * dpiScale;
                        rightPadding: 16 * dpiScale;
                        onClicked: {
                            if (videoArea.queue) videoArea.queue.deselectAllJobs();
                        }
                    }
                }
            }

            // ── Full mode panels ──
            // ItemLoader has internal visible binding, so we wrap with Item to hide in Simple mode
            Item {
                id: fullModePanels;
                width: parent.width;
                visible: !window.isSimpleMode;
                height: visible ? fullModeCol.height : 0;
                clip: true;
                Column {
                    id: fullModeCol;
                    width: parent.width;
                    ItemLoader { id: sync; visible: status === Loader.Ready && !(window.motionData && window.motionData.pureOpticalEnabled); opacity: batchState.active ? 0.4 : 1.0; sourceComponent: Component { Menu.Synchronization { } } }
                    Hr { id: syncHr; visible: sync.visible; }
                    ItemLoader { id: stab; sourceComponent: Component { Menu.Stabilization { } } }
                    Hr { id: stabHr; }
                    ItemLoader { id: exportSettings; opacity: batchState.active ? 0.4 : 1.0; sourceComponent: Component { Menu.Export { showBtn: !window.isMobileLayout; } } }
                    Hr { id: exportHr; visible: !isMobileLayout; }
                    ItemLoader { id: advanced; opacity: batchState.active ? 0.4 : 1.0; sourceComponent: Component { Menu.Advanced { } } }
                    Hr { id: advancedHr; visible: nlePlugins.active; }
                    ItemLoader { id: nlePlugins; opacity: batchState.active ? 0.4 : 1.0; active: window.nlePluginsSupported; sourceComponent: Component { Menu.NlePlugins { } } }

                    // Sync and export/advanced overlays to block interaction in batch mode
                    MouseArea {
                        visible: sync.visible && batchState.active;
                        z: 100;
                        x: 0; y: sync.y;
                        width: parent.width;
                        height: sync.height + syncHr.height;
                        hoverEnabled: true;
                    }
                    MouseArea {
                        visible: batchState.active;
                        z: 100;
                        x: 0; y: exportSettings.y;
                        width: parent.width;
                        height: exportSettings.height + exportHr.height + advanced.height + advancedHr.height + nlePlugins.height;
                        hoverEnabled: true;
                    }

                    // Desktop Full → Simple toggle (mobile Full uses per-tab LinkButton instead).
                    Item { width: 1; height: 5 * dpiScale; visible: !window.isMobileLayout; }
                    LinkButton {
                        visible: !window.isMobileLayout;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        text: qsTr("← Simple mode");
                        font.pixelSize: 14 * dpiScale;
                        opacity: 0.7;
                        onClicked: window.isSimpleMode = true;
                    }
                    Item { width: 1; height: 5 * dpiScale; visible: !window.isMobileLayout; }
                }
            }

            // ── Simple mode panels ──
            // Mode switcher moved to bottom (see simpleModeToggle below)

            // ── Simple mode: 4 collapsible sections (desktop only; mobile Simple uses simpleTabs) ──
            Column {
                id: simpleModeContainer;
                width: parent.width;
                visible: window.isSimpleMode && !isMobileLayout;
                spacing: 0;

                // Batch banner removed — RenderQueue.qml multi-select toolbar "Done" button
                // now applies batch params and deselects, replacing the Apply/Exit controls.

                // ── 1. Video information + Export ──
                MenuItem {
                    id: simpleVideoInfoSection;
                    width: parent ? parent.width : 0;
                    text: qsTranslate("VideoInformation", "Video information");
                    iconName: "info";
                    objectName: "simple-info";
                    opened: true;
                    opacity: _selectionDrivenBatch ? 0.4 : 1.0;
                    innerItem.enabled: !_selectionDrivenBatch;
                    Button {
                        id: simpleOpenFileBtn;
                        text: qsTranslate("VideoInformation", "Open file");
                        iconName: "video";
                        anchors.horizontalCenter: parent.horizontalCenter;
                        onClicked: window.openMainFileDialog();
                    }
                    TableList {
                        id: simpleInfoList;
                        visible: window.videoArea.vid.loaded;
                        width: parent.width;
                        model: window.vidInfo ? window.vidInfo.infoList.model : ({});
                        // [simple-mode] Mirror incremental updates emitted by VideoInformation.updateEntry
                        Connections {
                            target: window.vidInfo;
                            function onEntryUpdated(key: string, value: string): void {
                                simpleInfoList.updateEntry(key, value);
                            }
                        }
                    }
                }
                Hr { id: simpleVideoInfoHr; width: parent ? parent.width : 0; }

                // ── 2. Sensor & Lens ──
                // Three children render as locked cards (no chevron, no fold).
                // Section dividers between them are removed since each card already
                // has its own visual border.
                MenuItem {
                    id: simpleSensorLensSection;
                    showBtn: !window.useMobileWorkspace;
                    width: parent ? parent.width : 0;
                    text: qsTr("Sensor && Lens");
                    iconName: "chart";
                    objectName: "simple-sensor-lens";
                    opened: true;
                    spacing: 16 * dpiScale;
                    BasicText {
                        width: parent.width;
                        wrapMode: Text.WordWrap;
                        visible: text.length > 0 && !window.useMobileWorkspace;
                        text: window.motionData ? window.motionData.detectedFormat : "";
                        color: styleTextColor;
                        opacity: 0.7;
                        font.pixelSize: (window.useMobileWorkspace ? 14 : 12) * dpiScale;
                    }

                    Rectangle {
                        id: simpleDeviceCard;
                        width: parent.width;
                        visible: simpleDevice.active;
                        height: visible ? simpleDevice.height + (window.useMobileWorkspace ? 24 : 16) * dpiScale : 0;
                        color: window.useMobileWorkspace ? Mobile.MobileStyle.surface(style === "dark") : styleBackground2;
                        border.color: styleHrColor;
                        border.width: window.useMobileWorkspace ? 0 : Math.max(1, 1 * dpiScale);
                        radius: (window.useMobileWorkspace ? 5 : 10) * dpiScale;
                        opacity: _selectionDrivenBatch ? 0.4 : 1.0;
                        enabled: !_selectionDrivenBatch;
                        ItemLoader {
                            id: simpleDevice;
                            active: Util.shouldShowA1RealtimeDevice(
                                Qt.platform.os,
                                controller.device_connected,
                                controller.ota_state,
                                controller.device_connection_status);
                            x: (window.useMobileWorkspace ? 16 : 8) * dpiScale;
                            y: (window.useMobileWorkspace ? 12 : 8) * dpiScale;
                            width: parent.width - 2 * x;
                            sourceComponent: Component { Menu.SimpleDevice { locked: true; contentInset: window.useMobileWorkspace ? 0 : 15 * dpiScale; } }
                        }
                    }

                    Rectangle {
                        id: simpleMountingCard;
                        width: parent.width;
                        height: simpleMounting.height + (window.useMobileWorkspace ? 24 : 16) * dpiScale;
                        color: window.useMobileWorkspace ? Mobile.MobileStyle.surface(style === "dark") : styleBackground2;
                        border.color: styleHrColor;
                        border.width: window.useMobileWorkspace ? 0 : Math.max(1, 1 * dpiScale);
                        radius: (window.useMobileWorkspace ? 5 : 10) * dpiScale;
                        ItemLoader {
                            id: simpleMounting;
                            active: true;
                            x: (window.useMobileWorkspace ? 16 : 8) * dpiScale;
                            y: (window.useMobileWorkspace ? 12 : 8) * dpiScale;
                            width: parent.width - 2 * x;
                            sourceComponent: Component {
                                Menu.MountingPresetSelector {
                                    locked: true;
                                    contentInset: window.useMobileWorkspace ? 0 : 15 * dpiScale;
                                }
                            }
                        }
                    }

                    Rectangle {
                        id: lensGroupConfigCard;
                        width: parent.width;
                        height: lensGroupConfig.height + (window.useMobileWorkspace ? 24 : 16) * dpiScale;
                        color: window.useMobileWorkspace ? Mobile.MobileStyle.surface(style === "dark") : styleBackground2;
                        border.color: styleHrColor;
                        border.width: window.useMobileWorkspace ? 0 : Math.max(1, 1 * dpiScale);
                        radius: (window.useMobileWorkspace ? 5 : 10) * dpiScale;
                        ItemLoader {
                            id: lensGroupConfig;
                            // Always visible + interactive in Simple mode so users can configure
                            // lens groups for the multi-selected queue jobs.
                            active: true;
                            x: (window.useMobileWorkspace ? 16 : 8) * dpiScale;
                            y: (window.useMobileWorkspace ? 12 : 8) * dpiScale;
                            width: parent.width - 2 * x;
                            sourceComponent: Component { Menu.LensGroupConfig { locked: true; contentInset: window.useMobileWorkspace ? 0 : 15 * dpiScale; } }
                        }
                    }
                }
                Hr { id: simpleSensorLensHr; width: parent ? parent.width : 0; }

                // ── 3. Stabilization ──
                MenuItem {
                    id: simpleStabSection;
                    width: parent ? parent.width : 0;
                    text: qsTranslate("Stabilization", "Stabilization");
                    iconName: "gyroflow";
                    objectName: "simple-stab";
                    opened: false;
                    innerItem.enabled: !controller.video_loading_in_progress && !controller.loading_gyro_in_progress;
                    Menu.SimpleStabilization {
                        id: simpleStab;
                        width: parent.width;
                        enabled: window.videoArea.vid.loaded || batchState.active
                            || (window.isSimpleMode && render_queue.has_video_jobs);
                    }
                    Column {
                        id: simpleTranslationContent;
                        objectName: "simpleTranslationContent";
                        width: parent.width;
                    }
                }
                Hr { id: simpleStabHr; width: parent ? parent.width : 0; }

                MenuItem {
                    id: simpleExperimentalSection;
                    width: parent ? parent.width : 0;
                    text: qsTr("Experimental features");
                    iconName: "gyroflow";
                    objectName: "simple-experimental";
                    opened: false;
                    visible: !isMobile && !window.useMobileWorkspace;
                    // The ticks also set the render queue's analysis, so queued videos are enough; Analyze needs a preview video itself
                    innerItem.enabled: !controller.video_loading_in_progress && !controller.loading_gyro_in_progress;
                    Column {
                        id: simpleExperimentalContent;
                        width: parent.width;
                        spacing: 10 * dpiScale;
                    }
                }
                Hr { id: simpleExperimentalHr; width: parent ? parent.width : 0; visible: simpleExperimentalSection.visible; }

                // ── 4. Settings ──
                MenuItem {
                    id: simpleSettingsSection;
                    width: parent ? parent.width : 0;
                    text: qsTr("Settings");
                    iconName: "settings";
                    objectName: "simple-settings";
                    // Collapsed on first run; MenuItem still preserves the user's saved state.
                    opened: false;
                    // Settings card never dims/disables for batch selection: it has no batch-edit
                    // affordance to communicate, so it stays full opacity and interactive always.
                    // Export settings — moved here from the Video information section.
                    SectionDivider { label: qsTranslate("Export", "Export settings"); }
                    Menu.SimpleExport {
                        width: parent.width;
                    }
                    SectionDivider { label: qsTr("Other settings"); }
                    Label {
                        position: Label.LeftPosition;
                        text: qsTranslate("Advanced", "Language");
                        width: parent.width;
                        ComboBox {
                            id: simpleLang;
                            property var langs: window.advanced ? window.advanced.langList.langs : [];
                            model: langs.map(x => x[0]);
                            font.pixelSize: 14 * dpiScale;
                            width: parent.width;
                            currentIndex: window.advanced ? window.advanced.langList.currentIndex : 0;
                            onCurrentIndexChanged: {
                                if (window.advanced && window.advanced.langList.currentIndex !== currentIndex) {
                                    window.advanced.langList.currentIndex = currentIndex;
                                }
                            }
                        }
                    }
                    Label {
                        position: Label.LeftPosition;
                        text: qsTranslate("Advanced", "Theme");
                        width: parent.width;
                        ComboBox {
                            id: simpleTheme;
                            model: window.advanced ? window.advanced.themeList.model : [];
                            font.pixelSize: 14 * dpiScale;
                            width: parent.width;
                            currentIndex: window.advanced ? window.advanced.themeList.currentIndex : 1;
                            onActivated: (index) => {
                                if (window.advanced)
                                    window.advanced.setThemeIndex(index, true);
                            }
                        }
                    }
                    // GPU decode + GPU encode side-by-side. Both mirror the Full-mode sources:
                    // decode -> window.advanced.gpudecode, encode -> window.exportSettings.outGpu.
                    // Hidden in simple-mode-ux-overhaul: simple mode delegates these to defaults.
                    Row {
                        visible: false;
                        width: parent.width;
                        spacing: 8 * dpiScale;
                        CheckBox {
                            id: simpleGpuDecode;
                            text: qsTranslate("Advanced", "Use GPU decoding");
                            width: (parent.width - parent.spacing) / 2;
                            checked: window.advanced ? window.advanced.gpudecode.checked : true;
                            onCheckedChanged: {
                                if (window.advanced) window.advanced.gpudecode.checked = checked;
                            }
                        }
                        CheckBox {
                            id: simpleGpuEncodeMirror;
                            text: qsTranslate("Export", "Use GPU encoding");
                            width: (parent.width - parent.spacing) / 2;
                            checked: window.exportSettings ? window.exportSettings.outGpu : true;
                            onCheckedChanged: {
                                if (window.exportSettings) window.exportSettings.outGpu = checked;
                            }
                        }
                    }
                    // Default file suffix moved to Video information panel (menu/VideoInformation.qml)
                    Label {
                        position: Label.LeftPosition;
                        text: qsTranslate("Advanced", "Device for video processing");
                        visible: window.advanced && window.advanced.processingDevice.simpleModel.length > 0;
                        width: parent.width;
                        ComboBox {
                            id: simpleProcessingDevice;
                            model: window.advanced
                                ? window.advanced.processingDevice.simpleModel.map(x => x.display_name)
                                : [];
                            font.pixelSize: 11 * dpiScale;
                            width: parent.width;
                            currentIndex: window.advanced
                                ? window.advanced.processingDevice.simpleCurrentIndex
                                : -1;
                            onActivated: function(index) {
                                if (window.advanced) {
                                    window.advanced.processingDevice.selectSimpleDevice(index);
                                }
                            }
                        }
                    }

                    Item { width: 1; height: 10 * dpiScale; }
                    LinkButton {
                        text: qsTr("Check for updates");
                        iconName: "sync";
                        anchors.horizontalCenter: parent.horizontalCenter;
                        onClicked: window.showAvailableAppVersions();
                    }
                    LinkButton {
                        id: reportProblemBtn;
                        text: qsTr("Report a problem");
                        iconName: "info";
                        anchors.horizontalCenter: parent.horizontalCenter;
                        onClicked: window.feedbackDialog.open();
                    }
                    LinkButton {
                        text: qsTr("Replay tutorial");
                        iconName: "question";
                        visible: !isMobileLayout;
                        anchors.horizontalCenter: parent.horizontalCenter;
                        onClicked: window.showTutorial();
                    }

                    // 16-20px gap between Other settings and NLE plugin card.
                    Item { width: 1; height: 16 * dpiScale; visible: nlePluginsCard.visible; }
                    Rectangle {
                        id: nlePluginsCard;
                        width: parent.width;
                        visible: window.nlePluginsSupported;
                        height: visible ? nlePluginsLoader.height + 16 * dpiScale : 0;
                        color: styleBackground2;
                        border.color: styleHrColor;
                        border.width: Math.max(1, 1 * dpiScale);
                        radius: 10 * dpiScale;
                        ItemLoader {
                            id: nlePluginsLoader;
                            active: window.nlePluginsSupported;
                            x: 8 * dpiScale;
                            y: 8 * dpiScale;
                            width: parent.width - 16 * dpiScale;
                            sourceComponent: Component { Menu.NlePlugins { locked: true; } }
                        }
                    }
                }

                // Simple→Full toggle at bottom. Has an ID so reparentSimplePanels can push
                // it back to the bottom whenever sections are re-parented (Qt re-parenting
                // appends to the new parent's children, which would otherwise leave this
                // button stranded above the sections).
                Item { id: simpleContainerFullModeBtnSpacerTop; width: 1; height: 5 * dpiScale; }
                LinkButton {
                    id: simpleContainerFullModeBtn;
                    anchors.horizontalCenter: parent.horizontalCenter;
                    visible: controller.full_mode_enabled();
                    text: qsTr("Full mode →");
                    font.pixelSize: 14 * dpiScale;
                    opacity: 0.7;
                    onClicked: window.isSimpleMode = false;
                }
                Item { id: simpleContainerFullModeBtnSpacerBottom; width: 1; height: 5 * dpiScale; }
            }
            // Full→Simple toggle moved into fullModeCol (desktop) and per-tab LinkButton (mobile),
            // because the previous bottom button lived under SidePanel.col which gets hidden in
            // mobile + Full mode (col.visible: !isMobileLayout || isSimpleMode).
        }
    }

    Shortcuts {
        enabled: !window.useMobileWorkspace;
        videoArea: videoArea;
    }

    Loader {
        id: mobileWorkspaceLoader;
        anchors.fill: parent;
        active: window.useMobileWorkspace || window.mobileWorkspaceCreated;
        visible: window.useMobileWorkspace;
        onLoaded: window.mobileWorkspaceCreated = true;
        sourceComponent: Mobile.MobileWorkspace {
            host: window;
            screenLeftInset: main_window.applyMobileSafeArea ? (main_window.safeAreaMargins.left || 0) : 0;
            backend: render_queue;
            filesystemService: filesystem;
            unit: dpiScale;
            dark: style === "dark";
        }
    }

    // Simple-mode batch sync dispatch (queue mode). Shared by simpleAutoSyncBtn and by
    // RenderQueue's match-then-sync orchestration. Keeps the anamorphic confirmation.
    // Keep the existing missing-data check, list the per-lens-group reasons so the user
    // knows which slot needs attention, and let mixed queues skip invalid jobs or jump
    // straight to the first incomplete lens group.
    function lensDataGatePasses(intent: string, onContinue: var): bool {
        let res = { jobs: [], ready_count: 0 };
        try { res = JSON.parse(render_queue.get_lens_groups_missing_data_json(intent)); } catch (e) { }
        const jobs = res.jobs || [];
        if (!jobs.length) return true;
        let groups = {};
        for (const j of jobs) {
            if (typeof j.lens_index !== "number" || j.lens_index < 0) continue;
            if (!groups[j.lens_index]) groups[j.lens_index] = {};
            for (const r of (j.reasons || [])) groups[j.lens_index][r] = true;
        }
        const sortedGroups = Object.keys(groups).map(Number).sort((a, b) => a - b);
        const firstLensIndex = sortedGroups.length > 0 ? sortedGroups[0] : -1;
        let lines = [];
        for (const k of sortedGroups) {
            let reasonWords = [];
            if (groups[k]["focal"])      reasonWords.push(qsTr("missing focal length"));
            if (groups[k]["sensor"])     reasonWords.push(qsTr("missing sensor data for this camera model"));
            if (groups[k]["anamorphic"]) reasonWords.push(qsTr("missing anamorphic parameters"));
            if (reasonWords.length > 0)
                lines.push("L" + (k + 1) + ": " + reasonWords.join(", "));
        }
        const detail = lines.length > 0 ? ("\n\n" + lines.join("\n")) : "";
        if (!res.ready_count) {
            messageBox(Modal.Warning, qsTr("%1 video(s) have problems. No videos can be processed.").arg(jobs.length) + detail, [
                { text: qsTr("Go to settings"), accent: true, clicked: function() { window.navigateToLensGroupConfig(firstLensIndex); } },
                { text: qsTr("Cancel") },
            ]);
            return false;
        }
        messageBox(Modal.Warning, qsTr("%1 video(s) have problems and will be skipped.").arg(jobs.length) + detail, [
            { text: qsTr("Continue processing"), accent: true, clicked: function() {
                render_queue.skip_lens_data_jobs(JSON.stringify(jobs.map(function(job) { return job.job_id; })));
                onContinue();
            } },
            { text: qsTr("Go to settings"), clicked: function() { window.navigateToLensGroupConfig(firstLensIndex); } },
            { text: qsTr("Cancel") },
        ]);
        return false;
    }
    // Open and focus the lens-group configuration card (desktop right panel or
    // mobile Settings -> Lens tab), optionally switching the dropdown straight to
    // targetLensIndex (0..5) so the user lands on the incomplete lens group.
    function navigateToLensGroupConfig(targetLensIndex): void {
        if (window.useMobileWorkspace && window.mobileUI) {
            window.mobileUI.settingsTab = 1;
            window.mobileUI.showPanel("settings");
        } else {
            simpleSensorLensSection.opened = true;
        }
        const focusIdx = (typeof targetLensIndex === "number" && targetLensIndex >= 0) ? targetLensIndex : -1;
        // The callLater callback stays an untyped closure and swallows its own
        // errors: a `: void` function throwing inside a delayed callback hits
        // the Qt 6.7.3 V4 JIT void-coercion AV, and "not resolvable" is a
        // silent no-op by design anyway.
        Qt.callLater(function() {
            try {
                if (focusIdx >= 0 && lensGroupConfig && lensGroupConfig.item && typeof lensGroupConfig.item.focusLensGroup === "function") {
                    lensGroupConfig.item.focusLensGroup(focusIdx);
                }
                if (window.useMobileWorkspace) return;
                const t = lensGroupConfigCard;
                if (!rightPanel || !rightPanel.col || !t || !t.visible) return;
                const col = rightPanel.col;
                let inPanel = false, p = t;
                while (p) { if (p === col) { inPanel = true; break; } p = p.parent; }
                if (!inPanel) return;
                let flick = col.parent;
                while (flick && typeof flick.contentY !== "number") flick = flick.parent;
                if (!flick) return;
                const yInCol = t.mapToItem(col, 0, 0).y;
                const margin = 40 * dpiScale;
                const maxY = Math.max(0, flick.contentHeight - flick.height);
                flick.contentY = Math.max(0, Math.min(maxY, yInCol - margin));
            } catch (e) { }
        });
    }
    function runQueueOutputAction(callback: var): void {
        iosQueueOutputPolicy.runBeforeAction(callback);
    }
    function showMissingOutputFolder(folder: string): void {
        const path = filesystem.url_to_path(folder) || folder;
        messageBox(Modal.Warning, qsTr("The export folder does not exist:\n%1\nChoose an existing folder before processing.").arg(path), [
            { text: qsTr("Ok"), accent: true }
        ], undefined, Text.PlainText);
    }
    function singleVideoOutputFolderGatePasses(): bool {
        const folder = outputFile.folderUrl.toString();
        if (isSandboxed || !folder || filesystem.is_dir(outputFile.folderUrl)) return true;
        showMissingOutputFolder(folder);
        return false;
    }
    function queueVideoOutputFolderGatePasses(includeFinished: bool): bool {
        const folder = render_queue.missing_video_output_folder(includeFinished);
        if (!folder) return true;
        showMissingOutputFolder(folder);
        return false;
    }
    function runSimpleBatchSync(): void {
        if (window.motionData) window.motionData.syncQueueOpticalSettingsForProcessing();
        if (!lensDataGatePasses("sync", function() { window.runSimpleBatchSync(); })) return;
        // queue-stuck-state-recovery: the batch-sync entry point returns without
        // a word when nothing is dispatchable. This is the single choke point for
        // all three callers (the syncDirty branch, the re-export confirmation and
        // the post-match continuation), so the explanation belongs here rather
        // than at each of them.
        if (render_queue.dispatch_blocker_reason("sync")) { window.explainDispatchBlocked("sync"); return; }
        const anamorphicCount = render_queue.get_anamorphic_applied_count();
        if (anamorphicCount > 0) {
            messageBox(Modal.Question, qsTranslate("RenderQueue", "%1 video(s) will use Anamorphic lens").arg(anamorphicCount), [
                { text: qsTr("Cancel") },
                { text: qsTr("Continue"), accent: true, clicked: function() {
                    window.runQueueOutputAction(function() {
                        if (videoArea.queue) videoArea.queue.notifyBatchSyncStarted();
                        render_queue.start_batch_autosync();
                    });
                } }
            ]);
        } else {
            window.runQueueOutputAction(function() {
                if (videoArea.queue) videoArea.queue.notifyBatchSyncStarted();
                render_queue.start_batch_autosync();
            });
        }
    }
    // Simple-mode batch export dispatch (queue mode). Shared by simpleExportStabilizedBtn and
    // by RenderQueue's match-then-sync orchestration. Batch render auto-syncs not-yet-synced jobs.
    function runSimpleBatchExport(): void {
        if (window.motionData) window.motionData.syncQueueOpticalSettingsForProcessing();
        if (!queueVideoOutputFolderGatePasses(false)) return;
        if (!lensDataGatePasses("export", function() { window.runSimpleBatchExport(); })) return;
        if (render_queue.has_crm_proxy_jobs()) {
            window.showCanonCrmProjectOnlyMessage();
            return;
        }
        window.runQueueOutputAction(function() {
            render_queue.export_project = 4;
            render_queue.prepare_finished_jobs_for_video_export();
            render_queue.start();
        });
    }
    // simple-mode-reexport: when all of a Simple-mode batch button's work is
    // already done, ask before re-running it instead of a silent no-op / bare
    // notice. kind === "video" re-renders finished video exports with the baked
    // offsets (no re-match, no re-sync); kind === "plugins" re-runs sync (no
    // re-match). Declining changes nothing.
    function confirmReExport(kind: string): void {
        messageBox(Modal.Question, qsTr("Already exported. Re-export?"), [
            { text: qsTr("Yes"), clicked: function() {
                if (kind === "video") {
                    if (window.motionData) window.motionData.syncQueueOpticalSettingsForProcessing();
                    if (!window.queueVideoOutputFolderGatePasses(true)) return;
                    function proceed() {
                        if (render_queue.has_crm_proxy_jobs()) {
                            window.showCanonCrmProjectOnlyMessage();
                            return;
                        }
                        window.runQueueOutputAction(function() {
                            render_queue.export_project = 4;
                            render_queue.prepare_video_exports_for_rerender();
                            render_queue.start();
                        });
                    }
                    if (!window.lensDataGatePasses("reexport", proceed)) return;
                    proceed();
                } else if (kind === "plugins") {
                    window.runSimpleBatchSync();
                }
            } },
            { text: qsTr("No"), accent: true },
        ]);
    }
    // queue-stuck-state-recovery: say why a dispatch has nothing to do.
    //
    // Call this only where the flow would otherwise return with no visible
    // result. An enabled button that does nothing and says nothing reads as
    // broken — that is exactly the report this whole mechanism came from.
    //
    // Rust picks the single most actionable cause; several can hold at once.
    function explainDispatchBlocked(intent: string): void {
        const reason = render_queue.dispatch_blocker_reason(intent);
        if (!reason) return;
        let text;
        switch (reason) {
            case "plugin_only":
                text = qsTr("These videos cannot be exported directly. Use \"%1\" instead.")
                         .arg(qsTr("Stabilize (or use with plugins)"));
                break;
            case "image_stabilization":
                text = qsTr("In-camera stabilization was on when these videos were recorded, so they cannot be stabilized. Turn off stabilization in the camera and on the lens, then record again.");
                break;
            case "no_gyro":
                text = qsTr("None of the videos in the queue have gyro data.");
                break;
            case "calibration":
                text = qsTr("The queue only contains calibration videos, which are not processed on their own.");
                break;
            case "user_stopped":
                text = qsTr("The videos in the queue were stopped. Use the restart button on a row to run it again.");
                break;
            default:
                text = qsTr("There are no videos in the queue that can be processed.");
                break;
        }
        window.messageBox(Modal.Info, text, [ { text: qsTr("Ok"), accent: true } ]);
    }
    // queue-edit-writeback: persist the currently edited queue job (thumbnail +
    // full project state, trim included) back into the queue. Same add() path as
    // the full-mode Save button; add() clears editing_job_id internally, so it is
    // re-bound afterwards to keep the editing session alive (gyro_promote
    // precedent in VideoArea.qml). grabToImage is asynchronous and can fail to
    // deliver (no rendered frame yet) — the timeout below makes sure a dispatch
    // chain waiting on onDone can never hang on it.
    Timer {
        id: editWritebackTimeout;
        interval: 800;
        property var callback: null;
        onTriggered: { const cb = callback; callback = null; if (cb) cb(); }
    }
    function saveEditingJobToQueue(onDone: var): void {
        const job_id = render_queue.editing_job_id;
        if (job_id <= 0 || !videoArea.vid.loaded) { if (onDone) onDone(false); return; }
        let settled = false;
        function settle(saved) {
            if (settled) return;
            settled = true;
            editWritebackTimeout.stop();
            editWritebackTimeout.callback = null;
            if (onDone) onDone(saved);
        }
        editWritebackTimeout.callback = function() {
            console.warn("edit writeback: thumbnail grab timed out, continuing without writeback");
            settle(false);
        };
        editWritebackTimeout.restart();
        videoArea.vid.grabToImage(function(result) {
            if (settled) return; // the timeout already gave up on this save
            render_queue.add(window.getAdditionalProjectDataJson(), controller.image_to_b64(result.image));
            render_queue.editing_job_id = job_id;
            videoArea.captureEditingBaseline();
            settle(true);
        }, Qt.size(50 * dpiScale * videoArea.vid.parent.ratio, 50 * dpiScale));
    }
    // queue-edit-writeback: dispatch-time gate. Synchronous (and zero-cost) when
    // nothing is being edited, a queue-item load is still in flight, or nothing
    // changed since the item settled in the preview; asynchronous via the
    // writeback above when the preview state diverged from the job's stored
    // state. A missing baseline counts as dirty — losing an edit is worse than
    // an extra save.
    function saveEditingJobIfDirty(onDone: var): void {
        if (useMobileWorkspace) { flushMobileSettings(); onDone(); return; }
        if (render_queue.editing_job_id <= 0
            || videoArea.queueEditLoading
            || controller.video_loading_in_progress
            || !controller.queue_edit_writeback_enabled()) { onDone(); return; }
        const current = videoArea.currentEditingSnapshot();
        const baseline = videoArea.editingBaselineSnapshot;
        if (current && baseline && current === baseline) { onDone(); return; }
        saveEditingJobToQueue(function(_saved) { onDone(); });
    }
    // preview-queue-navigation: open the given queue item in the preview,
    // saving the current one first ONLY when it was actually edited. Shared by
    // Ctrl+Shift+A/D and the hover nav arrows. The save must be dirty-gated:
    // an unconditional save resets the untouched job to Queued, clears its
    // sync badge and regenerates its project snapshot — pure navigation
    // through a freshly-synced queue would strip the whole batch green by
    // green (live repro 2026-08-13). Deliberately NOT behind the
    // GYROFLOW_QUEUE_EDIT_WRITEBACK gate: this is an explicit user action.
    function saveAndLoadQueueItem(new_id: int): void {
        if (render_queue.editing_job_id <= 0) return;
        function proceed() {
            if (new_id > 0) {
                const data = render_queue.get_gyroflow_data(new_id);
                videoArea.loadGyroflowData(JSON.parse(data), new_id);
            }
        }
        const current = videoArea.currentEditingSnapshot();
        const baseline = videoArea.editingBaselineSnapshot;
        if (current && baseline && current === baseline) {
            console.log("queue nav: job " + render_queue.editing_job_id + " unchanged, skipping save");
            proceed();
            return;
        }
        console.log("queue nav: job " + render_queue.editing_job_id + " edited, saving back");
        window.renderBtn.isAddToQueue = true;
        saveEditingJobToQueue(function(_saved) { proceed(); });
    }
    // [simple-mode] Shared plugin-stabilize flow (match + sync, writes .gyroflow
    // projects). Extracted verbatim from simpleAutoSyncBtn.onClicked so the bottom
    // bar button, the deep-match success dialog and the same-day deep-search
    // soft-intercept dialog all run the exact same decision tree.
    function runPluginStabilizeFlow(): void {
        const queueMode = videoArea.queue && (window.useMobileWorkspace || videoArea.queue.shown) && render_queue.queue.rowCount() > 0;
        if (!queueMode) {
            if (window.motionData && window.motionData.pureOpticalEnabled) {
                window.motionData.analyzeOpticalModes();
                return;
            }
            // Single video, no queue to write back to. No usable gyro data:
            // prompt to load gyro instead of a silent no-op.
            if (!controller.gyro_loaded) {
                window.messageBox(Modal.Info, qsTr("Please load gyro data first."), [ { text: qsTr("Ok") } ]);
                return;
            }
            if (window.sync) window.sync.runAutosync();
            return;
        }
        // queue-edit-writeback: persist the in-preview edit of the played job
        // back into the queue before anything below reads it; the original
        // decision tree continues inside the callback (synchronous when clean).
        window.saveEditingJobIfDirty(function() {
            if (window.motionData) window.motionData.syncQueueOpticalSettingsForProcessing();
            // queue-stuck-state-recovery: lift terminal states this dispatch could get
            // past, BEFORE anything below reads the queue. Keeping it first is what
            // lets every gate downstream see an ordinary queue instead of needing a
            // special case for "skipped but should still count".
            render_queue.revive_stuck_jobs("sync");
            const hasGyroFiles = videoArea.queue ? videoArea.queue.hasGyroFiles : false;
            // No usable gyro/motion data at all: prompt to load gyro instead of a
            // silent no-op. Gyro files present but still parsing fall through to the
            // normal flow below (no parse-complete gate).
            if (!hasGyroFiles && !render_queue.batch_motion_ready()) {
                window.messageBox(Modal.Info, qsTr("Please load gyro data first."), [ { text: qsTr("Ok") } ]);
                return;
            }
            // Queue jobs with embedded gyro (no separate files): direct batch sync.
            if (!hasGyroFiles) {
                if (!render_queue.batch_motion_ready()) { window.explainDispatchBlocked("sync"); return; }
                window.runSimpleBatchSync();
                return;
            }
            // Queue mode with separate gyro files (D3 decision tree).
            const queue = videoArea.queue;
            if (queue.matchDirty) {
                // Gyro set changed / never matched: match first, then sync.
                queue.beginMatchThenSync("sync");
            } else if (window.syncDirty) {
                // AI toggle changed / never synced: re-sync without re-match.
                window.runSimpleBatchSync();
            } else {
                // Everything current: offer a re-export (re-sync) instead of a
                // passive notice.
                window.confirmReExport("plugins");
            }
        });
    }
    // [simple-mode] Shared stabilized-video export flow (no-gyro prompt + batch
    // branch). Extracted verbatim from simpleExportStabilizedBtn.onClicked so the
    // bottom bar button and the deep-match success dialog run the exact same
    // decision tree. Returns true when the click was consumed (prompt shown or
    // batch dispatched); false means the caller should continue with its
    // single-video path.
    function runStabilizedBatchExport(): bool {
        const queueMode = videoArea.queue && (window.useMobileWorkspace || videoArea.queue.shown) && render_queue.queue.rowCount() > 0;
        if (!queueMode) {
            // No usable gyro data on the single video: prompt to load gyro
            // instead of a silent no-op.
            if (!(window.motionData && window.motionData.pureOpticalEnabled) && !controller.gyro_loaded) {
                window.messageBox(Modal.Info, qsTr("Please load gyro data first."), [ { text: qsTr("Ok") } ]);
                return true;
            }
            return false;
        }
        // queue-edit-writeback: persist the in-preview edit of the played job
        // back into the queue before anything below reads it; the original
        // decision tree continues inside the callback (synchronous when clean).
        window.saveEditingJobIfDirty(function() {
            if (window.motionData) window.motionData.syncQueueOpticalSettingsForProcessing();
            // queue-stuck-state-recovery, "export" intent: unlike the stabilize flow
            // this deliberately leaves plugin-only skips in place (an encode can never
            // consume those sources), so the blocker below explains them instead.
            render_queue.revive_stuck_jobs("export");
            if (!window.queueVideoOutputFolderGatePasses(false)) return;
            const hasGyroFiles = videoArea.queue ? videoArea.queue.hasGyroFiles : false;
            // No usable gyro/motion data at all: prompt to load gyro instead of a
            // silent no-op. Gyro files present but still parsing fall through to the
            // normal batch path below.
            if (!hasGyroFiles && !render_queue.batch_motion_ready()) {
                window.messageBox(Modal.Info, qsTr("Please load gyro data first."), [ { text: qsTr("Ok") } ]);
                return;
            }
            // Batch path — render queue panel is open with pending jobs.
            // Match-first (D4): with separate gyro files that have changed / never
            // matched, run Auto match first; export dispatches on match success
            // (zero-match reuses matchWarning and does not start rendering).
            if (hasGyroFiles && videoArea.queue.matchDirty) {
                videoArea.queue.beginMatchThenSync("export");
                return;
            }
            if (!render_queue.batch_motion_ready()) {
                // No renderable job: if every renderable job is already a
                // finished video export, offer a re-export. Otherwise say why
                // nothing can run — this branch used to return in silence, which
                // reads as a dead button.
                if (render_queue.has_finished_video_exports())
                    window.confirmReExport("video");
                else
                    window.explainDispatchBlocked("export");
                return;
            }
            // Batch render auto-syncs not-yet-synced jobs (D4), so no explicit sync first.
            window.runSimpleBatchExport();
        });
        return true;
    }

    function showNotification(type: int, text: string, textFormat: var): void {
        if (typeof textFormat === "undefined" || !textFormat) textFormat = text.includes("<b>")? Text.StyledText : Text.AutoText; // default
        const im = Qt.createComponent("components/InfoMessage.qml").createObject(window.videoArea.infoMessages, {
            text: text,
            type: type - 1,
            opacity: 0
        });
        im.t.textFormat = textFormat;
        im.opacity = 1;
        Qt.createQmlObject("import QtQuick; Timer { interval: 5000; running: true; }", im, "t1").onTriggered.connect(() => {
            im.opacity = 0;
            im.height = -5 * dpiScale;
            im.destroy(700);
        });
    }

    // macOS file-permission (TCC) denial recovery. A non-sandboxed build cannot
    // re-trigger the system prompt or bypass a deny, so deep-link the user to the
    // Settings pane where Gyroflow is listed. A sandboxed build routes to the
    // in-app re-grant (powerbox + bookmark) instead.
    function showAccessDeniedDialog(url: url, isWrite: bool): void {
        if (isSandboxed) {
            if (isWrite) outputFile.selectFolder(outputFile.folderUrl, function(_) {});
            else         window.openMainFileDialog();
            return;
        }
        // External/network volumes need Full Disk Access; everything else Files and Folders.
        const kind = filesystem.protected_folder_kind(url);
        const pane = (kind === "removable" || kind === "network") ? "Privacy_AllFiles" : "Privacy_FilesAndFolders";
        messageBox(Modal.Error,
            qsTr("Please enable folder access permission."),
            [
                { text: qsTr("Open Settings"), accent: true, clicked: () => { Qt.openUrlExternally("x-apple.systempreferences:com.apple.preference.security?" + pane); return false; } },
                { text: qsTr("Close") },
            ]);
    }
    function messageBox(type: int, text: string, buttons: list<var>, parent: QtObject, textFormat: var, identifier: var): Modal {
        if (typeof textFormat === "undefined" || !textFormat) textFormat = text.includes("<b>")? Text.StyledText : Text.AutoText; // default
        if (typeof identifier === "undefined") identifier = "";

        let el = null;

        if (identifier && +settings.value("dontShowAgain-" + identifier, 0)) {
            const clickedButton = +settings.value("dontShowAgain-" + identifier, 0) - 1;
            if (identifier == "open-rdc-folder") {
                Qt.callLater(function() {
                    buttons[0].clicked();
                });
            }
            if (buttons.length == 1) {
                showNotification(type, text, textFormat);
                return null;
            } else {
                console.log("previously clicked", clickedButton);
                if (buttons.length == 1 || clickedButton != buttons.length - 1 || identifier == "delete-after-join") { // Don't auto-click the last button (it's always Cancel/Close)
                    Qt.callLater(function() {
                        if (el)
                            el.clicked(clickedButton, true);
                    });
                }
            }
        }
        if (type == Modal.Error)   play_sound("error");
        if (type == Modal.Success) play_sound("success");

        el = Qt.createComponent("components/Modal.qml").createObject(parent || window, { textFormat: textFormat, iconType: type, modalIdentifier: identifier || "" });
        el.text = text;
        el.onClicked.connect((index, dontShowAgain) => {
            if (identifier && dontShowAgain) {
                settings.setValue("dontShowAgain-" + identifier, index + 1);
            }

            let returnVal = undefined;
            if (buttons[index].clicked)
                returnVal = buttons[index].clicked();
            if (returnVal !== false) {
                el.close();
                window.isDialogOpened = false;
            }
        });
        let buttonTexts = [];
        for (const i in buttons) {
            buttonTexts.push(buttons[i].text);
            if (buttons[i].accent) {
                el.accentButton = i;
            }
        }
        el.buttons = buttonTexts;

        el.opened = true;
        window.isDialogOpened = true;
        return el;
    }
    function play_sound(type: string): void {
        if (settings.value("playSounds", "true") == "true")
            controller.play_sound(type);
    }
    function setAppUpdateDialogText(text: string): void {
        if (appUpdateDialog && appUpdateDialog.t) {
            appUpdateDialog.t.text = text;
        }
    }
    function closeAppUpdateDialog(): void {
        if (appUpdateDialog) {
            appUpdateDialog.close();
        }
        appUpdateDialog = null;
        appUpdateProgressBar = null;
    }
    function ensureAppUpdateProgressBar(): var {
        if (!appUpdateDialog || !appUpdateDialog.mainColumn) {
            return null;
        }
        if (!appUpdateProgressBar || appUpdateProgressBar.parent !== appUpdateDialog.mainColumn) {
            appUpdateProgressBar = appUpdateProgressBarComponent.createObject(appUpdateDialog.mainColumn);
        }
        return appUpdateProgressBar;
    }
    function updateAppUpdateProgressBar(downloaded: real, total: real): void {
        const bar = ensureAppUpdateProgressBar();
        if (!bar) {
            return;
        }
        if (total > 0) {
            bar.indeterminate = false;
            bar.value = Math.max(0, Math.min(1, downloaded / total));
        } else {
            bar.indeterminate = true;
            bar.value = 0;
        }
        bar.visible = true;
    }
    function showAppUpdateDownloadingDialog(heading: string, changelog: string): void {
        appUpdateDialog = messageBox(Modal.Info, heading + changelog + "\n\n" + qsTr("Downloading update..."), [
            { text: qsTr("Close"), clicked: () => { appUpdateDialog = null; appUpdateProgressBar = null; } }
        ], undefined, Text.MarkdownText);
        appUpdateDialog.t.horizontalAlignment = Text.AlignLeft;
        updateAppUpdateProgressBar(0, 0);
    }
    function normalizedUpdateVersion(version: string): string {
        return (version || "").trim().replace(/^v/, "");
    }
    function addAppUpdateOption(dialog: Modal, updateInfo: var): void {
        const versionId = updateInfo.version;
        const versionText = Qt.platform.os === "android" ? versionId.replace(/-ni\.[0-9]+$/, "") : versionId;
        const isManual = updateInfo.channel === "manual";
        const channelTitle = isManual ? qsTr("Manual test version") : qsTr("Stable update");
        const changelogText = updateInfo.changelog || "";
        const option = appUpdateOptionComponent.createObject(dialog.mainColumn, {
            channelTitle: channelTitle,
            versionText: versionText,
            changelogText: changelogText.replace(/\r\n|\n\r|\n|\r/g, "\n"),
            changelogTruncated: updateInfo.changelog_truncated === true,
            stable: !isManual
        });
        option.installClicked.connect(() => {
            const headingText = isManual
                ? qsTr("Test version available: %1.")
                : qsTr("Stable update available: %1.");
            const heading = "<p align=\"center\">" + headingText.arg("<b>" + versionText + "</b>") + "</p>\n\n";
            dialog.close();
            window.isDialogOpened = false;
            Qt.callLater(() => {
                showAppUpdateDownloadingDialog(heading, changelogText);
                if (isManual) {
                    controller.start_app_update_version(versionId);
                } else {
                    controller.start_app_update();
                }
            });
        });
    }
    function showAppUpdateOptions(visibleUpdates: var): void {
        const dialog = messageBox(Modal.Info, qsTr("Available updates"), [
            { text: qsTr("Close") }
        ]);
        for (const updateInfo of visibleUpdates) {
            addAppUpdateOption(dialog, updateInfo);
        }
    }
    function showAvailableAppVersions(): void {
        if (Qt.platform.os === "ios") return;
        let updates = [];
        let error = "";
        try {
            const payload = JSON.parse(controller.fetch_available_versions() || "{}");
            updates = Array.isArray(payload.updates) ? payload.updates : [];
            error = payload.error || "";
        } catch (e) {
            error = "" + e;
        }
        if (error) {
            messageBox(Modal.Error, qsTr("Update failed: %1").arg(error), [
                { text: qsTr("Close") }
            ]);
            return;
        }
        let stableUpdate = null;
        let manualUpdate = null;
        for (const updateInfo of updates) {
            const versionText = (updateInfo.version || "").trim();
            if (!versionText) {
                continue;
            }
            const candidate = {
                channel: updateInfo.channel,
                version: versionText,
                changelog: updateInfo.changelog || "",
                changelog_truncated: updateInfo.changelog_truncated === true
            };
            if (candidate.channel === "auto" && stableUpdate === null) {
                stableUpdate = candidate;
            } else if (candidate.channel === "manual" && manualUpdate === null) {
                manualUpdate = candidate;
            }
        }
        if (stableUpdate !== null && manualUpdate !== null &&
            normalizedUpdateVersion(stableUpdate.version) === normalizedUpdateVersion(manualUpdate.version)) {
            manualUpdate = null;
        }
        const visibleUpdates = [];
        if (stableUpdate !== null) {
            visibleUpdates.push(stableUpdate);
        }
        if (manualUpdate !== null) {
            visibleUpdates.push(manualUpdate);
        }
        if (visibleUpdates.length === 0) {
            messageBox(Modal.Info, qsTr("You are already on the latest version."), [
                { text: qsTr("Close") }
            ]);
            return;
        }

        showAppUpdateOptions(visibleUpdates);
    }

    Connections {
        id: appUpdateConnections;
        target: controller;
        function onError(text: string, arg: string, callback: string): void {
            text = getReadableError(qsTr(text).arg(arg));
            if (text)
                messageBox(Modal.Error, text, [ { text: qsTr("Ok"), clicked: window[callback] } ]);
        }
        function onMessage(text: string, arg: string, callback: string, id: string): void {
            messageBox(Modal.Info, qsTr(text).arg(arg), [ { text: qsTr("Ok"), clicked: window[callback] } ], null, undefined, id);
            // [project-save-button] "gyroflow-exported" is the only emitter of a
            // successful project export in the whole codebase, and every save entry
            // point (Ctrl+S, the save button, and the three Export split-button menu
            // items) funnels through it, so one hook covers them all. The render
            // queue writes job .gyroflow files through the job's own stab copy and
            // never emits this id - by design it must not clear the main preview flag.
            if (id === "gyroflow-exported") window.deferClearProjectDirty();
        }
        function onRequest_recompute(): void {
            Qt.callLater(controller.recompute_threaded);
            // [project-save-button] Broadest available "a parameter changed" signal.
            // Deliberately noisy: loads and syncs trigger it too, which is why every
            // load-settled path below clears the flag again.
            window.projectDirty = true;
        }
        // [project-save-button] A video load fires several recomputes on its way
        // (telemetry, gyro, lens, default preset), so a freshly loaded video would
        // otherwise start out dirty without the user touching anything.
        function onTelemetry_loaded(is_main_video: bool, filename: string, camera: string, additional_data: var): void {
            if (is_main_video) window.deferClearProjectDirty();
        }
        // Covers the paths that settle after telemetry_loaded: an associated project
        // file, queue "Play", the save-and-open-next shortcut, and do_load's UI reset
        // broadcast. Every emitter of this signal is a load event - controller's
        // import_gyroflow_data is reachable from QML only via
        // VideoArea.loadGyroflowData, which is never used to apply a preset
        // mid-session - so clearing here cannot swallow a user edit.
        function onGyroflow_file_loaded(obj: var): void {
            window.deferClearProjectDirty();
        }
        function onUpdates_available(version: string, changelog: string, download_url: string, changelog_truncated: bool): void {
            const info = { channel: "auto", version: version, changelog: changelog, changelog_truncated: changelog_truncated === true };
            // [update-deferral] Hold the automatic prompt during first-launch onboarding so it
            // doesn't appear over the language picker / tutorial; endOnboarding() flushes it.
            if (window.onboardingActive) {
                window.pendingAutoUpdate = info;
            } else {
                window.showAppUpdateOptions([info]);
            }
        }
        function onApp_update_progress(downloaded: real, total: real, message: string): void {
            const percent = total > 0 ? Math.round((downloaded / total) * 100) : 0;
            const line = total > 0
                ? qsTr("Downloading update... %1%").arg(percent)
                : qsTr("Downloading update...");
            window.setAppUpdateDialogText(line);
            window.updateAppUpdateProgressBar(downloaded, total);
        }
        function onApp_update_ready(path: string, platform: string, message: string): void {
            appUpdateReadyMessage = message || "";
            window.closeAppUpdateDialog();
            const isAndroid = platform === "android";
            const isLinux = platform === "linux";
            const quitWarning = isLinux
                ? qsTr("The AppImage is ready. Open its folder, exit Gyroflow, replace your previous AppImage, then start the new file. Gyroflow will stay open until you close it.")
                : isAndroid
                ? qsTr("The system installer will close Gyroflow while it updates. Make sure your project is saved before continuing.")
                : qsTr("Installing the update will quit Gyroflow. Make sure your project is saved before continuing.");
            const extra = platform === "macos"
                ? "\n\n" + qsTr("After the DMG opens, drag Gyroflow(NiYien).app to the Applications folder.")
                : "";
            const installLabel = isLinux             ? qsTr("Open containing folder")
                               : platform === "macos" ? qsTr("Open DMG and quit")
                               : isAndroid           ? qsTr("Install")
                                                     : qsTr("Install and quit");
            appUpdateDialog = messageBox(Modal.Info, qsTr("Update is ready.") + "\n\n" + quitWarning + extra, [
                { text: installLabel, accent: true, clicked: () => controller.open_downloaded_update() },
                { text: qsTr("Close") }
            ], undefined, Text.MarkdownText);
        }
        function onApp_update_error(message: string): void {
            window.closeAppUpdateDialog();
            // Mirrors INSTALL_PERMISSION_REQUIRED_ERROR in src/distribution.rs:
            // Android resumes installation after permission is granted. Keep the
            // ready dialog available if the user returns without granting it.
            if (message === "install-permission-required") {
                appUpdateConnections.onApp_update_ready("", "android", appUpdateReadyMessage);
                return;
            }
            appUpdateDialog = messageBox(Modal.Error, qsTr("Update failed: %1").arg(message), [
                { text: qsTr("Close") }
            ]);
        }
        function onApp_update_handoff_started(): void {
            if (Qt.platform.os === "android" || Qt.platform.os === "linux") {
                // Android's installer owns its lifecycle, while Linux only opens
                // the AppImage folder. Neither handoff should close this session.
                return;
            }
            main_window.closeConfirmed = true;
            Qt.quit();
        }
        function onRequest_location(url: string, type: string): void {
            // request_location is only emitted on a write PermissionDenied. A
            // non-sandboxed build can't re-grant by re-selecting (TCC is enforced
            // at the syscall regardless of the picker), so guide to System Settings.
            if (!isSandboxed) {
                window.showAccessDeniedDialog(url, true);
                return;
            }
            gfFileDialog.projectType = type;
            gfFileDialog.currentFolder = filesystem.get_folder(url);
            gfFileDialog.open();
        }
    }
    FileDialog {
        id: profileFileDialog;
        fileMode: FileDialog.SaveFile;
        title: qsTr("Select file destination");
        nameFilters: ["*.json"];
        type: "output-profile";
    }
    FileDialog {
        id: gfFileDialog;
        fileMode: FileDialog.SaveFile;
        title: qsTr("Select file destination");
        nameFilters: ["*.gyroflow"];
        type: "output-project";
        property string projectType: "Simple";
        onAccepted: saveProjectToUrl(selectedFile, projectType);
    }
    FileDialog {
        id: presetFileDialog;
        fileMode: FileDialog.SaveFile;
        title: qsTr("Select file destination");
        nameFilters: ["*.gyroflow"];
        type: "output-preset";
        property var presetData: ({});
        onAccepted: {
            presetData.name = filesystem.get_filename(selectedFile).replace(".gyroflow", "");
            const saved_to = controller.export_preset(selectedFile, presetData, "file", "");
            showNotification(Modal.Info, qsTr("Preset saved to %1").arg("<b>" + saved_to + "</b>"))
        }
    }

    // Feedback (Phase 4) — instance + crash startup hook.
    property alias feedbackDialog: feedbackDialog;
    FeedbackDialog { id: feedbackDialog; }

    // [tutorial] First-launch spotlight onboarding (desktop simple mode only).
    property alias tutorialOverlay: tutorialOverlay;
    // Static mock for the persistent simulated queue row (display-only). Real values
    // get captured via GYROFLOW_TUTORIAL_CAPTURE and pasted here later; shape matches
    // TutorialQueueRow. The row is shown by TutorialOverlay whenever the render queue
    // panel is open during the tour, representing the (simulated) loaded video.
    // Three real test clips (Nikon Z 30 + external SenseFlow .bin gyro), values
    // from the user's actual render-queue screenshot / gyroflow.log. Row 0
    // (DSC_0379) is the deep-matched anchor; rows 1-2 are auto-matched siblings.
    readonly property var tutorialQueueMock: [
        { thumbnail:        "qrc:/resources/tutorial/queue_row_thumb.png",
          filename:         "DSC_0379.MOV",
          duration_ms:      7007,
          smoothness:       0.15,
          horizon_lock:     false,
          auto_rotate:      false,
          zoom_mode:        "dynamic",
          framerate:        59.94,
          focal_mm:         30,
          gyro_filename:    "2025-08-20_09-18-05_mix.bin",
          gyro_time:        "09:18:05",
          gyro_duration_ms: 2573300,
          gyro_color_index: 0,
          deep:             true },
        { thumbnail:        "qrc:/resources/tutorial/queue_row_thumb_0380.png",
          filename:         "DSC_0380.MOV",
          duration_ms:      5806,
          smoothness:       0.15,
          horizon_lock:     false,
          auto_rotate:      false,
          zoom_mode:        "dynamic",
          framerate:        59.94,
          focal_mm:         32,
          gyro_filename:    "2025-08-20_09-18-05_mix.bin",
          gyro_time:        "",
          gyro_color_index: 0,
          deep:             false },
        { thumbnail:        "qrc:/resources/tutorial/queue_row_thumb_0385.png",
          filename:         "DSC_0385.MOV",
          duration_ms:      5706,
          smoothness:       0.15,
          horizon_lock:     false,
          auto_rotate:      false,
          zoom_mode:        "dynamic",
          framerate:        59.94,
          focal_mm:         43,
          gyro_filename:    "2025-08-20_09-18-05_mix.bin",
          gyro_time:        "",
          gyro_color_index: 0,
          deep:             false }
    ];
    TutorialOverlay {
        id: tutorialOverlay;
        scrollPanel: rightPanel;
        queueRowMock: window.tutorialQueueMock;
        onClosed: (completed) => { settings.setValue("niyien_tutorial_seen_v1", "1"); window.endOnboarding(); }
    }
    // [first-run-language-init] Layer 3 safety net: the tutorial's title/body/note are plain
    // strings snapshotted by buildTutorialSteps() (qsTr evaluated eagerly), so retranslate()
    // alone never refreshes them. If the language changes while the tutorial is open, rebuild
    // the step strings. Only `steps` is reassigned — `index` is preserved and
    // prepareStep()/anchor/scroll logic is NOT re-run (currentStep just re-evaluates).
    Connections {
        target: ui_tools;
        function onLanguage_changed() {
            if (tutorialOverlay.active) tutorialOverlay.steps = window.buildTutorialSteps();
        }
    }
    function showTutorial() {
        tutorialOverlay.steps = window.buildTutorialSteps();
        tutorialOverlay.start();
    }
    // [tutorial] Auto-show the onboarding once, on first desktop simple-mode launch.
    // Double callLater so the panel layout is settled before we measure anchors.
    // Extracted so it can be chained after the first-run language picker (no return
    // annotation: reached via Qt.callLater, where Qt 6.7.3 V4 miscompiles `: void`).
    function maybeAutoShowTutorial() {
        if (!isMobileLayout && isSimpleMode && settings.value("niyien_tutorial_seen_v1", "0") === "0") {
            Qt.callLater(() => Qt.callLater(window.showTutorial));
        }
    }
    // [first-run-language-init] Present the first-run language picker, then run `onDone`.
    // The picker is intentionally language-neutral: it shows before any translator is
    // installed, so it relies on native-name labels and literal (non-qsTr) chrome rather
    // than translatable strings.
    function showFirstRunLanguageDialog(onDone) {
        var dlg = languageDialogComponent.createObject(window, { onConfirmed: onDone });
        if (dlg) { dlg.opened = true; window.isDialogOpened = true; }
        else if (typeof onDone === "function") onDone(); // fail-safe: never strand startup
    }
    // [update-deferral] Onboarding (language picker + tutorial) has ended — release a deferred
    // automatic update prompt, if one arrived while it was showing. No return annotation:
    // reached via signal/callLater where Qt 6.7.3 V4 miscompiles `: void`.
    function endOnboarding() {
        window.onboardingActive = false;
        window.flushPendingAutoUpdate();
    }
    function flushPendingAutoUpdate() {
        if (window.pendingAutoUpdate) {
            const info = window.pendingAutoUpdate;
            window.pendingAutoUpdate = null;
            Qt.callLater(() => window.showAppUpdateOptions([info]));
        }
    }
    Component {
        id: languageDialogComponent;
        Modal {
            id: langDialog;
            iconType: Modal.Question;
            // Bilingual title + literal "OK": shown before a translator exists, so these are
            // deliberately NOT qsTr (no new translatable strings — i18n pipeline untouched).
            text: "选择语言 / Choose language";
            buttons: ["OK"];
            accentButton: 0;
            property var onConfirmed: null;
            // Mirrors Advanced.qml::langList.langs (source of truth there). Labels carry
            // native names so the list is self-evident regardless of the current UI language.
            property var langs: [
                ["English",                      "en"],
                ["Chinese - Simplified (简体中文)",  "zh_CN"],
                ["Chinese - Traditional (繁體中文)", "zh_TW"],
                ["Czech (Čeština)",              "cs"],
                ["Danish (dansk)",               "da"],
                ["Finnish (suomi)",              "fi"],
                ["French (français)",            "fr"],
                ["Galician (Galego)",            "gl"],
                ["German (Deutsch)",             "de"],
                ["Greek (Ελληνικά)",             "el"],
                ["Indonesian (Bahasa Indonesia)","id"],
                ["Italian (italiano)",           "it"],
                ["Japanese (日本語)",             "ja"],
                ["Korean (한국어)",              "ko"],
                ["Norwegian (norsk)",            "no"],
                ["Polish (polski)",              "pl"],
                ["Portuguese - Brazilian (português brasileiro)", "pt_BR"],
                ["Portuguese (português)",       "pt"],
                ["Russian (русский)",            "ru"],
                ["Slovak (slovenský)",           "sk"],
                ["Spanish (español)",            "es"],
                ["Turkish (Türkçe)",             "tr"],
                ["Ukrainian (Українська мова)",  "uk"]
            ];
            ComboBox {
                id: langDialogCombo;
                width: 260 * dpiScale;
                anchors.horizontalCenter: parent.horizontalCenter;
                model: langDialog.langs.map(x => x[0]);
                Component.onCompleted: {
                    // Pre-select the auto-detected language so most users just confirm.
                    const def = ui_tools.get_default_language();
                    for (let i = 0; i < langDialog.langs.length; ++i) {
                        if (langDialog.langs[i][1] === def) { currentIndex = i; break; }
                    }
                }
            }
            onClicked: (idx, dontShowAgain) => {
                const code = langDialog.langs[langDialogCombo.currentIndex][1];
                settings.setValue("lang", code);
                window.LayoutMirroring.enabled = code == "ar" || code == "fa" || code == "he";
                window.LayoutMirroring.childrenInherit = true;
                ui_tools.set_language(code);
                const cb = langDialog.onConfirmed;
                langDialog.close();
                window.isDialogOpened = false;
                if (typeof cb === "function") cb();
            }
        }
    }
    function buildTutorialSteps() {
        // Eight-step tour. Step fields:
        //   { target, section, openQueue, title, body, note, image, imageAnchor }.
        //   target      - control to spotlight, or null for a centered card.
        //   section     - MenuItem to expand (opened=true) so the target is visible;
        //                 the simple-mode sections persist their collapse state, so even
        //                 the top sections must be expanded explicitly before anchoring.
        //   openQueue   - show the render queue panel for queue-centric steps.
        //   title/body  - already-translated strings.
        //   note        - optional smaller, greyer caption rendered below the body
        //                 (only present on steps 4 and 7); empty/absent => no caption.
        //   image       - legacy canvas-anchored screenshot path; now unused (the
        //                 simulated queue row + replica menu replaced static screenshots),
        //                 kept as "" for shape compatibility.
        //   imageAnchor - "queue" | "preview"; where the canvas visual is anchored.
        //   menuHighlight - which menu item the persistent simulated queue row should
        //                   highlight on this step ("deep" | "edit"). The row itself is
        //                   shown by TutorialOverlay whenever the render queue is open
        //                   (its data is window.tutorialQueueMock), so it persists across
        //                   every queue-visible step rather than appearing per-step.
        // Final order (2026-06-20): load / mounting+lens / stabilization / deep search /
        // export / preview / preview-and-adjust / render queue. Menu steps are 4 (deep) and
        // 6 (edit). Simulated row is `matched` from step 5 (export) and `synced` from step 6
        // (preview). The queue is open from step 2 through 6; steps 7-8 close it
        // (preview-and-adjust shows stabPreviewBtn; render queue keeps the panel closed and
        // highlights renderBtnRow in the bottom bar — no close→reopen flicker).
        return [
            // 1. Load footage — queue not open yet, no row.
            { target: videoArea.previewArea,   section: null,                    image: "", imageAnchor: "",
              title: qsTr("Load your footage"),
              body:  qsTr("Drag your videos and gyro data right here.") },
            // 2. Mounting/lens — queue opens (after load); row appears, unmatched.
            { target: simpleSensorLensSection, section: simpleSensorLensSection, openQueue: true, image: "", imageAnchor: "", rowMatched: false, rowSynced: false,
              title: qsTr("Check mounting and lens data"),
              body:  qsTr("Set the mounting orientation; for manual-focus or anamorphic lenses, also set the lens group.") },
            // 3. Stabilization — row still unmatched.
            { target: simpleStabSection,       section: simpleStabSection,        image: "", imageAnchor: "", rowMatched: false, rowSynced: false,
              title: qsTr("Stabilization settings"),
              body:  qsTr("Adjust smoothness, horizon lock and zoom mode. In the render queue you can multi-select or batch-edit clips.") },
            // 4. Deep search — row unmatched (about to match); menu highlights deep match.
            { target: null,                    section: null, openQueue: true,    image: "", imageAnchor: "queue", menuHighlight: "deep", rowMatched: false, rowSynced: false,
              title: qsTr("Deep search"),
              body:  qsTr("Pick a clip with clear motion, then right-click and choose \"Deep match with gyro\" to align the video with the gyro data."),
              note:  qsTr("Note: the video must fall within the gyro's recorded time range.") + " " + qsTr("One deep search per shooting day is enough, the other clips from that day are matched automatically.") },
            // 5. Stabilize / export — row matched (after deep search), not yet synced.
            { target: simpleExportBtnRow,      section: null,                    image: "", imageAnchor: "", rowMatched: true, rowSynced: false,
              title: qsTr("Stabilize and export"),
              body:  qsTr("After deep search you must press one of these two buttons, only then does stabilization begin. Choose \"Stabilize (or use with plugins)\" for the editor plugins, or \"Export stabilized video\" for a finished clip.") },
            // 6. Preview — row matched + synced (after export); menu highlights edit.
            { target: null,                    section: null, openQueue: true,    image: "", imageAnchor: "queue", menuHighlight: "edit", rowMatched: true, rowSynced: true,
              title: qsTr("Preview"),
              body:  qsTr("Right-click a video in the queue and choose \"Edit\" to preview the result.") },
            // 7. Preview and adjust — queue closes, real preview button.
            { target: videoArea.stabPreviewBtn, section: null, closeQueue: true,
              title: qsTr("Preview and adjust"),
              body:  qsTr("Click the stabilization-preview button to switch between Original, Stabilized and Overview. You can also fine-tune the stabilization settings per clip."),
              note:  qsTr("Press Ctrl+S / Cmd+S to save once you're happy.") },
            // 8. Render queue — final step. Queue stays CLOSED: renderBtnRow lives in the
            // bottom button bar (visible whether or not the queue panel is open), so we
            // highlight it without reopening the panel — avoids the close→reopen flicker
            // after step 7 closed it. No openQueue / no simulated row here.
            { target: renderBtnRow,            section: null,                    image: "", imageAnchor: "",
              title: qsTr("Render queue"),
              body:  qsTr("Open the queue to batch-manage videos; you can also reset processing or clear the queue.") },
        ];
    }

    Connections {
        target: controller;
        function onCrashCheckpointFound(count) {
            // Crash-mode entry: pass the exact zip list the controller saw so
            // a Cancel / Esc / outside-click can write `.dismissed` markers
            // for only those zips. The auto-prompt won't reopen for them.
            feedbackDialog.pendingCrashPaths = controller.pendingCrashPaths();
            feedbackDialog.crashMode = true;
            feedbackDialog.pendingCrashCount = count;
            feedbackDialog.open();
        }
        function onFeedbackCompleted(success, id, error) {
            // Modal popup lives in App.qml so it can reach `window`/`messageBox`
            // (ids and root functions are file-scoped; FeedbackDialog cannot see them).
            if (success) {
                messageBox(Modal.Success, qsTr("Thanks! Your feedback has been submitted."), [{ text: qsTr("Ok") }]);
            } else {
                messageBox(Modal.Error, qsTr("Submission failed: %1").arg(error), [{ text: qsTr("Ok") }]);
            }
        }
    }

    // device-language-and-lens-display: single hook covering every language
    // switch entry point (first-run picker, Advanced dropdown). The signal
    // carries the language code — do NOT re-read settings("lang") here: the
    // Advanced dropdown writes its Settings alias with a deferred store
    // flush, so a read at signal time can still return the previous value
    // (field-tested 2026-08-02: the device kept receiving the old language).
    Connections {
        target: ui_tools;
        function onLanguage_changed(lang) {
            controller.set_device_ui_language("" + lang);
        }
    }
    Component.onCompleted: {
        // simple-mode-ux-overhaul: enforce Simple mode at every launch.
        // The property default is already true (line 25), but assign explicitly so
        // any future binding that flips it during init can't slip past us.
        window.isSimpleMode = true;
        // [update-deferral] Mark onboarding active BEFORE kicking the (async) update check so a
        // fast/cached `updates_available` is held rather than shown over the picker/tutorial.
        // Mirrors the picker/tutorial conditions used at the end of this handler.
        window.onboardingActive = (!settings.contains("lang"))
            || (!isMobileLayout && isSimpleMode && settings.value("niyien_tutorial_seen_v1", "0") === "0");
        // device-timezone-dst: hand the saved timezone to the controller before any
        // device Connected event, so connect-time auto sync uses the user's choice
        // even while the (lazily loaded) device panel does not exist yet. Pre-tzId
        // installs are mapped through their stored city key.
        controller.device_timezone_id = ("" + settings.value("niyienTimezoneTzId", ""))
            || DeviceTimezones.tzIdForCityKey("" + settings.value("niyienTimezoneKey", ""));
        // device-language-and-lens-display: hand the UI language to the controller
        // before any device Connected event, so connect-time auto language sync
        // works while no device panel exists. Runtime changes flow through the
        // ui_tools.language_changed hook below.
        controller.set_device_ui_language("" + settings.value("lang", "en"));
        controller.check_updates();
        // Defer crash scan one tick so QML overlay z-stack is ready.
        Qt.callLater(controller.scanCrashCheckpoints);
        updateLensGroupPanelState();
        render_queue.simple_mode = isSimpleMode;
        // [parallel-mode] Initialize parallel_renders per current mode
        render_queue.parallel_renders = isSimpleMode ? 3 : +settings.value("parallelRenders_v2", 3);
        // [simple-overwrite] Initialize overwrite mode per current mode — Simple forces silent overwrite
        render_queue.overwrite_mode = isSimpleMode ? 1 : +settings.value("defaultOverwriteAction", 0);

        QT_TRANSLATE_NOOP("App", "An error occured: %1");
        QT_TRANSLATE_NOOP("App", "Gyroflow file exported to %1.");
        QT_TRANSLATE_NOOP("App", "--REPLACE_WITH_NATIVE_NAME_OF_YOUR_LANGUAGE_IN_YOUR_LANGUAGE--", "Translate this to the native name of your language");
        QT_TRANSLATE_NOOP("App", "Gyroflow will shut down the computer in 60 seconds because all tasks have been completed.");
        QT_TRANSLATE_NOOP("App", "Gyroflow will reboot the computer in 60 seconds because all tasks have been completed.");

        Qt.callLater(filesystem.restore_allowed_folders);

        // [first-run-language-init] On the very first launch (no persisted "lang"), present
        // the language picker BEFORE the onboarding tutorial so the tutorial is captured in
        // the chosen language (buildTutorialSteps snapshots qsTr eagerly). On later launches
        // the language is already resolved at startup (main_window), so go straight to the
        // tutorial. The picker and the tutorial never both fire blindly — the tutorial is
        // chained off the picker's confirmation on first run.
        // [update-deferral] endOnboarding() flushes a held auto-update prompt on every terminal
        // path where the tutorial will NOT take over (no tutorial after the picker / no
        // onboarding at all). When the tutorial does show, its onClosed handler ends onboarding.
        const willShowTutorial = !isMobileLayout && isSimpleMode && settings.value("niyien_tutorial_seen_v1", "0") === "0";
        if (!settings.contains("lang")) {
            window.showFirstRunLanguageDialog(() => {
                if (willShowTutorial) window.maybeAutoShowTutorial();
                else window.endOnboarding();
            });
        } else if (willShowTutorial) {
            window.maybeAutoShowTutorial();
        } else {
            window.endOnboarding();
        }
    }

    function getReadableError(text: string): string {
        if (text.startsWith("gpu_encoder_failed:")) {
            const fields = text.substring("gpu_encoder_failed:".length).split(";");
            let cause = "";
            if (fields[0] === "codec") {
                cause = qsTr("This graphics card does not support exporting in %1. Choose another output format.").arg(fields[1]);
            } else if (fields[0] === "resolution") {
                cause = qsTr("This graphics card does not support the selected export resolution (%1). Lower the resolution, for example to 1920x1080.").arg(fields[2] + "x" + fields[3]);
            } else if (fields[0] === "pixel_format") {
                cause = qsTr("This graphics card does not support the current color format. Try another output format.");
            }
            if (cause) {
                return cause + "\n" + qsTr("You can also turn off \"Use GPU encoding\" and try again. Exporting will be slower.");
            }
        }
        // Marker-based short causes (render-queue-error-messages spec): Rust sends
        // machine-readable markers; the full diagnostics are already in the log file.
        if (text.startsWith("render_failed:")) {
            return qsTr("Rendering failed: %1").arg(text.substring(14).trim());
        }
        // queue-optical-analysis notices: "optical_fallback:<items>:<reason>" / "optical_skipped:reconstruction:<reason>".
        // Match known causes explicitly so translation extraction sees them. Raw diagnostics stay in the log.
        if (text.startsWith("optical_fallback:") || text.startsWith("optical_skipped:")) {
            const rest = text.substring(text.indexOf(":") + 1);
            const split = rest.indexOf(":");
            const items = (split >= 0 ? rest.substring(0, split) : rest).split(",").filter(item => item.length > 0);
            const rawReason = split >= 0 ? rest.substring(split + 1).trim() : "";
            let reason = "";
            switch (rawReason) {
                case "Not enough of the image could be tracked":
                    reason = qsTr("Not enough of the image could be tracked");
                    break;
                case "Needs motion data from the file":
                case "No motion data to correct":
                    reason = qsTranslate("MotionData", "Needs motion data from the file");
                    break;
                case "The analysis gave no usable result":
                case "NoMeasurements":
                    reason = qsTr("The analysis gave no usable result");
                    break;
                case "Motion data changed after analysis; analyze again":
                    reason = qsTranslate("MotionData", "Settings changed, analyze again");
                    break;
                default:
                    reason = qsTr("Analysis failed. See the log for details.");
            }
            if (text.startsWith("optical_skipped:")) {
                return qsTr("In-camera stabilization could not be reconstructed (%1).").arg(reason);
            }
            const simpleMode = typeof isSimpleMode !== "undefined" && isSimpleMode;
            const names = items.map(item => item === "translation" ? qsTranslate("MotionData", "Translation stabilization")
                : item === "reconstruction" ? qsTranslate("MotionData", "Stabilization reconstruction")
                : qsTranslate("MotionData", simpleMode ? "Optical stabilization" : "Optical correction"));
            return qsTr("%1 could not be applied (%2). Processed without it.").arg(names.join(qsTr(", "))).arg(reason);
        }
        switch (text) {
            case "gyro_export_failed":        return qsTr("Failed to export gyro data.");
            case "stmap_write_failed":        return qsTr("Failed to write the STMAP file.");
            case "project_export_failed":     return qsTr("Failed to export the project file.");
            case "project_load_failed":       return qsTr("Failed to load the project file.");
            case "thumb_failed":              return qsTr("Failed to generate the video thumbnail.");
            case "sync_decode_failed":        return qsTr("Video decoding failed, cannot synchronize.");
            case "sync_params_invalid":       return qsTr("Invalid synchronization parameters.");
            case "restore_state_failed":      return qsTr("Failed to restore the job state.");
            case "video_read_failed":         return qsTr("Unable to read the video file.");
            case "lens_profile_load_failed":  return qsTr("Failed to load the lens profile.");
            case "plugin_only_direct_export": return qsTr("This format cannot be exported directly. Use \"Stabilize\" with the video editor plugins instead.");
        }
        // macOS TCC denied output folder. Pure text for the inline queue-item label;
        // the modal is raised separately in RenderQueue.onError (avoid double dialogs).
        if (text.startsWith("access_denied:")) {
            return qsTr("Output folder access denied — enable Gyroflow in Settings → Files and Folders.");
        }
        if (text.includes("ffmpeg")) {
            if (text.includes("Encoder not found") && text.includes("libx26") && controller.check_external_sdk("ffmpeg_gpl")) {
                if (videoArea.externalSdkModal === null) {
                    const licenseUrl = "https://code.videolan.org/videolan/x264/-/raw/master/COPYING";
                    // const licenseUrl = "https://bitbucket.org/multicoreware/x265_git/raw/master/COPYING";
                    const dlg = messageBox(Modal.Info, qsTr("This encoder requires an external library licensed as GPL.\nDo you agree with the [GPL license] and want to download the additional codec?").replace(/\[(.*?)\]/, '<a href="' + licenseUrl + '"><font color="' + styleTextColor + '">$1</font></a>'), [
                        { text: qsTr("Yes, I agree"), accent: true, clicked: function() {
                            dlg.btnsRow.children[0].enabled = false;
                            controller.install_external_sdk("ffmpeg_gpl");
                            return false;
                        } },
                        { text: qsTr("Cancel"), clicked: function() {
                            videoArea.externalSdkModal = null;
                        } },
                    ]);
                    videoArea.externalSdkModal = dlg;
                    dlg.addLoader();
                }
                return "";
            }

            if (text.includes("Permission denied")) return qsTr("Cannot write the output file: permission denied. Change the output path, or make sure the file is not in use by another application.");
            if (text.includes("required nvenc API version")) return qsTr("NVIDIA driver is too old to GPU-encode this video. Update the GPU driver and try again.");

            text = text.replace(/ @ [A-F0-9]{6,}\]/g, "]"); // Remove ffmpeg function addresses

            // Remove duplicate lines
            text = [...new Set(text.split(/\r\n|\n\r|\n|\r/g))].join("\n");
        }
        if (text.startsWith("convert_format:")) {
            const format = text.split(":")[1].split(";")[0];
            return qsTr("GPU encoder doesn't support the pixel format %1.").arg("<b>" + format + "</b>");
        }
        if (text.startsWith("file_exists:")) {
            return qsTr("Output file already exists, do you want to overwrite it?");
        }
        if (text.startsWith("uses_cpu")) {
            return qsTr("GPU encoder failed to initialize, rendering on CPU instead (slower).");
        }
        if (text.includes("hevc") && text.includes("-12912")) {
            return qsTr("This GPU cannot encode H.265, so GPU export is not possible for this video.");
        }
        // Hardware encoder refused the session and the automatic codec switch either
        // didn't apply or didn't help. AMD's AMF wrapper collapses every cause into
        // AVERROR_BUG (558323010), so the message must not name one specific cause:
        // bit depth, bitrate, resolution and "this GPU has no encoder for that codec
        // at all" (e.g. AV1 on RDNA2) all arrive here identically.
        if (text.includes("encoder->Init() failed") || text.includes("558323010")) {
            return qsTr("The GPU encoder doesn't support this video's encoding parameters. Update the GPU driver and try again; if it still fails, use \"%1\" to send logs.").arg(qsTr("Report a problem"));
        }
        if (text.includes("failed to decode picture") && text.includes("-12909")) {
            return qsTr("GPU decoding failed for this file. Try again; if it keeps happening, use \"%1\" to send logs.").arg(qsTr("Report a problem"));
        }
        if (text.includes("codec not currently supported in container")) {
            return qsTr("The output format is incompatible with the video codec. Use \"%1\" to send logs.").arg(qsTr("Report a problem"));
        }
        if (text.includes("[aac]") && text.includes("Invalid data found when processing input")) {
            return qsTr("Audio encoding failed. Use \"%1\" to send logs.").arg(qsTr("Report a problem"));
        }

        return text.trim();
    }

    function renameOutput(filename: string, folderUrl: url): string {
        let newName = filename;
        for (let i = 1; i < 1000; ++i) {
            newName = filename.replace(/(_\d+)?((?:_%05d)?\.[a-z0-9]+)$/i, "_" + i + "$2");

            if (!filesystem.exists_in_folder(folderUrl, newName.replace("_%05d", "_00001")) && !render_queue.file_exists_in_folder(folderUrl, newName))
                break;
        }

        return newName;
    }

    function reportProgress(progress: real, type: string): void {
        if (videoArea.videoLoader.active) {
            if (type === "loader") ui_tools.set_progress(progress);
            return;
        }
        ui_tools.set_progress(progress);
    }

    function getAdditionalProjectData(): var {
        return {
            "output": exportSettings.item.getExportOptions(),
            "synchronization": sync.item.getSettings(),

            "muted": window.videoArea.vid.muted,
            "playback_speed": window.videoArea.vid.playbackRate
        };
    }
    function getAdditionalProjectDataJson(): string { return JSON.stringify(getAdditionalProjectData()); }

    function isCanonCrmWorkflow(): bool {
        return window.motionData
            && window.motionData.lastSelectedFile
            && window.motionData.lastSelectedFile.toString().toLowerCase().endsWith(".crm");
    }

    function showCanonCrmProjectOnlyMessage(): void {
        messageBox(Modal.Info, qsTr("This format cannot be exported directly. Use \"Stabilize\" with the video editor plugins instead."), [
            { text: qsTr("Ok"), accent: true }
        ]);
    }

    function saveProjectToUrl(url: url, type: string): void {
        videoArea.videoLoader.show(qsTr("Saving..."), false);
        controller.export_gyroflow_file(url, type, window.getAdditionalProjectData());
    }
    function saveProject(type: string): void {
        if (!type) type = "WithGyroData";

        if (controller.project_file_url) // Always overwrite
            return saveProjectToUrl(controller.project_file_url, type);

        const folder = filesystem.get_folder(controller.input_file_url);
        let rawFilename = filesystem.get_filename(controller.input_file_url);
        if (rawFilename.includes("%0")) {
            rawFilename = rawFilename.replace(/%0(\d+)d/, (_, len) => controller.image_sequence_start.toString().padStart(parseInt(len), '0'));
        }
        const filename = filesystem.filename_with_extension(rawFilename, "gyroflow");

        if (!filesystem.exists_in_folder(folder, filename)) {
            getSaveFileUrl(folder, filename, function(url) { saveProjectToUrl(url, type); }, type);
        } else {
            messageBox(Modal.Question, qsTr("`.gyroflow` file already exists, what do you want to do?"), [
                { text: qsTr("Overwrite"), "accent": true, clicked: function() {
                    getSaveFileUrl(folder, filename, function(url) { saveProjectToUrl(url, type); }, type);
                } },
                { text: qsTr("Rename"), clicked: () => {
                    let newGfFilename = filename;
                    let i = 1;
                    while (filesystem.exists_in_folder(folder, newGfFilename)) {
                        newGfFilename = filename.replace(/(_\d+)?\.([a-z0-9]+)$/i, "_" + i++ + ".$2");
                        if (i > 1000) break;
                    }

                    const suffix = advanced.item.defaultSuffix.text;
                    const newFilename = outputFile.filename.replace(new RegExp(suffix + "(_\\d+)?\\.([a-z0-9]+)$", "i"), suffix + "_" + (i - 1) + ".$2");
                    if (!filesystem.exists_in_folder(folder, newFilename)) {
                        outputFile.setFilename(newFilename);
                    }
                    getSaveFileUrl(folder, newGfFilename, function(url) { saveProjectToUrl(url, type); }, type);
                } },
                { text: qsTr("Choose a different location"), clicked: () => {
                    gfFileDialog.projectType = type;
                    gfFileDialog.currentFolder = folder;
                    gfFileDialog.open();
                } },
                { text: qsTr("Cancel") }
            ], undefined, Text.MarkdownText);
        }
    }
    function getSaveFileUrl(folder: url, filename: string, cb, type: string): void {
        if (isSandboxed) {
            const opf = Qt.createComponent("components/OutputPathField.qml").createObject(window, { visible: false });
            opf.selectFolder(folder, function(folder_url) {
                cb(filesystem.get_file_url(folder_url, filename, true));
                opf.destroy();
            });
            return;
        }
        if (filesystem.can_create_file(folder, filename)) {
            cb(filesystem.get_file_url(folder, filename, true));
        } else {
            if (type == "Lens profile") {
                profileFileDialog.currentFolder = folder;
                profileFileDialog.selectedFile = filesystem.get_file_url(folder, filename, true);
                profileFileDialog.accepted.disconnect();
                profileFileDialog.accepted.connect(function() { cb(profileFileDialog.selectedFile); });
                profileFileDialog.open();
            } else {
                gfFileDialog.projectType = type;
                gfFileDialog.currentFolder = folder;
                gfFileDialog.selectedFile = filesystem.get_file_url(folder, filename, true);
                gfFileDialog.open();
            }
        }
    }

    /*Row {
        id: fps;
        property int frameCounter: 0;
        property int fps: 0;
        Image {
            id: spinnerImage;
            width: 2; height: 2;
            source: "qrc:/resources/logo_black.svg";
            NumberAnimation on rotation { from: 0; to: 360; duration: 800; loops: Animation.Infinite }
            onRotationChanged: fps.frameCounter++;
        }
        Text { color: "red"; font.pixelSize: 18; text: fps.fps + " fps"; }
        Timer {
            interval: 2000;
            repeat: true;
            running: true;
            onTriggered: {
                fps.fps = fps.frameCounter / 2;
                fps.frameCounter = 0;
            }
        }
    }*/
}
