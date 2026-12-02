// SPDX-License-Identifier: GPL-3.0-or-later

import QtQuick
import QtTest
import "../../src/ui/menu" as Menu

TestCase {
    id: testCase;
    name: "BatchRollingShutter";
    when: windowShown;
    visible: true;
    width: 520;
    height: 900;

    property real dpiScale: 1;
    property string styleFont: "Arial";
    property string style: "dark";
    property color styleButtonColor: "#333333";
    property color styleTextColor: "#ffffff";
    property color styleTextColorOnAccent: "#ffffff";
    property color styleAccentColor: "#3a9cde";
    property color styleBackground: "#111111";
    property color styleBackground2: "#222222";
    property color styleHighlightColor: "#666666";
    property string stylePopupBorder: "#555555";
    property color styleSliderHandle: "#888888";
    property color styleSliderBackground: "#444444";
    property color styleVideoBorderColor: "#444444";
    property color styleHrColor: "#444444";
    property bool isMobile: false;
    property bool isMobileLayout: false;
    property bool animationsEnabled: false;
    property bool isLandscape: true;
    property var smoothingAlgorithms: ["No smoothing", "Default", "Plain 3D", "Fixed camera", "Optimal path"];

    QtObject {
        id: settingsStub;
        function value(key, fallback) { return fallback; }
        function setValue(key, value) { }
        function init(item) { }
        function propChanged(item) { }
    }
    property alias settings: settingsStub;

    QtObject {
        id: uiToolsStub;
        function modify_digit(val, pos, up) { return val + ";" + pos; }
    }
    property alias ui_tools: uiToolsStub;

    QtObject {
        id: renderQueueStub;
        property string status: "stopped";
        property bool has_video_jobs: true;
        property bool batch_sync_ai_method: false;
        property int editing_job_id: 0;
        function has_match_results() { return false; }
        function get_all_video_job_ids_json() { return "[1,2]"; }
    }
    property alias render_queue: renderQueueStub;

    QtObject {
        id: controllerStub;
        signal compute_progress(real id, real progress);
        signal telemetry_loaded(bool main, string filename, string camera, var data);
        signal rolling_shutter_estimated(real value);
        signal keyframes_changed();
        signal keyframe_value_updated(string key, real value);
        signal gyroflow_file_loaded(var data);
        signal smoothing_param_changed(string name, real value);
        property bool has_gravity_vectors: false;
        property bool has_per_frame_focal_length: false;
        property bool focal_length_smoothing_enabled: false;
        property real focal_length_max_zoom_rate: 50;
        property real frame_readout_time: 15.0;
        property int frame_readout_direction: 0;
        property int readoutSetCalls: 0;
        onFrame_readout_timeChanged: readoutSetCalls++;
        property real video_speed: 1;
        property bool video_speed_affects_smoothing: false;
        property bool video_speed_affects_zooming: false;
        property bool video_speed_affects_zooming_limit: false;
        property real adaptive_zoom_window: 4;
        property real adaptive_zoom: 4;
        property int zooming_method: 1;
        property real zooming_center_x: 0;
        property real zooming_center_y: 0;
        property real additional_rotation_x: 0;
        property real additional_rotation_y: 0;
        property real additional_rotation_z: 0;
        property real additional_translation_x: 0;
        property real additional_translation_y: 0;
        property real additional_translation_z: 0;
        property real lens_correction_amount: 1;
        property real fov: 1;
        function set_smoothing_method(index) { return []; }
        function set_smoothing_param(name, value) { }
        function set_horizon_lock() { }
        function set_use_gravity_vectors(value) { }
        function set_horizon_lock_integration_method(value) { }
        function set_max_zoom(value, iterations) { }
        function get_max_zoom() { return 120; }
        function set_max_zoom_iterations(iterations) { }
        function set_focal_length_smoothing_enabled(value) { }
        function set_focal_length_max_zoom_rate(value) { }
        function is_keyframed(key) { return false; }
        function get_keyframe_value(key, timestamp) { return 0; }
        function has_neuflow_support() { return false; }
        function has_optical_sync_support() { return true; }
        function set_of_method(m) { }
        function set_video_rotation(r) { }
        function set_output_size(w, h) { }
    }
    property alias controller: controllerStub;

    QtObject {
        id: windowStub;
        property bool isSimpleMode: true;
        property bool useMobileWorkspace: false;
        property bool syncDirty: false;
        property real width: 520;
        property real height: 900;
        property var stab: null;
        property var vidInfo: null;
        property var exportSettings: QtObject { property int originalWidth: 1920; property int originalHeight: 1080; }
        property var batchState: QtObject {
            property bool active: false;
            property string smoothingMethod: "Optimal path";
            property bool horizonLock: false;
            property real horizonLockAmount: 0;
            property real smoothness: 50;
            property real framerate: 0;
            property int zoomMode: 1;
            property real lensCorrection: 1.0;
            property bool autoRotate: false;
            property string detectedSource: "";
            property real rollingShutterMs: 0;
            property bool hasRollingShutter: false;
        }
        property var motionData: QtObject {
            property bool hasQuaternions: false;
            property bool hasRawGyro: true;
            property int integrationMethod: 1;
            property string detectedFormat: "";
        }
        property var videoArea: QtObject {
            property int outWidth: 1920;
            property int outHeight: 1080;
            property var vid: QtObject { property bool loaded: true; property real timestamp: 0; property real frameRate: 30; property int videoWidth: 1920; property int videoHeight: 1080; }
            property var timeline: QtObject { property real scaledFps: 30; function getTimestamp() { return 0; } }
            property var queue: QtObject { property bool shown: true; property var selectedJobs: ({}); property int selectedCount: 0; property var gyroFilesInfo: []; }
        }
        property var pendingRequests: [];
        function requestBatchRollingShutter(targetMs, onRevert) {
            pendingRequests.push({ targetMs: targetMs, onRevert: onRevert });
        }
        function applyBatchSmoothingMethod(name) { }
    }
    property alias window: windowStub;

    Component { id: fullPanelFactory; Menu.Stabilization { width: 420; } }
    Component { id: simplePanelFactory; Menu.SimpleStabilization { width: 420; } }

    function findByObjectName(rootItem, targetName) {
        if (!rootItem) return null;
        if (rootItem.objectName === targetName) return rootItem;
        const list = rootItem.children || [];
        for (let i = 0; i < list.length; ++i) {
            const hit = findByObjectName(list[i], targetName);
            if (hit) return hit;
        }
        return null;
    }

    function init() {
        windowStub.pendingRequests = [];
        windowStub.batchState.active = false;
        renderQueueStub.status = "stopped";
        controllerStub.frame_readout_time = 15.0;
        controllerStub.readoutSetCalls = 0;
    }

    function test_simple_mode_batch_numeric_only_and_confirmation() {
        const panel = createTemporaryObject(simplePanelFactory, testCase);
        verify(panel !== null);
        const cbWrap = findByObjectName(panel, "simpleRollingShutterCb");
        const sliderField = findByObjectName(panel, "simpleShutterSlider");
        const batchField = findByObjectName(panel, "simpleBatchShutterField");
        verify(cbWrap !== null);
        verify(sliderField !== null);
        verify(batchField !== null);

        // Single-video mode: batch numeric field is hidden.
        compare(batchField.visible, false);

        // Enter batch mode with 3.70 ms (e.g. RED HELIUM 8K).
        windowStub.batchState.active = true;
        panel.syncBatchRollingShutter(3.7);
        compare(cbWrap.enabled, true);
        compare(cbWrap.checked, true);
        tryCompare(batchField, "visible", true, 1500);
        compare(sliderField.visible, false);
        compare(batchField.live, false);
        fuzzyCompare(batchField.value, 3.7, 0.001);
        compare(controllerStub.readoutSetCalls, 0);

        // Unchecking in batch mode prompts confirmation instead of mutating controller.
        cbWrap.cb.checked = false;
        compare(controllerStub.readoutSetCalls, 0);
        compare(windowStub.pendingRequests.length, 1);
        fuzzyCompare(windowStub.pendingRequests[0].targetMs, 0.0, 0.001);

        // Cancelling confirmation reverts checkbox and field to 3.70 ms.
        windowStub.pendingRequests[0].onRevert();
        compare(cbWrap.checked, true);
        fuzzyCompare(batchField.value, 3.7, 0.001);

        // Numeric edit does not trigger on raw typing; committing triggers confirmation.
        windowStub.pendingRequests = [];
        batchField.text = "0.00";
        compare(windowStub.pendingRequests.length, 0);
        batchField.commitBatchEdit();
        compare(windowStub.pendingRequests.length, 1);
        fuzzyCompare(windowStub.pendingRequests[0].targetMs, 0.0, 0.001);

        // Confirming applies 0.00 ms and unchecks checkbox.
        panel.syncBatchRollingShutter(0.0);
        compare(cbWrap.checked, false);
        fuzzyCompare(batchField.value, 0.0, 0.001);

        // Active queue disables batch rolling shutter editing.
        renderQueueStub.status = "active";
        compare(cbWrap.enabled, false);
        renderQueueStub.status = "stopped";
        compare(cbWrap.enabled, true);

        // Leaving batch mode hides batch field and keeps controller readout intact.
        windowStub.batchState.active = false;
        compare(batchField.visible, false);
        compare(controllerStub.readoutSetCalls, 0);

        // Single-video mode: toggling checkbox updates controller directly without confirmation dialog.
        windowStub.pendingRequests = [];
        panel.syncSingleShutterFromPreview(3.7);
        compare(cbWrap.checked, true);
        cbWrap.cb.checked = false;
        compare(windowStub.pendingRequests.length, 0);
        fuzzyCompare(controllerStub.frame_readout_time, 0.0, 0.001);
    }

    function test_full_mode_batch_numeric_only_and_confirmation() {
        const panel = createTemporaryObject(fullPanelFactory, testCase);
        verify(panel !== null);
        const advBtn = findByObjectName(panel, "fullAdvancedSection");
        const cbWrap = findByObjectName(panel, "fullRollingShutterCb");
        const sliderField = findByObjectName(panel, "fullShutterSlider");
        const batchField = findByObjectName(panel, "fullBatchShutterField");
        verify(advBtn !== null);
        verify(cbWrap !== null);
        verify(sliderField !== null);
        verify(batchField !== null);

        advBtn.btn.clicked();
        windowStub.batchState.active = true;
        panel.syncBatchRollingShutter(3.7);
        compare(cbWrap.enabled, true);
        compare(cbWrap.checked, true);
        tryCompare(batchField, "visible", true, 1500);
        compare(sliderField.visible, false);
        compare(batchField.live, false);

        // Typing a new number + commit triggers confirmation; cancelling reverts.
        batchField.text = "8.50";
        compare(windowStub.pendingRequests.length, 0);
        batchField.commitBatchEdit();
        compare(windowStub.pendingRequests.length, 1);
        fuzzyCompare(windowStub.pendingRequests[0].targetMs, 8.5, 0.001);
        windowStub.pendingRequests[0].onRevert();
        fuzzyCompare(batchField.value, 3.7, 0.001);
        compare(controllerStub.readoutSetCalls, 0);
    }
}
