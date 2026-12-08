// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2024 NiYien

import QtQuick

import "../components/"

Column {
    id: root;
    width: parent.width;
    spacing: 5 * dpiScale;

    property alias horizonCb: horizonCb;
    property alias horizonSlider: horizonSlider;
    property alias smoothnessSlider: smoothnessSlider;
    property alias croppingMode: croppingMode;
    property alias lensCorrectionToggle: lensCorrectionToggle;
    property alias autoRotateCb: autoRotateCb;
    property alias batchFramerateField: batchFramerateField;

    readonly property var _batchGyroFilesInfo: {
        if (window && window.videoArea && window.videoArea.queue && window.videoArea.queue.gyroFilesInfo) {
            return window.videoArea.queue.gyroFilesInfo;
        }
        return [];
    }
    readonly property bool _queueShown: !!(window && window.videoArea && window.videoArea.queue && (window.useMobileWorkspace || window.videoArea.queue.shown))
    readonly property bool _queueAutoRotateContext: {
        return !!(
            root._queueShown && root._batchGyroFilesInfo.some((info) => root.isSenseFlowSource(info.detected_source || ""))
        );
    }
    readonly property string _detectedGyroSource: {
        if (root._batchActive) {
            for (const info of root._batchGyroFilesInfo) {
                if (root.isSenseFlowSource(info.detected_source || "")) {
                    return info.detected_source || "";
                }
            }
            if (window && window.batchState && window.batchState.detectedSource) {
                return window.batchState.detectedSource;
            }
        }
        if (window && window.videoArea && window.videoArea.queue && window.videoArea.queue.shown) {
            for (const info of root._batchGyroFilesInfo) {
                if (root.isSenseFlowSource(info.detected_source || "")) {
                    return info.detected_source || "";
                }
            }
        }
        if (window && window.motionData && window.motionData.detectedFormat) {
            return window.motionData.detectedFormat;
        }
        return "";
    }
    readonly property bool isSenseFlow: root.isSenseFlowSource(root._detectedGyroSource)
    property int _baselineRotation: 0
    property int _baselineOutWidth: 0
    property int _baselineOutHeight: 0
    property bool _autoRotateApplied: false
    property int _autoRotationDeg: 0
    property bool _metadataRotationApplied: false
    property bool _syncingBatchAutoRotate: false
    property bool _syncingBatchShutter: false
    property real _batchCommittedShutterMs: 0
    // Project readback guard: while loadGyroflow mirrors project values into
    // the controls, their change handlers must not push derived values back
    // to core — the Rust import already holds the authoritative (exact)
    // values and e.g. the zoom-mode bucket write would clobber them.
    property bool _importing: false;

    readonly property bool _batchActive: window.batchState && window.batchState.active
    on_BatchActiveChanged: {
        if (!root._batchActive) {
            root._syncingBatchShutter = true;
            try {
                shutterCb.checked = shutter.value > 0.0001;
            } finally {
                root._syncingBatchShutter = false;
            }
            Qt.callLater(root.refreshSmoothingMethod);
        }
    }
    readonly property var smoothingPanel: window.stab || null;
    onSmoothingPanelChanged: Qt.callLater(root.refreshSmoothingMethod);

    function autoRotateBatchJobIds(): var {
        if (!window.videoArea || !window.videoArea.queue) return [];

        const selected = Object.keys(window.videoArea.queue.selectedJobs || {}).map(Number);
        if (selected.length > 0) return selected;

        if (!root._queueShown) return [];

        // Simple-mode no-selection fallback: target all video jobs in the queue.
        if (window.isSimpleMode && render_queue.has_video_jobs) {
            try {
                return JSON.parse(render_queue.get_all_video_job_ids_json());
            } catch(e) {
                console.log("autoRotateBatchJobIds (simple-global) error:", e);
                return [];
            }
        }

        // Existing path: full-mode batch flow, requires match results.
        if (!render_queue.has_match_results()) return [];
        try {
            return JSON.parse(render_queue.get_assigned_gyro_job_ids_json());
        } catch(e) {
            console.log("autoRotateBatchJobIds error:", e);
            return [];
        }
    }

    function updateHorizonLock(): void {
        if (window.batchState && window.batchState.active) {
            window.batchState.horizonLock = horizonCb.checked;
            window.batchState.horizonLockAmount = horizonCb.checked ? horizonSlider.value : 0.0;
            return;
        }
        const lockAmount = horizonCb.checked ? horizonSlider.value : 0.0;
        const roll = horizonCb.checked ? horizonRollSlider.value : 0.0;
        controller.set_horizon_lock(lockAmount, roll, false, 0, false, 5.0, 500.0, 1.0, Infinity);
        controller.set_use_gravity_vectors(false);
        controller.set_horizon_lock_integration_method(1);
    }

    function isSenseFlowSource(source: string): bool {
        return (source || "").indexOf("SenseFlow") >= 0;
    }

    function readoutDirectionToInt(direction: var): int {
        if (typeof direction === "number") {
            return +direction;
        }
        switch (direction) {
            case "BottomToTop": return 1;
            case "LeftToRight": return 2;
            case "RightToLeft": return 3;
            default: return 0;
        }
    }

    function setDisplayedRotation(rotation: int): void {
        if (window.vidInfo) {
            window.vidInfo.videoRotation = rotation;
            window.vidInfo.updateEntry("Rotation", rotation + " °");
        }
        controller.set_video_rotation(rotation);
    }

    function captureAutoRotateBaseline(): void {
        _baselineRotation = window.vidInfo ? +(window.vidInfo.metadataRotation || 0) : 0;
        _baselineOutWidth = window.videoArea.outWidth || window.exportSettings.originalWidth || window.videoArea.vid.videoWidth;
        _baselineOutHeight = window.videoArea.outHeight || window.exportSettings.originalHeight || window.videoArea.vid.videoHeight;
        _autoRotateApplied = false;
    }

    function applyAutoRotation(): void {
        if (root._batchActive) return;
        if (root._metadataRotationApplied) return;

        let outWidth = _baselineOutWidth;
        let outHeight = _baselineOutHeight;
        if (_autoRotationDeg === 90 || _autoRotationDeg === 270) {
            outWidth = _baselineOutHeight;
            outHeight = _baselineOutWidth;
        }

        root.setDisplayedRotation(_autoRotationDeg);
        window.videoArea.outWidth = outWidth;
        window.videoArea.outHeight = outHeight;
        controller.set_output_size(outWidth, outHeight);
        _autoRotateApplied = true;
    }

    function revertAutoRotation(): void {
        if (root._batchActive) return;
        if (root._metadataRotationApplied) return;

        root.setDisplayedRotation(_baselineRotation);
        window.videoArea.outWidth = _baselineOutWidth;
        window.videoArea.outHeight = _baselineOutHeight;
        controller.set_output_size(_baselineOutWidth, _baselineOutHeight);
        _autoRotateApplied = false;
    }

    function loadGyroflow(obj: var): void {
        if (window.useMobileWorkspace) return;
        const stab = obj && obj.stabilization ? obj.stabilization : null;
        if (!stab) {
            return;
        }

        // Mirror project values into the simple-mode controls (display only —
        // core already got the exact values from the Rust import). Controls
        // whose field is absent in the project stay untouched.
        root._importing = true;
        try {
            if (stab.smoothing_params) {
                for (const x of stab.smoothing_params) {
                    if (x.name === "smoothness") smoothnessSlider.setValueFromBackend(+x.value);
                }
            }

            const kf = (typeof obj.keyframes === "object" && obj.keyframes !== null) ? obj.keyframes : ({});
            if (stab.hasOwnProperty("horizon_lock_amount")) {
                const locked = (+stab.horizon_lock_amount || 0) > 0;
                horizonCb.checked = locked;
                // Keyframed horizon values stay keyframe-driven (same rule as
                // the Full-mode panel) — only static values are mirrored.
                if (typeof kf.LockHorizonAmount !== "object") horizonSlider.value = locked ? +stab.horizon_lock_amount : 100;
                if (typeof kf.LockHorizonRoll !== "object") horizonRollSlider.value = locked ? (+stab.horizon_lock_roll || 0) : 0;
            }

            if (stab.hasOwnProperty("adaptive_zoom_window")) {
                const az = +stab.adaptive_zoom_window;
                croppingMode.currentIndex = az < -0.9 ? 2 : (az > 0 ? 1 : 0);
            }

            if (stab.hasOwnProperty("lens_correction_amount")) {
                lensCorrectionToggle.checked = +stab.lens_correction_amount > 0;
            }
        } finally {
            root._importing = false;
        }

        if (typeof stab.frame_readout_time !== "undefined") {
            const importedTime = Math.abs(+stab.frame_readout_time || 0);
            const importedDirection = readoutDirectionToInt(stab.frame_readout_direction);

            root._syncingBatchShutter = true;
            try {
                shutter.value = importedTime;
                if (!root._batchActive) shutterCb.checked = importedTime > 0;
            } finally {
                root._syncingBatchShutter = false;
            }
            controller.frame_readout_direction = importedDirection;
            controller.frame_readout_time = importedTime > 0 ? importedTime : 0.0;
        }
    }

    function syncBatchRollingShutter(ms: real): void {
        const clean = Math.max(0.0, Number(ms) || 0.0);
        root._syncingBatchShutter = true;
        try {
            root._batchCommittedShutterMs = clean;
            batchShutterField.value = clean;
            shutterCb.checked = clean > 0.0001;
        } finally {
            root._syncingBatchShutter = false;
        }
    }

    function syncSingleShutterFromPreview(ms: real): void {
        const clean = Math.max(0.0, Number(ms) || 0.0);
        root._syncingBatchShutter = true;
        try {
            shutter.setValueFromBackend(clean);
            if (!root._batchActive) shutterCb.checked = clean > 0.0001;
        } finally {
            root._syncingBatchShutter = false;
        }
    }

    function refreshSmoothingMethod(): void {
        if (!root.smoothingPanel || root._batchActive || window.useMobileWorkspace) return;
        const param = root.smoothingPanel.getParamElement("smoothness");
        if (!param) return;
        const wasImporting = root._importing;
        root._importing = true;
        smoothnessSlider.setValueFromBackend(param.value);
        root._importing = wasImporting;
    }
    Component.onCompleted: Qt.callLater(root.refreshSmoothingMethod);

    ComboBox {
        objectName: "smoothingMethod";
        width: parent.width;
        model: [QT_TRANSLATE_NOOP("Popup", "Default"), QT_TRANSLATE_NOOP("Popup", "Optimal path")];
        visible: !window.useMobileWorkspace;
        enabled: !!root.smoothingPanel && (!root._batchActive || render_queue.status !== "active");
        currentIndex: root.smoothingPanel ? model.indexOf(root.smoothingPanel.displayedMethod) : -1;
        displayText: currentIndex < 0 && root.smoothingPanel ? (root.smoothingPanel.displayedMethod || "—") : currentText;
        onActivated: (index) => root.smoothingPanel.selectSmoothingMethod([1, 4][index]);
    }

    // ── Smoothness ──
    Label {
        position: Label.LeftPosition;
        text: qsTranslate("Stabilization", "Smoothness");
        width: parent.width;
        SliderWithField {
            id: smoothnessSlider;
            width: parent.width;
            from: 0.1;
            to: 100.0;
            value: 0.5;
            defaultValue: 50.0;
            unit: qsTr("%");
            precision: 1;
            scaler: 100.0;
            keyframe: "SmoothingParamSmoothness";
            onValueChanged: {
                if (root._importing) return;
                if (window.batchState && window.batchState.active) {
                    window.batchState.smoothness = value * 100.0;
                    return;
                }
                controller.set_smoothing_param("smoothness", value);
            }
        }
    }

    // ── Horizon Lock ──
    CheckBoxWithContent {
        id: horizonCb;
        text: qsTranslate("Stabilization", "Lock horizon");
        cb.onCheckedChanged: {
            if (root._importing) return;
            if (!root._batchActive && cb.checked && root.smoothingPanel && root.smoothingPanel.smoothingMethodId === 4) {
                // Keep syncHorizon=false so the hidden full panel does not overwrite
                // simple mode's horizon lock state with its own unchecked checkbox.
                root.smoothingPanel.switchOptimalToDefaultForHorizonLock(false);
            }
            Qt.callLater(root.updateHorizonLock);
        }

        Label {
            position: Label.LeftPosition;
            text: qsTranslate("Stabilization", "Lock amount", "Horizon locking amount");
            width: parent.width;
            SliderWithField {
                id: horizonSlider;
                defaultValue: 100;
                to: 100;
                width: parent.width;
                unit: qsTr("%");
                precision: 0;
                value: 100;
                keyframe: "LockHorizonAmount";
                onValueChanged: { if (root._importing) return; Qt.callLater(root.updateHorizonLock); }
            }
        }

        Label {
            position: Label.LeftPosition;
            width: parent.width;
            text: qsTranslate("Stabilization", "Roll angle correction");
            SliderWithField {
                id: horizonRollSlider;
                enabled: !root._batchActive;
                opacity: root._batchActive ? 0.4 : 1.0;
                width: parent.width;
                from: -180;
                to: 180;
                value: 0;
                defaultValue: 0;
                unit: qsTr("°");
                precision: 1;
                keyframe: "LockHorizonRoll";
                onValueChanged: { if (root._importing) return; Qt.callLater(root.updateHorizonLock); }
            }
        }
    }

    CheckBox {
        id: autoRotateCb;
        visible: root.isSenseFlow && (root._baselineRotation === 0 || root._queueAutoRotateContext);
        text: qsTranslate("Stabilization", "Auto rotate");
        checked: false;
        onCheckedChanged: {
            const batchJobIds = root.autoRotateBatchJobIds();
            if (root._batchActive || root._queueShown || batchJobIds.length > 0) {
                if (root._syncingBatchAutoRotate) return;
                if (window.batchState) {
                    window.batchState.autoRotate = checked;
                }
                if (window.videoArea && window.videoArea.queue) {
                    if (batchJobIds.length > 0) {
                        render_queue.set_batch_auto_rotate(JSON.stringify(batchJobIds), checked);
                        if (render_queue.has_match_results()) {
                            render_queue.reapply_batch_auto_rotate(JSON.stringify(batchJobIds));
                        }
                        window.videoArea.queue.matchVersion++;
                    }
                }
                return;
            }
            if (root._metadataRotationApplied) return;
            if (checked) {
                root.applyAutoRotation();
            } else if (!checked && root._autoRotateApplied) {
                root.revertAutoRotation();
            }
        }
    }

    // ── Zoom Mode ──
    ZoomModeSelector {
        id: croppingMode;
        currentIndex: 1;
        font.pixelSize: 12 * dpiScale;
        width: parent.width;
        onCurrentIndexChanged: {
            if (root._importing) return;
            if (window.batchState && window.batchState.active) {
                window.batchState.zoomMode = currentIndex;
                return;
            }
            switch (currentIndex) {
                case 0: controller.adaptive_zoom = 0.0; break;
                case 1: controller.adaptive_zoom = 4.0; break;
                case 2: controller.adaptive_zoom = -1.0; break;
            }
        }
    }

    // ── Lens Correction Toggle ──
    CheckBox {
        id: lensCorrectionToggle;
        text: qsTranslate("Stabilization", "Lens correction");
        checked: true;
        onCheckedChanged: {
            if (root._importing) return;
            if (window.batchState && window.batchState.active) {
                window.batchState.lensCorrection = checked ? 1.0 : 0.0;
                return;
            }
            controller.lens_correction_amount = checked ? 100.0 : 0.0;
        }
    }

    // Batch-only: framerate override
    // simple-mode-ux-overhaul: hidden — framerate edit moved to render-queue
    // right-click "Change framerate" (supports single + multi-select).
    // The field stays in the tree so existing batchState sync logic + tests
    // (App.qml:485, render_queue.rs:14575) keep working.
    Label {
        visible: false;
        position: Label.LeftPosition;
        text: qsTr("Frame rate (0=unchanged)");
        width: parent.width;
        NumberField {
            id: batchFramerateField;
            width: parent.width;
            value: window.batchState ? window.batchState.framerate : 0;
            defaultValue: 0;
            from: 0; to: 240;
            unit: "fps";
            onValueChanged: { if (window.batchState) window.batchState.framerate = value; }
        }
    }

    // ── Rolling Shutter ──
    CheckBoxWithContent {
        id: shutterCb;
        objectName: "simpleRollingShutterCb";
        text: qsTranslate("Stabilization", "Rolling shutter correction");
        enabled: !root._batchActive || typeof render_queue === "undefined" || render_queue.status !== "active";
        opacity: enabled ? 1.0 : 0.4;
        cb.onCheckedChanged: {
            if (root._importing || root._syncingBatchShutter) return;
            if (root._batchActive) {
                if (!cb.checked) {
                    if (root._batchCommittedShutterMs > 0.0001) {
                        window.requestBatchRollingShutter(0.0, function() {
                            root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                        });
                    }
                } else {
                    const candidate = Math.max(0.0, Number(batchShutterField.value) || 0.0);
                    if (candidate > 0.0001 && Math.abs(candidate - root._batchCommittedShutterMs) > 0.0001) {
                        window.requestBatchRollingShutter(candidate, function() {
                            root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                        });
                    } else if (candidate <= 0.0001) {
                        Qt.callLater(function() {
                            if (batchShutterField && batchShutterField.visible) {
                                batchShutterField.forceActiveFocus();
                                batchShutterField.selectAll();
                            }
                        });
                    }
                }
                return;
            }
            controller.frame_readout_time = cb.checked ? shutter.value : 0.0;
        }

        Label {
            position: Label.LeftPosition;
            text: qsTranslate("Stabilization", "Frame readout time");
            width: parent.width;
            SliderWithField {
                id: shutter;
                objectName: "simpleShutterSlider";
                visible: !root._batchActive;
                defaultValue: 0;
                from: 0.0;
                to: 1000 / Math.max(1, window.videoArea.timeline.scaledFps);
                width: parent.width;
                unit: qsTr("ms");
                precision: 2;
                onValueChanged: {
                    if (root._importing || root._syncingBatchShutter || root._batchActive) return;
                    controller.frame_readout_time = value;
                }
            }
            NumberField {
                id: batchShutterField;
                objectName: "simpleBatchShutterField";
                visible: root._batchActive;
                live: false;
                defaultValue: 0;
                from: 0.0;
                to: 1000.0;
                width: parent.width;
                unit: qsTr("ms");
                precision: 2;
                reset: () => {
                    if (root._batchActive && root._batchCommittedShutterMs > 0.0001) {
                        window.requestBatchRollingShutter(0.0, function() {
                            root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                        });
                    }
                }
                function commitBatchEdit(): void {
                    if (root._importing || root._syncingBatchShutter || !root._batchActive) return;
                    if (!acceptableInput) {
                        root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                        return;
                    }
                    updateValue();
                    const candidate = Math.max(0.0, Math.min(1000.0, Number(value) || 0.0));
                    if (Math.abs(candidate - root._batchCommittedShutterMs) <= 0.0001) {
                        if (candidate <= 0.0001 && shutterCb.checked) {
                            root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                        }
                        return;
                    }
                    window.requestBatchRollingShutter(candidate, function() {
                        root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                    });
                }
                onEditingFinished: commitBatchEdit();
                onActiveFocusChanged: if (!activeFocus && !acceptableInput) root.syncBatchRollingShutter(root._batchCommittedShutterMs);
                Keys.onEscapePressed: root.syncBatchRollingShutter(root._batchCommittedShutterMs);
            }
        }
    }

    // ── AI SYNC (NeuFlow v2 Burn) ──
    // Persisted to QSettings (key: simpleAiSync). When checked, batch sync uses
    // of_method=4 (NeuFlow Burn) instead of the default of_method=2 (DIS).
    // The switch is one-way QML→render_queue; loading a .gyroflow project
    // does NOT modify this UI preference.
    //
    // Every consumer of this preference must AND it with has_neuflow_support().
    // Hiding the checkbox is NOT a guard: `visible: false` only affects painting,
    // so the element is still instantiated, `checked` is still evaluated from the
    // persisted setting, and Component.onCompleted still runs. A stale
    // simpleAiSync=true therefore keeps driving downstream writes on builds where
    // the toggle is invisible and the user has no way to turn it off. The value
    // itself is deliberately left on disk so the preference comes back when the
    // `neuflow-burn` feature is re-enabled.
    CheckBox {
        id: aiSyncCb;
        enabled: !root.opticalSyncEnabled;
        text: qsTr("AI SYNC");
        // Visibility follows the `neuflow-burn` cargo feature via
        // has_neuflow_support(), so builds without Burn never offer a toggle
        // that cannot take effect. Re-enabling the feature brings the checkbox
        // back with no QML change. Also hidden on mobile, which has no Burn
        // support of its own.
        visible: !isMobile && controller.has_neuflow_support();
        checked: settings.value("simpleAiSync", false) === true || settings.value("simpleAiSync", false) === "true";
        onCheckedChanged: {
            settings.setValue("simpleAiSync", checked);
            render_queue.batch_sync_ai_method = checked && controller.has_neuflow_support() && !root.opticalSyncEnabled;
            // The AI sync toggle changes the optical-flow method consumed by sync, so any
            // prior batch sync is now stale and must re-run on the next sync action.
            window.syncDirty = true;
            // Drive the live preview OF method in Simple mode so unchecking AI returns
            // to DIS and clears the stale NeuFlow pose/flow overlay. set_of_method()
            // already clears the pose estimator unconditionally, so this also wipes
            // the previous method's displayed results. Batch sync does not read this
            // value — it resolves its own method from batch_sync_ai_method above; Full
            // mode lets the optical-flow dropdown own the live method.
            if (window.isSimpleMode)
                controller.set_of_method(checked && controller.has_neuflow_support() ? 4 : 2);
        }
        Component.onCompleted: render_queue.batch_sync_ai_method = checked && controller.has_neuflow_support() && !root.opticalSyncEnabled;
    }

    // Simple mode always uses optical sync when the build supports it. App
    // mirrors the mode to RenderQueue, which also updates queued projects.
    readonly property bool opticalSyncEnabled: window.isSimpleMode && controller.has_optical_sync_support();
    onOpticalSyncEnabledChanged: {
        render_queue.batch_sync_ai_method = aiSyncCb.checked && controller.has_neuflow_support() && !root.opticalSyncEnabled;
        window.syncDirty = true;
    }

    // ── Sync with Full mode ──
    Connections {
        target: root.smoothingPanel;
        function onSmoothingMethodIdChanged(): void { Qt.callLater(root.refreshSmoothingMethod); }
    }
    Connections {
        target: controller;
        function onSmoothing_param_changed(name: string, value: real): void {
            if (name !== "smoothness" || window.useMobileWorkspace || root._batchActive) return;
            root._importing = true;
            smoothnessSlider.setValueFromBackend(value);
            root._importing = false;
        }
        function onGyroflow_file_loaded(obj: var): void {
            root.loadGyroflow(obj);
        }
        function onTelemetry_loaded(is_main_video: bool, filename: string, camera: string, additional_data: var): void {
            if (is_main_video) {
                const isSenseFlow = root.isSenseFlowSource(root._batchActive ? window.batchState.detectedSource : camera);
                root.captureAutoRotateBaseline();
                root._autoRotationDeg = 0;
                root._metadataRotationApplied = false;

                const metaRot = root._baselineRotation;
                const isR3D = (filename || "").toLowerCase().endsWith(".r3d");
                if (!isR3D && metaRot !== 0 && !root._batchActive) {
                    // Priority 1: video metadata rotation
                    // Dimensions already swapped in videoInfoLoaded (via VideoInformation),
                    // so just mark as applied — no dimension swap needed here.
                    root._autoRotationDeg = metaRot;
                    root._metadataRotationApplied = true;
                    root._autoRotateApplied = true;
                } else if (!isR3D && isSenseFlow && additional_data && additional_data.auto_rotation_deg !== undefined) {
                    // Priority 2: gyroscope rotation → only apply if checkbox is on
                    root._autoRotationDeg = +additional_data.auto_rotation_deg;
                    if (autoRotateCb.checked && !root._batchActive) {
                        root.applyAutoRotation();
                    }
                }
                if (Math.abs(+additional_data.frame_readout_time) > 0) {
                    const rt = Math.abs(+additional_data.frame_readout_time);
                    root._syncingBatchShutter = true;
                    try {
                        shutter.value = rt;
                        if (!root._batchActive) shutterCb.checked = true;
                    } finally {
                        root._syncingBatchShutter = false;
                    }
                    if (!root._batchActive) controller.frame_readout_time = rt;
                }
            }
        }
        function onRolling_shutter_estimated(rolling_shutter: real): void {
            const rt = Math.abs(rolling_shutter);
            root._syncingBatchShutter = true;
            try {
                shutter.value = rt;
                if (!root._batchActive) shutterCb.checked = rt > 0;
            } finally {
                root._syncingBatchShutter = false;
            }
            if (!root._batchActive) controller.frame_readout_time = rt;
        }
    }
}
