// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>
#![recursion_limit = "256"]

pub mod calibration;
pub mod camera_identifier;
pub mod distribution;
pub mod dng_tone_curve;
pub mod gyro_source;
pub mod imu_integration;
pub mod keyframes;
pub mod lens_profile;
pub mod lens_profile_database;
pub mod manual_camera;
pub mod niyien_lens_presets;
pub mod stabilization;
pub mod stmap;
pub mod synchronization;

pub mod filesystem;
pub mod filtering;
pub mod gyro_export;
pub mod settings;
pub mod smoothing;
pub mod zooming;

pub mod gpu;
pub mod gyro_match;
#[cfg(feature = "neuflow-ort")]
pub mod neuflow;
#[cfg(neuflow_burn_enabled)]
pub mod neuflow_burn;

pub mod batch_sync_diag;
pub mod log_context;
pub mod log_throttle;
pub mod smooth_diag;
pub mod stabilization_params;
pub mod util;
pub mod worker_priority;

use camera_identifier::CameraIdentifier;
use gpu::Buffers;
use gpu::drawing::*;
use gyro_source::{GyroSource, Quat64, TimeQuat, TimeVec};
use keyframes::*;
use lens_profile::LensProfile;
use lens_profile_database::LensProfileDatabase;
use nalgebra::Vector4;
use niyien_lens_presets::{LensGroupConfig, LensGroupStatus};
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use smoothing::Smoothing;
pub use stabilization::PixelType;
use stabilization::{ComputeParams, KernelParamsFlags, Stabilization};
use stabilization_params::{ReadoutDirection, StabilizationParams};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
};
use std::time::{Duration, Instant};
pub use wgpu::TextureFormat as WgpuTextureFormat;

use std::io::{Read, Seek};
pub use telemetry_parser;

#[cfg(feature = "opencv")]
use calibration::LensCalibrator;

lazy_static::lazy_static! {
    // Global rayon pool used by every `par_iter()` that does not pin itself to
    // another pool. Workers spawn at the resolved worker_priority level so
    // background parallelism does not starve the Qt UI thread.
    static ref THREAD_POOL: rayon::ThreadPool = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("rayon-global {}", i))
        .spawn_handler(|thread| {
            let mut b = std::thread::Builder::new();
            if let Some(name) = thread.name() {
                b = b.name(name.to_string());
            }
            b.spawn(move || {
                worker_priority::apply_to_current_thread();
                thread.run();
            })?;
            Ok(())
        })
        .build()
        .unwrap();
}

// Operation lifecycle: in-flight ops counter primitive.
//
// Long-running operations enter `OpGuard::enter` on start; the RAII Drop
// decrements the counter on every exit path including panic unwind. The
// decrement uses saturating-sub semantics so a stray double-drop cannot wrap
// the counter to `usize::MAX`.
pub struct OpGuard(Arc<AtomicUsize>);
impl OpGuard {
    pub fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, SeqCst);
        Self(counter.clone())
    }
}
impl Drop for OpGuard {
    fn drop(&mut self) {
        self.0
            .fetch_update(SeqCst, SeqCst, |v| if v == 0 { None } else { Some(v - 1) })
            .ok();
    }
}

// Monotonic counter incremented on each entry into the Max-Zoom limiter block
// (sync + async). Emitted as `seq` in the per-invocation `stab.load` snapshot
// so a reader correlates consecutive invocations within one plugin load.
static MAX_ZOOM_INVOKE_SEQ: AtomicU64 = AtomicU64::new(0);

// Returns true when no frame can possibly trigger the limiter under the
// current configuration, so the whole iteration loop (and its
// `smoothing_fov_limit_per_frame` allocation) can be skipped.
//
// The check uses the LEAST permissive per-frame zoom_limit (smallest keyframe
// value if any, else the static `max_zoom_param`), which yields the LARGEST
// per-frame fov_limit. If `min_fov >= largest_fov_limit`, then every per-frame
// `fov[i] >= fov_limit[i]` and no frame would trigger.
//
// This deviates from the optimize-stab-load-pipeline spec §4.1 wording (which
// uses the LARGEST keyframe value); the spec's direction is unsafe for clips
// where MaxZoom is keyframed across a wide range (a frame with a smaller per-
// frame zoom_limit could still trigger even when min_fov passes the largest-
// keyframe check). For non-keyframed clips — including the original Canon MXF
// bug — both forms produce the same answer. The implementation chooses the
// safe form so a keyframed clip can't silently get the wrong crop.
fn max_zoom_preskip_allows_skip(
    fovs: &[f64],
    max_zoom_param: f64,
    max_zoom_keyframes: Option<&std::collections::BTreeMap<i64, crate::keyframes::Keyframe>>,
    scaling_factor: f64,
) -> bool {
    if fovs.is_empty() || scaling_factor <= 0.0 {
        return false;
    }
    let smallest_keyframe = max_zoom_keyframes
        .and_then(|m| m.values().map(|k| k.value).reduce(f64::min))
        .filter(|v| *v > 0.0);
    let least_permissive_zoom_limit = match smallest_keyframe {
        Some(v) => v.min(max_zoom_param) / 100.0,
        None => max_zoom_param / 100.0,
    };
    if least_permissive_zoom_limit <= 0.0 {
        return false;
    }
    let largest_fov_limit = 1.0 / (least_permissive_zoom_limit * scaling_factor);
    let min_fov = fovs.iter().copied().fold(f64::INFINITY, f64::min);
    min_fov >= largest_fov_limit
}

// Single-call diagnostic snapshot emitted on each Max-Zoom limiter entry. The
// numbers reflect the limiter's own scaling_factor/fov_limit formula; the field
// list is governed by the `plugin-stab-load-coherence` spec. A reader correlates
// consecutive invocations within one plugin load by comparing `seq` values.
fn emit_max_zoom_load_snapshot(
    params: &ComputeParams,
    size: (usize, usize),
    output_size: (usize, usize),
    max_zoom_param: f64,
    scaling_factor: f64,
    max_zoom_iters: usize,
) {
    if !zooming::zoom_diag::is_enabled() { return; }
    let seq = MAX_ZOOM_INVOKE_SEQ.fetch_add(1, SeqCst) + 1;
    let h_stretch = params.lens.horizontal_stretch_normalized();
    let zoom_limit = max_zoom_param / 100.0;
    let fov_limit = if zoom_limit > 0.0 && scaling_factor > 0.0 {
        1.0 / (zoom_limit * scaling_factor)
    } else {
        f64::INFINITY
    };
    let total = params.fovs.len();
    let (mut min_fov, mut max_fov, mut above_count) = (f64::INFINITY, f64::NEG_INFINITY, 0usize);
    for fov in &params.fovs {
        if *fov < min_fov {
            min_fov = *fov;
        }
        if *fov > max_fov {
            max_fov = *fov;
        }
        if *fov < fov_limit {
            above_count += 1;
        }
    }
    log::info!(
        target: "stab.load",
        "max_zoom_entry seq={seq} size={size:?} output_size={output_size:?} h_stretch={h_stretch:.4} zoom_limit={zoom_limit:.4} scaling_factor={scaling_factor:.6} fov_limit={fov_limit:.6} min_fov={min_fov:.6} max_fov={max_fov:.6} above_count={above_count}/{total} iters_cap={max_zoom_iters}",
    );
}

// What one Max-Zoom limiter step found
#[derive(Debug, Clone, Copy, PartialEq)]
enum MaxZoomStep {
    // Frames above the limit got weaker smoothing; smoothing and zoom have to be recomputed
    Relaxed,
    // No frame is above its limit
    Converged,
    // The last relaxation didn't bring the frames any closer to the limit, or nothing is left to relax
    Stalled { frames: u32 },
}

// The Max-Zoom limiter weakens the smoothing of the frames above the limit until the zoom fits.
//
// The crop a frame needs (1 / fov) is the crop it needs with no smoothing at all (the floor, `floor_fovs`) plus
// the part the smoothing adds, and only that part can shrink. A step multiplies the smoothing limit of each frame
// above the limit by the factor that brings that part down to what the limit leaves of it, assuming
// part ~ limit^e. The exponent e is measured per frame from the frame's previous step. How fast the part falls
// differs a lot between motions: the slowest smoothing rate doesn't scale with the limit (e < 1), while the
// zero-phase passes leave little lag on steady motion so mostly curvature remains (e near 2 and above). The
// exponent grows as the smoothing weakens, so the measured one is the smaller and a step can overshoot the limit
// somewhat; a measured value below 1 counts as 1 (a lag proportional to the limit), so the near-flat response
// of strong smoothing can't send the factor towards 0. A frame's first step has nothing measured and uses the
// original rule, fov / fov_limit. The threshold schedule caps every step, so the loop still crosses the limit
// where the estimate approaches it from above.
//
// A frame whose floor is above the limit can't reach it with any smoothing; the closest it gets is the floor, so
// nothing of the part may stay and its limit factor goes to 0, no smoothing. That's where a limit just above the
// floor ends up too, so lowering the limit past the floor doesn't jump back to stronger smoothing and more zoom.
// The loop stops when a step didn't reduce how far the frames are above the limit.
struct MaxZoomLimiter {
    max_zoom_param: f64,
    scaling_factor: f64,
    floor_fovs: Vec<f64>,
    prev_excess: f64,
    // Per frame stepped last time: the smoothing's part of the crop then and the factor applied
    last_steps: BTreeMap<usize, (f64, f64)>,
}

impl MaxZoomLimiter {
    fn new(max_zoom_param: f64, scaling_factor: f64, floor_fovs: Vec<f64>) -> Self {
        Self {
            max_zoom_param,
            scaling_factor,
            floor_fovs,
            prev_excess: f64::INFINITY,
            last_steps: BTreeMap::new(),
        }
    }

    fn fov_limit(&self, params: &ComputeParams, frame: usize) -> f64 {
        let ts = crate::timestamp_at_frame(frame as i32, params.scaled_fps);
        let mut zoom_limit = params
            .keyframes
            .value_at_video_timestamp(&KeyframeType::MaxZoom, ts)
            .unwrap_or(self.max_zoom_param)
            / 100.0;

        if params.video_speed_affects_zooming_limit
            && (params.video_speed != 1.0
                || params.keyframes.is_keyframed(&KeyframeType::VideoSpeed))
        {
            let vid_speed = params
                .keyframes
                .value_at_video_timestamp(&KeyframeType::VideoSpeed, ts)
                .unwrap_or(params.video_speed)
                .abs();
            zoom_limit *= (1.0 + ((vid_speed - 1.0) / 4.0)).min(1.8);
        }

        1.0 / (zoom_limit * self.scaling_factor)
    }

    // Scans `params.fovs` and, unless the loop should stop, weakens the smoothing of the frames above the limit
    fn step(&mut self, params: &mut ComputeParams, iter: usize) -> MaxZoomStep {
        let thresholds = [0.95, 0.9, 0.85, 0.8];
        let threshold = *thresholds.get(iter).unwrap_or(thresholds.last().unwrap());

        let mut above_count: u32 = 0;
        let mut excess = 0.0;
        let mut steps = BTreeMap::new();
        for (i, fov) in params.fovs.iter().enumerate() {
            let fov_limit = self.fov_limit(params, i);
            if *fov >= fov_limit {
                continue;
            }
            above_count = above_count.saturating_add(1);
            excess += (fov_limit / *fov).ln();
            let floor = self.floor_fovs.get(i).copied().unwrap_or(f64::INFINITY);
            // The smoothing's part of the crop, and what the limit leaves of it
            let part = 1.0 / *fov - 1.0 / floor;
            if part <= 0.0 {
                // No more crop than without smoothing, weaker smoothing can't reduce it
                continue;
            }
            let allowed = (1.0 / fov_limit - 1.0 / floor).max(0.0);
            let factor = match self.last_steps.get(&i) {
                Some(&(last_part, last_factor)) => {
                    let exponent = (part / last_part).ln() / last_factor.ln();
                    (allowed / part).powf(1.0 / exponent.max(1.0))
                }
                None => *fov / fov_limit,
            };
            steps.insert(i, (part, factor.min(threshold)));
        }

        if above_count == 0 {
            return MaxZoomStep::Converged;
        }
        if steps.is_empty() || excess >= self.prev_excess {
            return MaxZoomStep::Stalled { frames: above_count };
        }
        self.prev_excess = excess;
        for (&i, &(_, factor)) in &steps {
            params.smoothing_fov_limit_per_frame[i] *= factor;
        }
        self.last_steps = steps;
        MaxZoomStep::Relaxed
    }

    // Handles a step that ends the loop
    fn stop(&self, params: &mut ComputeParams, iter: usize, step: MaxZoomStep, path: &str) {
        if iter == 0 {
            // Nothing was relaxed
            params.smoothing_fov_limit_per_frame.clear();
        }
        if let MaxZoomStep::Stalled { frames } = step {
            log::warn!(
                target: "stab",
                "Max Zoom limit unreachable{path}: {frames} frames remain above limit after {} iterations; consider raising max_zoom",
                iter + 1
            );
        }
    }
}

// Outcome of `StabilizationManager::wait_until_idle`. Callers MUST match on
// this — a `Timeout` variant means shared state mutation is unsafe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Idle,
    Timeout { remaining: usize },
}

/// Controls whether project import may resolve or open paths referenced by the
/// project payload. Existing callers retain the historical allow behavior;
/// sandboxed hosts can opt into a payload-only import with [`Deny`](Self::Deny).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExternalIoPolicy {
    #[default]
    Allow,
    Deny,
}

/// Reconcile a sensor-space (w, h) with the video's container-level rotation
/// when the value is consumed as a render/output target. `LensProfile.output_dimension`
/// is always stored in sensor space (the natural desqueezed shape of the recorded
/// frame, ignoring rotation). For 90° / 270° rotations the displayed frame has
/// width and height transposed relative to the sensor, so callers that derive a
/// render target from sensor-space dimensions must swap (w, h). 0° / 180° (or any
/// other rotation) passes through unchanged. Rotations come from container metadata
/// and are integer-valued, so exact equality on `abs()` is sufficient.
pub fn rotated_output_dim(sensor: (usize, usize), video_rotation: f64) -> (usize, usize) {
    let r = video_rotation.abs();
    if r == 90.0 || r == 270.0 {
        (sensor.1, sensor.0)
    } else {
        sensor
    }
}

fn constrained_output_size(
    input_size: (usize, usize),
    requested_size: (usize, usize),
    video_rotation: f64,
    input_stretch: (f64, f64),
) -> Option<(usize, usize)> {
    if requested_size.0 == 0 || requested_size.1 == 0 {
        return None;
    }

    let stretch_h = if input_stretch.0 > 0.01 {
        input_stretch.0
    } else {
        1.0
    };
    let stretch_v = if input_stretch.1 > 0.01 {
        input_stretch.1
    } else {
        1.0
    };

    let r = video_rotation.abs();
    let (ow, oh) = if r == 90.0 || r == 270.0 {
        (
            input_size.1 as f64 * stretch_v,
            input_size.0 as f64 * stretch_h,
        )
    } else {
        (
            input_size.0 as f64 * stretch_h,
            input_size.1 as f64 * stretch_v,
        )
    };

    let wp = requested_size.0 as f64;
    let hp = requested_size.1 as f64;
    let scale = (ow / wp).min(oh / hp);

    let mut nw = (wp * scale).round() as usize;
    let mut nh = (hp * scale).round() as usize;

    if nw % 2 != 0 {
        nw -= 1;
    }
    if nh % 2 != 0 {
        nh -= 1;
    }

    Some((nw, nh))
}

#[derive(Default, Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InputFile {
    pub url: String,
    pub project_file_url: Option<String>,
    pub image_sequence_fps: f64,
    pub image_sequence_start: i32,
    pub preset_name: Option<String>,
    pub preset_output_size: Option<(usize, usize)>,
}

#[derive(Clone)]
pub struct SyncData {
    pub rank: Vec<f32>,
    pub ratio: f64,
    pub rank_window_center_offset_ms: f64,
}
impl Default for SyncData {
    fn default() -> Self {
        Self {
            rank: vec![],
            ratio: 0.016,
            rank_window_center_offset_ms: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpticalUi {
    pub correction_enabled: bool,
    pub translation_enabled: bool,
    pub stab_enabled: bool,
    pub translation_settings: gyro_source::OpticalTranslationSettings,
}

/// Switches the optical results on or off as the panel has them. True when the correction, the residual rotation or
/// the reconstruction changed: the ones `integrate` composes
fn follow_optical_ui(gyro: &mut gyro_source::GyroSource, ui: &OpticalUi) -> bool {
    let mut changed = false;
    if let Some(c) = gyro.optical_correction.as_mut() { changed |= std::mem::replace(&mut c.enabled, ui.correction_enabled) != ui.correction_enabled; }
    if let Some(r) = gyro.optical_residual.as_mut() { changed |= std::mem::replace(&mut r.enabled, ui.correction_enabled) != ui.correction_enabled; }
    if let Some(s) = gyro.optical_stab.as_mut() { changed |= std::mem::replace(&mut s.enabled, ui.stab_enabled) != ui.stab_enabled; }
    if let Some(t) = gyro.optical_translation.as_mut() { t.enabled = ui.translation_enabled; }
    changed
}

impl Default for OpticalUi {
    fn default() -> Self {
        // New sessions use automatic parameters; older result payloads retain their manual defaults.
        Self { correction_enabled: true, translation_enabled: false, stab_enabled: false,
            translation_settings: gyro_source::OpticalTranslationSettings { auto: true, ..Default::default() } }
    }
}

#[derive(Clone)]
pub struct StabilizationManager {
    pub gyro: Arc<RwLock<GyroSource>>,
    pub lens: Arc<RwLock<LensProfile>>,
    pub smoothing: Arc<RwLock<Smoothing>>,

    pub stabilization: Arc<RwLock<Stabilization>>,

    pub pose_estimator: Arc<synchronization::PoseEstimator>,
    #[cfg(feature = "opencv")]
    pub lens_calibrator: Arc<RwLock<Option<LensCalibrator>>>,

    /// What may replace the correction: a finished analysis or refit, and `invalidate_optical_measurements`.
    pub optical_measurements: Arc<RwLock<Option<Arc<synchronization::optical_analysis::OpticalMeasurements>>>>,
    pub optical_settings: Arc<RwLock<gyro_source::OpticalCorrectionSettings>>,
    pub optical_ui: Arc<RwLock<OpticalUi>>,
    /// Another file, project or Clear moves this on: running analyses stop and their measurements are dropped.
    pub optical_generation: Arc<AtomicU64>,
    pub current_compute_id: Arc<AtomicU64>,
    pub smoothing_checksum: Arc<AtomicU64>,
    pub zooming_checksum: Arc<AtomicU64>,
    pub prevent_recompute: Arc<AtomicBool>,
    pub smoothing_invalidated: Arc<AtomicBool>,
    pub zooming_invalidated: Arc<AtomicBool>,
    pub undistortion_invalidated: Arc<AtomicBool>,
    pub gpu_decoding: Arc<AtomicBool>,

    pub camera_id: Arc<RwLock<Option<CameraIdentifier>>>,
    pub lens_profile_db: Arc<RwLock<LensProfileDatabase>>,

    pub input_file: Arc<RwLock<InputFile>>,

    pub lens_group_config: Arc<RwLock<Vec<LensGroupConfig>>>,
    // Lens carried by the loaded `.gyroflow`, backing the `Now` dropdown entry.
    // Read-only as far as the panel is concerned: it never merges into
    // `lens_group_config` and is never written back to settings.
    pub project_lens: Arc<RwLock<Option<niyien_lens_presets::ProjectLens>>>,
    pub lens_group_status: Arc<RwLock<Vec<LensGroupStatus>>>,
    // Global "Manual edit" toggle for the lens group panel. Missing focal length
    // can still be filled from the group config; anamorphic replacement requires
    // this toggle — see `should_use_manual_config`.
    pub lens_group_manual_edit: Arc<AtomicBool>,
    // Snapshot of the lens profile taken the first time anamorphic is enabled, used to
    // restore the original fx/fy/cx/cy/distortion when anamorphic is switched off again.
    // Not serialized — purely runtime UI state.
    pub pre_anamorphic_backup: Arc<RwLock<Option<LensProfile>>>,

    pub keyframes: Arc<RwLock<KeyframeManager>>,

    pub params: Arc<RwLock<StabilizationParams>>,

    pub sync_data: Arc<RwLock<SyncData>>,

    // Operation lifecycle: tracks the number of long-running operations
    // currently executing. New state-mutating ops MUST call `wait_until_idle`
    // before mutating shared state. Each long op holds an `OpGuard` so the
    // counter self-decrements on every exit (including panic).
    pub in_flight_count: Arc<AtomicUsize>,
    // Bumped whenever cached GPU bindings (OpenCL D3D11 shares / wgpu wrappers
    // / per-render-thread thread_locals) become stale because the underlying
    // video URL changed. Render threads compare per-thread last-seen epoch and
    // self-clear their thread_local caches when they diverge.
    pub gpu_epoch: Arc<AtomicU64>,
    // Monotonic ms timestamp (since process start) of the last GPU invalidation
    // request that actually fired. Used by `request_gpu_invalidation` to
    // coalesce back-to-back requests that would otherwise trigger redundant
    // d3d11 / wgpu resource reinit within the same QML/MDK transition window
    // (see Bug 2 / DXGI 0x887a0005 root cause). Sentinel value 0 means
    // "never fired"; first fire stores `now.max(1)` so subsequent deltas are
    // always computed from a real timestamp.
    pub last_gpu_invalidation_ms: Arc<AtomicU64>,
    // Holds the OpGuard for the in-flight video load across the full
    // QML → MDK async → load_telemetry chain (see
    // video-load-lifecycle-guard change). do_load writes Some(guard) when
    // the mutation block runs; load_telemetry's `finished` callback takes
    // the guard on the main-video path so `in_flight_count` only decrements
    // after telemetry is committed and `telemetry_loaded` has been emitted.
    // Error paths (e.g. MDK metadata fail) call
    // `Controller::abort_pending_video_load` to drain the guard; the
    // invalid-media-timing path in `load_telemetry` releases it inline.
    // The paired `Instant` records park time so
    // `try_break_stale_video_load_guard` can force-release a guard leaked
    // by any path not covered above (stale-guard circuit breaker).
    //
    // NOTE: it is intentional that this is independent of `in_flight_count`
    // itself — replacing the inner Some(_) with a new guard during a
    // second load_video raced against the first is safe because the
    // previous OpGuard's Drop fires automatically, keeping the counter
    // consistent. The Mutex is for concurrent reader/writer arbitration
    // between QML do_load (write) and load_telemetry::finished (take).
    pub video_load_guard: Arc<Mutex<Option<(OpGuard, Instant)>>>,
}

impl Default for StabilizationManager {
    fn default() -> Self {
        util::init_telemetry_parser();
        Self {
            smoothing: Arc::new(RwLock::new(Smoothing::default())),

            params: Arc::new(RwLock::new(StabilizationParams::default())),

            stabilization: Arc::new(RwLock::new(Stabilization::default())),
            gyro: Arc::new(RwLock::new(GyroSource::new())),
            lens: Arc::new(RwLock::new(LensProfile::default())),

            optical_measurements: Arc::new(RwLock::new(None)),
            optical_settings: Arc::new(RwLock::new(Default::default())),
            optical_ui: Arc::new(RwLock::new(Default::default())),
            optical_generation: Arc::new(AtomicU64::new(0)),
            current_compute_id: Arc::new(AtomicU64::new(0)),
            smoothing_checksum: Arc::new(AtomicU64::new(0)),
            zooming_checksum: Arc::new(AtomicU64::new(0)),
            prevent_recompute: Arc::new(AtomicBool::new(false)),
            smoothing_invalidated: Arc::new(AtomicBool::new(false)),
            zooming_invalidated: Arc::new(AtomicBool::new(false)),
            undistortion_invalidated: Arc::new(AtomicBool::new(false)),

            gpu_decoding: Arc::new(AtomicBool::new(settings::get_bool("gpudecode", true))),

            pose_estimator: Arc::new(synchronization::PoseEstimator::default()),

            lens_profile_db: Arc::new(RwLock::new(LensProfileDatabase::default())),

            input_file: Arc::new(RwLock::new(InputFile::default())),
            lens_group_config: Arc::new(RwLock::new({
                // Restore persisted per-group lens configs (focal length, anamorphic, manual flag)
                // so user-made settings survive across sessions.
                let stored = settings::get_str("lens_group_configs_v1", "");
                if stored.is_empty() {
                    niyien_lens_presets::default_lens_group_configs()
                } else {
                    niyien_lens_presets::lens_group_configs_from_json(&stored)
                }
            })),
            project_lens: Arc::new(RwLock::new(None)),
            lens_group_status: Arc::new(RwLock::new(
                niyien_lens_presets::default_lens_group_statuses(),
            )),
            lens_group_manual_edit: Arc::new(AtomicBool::new(settings::get_bool(
                "lens_group_manual_edit",
                false,
            ))),
            pre_anamorphic_backup: Arc::new(RwLock::new(None)),

            #[cfg(feature = "opencv")]
            lens_calibrator: Arc::new(RwLock::new(None)),

            keyframes: Arc::new(RwLock::new(KeyframeManager::new())),

            camera_id: Arc::new(RwLock::new(None)),

            sync_data: Arc::new(RwLock::new(SyncData::default())),

            in_flight_count: Arc::new(AtomicUsize::new(0)),
            gpu_epoch: Arc::new(AtomicU64::new(0)),
            last_gpu_invalidation_ms: Arc::new(AtomicU64::new(0)),
            video_load_guard: Arc::new(Mutex::new(None)),
        }
    }
}

// Resolved once per process from env `GYROFLOW_GPU_INVALIDATE_COALESCE_MS`.
// Default 1000 ms; value 0 disables coalescing (every request fires).
static GPU_INVALIDATE_COALESCE_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
static GPU_INVALIDATE_COALESCE_LOGGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
// Monotonic anchor for `last_gpu_invalidation_ms`. Initialized on first call,
// not at literal process start; only deltas matter, so this is fine.
static GPU_INVALIDATE_TIME_ANCHOR: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn gpu_invalidate_coalesce_ms() -> u64 {
    let value = *GPU_INVALIDATE_COALESCE_MS.get_or_init(|| {
        match std::env::var("GYROFLOW_GPU_INVALIDATE_COALESCE_MS") {
            Ok(raw) if !raw.is_empty() => match raw.parse::<u64>() {
                Ok(v) => v,
                Err(_) => {
                    log::warn!(
                        target: "lifecycle",
                        "GYROFLOW_GPU_INVALIDATE_COALESCE_MS={} invalid, using default 1000",
                        raw
                    );
                    1000
                }
            },
            _ => 1000,
        }
    });
    if GPU_INVALIDATE_COALESCE_LOGGED.set(()).is_ok() {
        let source = if std::env::var("GYROFLOW_GPU_INVALIDATE_COALESCE_MS")
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            "env"
        } else {
            "default"
        };
        log::info!(
            target: "lifecycle",
            "gpu_invalidate_coalesce_ms resolved={} source={}",
            value, source
        );
    }
    value
}

fn gpu_invalidate_now_ms() -> u64 {
    let anchor = *GPU_INVALIDATE_TIME_ANCHOR.get_or_init(Instant::now);
    anchor.elapsed().as_millis() as u64
}

// Grace period (ms) between bumping `gpu_epoch` and actually dropping the
// taken OpenCL / wgpu wrappers on a background thread. Render threads observe
// the new epoch on their next vsync frame (see
// `controller.rs::onProcessTexture` §8b) and self-clear thread_local LRUs;
// this delay gives any mid-dispatch frame time to bail out before the
// underlying GPU runtime is torn down on Drop. Closes the load_video →
// request_gpu_invalidation AV window observed on Windows / OpenCL when a
// new `.gyroflow` is dragged in while a prior project's stab render is
// actively in flight.
//
// Default 50 ms (≥3 frames at 60 Hz). `0` runs the Drop synchronously on
// the caller thread, matching the pre-change behaviour for A/B diagnostic.
// Clamped to [0, 1000] to keep the worker thread short-lived.
static GPU_INVALIDATE_DROP_DELAY_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
static GPU_INVALIDATE_DROP_DELAY_LOGGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn gpu_invalidate_drop_delay_ms() -> u64 {
    let value = *GPU_INVALIDATE_DROP_DELAY_MS.get_or_init(|| {
        match std::env::var("GYROFLOW_GPU_INVALIDATE_DROP_DELAY_MS") {
            Ok(raw) if !raw.is_empty() => match raw.parse::<u64>() {
                Ok(v) if v <= 1000 => v,
                Ok(v) => {
                    log::warn!(
                        target: "lifecycle",
                        "GYROFLOW_GPU_INVALIDATE_DROP_DELAY_MS={} > 1000ms cap, using 1000",
                        v
                    );
                    1000
                }
                Err(_) => {
                    log::warn!(
                        target: "lifecycle",
                        "GYROFLOW_GPU_INVALIDATE_DROP_DELAY_MS={} invalid, using default 50",
                        raw
                    );
                    50
                }
            },
            _ => 50,
        }
    });
    if GPU_INVALIDATE_DROP_DELAY_LOGGED.set(()).is_ok() {
        let source = if std::env::var("GYROFLOW_GPU_INVALIDATE_DROP_DELAY_MS")
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            "env"
        } else {
            "default"
        };
        log::info!(
            target: "lifecycle",
            "gpu_invalidate_drop_delay_ms resolved={} source={}",
            value,
            source
        );
    }
    value
}

// Bug 2 / Bug 1 master kill switch. Set `GYROFLOW_VIDEO_LOAD_GUARD=0` to
// disable the extended-lifecycle OpGuard hold (do_load drops the guard
// inline as in the c623a548 baseline) and the QML video_loading_in_progress
// gate is never flipped to true. Useful for A/B diagnostic against the
// pre-change behavior.
static VIDEO_LOAD_GUARD_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static VIDEO_LOAD_GUARD_LOGGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

pub fn video_load_guard_enabled() -> bool {
    let enabled = *VIDEO_LOAD_GUARD_ENABLED.get_or_init(|| {
        match std::env::var("GYROFLOW_VIDEO_LOAD_GUARD") {
            Ok(raw) => {
                let trimmed = raw.trim();
                !(trimmed == "0"
                    || trimmed.eq_ignore_ascii_case("off")
                    || trimmed.eq_ignore_ascii_case("false"))
            }
            Err(_) => true,
        }
    });
    if VIDEO_LOAD_GUARD_LOGGED.set(()).is_ok() {
        let source = if std::env::var("GYROFLOW_VIDEO_LOAD_GUARD")
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            "env"
        } else {
            "default"
        };
        log::info!(
            target: "lifecycle",
            "video_load_guard_enabled resolved={} source={}",
            enabled, source
        );
    }
    enabled
}

// Stale-guard circuit breaker threshold (seconds). A video-load guard parked
// longer than this is considered leaked and may be force-released at a
// wait-timeout site (`try_break_stale_video_load_guard`). `0` disables the
// breaker entirely (a leaked guard is then never force-released). Legitimate
// hold time is MDK metadata + telemetry parse, which can reach 30s+ on large
// files — the 60s default keeps a wide margin above that.
static VIDEO_LOAD_GUARD_STALE_S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
static VIDEO_LOAD_GUARD_STALE_LOGGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

pub fn video_load_guard_stale_secs() -> u64 {
    let value = *VIDEO_LOAD_GUARD_STALE_S.get_or_init(|| {
        match std::env::var("GYROFLOW_VIDEO_LOAD_GUARD_STALE_S") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(v) => v,
                Err(_) => {
                    log::warn!(
                        target: "lifecycle",
                        "GYROFLOW_VIDEO_LOAD_GUARD_STALE_S invalid ({}), falling back to 60",
                        raw
                    );
                    60
                }
            },
            Err(_) => 60,
        }
    });
    if VIDEO_LOAD_GUARD_STALE_LOGGED.set(()).is_ok() {
        let source = if std::env::var("GYROFLOW_VIDEO_LOAD_GUARD_STALE_S")
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            "env"
        } else {
            "default"
        };
        log::info!(
            target: "lifecycle",
            "video_load_guard_stale_s resolved={} source={}",
            value, source
        );
    }
    value
}

fn populate_lens_metadata_fields(
    lens: &mut LensProfile,
    md: &gyro_source::FileMetadata,
    size: (usize, usize),
) {
    if let Some(ref cam_id) = md.camera_identifier {
        if lens.camera_brand.is_empty() {
            lens.camera_brand = cam_id.brand.clone();
        }
        if lens.camera_model.is_empty() {
            lens.camera_model = cam_id.model.clone();
        }
        if lens.lens_model.is_empty() {
            lens.lens_model = cam_id.lens_model.clone();
        }
        if lens.camera_setting.is_empty() {
            lens.camera_setting = cam_id.camera_setting.clone();
        }
        if lens.focal_length.is_none() {
            lens.focal_length = cam_id.focal_length;
        }
    } else if let Some(detected) = md.detected_source.as_deref() {
        let parts: Vec<&str> = detected.splitn(2, ' ').collect();
        if lens.camera_brand.is_empty() {
            lens.camera_brand = parts.first().unwrap_or(&"").to_string();
        }
        if lens.camera_model.is_empty() {
            lens.camera_model = parts.get(1).unwrap_or(&"").to_string();
        }
    }

    if let Some(first_lp) = md.lens_params.values().next() {
        if lens.focal_length.is_none() {
            lens.focal_length = first_lp.focal_length.map(|v| v as f64);
        }
    }
    if lens.fisheye_params.camera_matrix.is_empty() {
        if let Some(pfl) = md.lens_params.values().find_map(|params| params.pixel_focal_length) {
            lens.fisheye_params.camera_matrix = vec![
                [pfl.0 as f64, 0.0, size.0 as f64 / 2.0],
                [0.0, pfl.1 as f64, size.1 as f64 / 2.0],
                [0.0, 0.0, 1.0],
            ];
        }
    }

    if lens.calib_dimension.w == 0 || lens.calib_dimension.h == 0 {
        lens.calib_dimension = crate::lens_profile::Dimensions {
            w: size.0,
            h: size.1,
        };
    }
    if lens.orig_dimension.w == 0 || lens.orig_dimension.h == 0 {
        lens.orig_dimension = crate::lens_profile::Dimensions {
            w: size.0,
            h: size.1,
        };
    }

    if lens.calibrated_by.is_empty() {
        lens.calibrated_by = "NiYien".to_string();
    }
    let sanitized_readout_time = md.frame_readout_time.filter(|v| v.is_finite());
    if lens
        .frame_readout_time
        .map(|v| v.is_finite())
        .unwrap_or(false)
        == false
    {
        lens.frame_readout_time = sanitized_readout_time;
    }
    if lens.frame_readout_direction.is_none() && sanitized_readout_time.is_some() {
        lens.frame_readout_direction = Some(md.frame_readout_direction);
    }
    lens.official = true;
}

fn build_synthetic_lens_profile(
    md: &gyro_source::FileMetadata,
    size: (usize, usize),
) -> LensProfile {
    let mut lens = LensProfile::default();
    populate_lens_metadata_fields(&mut lens, md, size);
    if lens.fisheye_params.camera_matrix.is_empty() {
        if let Some(profile) = niyien_lens_presets::build_lens_profile(md, size, None, Some(&lens), None) {
            return profile;
        }
    }
    lens
}

fn apply_effective_frame_rate(params: &mut StabilizationParams, effective_fps: f64) -> bool {
    if !effective_fps.is_finite()
        || effective_fps <= 0.0
        || !params.fps.is_finite()
        || params.fps <= 0.0
    {
        params.set_fps_scale(None);
        return false;
    }

    // Only apply fps_scale when it indicates real slow-motion (overcranked)
    // playback (record_fps > playback_fps, e.g. 40->24 scale=1.667,
    // 60->24 scale=2.5). The 1.3 threshold admits genuine overcrank such as
    // the common RED KOMODO 40->24 mode: its internal IMU is timestamped in
    // recording time, so without scaling the gyro only covers
    // playback_fps/record_fps = 60% of the playback timeline (the orientation
    // graph stops ~60% across and the tail freezes). NTSC micro-adjustments
    // (e.g. 30/29.97 ≈ 1.001) are still rejected because some cameras (e.g.
    // Fujifilm X-H2S, no internal IMU) emit a bogus RecordFrameRate=30 tag
    // against a true 29.97 container, which would otherwise drag the gyro
    // timeline by 0.1% and break sync on external IMU. Note: 30->24 (1.25)
    // stays below the threshold and is left unscaled.
    let scale = effective_fps / params.fps;
    if scale > 1.3 {
        params.set_fps_scale(Some(scale));
    } else {
        params.set_fps_scale(None);
    }
    true
}

impl StabilizationManager {
    // §8a Layer A + epoch bump, with coalescing of back-to-back requests.
    // Clears the GPU wrappers held on the Stabilization struct AND increments
    // `gpu_epoch` so render threads see the change on their next frame and
    // self-clear their thread_local CACHED_OPENCL / CACHED_WGPU LRUs. MUST be
    // called after MDK setUrl, so the render thread sees the new texture
    // handle when it re-initializes.
    //
    // Within `GYROFLOW_GPU_INVALIDATE_COALESCE_MS` (default 1000 ms) of a
    // previous fire, subsequent calls are no-ops with a coalesced log line.
    // This prevents the double-setUrl race during a video-load-during-load
    // sequence from triggering DXGI device-removed (Bug 2 / 0x887a0005).
    // `try_write` is used so we never block the QML thread; if the stab
    // RwLock is busy, the epoch is still bumped and the render thread will
    // self-clear on the next frame.
    pub fn request_gpu_invalidation(&self) {
        let now = gpu_invalidate_now_ms();
        let window = gpu_invalidate_coalesce_ms();
        let last = self.last_gpu_invalidation_ms.load(SeqCst);
        let elapsed = now.saturating_sub(last);
        let fire = last == 0 || window == 0 || elapsed >= window;
        if !fire {
            log::info!(
                target: "lifecycle",
                "gpu_invalidation_coalesced prev_ms_ago={} window_ms={}",
                elapsed,
                window
            );
            return;
        }
        let drop_delay_ms = gpu_invalidate_drop_delay_ms();

        // Step 1: bump `gpu_epoch` FIRST, BEFORE we touch the underlying
        // GPU wrappers. Render threads observe `gpu_epoch` at the top of
        // every frame (see `controller.rs::onProcessTexture` §8b) and call
        // `clear_caller_thread_gpu_caches` when it advances. Bumping here
        // first means the render thread sees the new epoch on its next
        // frame BEFORE the OpenCL / wgpu runtime is destroyed.
        //
        // Pre-change ordering bumped the epoch AFTER the synchronous Drop
        // inside `invalidate_gpu_bindings`, leaving a window where the
        // render thread could be mid-frame holding stale handles when the
        // GPU runtime got torn down — STATUS_ACCESS_VIOLATION on the next
        // dispatch (load_video AV observed 2026-05-27 on OpenCL).
        let prev_epoch = self.gpu_epoch.fetch_add(1, SeqCst);
        // Store at least 1 so the "never fired" sentinel (0) is consumed even
        // when `now` happens to also be 0 (sub-millisecond after anchor init).
        self.last_gpu_invalidation_ms.store(now.max(1), SeqCst);

        // Step 2: take the GPU wrappers out under try_write (non-blocking).
        // `take_gpu_bindings` resets non-GPU state (initialized_backend,
        // next_backend, stab_data) synchronously and returns the moved-out
        // wrappers for deferred Drop. If try_write fails (render thread
        // holds the read lock right now) we skip the take entirely; the
        // epoch bump above is the safety net — the render thread will
        // clear its thread_local LRU on the next frame regardless.
        let (taken, stab_locked) = match self.stabilization.try_write() {
            Some(mut g) => (g.take_gpu_bindings(), false),
            None => (None, true),
        };
        let took_bindings = taken.is_some();

        // Step 3: Drop the taken wrappers off the QML thread. `drop_delay_ms`
        // is the grace window the render thread has to (a) observe the new
        // gpu_epoch, (b) clear its thread_local LRU, (c) finish any
        // in-flight dispatch — before the OpenCL / wgpu Drop tears down the
        // runtime. `drop_delay_ms == 0` runs the Drop synchronously on the
        // caller thread (matches pre-change behaviour for A/B diagnostic).
        //
        // Mirrors the pre-existing `ThreadLocalWgpuCache::Drop` workaround
        // (src/core/stabilization/mod.rs:51) which already hands wgpu Drop
        // to a background thread on render-thread exit.
        if let Some(taken) = taken {
            if drop_delay_ms == 0 {
                drop(taken);
                log::info!(
                    target: "lifecycle",
                    "gpu_invalidation_drop sync (delay=0)"
                );
            } else {
                let spawn_res = std::thread::Builder::new()
                    .name("gpu-invalidate-drop".to_string())
                    .spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(drop_delay_ms));
                        drop(taken);
                        log::info!(
                            target: "lifecycle",
                            "gpu_invalidation_drop completed after {}ms",
                            drop_delay_ms
                        );
                    });
                if let Err(e) = spawn_res {
                    // Worker spawn failed — fall back to synchronous Drop
                    // so resources still get released. `taken` was moved
                    // into the closure, so this branch only logs.
                    log::warn!(
                        target: "lifecycle",
                        "gpu_invalidation_drop worker spawn failed ({e}); resources will Drop on caller (already taken)"
                    );
                }
            }
        }

        log::info!(
            target: "lifecycle",
            "gpu_invalidation_applied at_ms={} prev_ms={} window_ms={} stab_locked={} epoch={}→{} took_bindings={} drop_delay_ms={}",
            now,
            last,
            window,
            stab_locked,
            prev_epoch,
            prev_epoch + 1,
            took_bindings,
            drop_delay_ms
        );
    }

    // Legacy entry point retained for backwards compatibility with any external
    // callers (NLE plugins, etc.). Routes through `request_gpu_invalidation`
    // so the coalescing policy is applied uniformly. New code should call
    // `request_gpu_invalidation` directly.
    pub fn invalidate_gpu_bindings(&self) {
        self.request_gpu_invalidation();
    }

    // Signal cancellation to in-flight long ops, then block (polling, 20 ms
    // grain) until `in_flight_count` reaches 0 or the deadline passes. Returns
    // `WaitOutcome::Idle` on success and `WaitOutcome::Timeout { remaining }`
    // on deadline. The cancel_flag is NOT cleared on timeout — callers MUST
    // refuse to mutate shared state and surface the timeout to the user.
    //
    // The OpGuard for the calling op MUST be entered AFTER this returns
    // `Idle`, not before. Self-counting before the wait would force
    // `in_flight_count >= 1` and trigger a timeout every call.
    //
    // The default timeout is 2000 ms; callers may override via env var
    // `GYROFLOW_WAIT_IDLE_TIMEOUT_MS` (parsed at call time; parse failure or
    // absent → use the timeout passed in).
    pub fn wait_until_idle(&self, cancel_flag: &Arc<AtomicBool>, timeout: Duration) -> WaitOutcome {
        let effective_timeout = std::env::var("GYROFLOW_WAIT_IDLE_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(timeout);
        cancel_flag.store(true, SeqCst);
        let deadline = Instant::now() + effective_timeout;
        loop {
            let c = self.in_flight_count.load(SeqCst);
            if c == 0 {
                return WaitOutcome::Idle;
            }
            if Instant::now() >= deadline {
                // guard_held / guard_age_ms let incidents-log triage tell a
                // leaked video_load_guard (held, old) from a compute race
                // (not held, or freshly parked) without session logs.
                let guard_age = self
                    .video_load_guard
                    .lock()
                    .as_ref()
                    .map(|(_, parked_at)| parked_at.elapsed().as_millis() as u64);
                log::warn!(
                    target: "lifecycle",
                    "wait_until_idle timeout ({:?}) with {} ops still running guard_held={} guard_age_ms={}",
                    effective_timeout,
                    c,
                    guard_age.is_some(),
                    guard_age.map(|ms| ms.to_string()).unwrap_or_else(|| "-".into())
                );
                return WaitOutcome::Timeout { remaining: c };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // Stale-guard circuit breaker (video-load-lifecycle-refusal-hardening):
    // force-releases `video_load_guard` when it has been parked longer than
    // the configured threshold (`GYROFLOW_VIDEO_LOAD_GUARD_STALE_S`, default
    // 60s, 0 = disabled). Catch-all for leak paths not covered by the
    // explicit releases (finished callback / invalid-timing else /
    // abort_pending_video_load) — e.g. a telemetry parse panic or MDK never
    // delivering metadata. Called from wait-timeout sites only; there is
    // deliberately no background watchdog thread. Returns true when a guard
    // was force-released — the caller should retry its wait exactly once and
    // reset any QML-visible loading flag via its own queued callback.
    pub fn try_break_stale_video_load_guard(&self) -> bool {
        let threshold_s = video_load_guard_stale_secs();
        if threshold_s == 0 {
            return false;
        }
        self.try_break_stale_video_load_guard_with_threshold(Duration::from_secs(threshold_s))
    }

    // Threshold-injectable body, split out so unit tests bypass the env cache.
    pub fn try_break_stale_video_load_guard_with_threshold(&self, threshold: Duration) -> bool {
        let mut lock = self.video_load_guard.lock();
        match lock.as_ref() {
            Some((_, parked_at)) if parked_at.elapsed() >= threshold => {
                let age_ms = parked_at.elapsed().as_millis() as u64;
                *lock = None; // OpGuard Drop decrements in_flight_count
                log::error!(
                    target: "lifecycle",
                    "video_load_guard_exit reason=stale_circuit_breaker age_ms={}",
                    age_ms
                );
                true
            }
            _ => false,
        }
    }

    fn apply_effective_video_fps(&self, effective_fps: f64) -> bool {
        let mut params = self.params.write();
        if !apply_effective_frame_rate(&mut params, effective_fps) {
            return false;
        }
        self.gyro.write().init_from_params(&params);
        self.keyframes.write().timestamp_scale = params.fps_scale;
        true
    }

    pub fn apply_main_video_telemetry(
        &self,
        md: &mut gyro_source::FileMetadata,
        url: &str,
        preserve_existing_readout_if_missing: bool,
    ) {
        self.apply_telemetry_metadata(md, url, preserve_existing_readout_if_missing, true, true);
    }

    pub fn apply_main_video_telemetry_without_lens_group(
        &self,
        md: &mut gyro_source::FileMetadata,
        url: &str,
        preserve_existing_readout_if_missing: bool,
    ) {
        self.apply_telemetry_metadata(md, url, preserve_existing_readout_if_missing, false, true);
    }

    fn apply_telemetry_metadata(
        &self,
        md: &mut gyro_source::FileMetadata,
        url: &str,
        preserve_existing_readout_if_missing: bool,
        apply_lens_group: bool,
        apply_lens_profile: bool,
    ) {
        if md
            .detected_source
            .as_ref()
            .map(|v| v.starts_with("GoPro "))
            .unwrap_or_default()
            && !md.is_gyroflow_proto
        {
            // If gopro reports rolling shutter value, it already applied it, ie. the video is already corrected
            md.frame_readout_time = None;
        }

        if apply_lens_profile {
            let baseline = self.lens.read().clone();
            if let Some(profile) = self.video_lens_profile(md, url, apply_lens_group, Some(&baseline)) {
                *self.lens.write() = profile;
            }
        }

        let record_fps_applied = md
            .record_frame_rate
            .map(|record_fps| self.apply_effective_video_fps(record_fps))
            .unwrap_or(false);

        if !record_fps_applied {
            if let Some(md_fps) = md.frame_rate {
                let fps = self.params.read().fps;
                if (md_fps - fps).abs() > 1.0 {
                    self.override_video_fps(md_fps, false);
                }
            }
        } else if let Some(record_fps) = md.record_frame_rate {
            let fps = self.params.read().fps;
            log::info!(
                "[video_fps] record_fps={record_fps:.6}, playback_fps={fps:.6}, fps_scale={:?}",
                self.params.read().fps_scale
            );
        }

        let mut frame_readout_direction = md.frame_readout_direction;
        if md
            .detected_source
            .as_ref()
            .map(|v| v.starts_with("Blackmagic "))
            .unwrap_or_default()
            && !md.is_gyroflow_proto
        {
            if let Some(rot) = md.additional_data.get("rotation").and_then(|x| x.as_u64()) {
                if rot == 90 || rot == 270 {
                    log::info!("Using horizontal rolling shutter correction");
                    if rot == 90 {
                        frame_readout_direction = ReadoutDirection::RightToLeft;
                        md.imu_orientation = Some("xYz".into());
                    } else {
                        frame_readout_direction = ReadoutDirection::LeftToRight;
                        md.imu_orientation = Some("Xyz".into());
                    }
                }
                if rot == 180 {
                    frame_readout_direction = ReadoutDirection::BottomToTop;
                    md.imu_orientation = Some("YXz".into());
                }
            }
        }

        if let Some(frame_readout_time) = md.frame_readout_time.filter(|v| v.is_finite()) {
            let mut params = self.params.write();
            params.frame_readout_direction = frame_readout_direction;
            params.frame_readout_time = frame_readout_time;
        } else if !preserve_existing_readout_if_missing {
            let mut params = self.params.write();
            params.frame_readout_direction = frame_readout_direction;
            params.frame_readout_time = 0.0;
        }
    }

    fn video_lens_profile(&self, md: &gyro_source::FileMetadata, url: &str, apply_lens_group: bool, baseline: Option<&LensProfile>) -> Option<LensProfile> {
        let size = {
            let p = self.params.read();
            p.size
        };
        // Canon clips defer ALL auto lens generation to the batch senseflow apply:
        // the opencv_standard profile is held in canon_auto_lens_profile (not
        // lens_profile), and the generic synthetic build is suppressed here too, so
        // a single-video / pre-batch load stays fully bare (lens profile entirely
        // empty). Keyed on the Canon body alone (NOT keep_video_gyro): some Canon
        // clips fail to parse gyro samples (raw_imu=0) yet must still defer.
        // lens_profile is None pre-batch and Some (injected) in the batch path, and
        // the matched md there is SenseFlow, so this never fires during batch apply.
        let canon_defer_lens = md.lens_profile.is_none()
            && !md.is_gyroflow_proto
            && md
                .detected_source
                .as_deref()
                .map_or(false, |s| s.starts_with("Canon"));

        let can_build_synthetic =
            !md.lens_params.is_empty() || md.unit_pixel_focal_length.is_some();
        let mut profile = None;

        if let Some(ref lens) = md.lens_profile {
            if let Some(lens_str) = lens.as_str() {
                let mut db = self.lens_profile_db.read();
                if !db.loaded {
                    drop(db);
                    {
                        let mut db = self.lens_profile_db.write();
                        db.load_all();
                    }
                    db = self.lens_profile_db.read();
                }
                profile = db.find(lens_str).cloned();
            } else if lens.is_object() {
                let mut native = LensProfile::default();
                if native.load_from_json_value(lens).is_some() {
                    native.path_to_file = filesystem::url_to_path(url);
                    native.resolve_interpolations(&self.lens_profile_db.read());
                    profile = Some(native);
                }
            }
        }

        if canon_defer_lens {
            profile = Some(LensProfile::default());
        } else if profile.is_none() && can_build_synthetic {
            profile = Some(build_synthetic_lens_profile(md, size));
        }

        // Lens-group profile build. Pass the group config only when it should fill
        // missing focal length or apply manual-edit anamorphic; otherwise build from
        // telemetry auto focal only.
        if apply_lens_group {
            if let Some(lens_index) = niyien_lens_presets::extract_lens_index(&md.additional_data) {
                let manual_edit = self.lens_group_manual_edit.load(SeqCst);
                let group_cfg = self.lens_group_config.read().get(lens_index).cloned();
                // Main preview has no job context: the queue's per-job focal
                // override never applies here (known asymmetry, see the
                // focal-length-user-override design doc). Manual edit ON is the
                // main preview's forcing signal instead (design D10): the group
                // manual focal then overrides the telemetry auto focal.
                let cfg_for_build = group_cfg.as_ref().and_then(|cfg| {
                    niyien_lens_presets::effective_lens_group_config_for_build(
                        manual_edit,
                        manual_edit,
                        cfg,
                        md,
                    )
                });
                if let Some(group) = niyien_lens_presets::build_lens_profile(
                    md,
                    size,
                    cfg_for_build.as_ref(),
                    profile.as_ref().or(baseline),
                    None,
                ) {
                    return Some(group);
                }
            }
        }

        profile
    }

    pub fn autoload_lens_from_camera_id(&self) -> Result<bool, crate::GyroflowCoreError> {
        let has_builtin_profile = {
            let gyro = self.gyro.read();
            let file_metadata = gyro.file_metadata.read();
            file_metadata
                .lens_profile
                .as_ref()
                .map(|y| y.is_object())
                .unwrap_or_default()
        };

        let id_str = self
            .camera_id
            .read()
            .as_ref()
            .map(|v| v.get_identifier_for_autoload())
            .unwrap_or_default();
        if id_str.is_empty() || has_builtin_profile {
            return Ok(false);
        }

        let mut db = self.lens_profile_db.read();
        if !db.loaded {
            drop(db);
            {
                let mut db = self.lens_profile_db.write();
                db.load_all();
            }
            db = self.lens_profile_db.read();
        }
        if !db.contains_id(&id_str) {
            return Ok(false);
        }
        drop(db);

        self.load_lens_profile(&id_str)?;

        let (fr, frd) = {
            let lens = self.lens.read();
            (lens.frame_readout_time, lens.frame_readout_direction)
        };
        if let Some(fr) = fr {
            let mut params = self.params.write();
            params.frame_readout_time = fr.abs();
            params.frame_readout_direction = frd.unwrap_or(if fr < 0.0 {
                ReadoutDirection::BottomToTop
            } else {
                ReadoutDirection::TopToBottom
            });
        }
        Ok(true)
    }

    pub fn init_from_video_data(
        &self,
        duration_ms: f64,
        fps: f64,
        frame_count: usize,
        video_size: (usize, usize),
    ) {
        {
            let mut params = self.params.write();
            params.fps = fps;
            params.frame_count = frame_count;
            params.duration_ms = duration_ms;
            params.size = video_size;
        }
        self.pose_estimator.sync_results.write().clear();
        self.keyframes.write().clear();
    }

    fn is_gyroflow_proto_jsonl_stream<T: Read + Seek>(url: &str, stream: &mut T) -> bool {
        let filename = filesystem::get_filename(url);
        let is_jsonl_ext = filename
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
        if !is_jsonl_ext {
            return false;
        }
        let Ok(pos) = stream.stream_position() else {
            return false;
        };
        let mut buf = Vec::with_capacity(4096);
        let read_ok = stream.by_ref().take(64 * 1024).read_to_end(&mut buf).is_ok();
        let _ = stream.seek(std::io::SeekFrom::Start(pos));
        read_ok && telemetry_parser::gyroflow::GyroflowProtobuf::is_jsonl_stream(&buf)
    }

    pub fn load_gyro_data<T: Read + Seek, F: Fn(f64)>(
        &self,
        stream: &mut T,
        filesize: usize,
        url: &str,
        is_main_video: bool,
        options: &gyro_source::FileLoadOptions,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
    ) -> std::result::Result<(), GyroflowCoreError> {
        let t_total = std::time::Instant::now();
        log::info!(
            "[load_gyro_data] begin url='{}' filesize={} is_main_video={} header_only={} time_range_ms={:?}",
            url,
            filesize,
            is_main_video,
            options.header_only,
            options.time_range_ms
        );
        let proto_jsonl_override = !is_main_video
            && !options.bypass_builtin_gyro_arbitration
            && Self::is_gyroflow_proto_jsonl_stream(url, stream);
        let backup_lens_data = if !is_main_video {
            let gyro = self.gyro.read();
            let fm = gyro.file_metadata.read();
            // A main video whose own built-in gyro is the trusted motion source
            // (RED Komodo or a Sony body with embedded gyro) keeps that gyro and
            // rejects any external IMU as a motion source. Once classified this
            // way, a subsequent external IMU load is silently ignored (no clear,
            // no overwrite); only its lens metadata is taken elsewhere (batch
            // apply_match). The deep-match probe is the single sanctioned
            // exception: it loads the external IMU on explicit user request and
            // restores the built-in gyro from its snapshot afterwards.
            // Explicit GyroflowProtobuf JSONL files also override built-in video gyro.
            if fm.keep_video_gyro && options.bypass_builtin_gyro_arbitration {
                log::info!(
                    target: "sync",
                    "[deep-match] builtin-gyro arbitration bypassed for probe load: url='{}' detected_source={:?}",
                    url,
                    fm.detected_source
                );
            }
            if fm.keep_video_gyro && !options.bypass_builtin_gyro_arbitration {
                if proto_jsonl_override {
                    log::info!(
                        "[proto_arbitration] overriding built-in video gyro with GyroflowProtobuf JSONL: {url}"
                    );
                } else {
                    let is_canon = fm
                        .detected_source
                        .as_deref()
                        .map_or(false, |s| s.starts_with("Canon"));
                    let is_bmd = fm
                        .detected_source
                        .as_deref()
                        .map_or(false, |s| s.starts_with("Blackmagic"));
                    if fm.is_komodo {
                        log::info!(
                            "[red_arbitration] main video is RED Komodo, ignoring external IMU file: {url}"
                        );
                    } else if is_canon {
                        log::info!(
                            "[canon_arbitration] main video is Canon with built-in gyro, ignoring external IMU file: {url}"
                        );
                    } else if is_bmd {
                        log::info!(
                            "[bmd_arbitration] main video is Blackmagic with built-in gyro, ignoring external IMU file: {url}"
                        );
                    } else {
                        log::info!(
                            "[sony_arbitration] main video is Sony with built-in gyro, ignoring external IMU file: {url}"
                        );
                    }
                    log::info!(
                        "[load_gyro_data] end url='{}' elapsed_ms={:.1} skipped=builtin_gyro_external_imu",
                        url,
                        t_total.elapsed().as_secs_f64() * 1000.0
                    );
                    return Ok(());
                }
            }
            Some((
                fm.lens_params.clone(),
                fm.lens_positions.clone(),
                fm.lens_profile.clone(),
                fm.additional_data.get(telemetry_parser::lumix_readout::CONTEXT_KEY)
                    .map(|context| {
                        let mut snapshot = serde_json::json!({"lumix_readout":context});
                        if let Some(estimated) = fm.additional_data.get("readout_estimated") {
                            snapshot["readout_estimated"] = estimated.clone();
                        }
                        (snapshot, fm.frame_readout_time, fm.frame_readout_direction)
                    }),
            ))
        } else {
            None
        };
        {
            let params = self.params.read();
            let mut gyro = self.gyro.write();
            gyro.init_from_params(&params);
            gyro.clear();
            gyro.file_url = url.to_string();
            gyro.file_metadata = Default::default();
        }
        self.invalidate_optical_measurements();
        self.invalidate_smoothing();
        self.invalidate_zooming();

        let last_progress = std::cell::RefCell::new(std::time::Instant::now());
        let progress_cb = |p| {
            let now = std::time::Instant::now();
            if (now - *last_progress.borrow()).as_millis() > 100 {
                progress_cb(p);
                *last_progress.borrow_mut() = now;
            }
        };

        let (fps, size, frame_count) = {
            let params = self.params.read();
            (params.fps, params.size, params.frame_count)
        };
        let parse_options = gyro_source::FileLoadOptions {
            video_frames: options.video_frames.or((frame_count > 0).then_some(frame_count)),
            ..options.clone()
        };

        let cancel_flag2 = cancel_flag.clone();
        let parse_result = GyroSource::parse_telemetry_file(
            stream,
            filesize,
            &url,
            &parse_options,
            size,
            fps,
            progress_cb,
            cancel_flag2,
        );
        let mut md = match parse_result {
            Ok(md) => md,
            Err(e) => {
                log::warn!(
                    "[load_gyro_data] error url='{}' elapsed_ms={:.1} error={}",
                    url,
                    t_total.elapsed().as_secs_f64() * 1000.0,
                    e
                );
                return Err(e);
            }
        };
        if cancel_flag.load(SeqCst) { return Ok(()); }

        let is_gyroflow_proto = md.is_gyroflow_proto;
        if is_main_video {
            self.apply_main_video_telemetry(&mut md, &url, false);
        } else if is_gyroflow_proto {
            let has_proto_lens = md.lens_profile.is_some()
                || md.lens_geometry_count() > 0
                || md.unit_pixel_focal_length.is_some();
            self.apply_telemetry_metadata(&mut md, &url, true, true, has_proto_lens);
        } else {
            log::info!(
                "Not a main video, clearing {} per-frame offsets",
                md.per_frame_time_offsets.len()
            );
            md.per_frame_time_offsets.clear();
        }
        // Restore lens data from main video if external gyro file doesn't provide its own
        if let Some((backup_params, backup_positions, backup_profile, backup_readout)) = backup_lens_data {
            if md.lens_params.is_empty() {
                md.lens_params = backup_params;
            }
            if let Some((source, time, direction)) = backup_readout {
                if md.frame_readout_time.is_none() {
                    md.frame_readout_time = time;
                    md.frame_readout_direction = direction;
                    md.restore_lumix_readout_metadata(&source);
                }
            }
            if md.lens_positions.is_empty() {
                md.lens_positions = backup_positions;
            }
            if md.lens_profile.is_none() {
                md.lens_profile = backup_profile;
            }
        }
        let camera_id = md.camera_identifier.clone();
        if !cancel_flag.load(SeqCst) {
            let (
                raw_imu,
                quaternions,
                lens_params,
                lens_positions,
                creation_date_utc,
                has_accurate_timestamps,
                detected_source,
                is_komodo,
            ) = {
                let mut gyro = self.gyro.write();
                gyro.load_from_telemetry(md);
                gyro.file_load_options = options.clone();
                gyro.all_metadata = is_main_video || is_gyroflow_proto;
                let fm = gyro.file_metadata.read();
                (
                    fm.raw_imu.len(),
                    fm.quaternions.len(),
                    fm.lens_params.len(),
                    fm.lens_positions.len(),
                    fm.creation_date_utc.clone(),
                    fm.has_accurate_timestamps,
                    fm.detected_source.clone(),
                    fm.is_komodo,
                )
            };
            log::info!(
                "[load_gyro_data] end url='{}' elapsed_ms={:.1} canceled=false raw_imu={} quats={} lens_params={} lens_positions={} creation_date_utc={:?} accurate_ts={} detected={:?} is_komodo={}",
                url,
                t_total.elapsed().as_secs_f64() * 1000.0,
                raw_imu,
                quaternions,
                lens_params,
                lens_positions,
                creation_date_utc,
                has_accurate_timestamps,
                detected_source,
                is_komodo
            );

            // Canon intrinsic frame timing is activated by batch senseflow apply
            // (render_queue apply_match), without an additional fixed offset.
            // Single-video loads stay bare. The proxy<->CRM display
            // anchor (video_display_anchor_us) is a separate, orthogonal mechanism
            // and is unaffected.
        } else {
            log::info!(
                "[load_gyro_data] end url='{}' elapsed_ms={:.1} canceled=true",
                url,
                t_total.elapsed().as_secs_f64() * 1000.0
            );
        }

        if !cancel_flag.load(SeqCst) {
            if is_main_video || camera_id.is_some() {
                *self.camera_id.write() = camera_id;
            }
        }
        Ok(())
    }

    pub fn load_lens_profile(&self, url: &str) -> Result<(), crate::GyroflowCoreError> {
        let url = if (url.starts_with('/')
            || url.starts_with('\\')
            || (url.len() > 3 && &url[1..2] == ":"))
            && !url.contains("://")
            && !url.starts_with('{')
        {
            crate::filesystem::path_to_url(url)
        } else {
            url.to_owned()
        };
        let db = self.lens_profile_db.read();
        let (result, from_db) = if let Some(lens) = db.get_by_id(&url) {
            *self.lens.write() = lens.clone();
            (Ok(()), true)
        } else if url.starts_with('{') {
            (self.lens.write().load_from_data(&url), false)
        } else {
            (self.lens.write().load_from_file(&url), false)
        };
        let (width, height, aspect, id, fps) = {
            let params = self.params.read();
            (
                params.size.0,
                params.size.1,
                ((params.size.0 * 100) as f64 / params.size.1.max(1) as f64).round() as u32,
                self.camera_id
                    .read()
                    .as_ref()
                    .map(|x| x.get_identifier_for_autoload())
                    .unwrap_or_default(),
                (params.fps * 100.0).round() as i32,
            )
        };

        let mut lens = self.lens.write();

        // Check if the lens profile needs to be swapped for vertical
        let lens_aspect_swapped = ((lens.calib_dimension.h * 100) as f64
            / lens.calib_dimension.w.max(1) as f64)
            .round() as u32;
        if (width == lens.calib_dimension.h && height == lens.calib_dimension.w)
            || lens_aspect_swapped == aspect
        {
            log::info!(
                "Lens profile swapped from {}x{} to {}x{} to match the video aspect",
                lens.calib_dimension.w,
                lens.calib_dimension.h,
                lens.calib_dimension.h,
                lens.calib_dimension.w
            );
            *lens = lens.swapped();
        }

        let matching = lens.get_all_matching_profiles();
        if matching.len() > 1 {
            let mut found = false;
            if !id.is_empty() && lens.identifier == id {
                found = true;
            }
            // Find best match for:
            if !found {
                // 1. Identifier
                for x in &matching {
                    if !id.is_empty() && x.identifier == id {
                        *lens = x.clone();
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                // 2. Resolution and fps
                for x in &matching {
                    if width == x.calib_dimension.w
                        && height == x.calib_dimension.h
                        && fps == (x.fps * 100.0).round() as i32
                    {
                        *lens = x.clone();
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                // 3. Aspect ratio and fps
                for x in &matching {
                    let a = ((x.calib_dimension.w * 100) as f64 / x.calib_dimension.h.max(1) as f64)
                        .round() as u32;
                    if a == aspect && fps == (x.fps * 100.0).round() as i32 {
                        *lens = x.clone();
                        break;
                    }
                }
            }
            if !found {
                // 4. Resolution
                for x in &matching {
                    if width == x.calib_dimension.w && height == x.calib_dimension.h {
                        *lens = x.clone();
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                // 5. Aspect ratio
                for x in &matching {
                    let a = ((x.calib_dimension.w * 100) as f64 / x.calib_dimension.h.max(1) as f64)
                        .round() as u32;
                    if a == aspect {
                        *lens = x.clone();
                        break;
                    }
                }
            }
        }
        if !from_db {
            lens.resolve_interpolations(&db);
        }
        result
    }

    pub fn init_size(&self) {
        let (w, h, ow, oh) = {
            let params = self.params.read();
            (
                params.size.0,
                params.size.1,
                params.output_size.0,
                params.output_size.1,
            )
        };

        if w > 0 && ow > 0 && h > 0 && oh > 0 {
            {
                let mut stab = self.stabilization.write();
                stab.init_size((w, h), (ow, oh));
            }
            self.lens.write().optimal_fov = None;

            // Refresh compute_params so FrameTransform uses the new output_size /
            // lens.camera_matrix when sampling (otherwise the preview keeps sampling
            // against stale cx/cy after anamorphic squeezes the output dimension).
            let compute_params = stabilization::ComputeParams::from_manager(self);
            self.stabilization
                .write()
                .set_compute_params(compute_params);

            self.invalidate_smoothing();
        }
    }

    pub fn set_size(&self, width: usize, height: usize) {
        {
            let mut params = self.params.write();
            params.size = (width, height);
        }
        self.init_size();
    }
    pub fn set_output_size(&self, width: usize, height: usize) -> bool {
        if width > 0 && height > 0 {
            let input_stretch = {
                let lens = self.lens.read();
                (lens.horizontal_stretch_normalized(), lens.vertical_stretch_normalized())
            };
            let params = self.params.upgradable_read();
            let output_size = constrained_output_size(
                params.size,
                (width, height),
                params.video_rotation as f64,
                input_stretch,
            )
            .unwrap_or_default();

            if params.output_size != output_size {
                {
                    let mut params = RwLockUpgradableReadGuard::upgrade(params);
                    params.output_size = output_size;
                }
                self.init_size();

                return true;
            }
        }
        false
    }

    fn apply_focal_length_smoothing(
        params: &mut ComputeParams,
        stabilization_params: &RwLock<StabilizationParams>,
    ) {
        let (enabled, max_zoom_rate) = {
            let sp = stabilization_params.read();
            (
                sp.focal_length_smoothing_enabled,
                sp.focal_length_max_zoom_rate,
            )
        };
        // The base curve evaluates the projection for every frame (a third of a second per minute of 60 fps footage),
        // and a recompute is requested on every slider change, so it's reused while nothing it depends on changed:
        // the file and its lens metadata, the lens profile and the video geometry. The settings (the delay, the rate
        // limit, whether smoothing is on) and the trim only act on the curves derived from it, in O(frames), so
        // none of them is part of the key and a change of theirs never repeats the sweep
        use crate::smoothing::focal_length::{compute_base_curve, derive_curves};
        let base_key = {
            use std::hash::Hasher;
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let gyro = params.gyro.read();
            let md = gyro.file_metadata.read();
            h.write(gyro.file_url.as_bytes());
            h.write_usize(md.lens_params.len());
            h.write_usize(md.lens_positions.len());
            h.write_u64(md.digital_zoom.unwrap_or_default().to_bits());
            h.write_u64(params.lens.get_checksum());
            h.write_usize(params.width);
            h.write_usize(params.height);
            h.write_u64(params.scaled_fps.to_bits());
            h.write_usize(params.frame_count);
            h.finish()
        };
        let derive = |base: &[f64]| {
            derive_curves(
                base,
                params.lens_metadata_delay_frames,
                enabled,
                max_zoom_rate,
                params.scaled_fps,
                &params.trim_ranges,
            )
        };
        let cached = {
            let sp = stabilization_params.read();
            (sp.focal_length_base_key == base_key).then(|| derive(&sp.focal_length_base))
        };
        let (base, (focal_lengths, smoothed)) = match cached {
            Some(curves) => (None, curves),
            None => {
                let base = compute_base_curve(params);
                let curves = derive(&base);
                (Some(base), curves)
            }
        };

        params.focal_length_smoothing_enabled = enabled && !smoothed.is_empty();
        params.focal_length_max_zoom_rate = max_zoom_rate;
        params.focal_lengths = focal_lengths.clone();
        params.smoothed_focal_lengths = smoothed.clone();

        let mut sp = stabilization_params.write();
        sp.focal_lengths = focal_lengths;
        sp.smoothed_focal_lengths = smoothed;
        if let Some(base) = base {
            sp.focal_length_base = base;
            sp.focal_length_base_key = base_key;
        }
    }

    pub fn recompute_adaptive_zoom_static(
        compute_params: &ComputeParams,
        params: &RwLock<StabilizationParams>,
    ) -> (Vec<f64>, Vec<f64>, BTreeMap<i64, Vec<(f64, f64)>>) {
        let (frames, fps, method) = {
            let params = params.read();
            (
                params.frame_count,
                params.get_scaled_fps(),
                params.adaptive_zoom_method,
            )
        };
        let timestamps = (0..frames)
            .map(|i| (i, i as f64 * 1000.0 / fps))
            .collect::<Vec<(usize, f64)>>();

        zooming::calculate_fovs(compute_params, &timestamps, method.into())
    }
    // The fovs the zoom needs with no smoothing at all, the floor the Max-Zoom limiter relaxes towards (see
    // `MaxZoomLimiter`). Horizon lock stays, weaker smoothing doesn't remove it. Translation stabilization is left
    // out: its crop doesn't follow the smoothing, and a lower floor only makes the limiter's steps more cautious
    fn max_zoom_floor_fovs(
        compute_params: &ComputeParams,
        gyro: &RwLock<GyroSource>,
        horizon_lock: smoothing::horizon::HorizonLock,
        params: &RwLock<StabilizationParams>,
    ) -> Vec<f64> {
        let floor_gyro = {
            let gyro = gyro.read();
            let (quats, max_angles) = gyro.recompute_smoothness(
                &smoothing::none::None::default(),
                horizon_lock,
                compute_params,
            );
            let mut floor_gyro = gyro.clone();
            floor_gyro.smoothed_quaternions = quats;
            floor_gyro.max_angles = max_angles;
            floor_gyro
        };
        let mut floor_params = compute_params.clone();
        floor_params.gyro = Arc::new(RwLock::new(floor_gyro));
        floor_params.apply_optical_translation = false;
        Self::recompute_adaptive_zoom_static(&floor_params, params).0
    }
    pub fn recompute_adaptive_zoom(&self) {
        let mut params = stabilization::ComputeParams::from_manager(self);
        params.calculate_smoothing_geometry(self.smoothing.read().current_id() == smoothing::OPTIMAL_ID);
        let generation = self.optical_generation.load(SeqCst);
        if !Self::refresh_translation_for_zoom(&mut params, &self.optical_ui,
            &|| self.optical_generation.load(SeqCst) != generation) { return; }

        Self::apply_focal_length_smoothing(&mut params, &self.params);

        let lens_fov_adjustment = params.lens.optimal_fov.unwrap_or(1.0);
        let (fovs, minimal_fovs, debug_points) =
            Self::recompute_adaptive_zoom_static(&params, &self.params);
        params.fovs = fovs;
        params.minimal_fovs = minimal_fovs;

        let (max_zoom_param, max_zoom_max, max_zoom_iters, scaling_factor, size, output_size) = {
            let mut stab_params = self.params.write();
            stab_params.set_fovs(
                params.fovs.clone(),
                lens_fov_adjustment,
                params.lens.horizontal_stretch_normalized(),
            );
            stab_params.minimal_fovs = params.minimal_fovs.clone();
            stab_params.zooming_debug_points = debug_points;
            (
                stab_params.max_zoom.unwrap_or(0.0),
                params
                    .keyframes
                    .get_keyframes(&KeyframeType::MaxZoom)
                    .map(|x| {
                        x.iter()
                            .map(|x| x.1.value)
                            .max_by(|a, b| a.total_cmp(b))
                            .unwrap_or(stab_params.max_zoom.unwrap_or(0.0))
                    })
                    .unwrap_or(stab_params.max_zoom.unwrap_or(0.0)),
                stab_params.max_zoom_iterations,
                // Effective input width: matches set_fovs above so the Max-Zoom
                // limiter's fov_limit threshold tracks the same display crop.
                (stab_params.size.0 as f64 * params.lens.horizontal_stretch_normalized().max(1.0))
                    / stab_params.output_size.0.max(1) as f64,
                stab_params.size,
                stab_params.output_size,
            )
        };

        // Max zoom
        if max_zoom_max > 50.0 && max_zoom_iters > 0 {
            emit_max_zoom_load_snapshot(
                &params,
                size,
                output_size,
                max_zoom_param,
                scaling_factor,
                max_zoom_iters,
            );
            // §4 pre-skip: avoid the per-frame Vec allocation, the smoothness
            // pass, and the adaptive-zoom recompute if no frame would ever
            // trigger the limiter. Falls through to the loop body when even a
            // single frame is below the largest per-frame fov_limit. The diag
            // dump below still runs so GYROFLOW_SMOOTH_DIAG users see the pass.
            let do_max_zoom_loop = !max_zoom_preskip_allows_skip(
                &params.fovs,
                max_zoom_param,
                params.keyframes.get_keyframes(&KeyframeType::MaxZoom),
                scaling_factor,
            );
            if !do_max_zoom_loop && zooming::zoom_diag::is_enabled() {
                log::debug!(
                    target: "stab",
                    "Max Zoom pre-skip: no frame exceeds per-frame fov_limit (zoom_param={max_zoom_param} scaling_factor={scaling_factor}), skipping loop"
                );
            }
            if do_max_zoom_loop {
                params.smoothing_fov_limit_per_frame.clear();
                for _ in params.fovs.iter() {
                    params.smoothing_fov_limit_per_frame.push(1.0);
                }
                let floor_fovs = Self::max_zoom_floor_fovs(
                    &params,
                    &self.gyro,
                    self.smoothing.read().horizon_lock.clone(),
                    &self.params,
                );
                let mut limiter = MaxZoomLimiter::new(max_zoom_param, scaling_factor, floor_fovs);
                for iter in 0..max_zoom_iters {
                    let step = limiter.step(&mut params, iter);
                    if step != MaxZoomStep::Relaxed {
                        limiter.stop(&mut params, iter, step, "");
                        break;
                    }

                    // Smoothing
                    {
                        let smoothing = self.smoothing.read();
                        let horizon_lock = smoothing.horizon_lock.clone();

                        let (quats, max_angles) = self.gyro.read().recompute_smoothness(
                            smoothing.current().as_ref(),
                            horizon_lock,
                            &params,
                        );
                        let mut gyro = self.gyro.write();
                        gyro.max_angles = max_angles;
                        gyro.smoothed_quaternions = quats;
                    }

                    Self::apply_focal_length_smoothing(&mut params, &self.params);
                    if !Self::refresh_translation_for_zoom(&mut params, &self.optical_ui,
                        &|| self.optical_generation.load(SeqCst) != generation) { return; }
                    // Zooming
                    let lens_fov_adjustment = params.lens.optimal_fov.unwrap_or(1.0);
                    let (fovs, minimal_fovs, debug_points) =
                        Self::recompute_adaptive_zoom_static(&params, &self.params);
                    params.fovs = fovs;
                    params.minimal_fovs = minimal_fovs;
                    {
                        let mut stab_params = self.params.write();
                        stab_params.set_fovs(
                            params.fovs.clone(),
                            lens_fov_adjustment,
                            params.lens.horizontal_stretch_normalized(),
                        );
                        stab_params.minimal_fovs = params.minimal_fovs.clone();
                        stab_params.zooming_debug_points = debug_points;
                    }
                }
            } // end §4 pre-skip guard
        }

        if params.apply_fixed_zoom() {
            self.params.write().set_fovs(params.fovs.clone(), lens_fov_adjustment, params.lens.horizontal_stretch_normalized());
        }

        // Smoothing diagnostics dump (gated by GYROFLOW_SMOOTH_DIAG=1).
        // Snapshot per-frame q_raw / q_smooth / fov pairs and forward to the
        // diag module after dropping all read locks so heavy quaternion math
        // does not block writers.
        if crate::smooth_diag::is_enabled() {
            let gyro = self.gyro.read();
            let stab_params = self.params.read();
            let smoothing = self.smoothing.read();

            let frame_count = stab_params.frame_count;
            let fps = stab_params.get_scaled_fps();

            let mut ts_ms = Vec::with_capacity(frame_count);
            let mut q_raw_v = Vec::with_capacity(frame_count);
            let mut q_smooth_v = Vec::with_capacity(frame_count);
            let mut fovs_pairs = Vec::with_capacity(frame_count);

            // Use interpolated lookup helpers that handle gyro-vs-video time offset
            // and interpolate between adjacent gyro samples — exact key match on the
            // raw BTreeMap would almost always miss (gyro at ~200 Hz vs video frame ts).
            //
            // IMPORTANT: gyro.smoothed_quaternions stores the correction rotation
            // q_smooth.inverse() * q_raw (see gyro_source/mod.rs:1683-1688), NOT the
            // absolute smoothed pose. Reconstruct the absolute q_smooth so that the
            // dump's delta = q_raw.inverse() * q_smooth_abs reflects the actual
            // virtual-camera deviation rather than q_raw's own absolute angle.
            for i in 0..frame_count {
                let ts_video_ms = i as f64 * 1000.0 / fps;
                let qr = gyro.org_quat_at_timestamp(ts_video_ms);
                let correction = gyro.smoothed_quat_at_timestamp(ts_video_ms);
                let qs = qr * correction.inverse();
                ts_ms.push(ts_video_ms);
                q_raw_v.push((qr.w, qr.i, qr.j, qr.k));
                q_smooth_v.push((qs.w, qs.i, qs.j, qs.k));
                let fov_final = stab_params.fovs.get(i).copied().unwrap_or(1.0);
                let fov_baseline = stab_params
                    .minimal_fovs
                    .get(i)
                    .copied()
                    .unwrap_or(fov_final);
                fovs_pairs.push((fov_baseline, fov_final));
            }

            let smoothing_meta = crate::smooth_diag::SmoothingMeta {
                method: smoothing.current().get_name(),
                method_id: smoothing.current_id(),
                params_json: smoothing.current().get_parameters_json(),
                adaptive_zoom_window: stab_params.adaptive_zoom_window,
                zoom_method: match stab_params.adaptive_zoom_method {
                    0 => "GaussianFilter".into(),
                    1 => "EnvelopeFollower".into(),
                    n => format!("Unknown({n})"),
                },
                max_zoom_pct: stab_params.max_zoom.unwrap_or(0.0),
                max_zoom_iterations: stab_params.max_zoom_iterations,
            };

            let url = self.input_file.read().url.clone();
            let path_basename = std::path::Path::new(&url)
                .file_name()
                .and_then(|n| n.to_str().map(String::from))
                .unwrap_or_default();

            let video_meta = crate::smooth_diag::VideoMeta {
                path_basename,
                duration_ms: stab_params.get_scaled_duration_ms(),
                frame_count,
                fps,
                width: stab_params.size.0,
                height: stab_params.size.1,
                gyro_sample_rate_hz: 0.0, // optional — reader can derive from quaternions count
            };

            drop(gyro);
            drop(stab_params);
            drop(smoothing);

            crate::smooth_diag::record_session(
                &ts_ms,
                &q_raw_v,
                &q_smooth_v,
                &fovs_pairs,
                &smoothing_meta,
                &video_meta,
            );
        }
    }

    pub fn recompute_smoothness(&self) {
        let mut params = stabilization::ComputeParams::from_manager(self);
        params.calculate_smoothing_geometry(self.smoothing.read().current_id() == smoothing::OPTIMAL_ID);

        let smoothing = self.smoothing.read();
        let horizon_lock = smoothing.horizon_lock.clone();

        let (quats, max_angles) = self.gyro.read().recompute_smoothness(
            smoothing.current().as_ref(),
            horizon_lock,
            &params,
        );
        let mut gyro = self.gyro.write();
        gyro.max_angles = max_angles;
        gyro.smoothed_quaternions = quats;
    }

    pub fn recompute_undistortion(&self) {
        let params = stabilization::ComputeParams::from_manager(self);
        self.stabilization.write().set_compute_params(params);
    }

    pub fn recompute_blocking(&self) {
        let optical_generation = self.optical_generation.load(SeqCst);
        self.refresh_optical_correction();
        crate::smooth_diag::init_session();
        if !smooth_blocking_gate_enabled() {
            self.recompute_smoothness();
            self.recompute_adaptive_zoom();
            self.recompute_undistortion();
            crate::smooth_diag::flush_and_close();
            return;
        }

        // Gated path: same checksum criteria as recompute_threaded, with the
        // lazy `*_invalidated` flags honored as force triggers (and cleared
        // when the corresponding leg actually runs). The ledger atomics are
        // shared with the threaded path so neither redoes the other's work.
        let gyro_checksum = self.gyro.read().get_checksum();
        let mut compute_params = ComputeParams::from_manager(self);
        compute_params.calculate_smoothing_geometry(self.smoothing.read().current_id() == smoothing::OPTIMAL_ID);
        Self::apply_focal_length_smoothing(&mut compute_params, &self.params);
        let run_smoothing = self.smoothing_invalidated.load(SeqCst)
            || self.smoothing.read().get_state_checksum(gyro_checksum, &compute_params)
                != self.smoothing_checksum.load(SeqCst);
        let timing = stabilization::timing_enabled();
        let mut smoothing_ms = 0.0f64;
        if run_smoothing {
            let t = timing.then(std::time::Instant::now);
            self.recompute_smoothness();
            smoothing_ms = t.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            self.smoothing_invalidated.store(false, SeqCst);
        }
        // Publish the ledger only if gyro didn't change under us mid-run;
        // a mid-run mutation stores 0 so the next recompute can't skip.
        let gyro_checksum_after = self.gyro.read().get_checksum();
        let ledger = if gyro_checksum_after == gyro_checksum {
            self.smoothing.read().get_state_checksum(gyro_checksum, &compute_params)
        } else {
            0
        };
        self.smoothing_checksum.store(ledger, SeqCst);

        if !Self::refresh_translation_for_zoom(&mut compute_params, &self.optical_ui,
            &|| self.optical_generation.load(SeqCst) != optical_generation) { return; }

        let zoom_checksum = zooming::get_checksum(&compute_params, ledger);
        let run_zoom = run_smoothing
            || self.zooming_invalidated.load(SeqCst)
            || zoom_checksum != self.zooming_checksum.load(SeqCst);
        let mut zoom_ms = 0.0f64;
        if run_zoom {
            let t = timing.then(std::time::Instant::now);
            self.recompute_adaptive_zoom();
            zoom_ms = t.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            self.zooming_invalidated.store(false, SeqCst);
            // Max Zoom can change the retained path and rebuild translation again.
            compute_params.optical_translation_checksum = self.gyro.read().optical_translation.as_ref().map_or(0, |t| t.checksum());
            self.zooming_checksum.store(zooming::get_checksum(&compute_params, ledger), SeqCst);
        }
        // Undistortion stays unconditional: it's the cheap leg and keeps
        // callers that write params directly (fov, lens_correction_amount,
        // background, ...) correct without any checksum coverage.
        self.recompute_undistortion();
        self.undistortion_invalidated.store(false, SeqCst);

        if timing { ::log::info!(
            target: "stab.timing",
            "recompute_blocking smoothing_ms={:.1} zoom_ms={:.1} quats={} frames={} gated_smoothing={} gated_zoom={}",
            smoothing_ms,
            zoom_ms,
            self.gyro.read().quaternions.len(),
            self.params.read().frame_count,
            if run_smoothing { "run" } else { "skip" },
            if run_zoom { "run" } else { "skip" },
        ); }
        crate::smooth_diag::flush_and_close();
    }

    pub fn invalidate_ongoing_computations(&self) {
        self.current_compute_id.store(fastrand::u64(..), SeqCst);
    }

    pub fn recompute_threaded<F: Fn((u64, bool)) + Send + Sync + Clone + 'static>(
        &self,
        cb: F,
    ) -> u64 {
        self.refresh_optical_correction();
        //self.recompute_smoothness();
        //self.recompute_adaptive_zoom();
        let mut params = stabilization::ComputeParams::from_manager(self);
        params.calculate_smoothing_geometry(self.smoothing.read().current_id() == smoothing::OPTIMAL_ID);

        let smoothing = self.smoothing.clone();
        let stabilization_params = self.params.clone();
        let gyro = self.gyro.clone();

        let compute_id = fastrand::u64(..);
        self.current_compute_id.store(compute_id, SeqCst);

        let mut gyro_checksum = gyro.read().get_checksum();

        let prevent_recompute = self.prevent_recompute.clone();
        let current_compute_id = self.current_compute_id.clone();
        let smoothing_checksum = self.smoothing_checksum.clone();
        let zooming_checksum = self.zooming_checksum.clone();

        let stabilization = self.stabilization.clone();
        let optical_ui = self.optical_ui.clone();
        let optical_generation = self.optical_generation.clone();
        let requested_generation = optical_generation.load(SeqCst);
        let in_flight_count = self.in_flight_count.clone();
        THREAD_POOL.spawn(move || {
            // §4.4 OpGuard: recompute mutates smoothing/zooming/stabilization
            // state; account for it so concurrent project-load waits.
            let _g = OpGuard::enter(&in_flight_count);
            // Locus D body span: emits batch_sync.recompute_body wall_ms on drop.
            // Wraps the full closure including early-return prevent_recompute /
            // stale-compute_id paths so all exits are accounted for.
            let _diag_recompute = batch_sync_diag::RecomputeBodySpan::new(compute_id);
            // std::thread::sleep(std::time::Duration::from_millis(20));
            if prevent_recompute.load(SeqCst) { return cb((compute_id, true)); } // we're still loading, don't recompute
            if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

            let commit = |checksum: &AtomicU64, value: u64| -> bool {
                checksum.store(value, SeqCst);
                if current_compute_id.load(SeqCst) != compute_id { checksum.store(0, SeqCst); return false; }
                true
            };

            let timing = stabilization::timing_enabled();
            let mut smoothing_ms = 0.0f64;
            let t_smoothing = timing.then(std::time::Instant::now);
            let mut smoothing_recomputed = false;
            if smoothing.read().get_state_checksum(gyro_checksum, &params) != smoothing_checksum.load(SeqCst) {
                let (mut smoothing, horizon_lock) = {
                    let lock = smoothing.read();
                    (lock.current().clone(), lock.horizon_lock.clone())
                };

                let (quats, max_angles) = gyro.read().recompute_smoothness(smoothing.as_mut(), horizon_lock, &params);

                if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }
                if gyro_checksum != gyro.read().get_checksum() { return cb((compute_id, true)); }

                {
                    let mut lib_gyro = gyro.write();
                    lib_gyro.max_angles = max_angles;
                    lib_gyro.smoothed_quaternions = quats;
                    lib_gyro.smoothing_status = smoothing.get_status_json();
                    gyro_checksum = lib_gyro.get_checksum();
                }
                smoothing_recomputed = true;
                smoothing_ms = t_smoothing.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            }
            let smoothing_state = smoothing.read().get_state_checksum(gyro_checksum, &params);
            if smoothing_recomputed && !commit(&*smoothing_checksum, smoothing_state) { return cb((compute_id, true)); }

            if !Self::refresh_translation_for_zoom(&mut params, &optical_ui, &|| current_compute_id.load(SeqCst) != compute_id
                || optical_generation.load(SeqCst) != requested_generation) {
                return cb((compute_id, true));
            }

            // Before the zoom: it accounts for the focal length compensation
            Self::apply_focal_length_smoothing(&mut params, &stabilization_params);

            if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

            let zoom_key = zooming::get_checksum(&params, smoothing_state);
            // Freshly recomputed quaternions are the plain smoothing output, and the max zoom folds its limit back into
            // them inside the zoom pass, so a smoothing recompute needs the zoom pass again even when the zoom key still
            // matches the last commit: a run killed inside the max-zoom iterations leaves that key committed next to
            // quaternions that no longer carry the limit
            let t_zoom = timing.then(std::time::Instant::now);
            let zoom_ran = smoothing_recomputed || zoom_key != zooming_checksum.load(SeqCst);
            if zoom_ran {
                let (fovs, minimal_fovs, debug_points) = Self::recompute_adaptive_zoom_static(&params, &stabilization_params);
                params.fovs = fovs;
                params.minimal_fovs = minimal_fovs;

                if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

                let (max_zoom_param, max_zoom_max, max_zoom_iters, scaling_factor, size, output_size) = {
                    let mut stab_params = stabilization_params.write();
                    stab_params.set_fovs(params.fovs.clone(), params.lens.optimal_fov.unwrap_or(1.0), params.lens.horizontal_stretch_normalized());
                    stab_params.minimal_fovs = params.minimal_fovs.clone();
                    stab_params.zooming_debug_points = debug_points;
                    (
                        stab_params.max_zoom.unwrap_or(0.0),
                        params.keyframes.get_keyframes(&KeyframeType::MaxZoom).map(|x| x.iter().map(|x| x.1.value).max_by(|a, b| a.total_cmp(b)).unwrap_or(stab_params.max_zoom.unwrap_or(0.0))).unwrap_or(stab_params.max_zoom.unwrap_or(0.0)),
                        stab_params.max_zoom_iterations,
                        // Effective input width: matches set_fovs above so the Max-Zoom
                        // limiter's fov_limit threshold tracks the same display crop.
                        (stab_params.size.0 as f64 * params.lens.horizontal_stretch_normalized().max(1.0)) / stab_params.output_size.0.max(1) as f64,
                        stab_params.size,
                        stab_params.output_size,
                    )
                };

                // Max zoom
                if max_zoom_max > 50.0 && max_zoom_iters > 0 {
                    emit_max_zoom_load_snapshot(
                        &params,
                        size,
                        output_size,
                        max_zoom_param,
                        scaling_factor,
                        max_zoom_iters,
                    );
                    // §4 pre-skip (async path mirror of recompute_adaptive_zoom).
                    let do_max_zoom_loop = !max_zoom_preskip_allows_skip(
                        &params.fovs,
                        max_zoom_param,
                        params.keyframes.get_keyframes(&KeyframeType::MaxZoom),
                        scaling_factor,
                    );
                    if !do_max_zoom_loop && zooming::zoom_diag::is_enabled() {
                        log::debug!(
                            target: "stab",
                            "Max Zoom pre-skip (async): no frame exceeds per-frame fov_limit (zoom_param={max_zoom_param} scaling_factor={scaling_factor}), skipping loop"
                        );
                    }
                    if do_max_zoom_loop {
                    // The iterations rewrite the quaternions with the zoom limit folded in, and the fovs along with them.
                    // Until they finish, neither is the state its key describes, so a run killed in here has to redo both
                    smoothing_checksum.store(0, SeqCst);
                    zooming_checksum.store(0, SeqCst);

                    params.smoothing_fov_limit_per_frame.clear();
                    for _ in params.fovs.iter() {
                        params.smoothing_fov_limit_per_frame.push(1.0);
                    }
                    let horizon_lock = smoothing.read().horizon_lock.clone();
                    let floor_fovs = Self::max_zoom_floor_fovs(&params, &gyro, horizon_lock, &stabilization_params);
                    if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }
                    let mut limiter = MaxZoomLimiter::new(max_zoom_param, scaling_factor, floor_fovs);
                    for iter in 0..max_zoom_iters {
                        let step = limiter.step(&mut params, iter);
                        if step != MaxZoomStep::Relaxed {
                            limiter.stop(&mut params, iter, step, " (async)");
                            break;
                        }

                        if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

                        // Smoothing
                        let (mut smoothing, horizon_lock) = {
                            let lock = smoothing.read();
                            (lock.current().clone(), lock.horizon_lock.clone())
                        };
                        let (quats, max_angles) = gyro.read().recompute_smoothness(smoothing.as_mut(), horizon_lock, &params);

                        if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

                        {
                            let mut lib_gyro = gyro.write();
                            lib_gyro.max_angles = max_angles;
                            lib_gyro.smoothed_quaternions = quats;
                            lib_gyro.smoothing_status = smoothing.get_status_json();
                        }

                        // The focal length curves don't change within max-zoom iterations:
                        // settings and raw metadata are the same, so the outer apply is reused

                        if !Self::refresh_translation_for_zoom(&mut params, &optical_ui, &|| current_compute_id.load(SeqCst) != compute_id
                            || optical_generation.load(SeqCst) != requested_generation) {
                            return cb((compute_id, true));
                        }

                        let (fovs, minimal_fovs, debug_points) = Self::recompute_adaptive_zoom_static(&params, &stabilization_params);
                        params.fovs = fovs;
                        params.minimal_fovs = minimal_fovs;

                        if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

                        {
                            let mut stab_params = stabilization_params.write();
                            stab_params.set_fovs(params.fovs.clone(), params.lens.optimal_fov.unwrap_or(1.0), params.lens.horizontal_stretch_normalized());
                            stab_params.minimal_fovs = params.minimal_fovs.clone();
                            stab_params.zooming_debug_points = debug_points;
                        }
                    }
                    } // end §4 pre-skip guard (async)

                    // The quaternions are final again (zoom limit folded in), which is what the smoothing key describes
                    if !commit(&*smoothing_checksum, smoothing_state) { return cb((compute_id, true)); }
                }

                if params.apply_fixed_zoom() {
                    stabilization_params.write().set_fovs(params.fovs.clone(), params.lens.optimal_fov.unwrap_or(1.0), params.lens.horizontal_stretch_normalized());
                }
                if !commit(&*zooming_checksum, zooming::get_checksum(&params, smoothing_state)) { return cb((compute_id, true)); }
            }
            if timing { ::log::info!(
                target: "stab.timing",
                "recompute_threaded smoothing_ms={:.1} zoom_ms={:.1} quats={} frames={} gated_smoothing={} gated_zoom={}",
                smoothing_ms,
                if zoom_ran { t_zoom.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0) } else { 0.0 },
                gyro.read().quaternions.len(),
                params.frame_count,
                if smoothing_recomputed { "run" } else { "skip" },
                if zoom_ran { "run" } else { "skip" },
            ); }

            if current_compute_id.load(SeqCst) != compute_id { return cb((compute_id, true)); }

            stabilization.write().set_compute_params(params);

            cb((compute_id, false));
        });
        compute_id
    }

    pub fn get_features_pixels(
        &self,
        timestamp_us: i64,
        size: (usize, usize),
    ) -> Option<Vec<(i32, i32)>> {
        // (x, y, alpha)
        let mut ret = None;
        use crate::util::MapClosest;
        use synchronization::OpticalFlowTrait;

        if let Some(l) = self.pose_estimator.sync_results.try_read() {
            if let Some(entry) = l.get_closest(&timestamp_us, 2000) {
                // closest within 2ms
                let ratio = size.1 as f32 / entry.frame_size.1.max(1) as f32;
                for pt in entry.of_method.features() {
                    if ret.is_none() {
                        // Only allocate if we actually have any points
                        ret = Some(Vec::with_capacity(2048));
                    }
                    ret.as_mut()
                        .unwrap()
                        .push(((pt.0 * ratio) as i32, (pt.1 * ratio) as i32));
                }
            }
        }
        ret
    }
    pub fn get_opticalflow_pixels(
        &self,
        timestamp_us: i64,
        num_frames: usize,
        size: (usize, usize),
    ) -> Option<Vec<(i32, i32, usize)>> {
        // (x, y, alpha)
        let mut ret = None;
        for i in 0..num_frames {
            match self
                .pose_estimator
                .get_of_lines_for_timestamp(&timestamp_us, i, 1.0, 1, false)
            {
                (Some(lines), Some(frame_size)) => {
                    let ratio = size.1 as f32 / frame_size.1.max(1) as f32;
                    lines
                        .0
                        .1
                        .into_iter()
                        .zip(lines.1.1.into_iter())
                        .for_each(|(p1, p2)| {
                            if ret.is_none() {
                                // Only allocate if we actually have any points
                                ret = Some(Vec::with_capacity(2048));
                            }
                            let line = line_drawing::Bresenham::new(
                                ((p1.0 * ratio) as isize, (p1.1 * ratio) as isize),
                                ((p2.0 * ratio) as isize, (p2.1 * ratio) as isize),
                            );
                            for point in line {
                                ret.as_mut()
                                    .unwrap()
                                    .push((point.0 as i32, point.1 as i32, i));
                            }
                        });
                }
                _ => {}
            }
        }
        ret
    }

    pub fn draw_overlays(&self, drawing: &mut DrawCanvas, timestamp_us: i64) {
        drawing.clear();

        if let Some(p) = self.params.try_read() {
            let y_inverted = p.framebuffer_inverted;
            let size = p.size;
            let frame =
                frame_at_timestamp(timestamp_us as f64 / 1000.0, p.get_scaled_fps()) as usize; // used only to draw features and OF

            if p.show_optical_flow {
                let num_frames = if p.of_method == 2 || p.of_method == 3 || p.of_method == 4 {
                    1
                } else {
                    3
                };
                if let Some(pxs) = self.get_opticalflow_pixels(timestamp_us, num_frames, size) {
                    for (x, y, a) in pxs {
                        let a = Alpha::from(a as u8);
                        drawing.put_pixel(x, y, Color::Yellow, a, Stage::OnInput, y_inverted, 1);
                    }
                }
            }
            if p.show_detected_features {
                if let Some(pxs) = self.get_features_pixels(timestamp_us, size) {
                    for (x, y) in pxs {
                        drawing.put_pixel(
                            x,
                            y,
                            Color::Green,
                            Alpha::Alpha100,
                            Stage::OnInput,
                            y_inverted,
                            3,
                        );
                    }
                }
            }
            #[cfg(feature = "opencv")]
            if p.is_calibrator {
                let lock = self.lens_calibrator.read();
                if let Some(ref cal) = *lock {
                    let points = cal.all_matches.read();
                    if let Some(entry) = points.get(&(frame as i32)) {
                        calibration::drawing::draw_chessboard_corners(
                            cal.width,
                            cal.height,
                            p.size.0,
                            p.size.1,
                            drawing,
                            (cal.columns, cal.rows),
                            &entry.points,
                            true,
                            y_inverted,
                        );
                    }
                }
            }
            if !p.zooming_debug_points.is_empty() {
                if let Some((_, points)) =
                    p.zooming_debug_points.range(timestamp_us - 1000..).next()
                {
                    for i in 0..points.len() {
                        // Same total zoom as FrameTransform::at_timestamp: the polygon is measured at fov = 1
                        let mut fov = ((p.fov + if p.fov_overview { 1.0 } else { 0.0 })
                            * p.fovs.get(frame).unwrap_or(&1.0))
                        .max(0.0001);
                        fov *= p.size.0 as f64 / p.output_size.0.max(1) as f64;
                        fov *= smoothing::focal_length::compensation(
                            &p.focal_lengths,
                            &p.smoothed_focal_lengths,
                            p.focal_length_smoothing_enabled,
                            frame,
                        );
                        let mut pt = points[i];
                        let width_ratio = p.size.0 as f64 / p.output_size.0 as f64;
                        let height_ratio = p.size.1 as f64 / p.output_size.1 as f64;
                        pt = (pt.0 - 0.5, pt.1 - 0.5);
                        pt = (pt.0 / fov * width_ratio, pt.1 / fov * height_ratio);
                        pt = (pt.0 + 0.5, pt.1 + 0.5);
                        if pt.0 >= 0.0 && pt.1 >= 0.0 {
                            drawing.put_pixel(
                                (pt.0 * p.output_size.0 as f64) as i32,
                                (pt.1 * p.output_size.1 as f64) as i32,
                                Color::Red,
                                Alpha::Alpha100,
                                Stage::OnOutput,
                                y_inverted,
                                4,
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn process_pixels<T: PixelType>(
        &self,
        mut timestamp_us: i64,
        frame: Option<usize>,
        buffers: &mut Buffers,
    ) -> Result<stabilization::ProcessedInfo, GyroflowCoreError> {
        if let gpu::BufferSource::Cpu { buffer } = &buffers.input.data {
            if buffer.is_empty() {
                return Err(GyroflowCoreError::InputBufferEmpty);
            }
        }
        if let gpu::BufferSource::Cpu { buffer } = &buffers.output.data {
            if buffer.is_empty() {
                return Err(GyroflowCoreError::OutputBufferEmpty);
            }
        }

        let (offset, fps) = {
            let params = self.params.read();
            (params.frame_offset, params.fps)
        };
        let frame = frame.map(|x| (x as i32 + offset).max(0) as usize);
        timestamp_us += (offset as f64 / fps * 1000000.0).round() as i64;

        if let Some(scale) = self.params.read().fps_scale {
            timestamp_us = (timestamp_us as f64 / scale).round() as i64;
        }

        if self.smoothing_invalidated.load(SeqCst) {
            self.recompute_smoothness();
            self.smoothing_invalidated.store(false, SeqCst);
        }
        if self.zooming_invalidated.load(SeqCst) {
            self.recompute_adaptive_zoom();
            self.zooming_invalidated.store(false, SeqCst);
        }
        if self.undistortion_invalidated.load(SeqCst) {
            self.recompute_undistortion();
            self.undistortion_invalidated.store(false, SeqCst);
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if gpu::cuda_native::has_host_stream(buffers) {
            let mut undist = self.stabilization.try_write_for(std::time::Duration::from_secs(30))
                .ok_or(GyroflowCoreError::Unknown)?;
            self.draw_overlays(&mut undist.drawing, timestamp_us);
            if let Some(info) = undist.try_process_cuda::<T>(timestamp_us, frame, buffers) {
                return Ok(info);
            }
            // Legacy backends do not consume the host's non-default stream.
            // Establish input readiness before initializing or calling them.
            gpu::cuda_native::wait_for_host_stream().map_err(|error| {
                log::error!("Cannot safely fall back after native CUDA failure: {error}");
                GyroflowCoreError::Unknown
            })?;
        }

        let (use_cache, hash, current_hash, has_pending_device) = {
            let stab = self.stabilization.read();
            (
                stab.cache_frame_transform,
                stab.get_current_checksum(buffers),
                stab.initialized_backend.get_hash(),
                stab.pending_device_change.is_some(),
            )
        };

        if use_cache || hash != current_hash || has_pending_device {
            if let Some(mut undist) = self
                .stabilization
                .try_write_for(std::time::Duration::from_millis(30000))
            {
                self.draw_overlays(&mut undist.drawing, timestamp_us);
                undist.ensure_ready_for_processing::<T>(timestamp_us, frame, buffers);
            } else {
                return Err(GyroflowCoreError::Unknown);
            }
        }

        if let Some(undist) = self
            .stabilization
            .try_read_for(std::time::Duration::from_millis(30000))
        {
            undist.process_pixels::<T>(timestamp_us, frame, buffers, None)
        } else {
            Err(GyroflowCoreError::Unknown)
        }
    }

    pub fn set_video_rotation(&self, v: f64) {
        self.params.write().video_rotation = v;
        self.invalidate_smoothing();
    }

    pub fn trim_ranges(&self) -> Vec<(f64, f64)> {
        self.params.read().trim_ranges.clone()
    }
    pub fn set_trim_ranges(&self, v: Vec<(f64, f64)>) {
        self.params.write().trim_ranges = if v.first() == Some(&(0.0, 1.0)) {
            Vec::new()
        } else {
            v
        };
        self.invalidate_smoothing();
    }

    pub fn set_of_method(&self, v: u32) {
        self.params.write().of_method = v;
        self.pose_estimator.clear();
    }
    pub fn set_show_detected_features(&self, v: bool) {
        self.params.write().show_detected_features = v;
    }
    pub fn set_show_optical_flow(&self, v: bool) {
        self.params.write().show_optical_flow = v;
    }
    pub fn set_stab_enabled(&self, v: bool) {
        self.params.write().stab_enabled = v;
    }
    pub fn set_frame_readout_time(&self, v: f64) {
        self.params.write().frame_readout_time = v;
    }
    pub fn set_frame_readout_direction(&self, v: impl Into<ReadoutDirection>) {
        self.params.write().frame_readout_direction = v.into();
    }
    pub fn set_adaptive_zoom(&self, v: f64) {
        self.params.write().adaptive_zoom_window = v;
        self.invalidate_zooming();
    }
    pub fn set_zooming_center_x(&self, v: f64) {
        self.params.write().adaptive_zoom_center_offset.0 = v;
        self.invalidate_zooming();
    }
    pub fn set_zooming_center_y(&self, v: f64) {
        self.params.write().adaptive_zoom_center_offset.1 = v;
        self.invalidate_zooming();
    }
    pub fn set_additional_rotation_x(&self, v: f64) {
        self.params.write().additional_rotation.0 = v;
        self.invalidate_smoothing();
    }
    pub fn set_additional_rotation_y(&self, v: f64) {
        self.params.write().additional_rotation.1 = v;
        self.invalidate_smoothing();
    }
    pub fn set_additional_rotation_z(&self, v: f64) {
        self.params.write().additional_rotation.2 = v;
        self.invalidate_smoothing();
    }
    pub fn set_additional_translation_x(&self, v: f64) {
        self.params.write().additional_translation.0 = v;
        self.invalidate_zooming();
    }
    pub fn set_additional_translation_y(&self, v: f64) {
        self.params.write().additional_translation.1 = v;
        self.invalidate_zooming();
    }
    pub fn set_additional_translation_z(&self, v: f64) {
        self.params.write().additional_translation.2 = v;
        self.invalidate_zooming();
    }
    pub fn set_zooming_method(&self, v: i32) {
        self.params.write().adaptive_zoom_method = v;
        self.invalidate_zooming();
    }
    pub fn set_fov(&self, v: f64) {
        self.params.write().fov = v;
    }
    pub fn set_fov_overview(&self, v: bool) {
        self.params.write().fov_overview = v;
    }
    pub fn set_show_safe_area(&self, v: bool) {
        self.params.write().show_safe_area = v;
    }
    pub fn set_lens_correction_amount(&self, v: f64) {
        self.params.write().lens_correction_amount = v;
        self.invalidate_zooming();
    }
    pub fn set_frame_offset(&self, v: i32) {
        self.params.write().frame_offset = v;
    }
    pub fn set_light_refraction_coefficient(&self, v: f64) {
        self.params.write().light_refraction_coefficient = v;
        self.invalidate_zooming();
    }
    pub fn set_background_color(&self, bg: Vector4<f32>) {
        self.params.write().background = bg;
    }
    pub fn set_background_mode(&self, v: i32) {
        self.params.write().background_mode = stabilization_params::BackgroundMode::from(v);
    }
    pub fn set_background_margin(&self, v: f64) {
        self.params.write().background_margin = v;
    }
    pub fn set_background_margin_feather(&self, v: f64) {
        self.params.write().background_margin_feather = v;
    }
    pub fn set_input_horizontal_stretch(&self, v: f64) {
        self.lens.write().set_input_horizontal_stretch_mirrored(v);
        self.invalidate_smoothing();
    }
    pub fn set_input_vertical_stretch(&self, v: f64) {
        self.lens.write().set_input_vertical_stretch_mirrored(v);
        self.invalidate_smoothing();
    }
    pub fn set_fixed_zoom(&self, fixed: bool) {
        {
            let mut params = self.params.write();
            params.fixed_zoom = fixed;
            if fixed { params.max_zoom_linked = false; }
        }
        self.invalidate_smoothing();
        self.invalidate_zooming();
    }
    pub fn set_max_zoom(&self, v: f64, iters: usize) {
        let mut params = self.params.write();
        params.max_zoom = if v > 50.0 { Some(v) } else { None };
        params.max_zoom_iterations = iters.max(1);
        params.max_zoom_linked = false;
        self.invalidate_smoothing();
    }
    pub fn set_max_zoom_iterations(&self, iters: usize) {
        self.params.write().max_zoom_iterations = iters.max(1);
        self.invalidate_smoothing();
    }

    pub fn set_video_speed(
        &self,
        v: f64,
        link_with_smoothness: bool,
        link_with_zooming: bool,
        link_with_zooming_limit: bool,
    ) {
        let mut params = self.params.write();
        params.video_speed = v;
        params.video_speed_affects_smoothing = link_with_smoothness;
        params.video_speed_affects_zooming = link_with_zooming;
        params.video_speed_affects_zooming_limit = link_with_zooming_limit;
        self.invalidate_smoothing();
    }

    pub fn disable_lens_stretch(&self, adjust_size: bool) {
        let (x_stretch, y_stretch) = {
            let lens = self.lens.read();
            (
                lens.horizontal_stretch_normalized(),
                lens.vertical_stretch_normalized(),
            )
        };
        if x_stretch != 1.0 || y_stretch != 1.0 {
            let mut size_scale = [1.0; 2];
            if adjust_size {
                let mut params = self.params.write();
                let original = params.size;
                params.size.0 = (params.size.0 as f64 * x_stretch).round() as usize;
                params.size.1 = (params.size.1 as f64 * y_stretch).round() as usize;
                size_scale = [
                    params.size.0 as f64 / original.0.max(1) as f64,
                    params.size.1 as f64 / original.1.max(1) as f64,
                ];
            }
            {
                let mut lens = self.lens.write();
                let applied = lens.applied_input_stretch();
                lens.input_stretch_applied = Some([
                    applied[0] * x_stretch,
                    applied[1] * y_stretch,
                ]);
                let previous_size_scale = lens.input_size_scale();
                lens.input_stretch_size_scale = Some([
                    previous_size_scale[0] * size_scale[0],
                    previous_size_scale[1] * size_scale[1],
                ]);
            }
        }
    }

    pub fn get_scaling_ratio(&self) -> f64 {
        let params = self.params.read();
        params.size.0 as f64 / params.output_size.0 as f64
    }
    pub fn get_min_fov(&self) -> f64 {
        self.params.read().min_fov
    }

    pub fn invalidate_smoothing(&self) {
        self.invalidate_ongoing_computations();
        self.smoothing_checksum.store(0, SeqCst);
        self.invalidate_zooming();
    }
    pub fn invalidate_zooming(&self) {
        self.invalidate_ongoing_computations();
        self.zooming_checksum.store(0, SeqCst);
    }

    pub fn invalidate_blocking_smoothing(&self) {
        self.invalidate_ongoing_computations();
        self.smoothing_invalidated.store(true, SeqCst);
        self.zooming_invalidated.store(true, SeqCst);
        self.undistortion_invalidated.store(true, SeqCst);
    }
    pub fn invalidate_blocking_zooming(&self) {
        self.invalidate_ongoing_computations();
        self.zooming_invalidated.store(true, SeqCst);
        self.undistortion_invalidated.store(true, SeqCst);
    }
    pub fn invalidate_blocking_undistortion(&self) {
        self.invalidate_ongoing_computations();
        self.undistortion_invalidated.store(true, SeqCst);
    }

    pub fn set_digital_lens_name(&self, v: String) {
        self.lens.write().digital_lens = if !v.is_empty() { Some(v.clone()) } else { None };
        #[cfg(feature = "opencv")]
        if let Some(ref mut calib) = *self.lens_calibrator.write() {
            calib.digital_lens = if !v.is_empty() { Some(v) } else { None };
        }
        self.invalidate_zooming();
    }
    pub fn set_digital_lens_param(&self, index: usize, value: f64) {
        let mut lens = self.lens.write();
        if lens.digital_lens_params.is_none() {
            lens.digital_lens_params = Some(vec![0f64; 4]);
        }
        lens.digital_lens_params.as_mut().unwrap()[index] = value;
        #[cfg(feature = "opencv")]
        if let Some(ref mut calib) = *self.lens_calibrator.write() {
            calib.digital_lens_params = lens.digital_lens_params.clone();
        }
        self.invalidate_zooming();
    }
    pub fn set_lens_is_asymmetrical(&self, v: bool) {
        self.lens.write().asymmetrical = v;
        #[cfg(feature = "opencv")]
        if let Some(ref mut calib) = *self.lens_calibrator.write() {
            calib.asymmetrical = v;
        }
        self.invalidate_zooming();
    }

    pub fn remove_offset(&self, timestamp_us: i64) {
        self.gyro.write().remove_offset(timestamp_us);
        self.keyframes.write().update_gyro(&self.gyro.read());
        self.invalidate_zooming();
    }
    pub fn set_offset(&self, timestamp_us: i64, offset_ms: f64) {
        self.gyro.write().set_offset(timestamp_us, offset_ms);
        self.keyframes.write().update_gyro(&self.gyro.read());
        self.invalidate_zooming();
    }
    pub fn clear_offsets(&self) {
        self.gyro.write().clear_offsets();
        self.keyframes.write().update_gyro(&self.gyro.read());
        self.invalidate_zooming();
    }
    pub fn offset_at_video_timestamp(&self, timestamp_us: i64) -> f64 {
        self.gyro
            .read()
            .offset_at_video_timestamp(timestamp_us as f64 / 1000.0)
    }

    pub fn set_imu_lpf(&self, lpf: f64) {
        self.gyro.write().imu_transforms.imu_lpf = lpf;
    }
    pub fn set_imu_median_filter(&self, size: i32) {
        self.gyro.write().imu_transforms.imu_mf = size;
    }
    pub fn set_optical_correction(&self, mut correction: Option<gyro_source::OpticalCorrection>) {
        if let Some(c) = &correction {
            let mut ui = self.optical_ui.write();
            ui.correction_enabled = c.enabled;
        }
        let context = correction.is_some().then(|| self.optical_context());
        #[cfg(test)]
        tests::TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| { if let Some(hook) = hook.take() { hook(); } });
        {
            let mut gyro = self.gyro.write();
            let ui = self.optical_ui.read();
            if let Some(c) = &mut correction { c.enabled = ui.correction_enabled; }
            if let Some(r) = &mut gyro.optical_residual { r.enabled = ui.correction_enabled; }
            if let Some(context) = context { gyro.optical_context = context; }
            gyro.set_optical_correction(correction);
            if let Some(s) = &mut gyro.optical_stab { s.enabled = ui.stab_enabled; }
        }
        self.recompute_gyro();
    }
    pub fn set_optical_correction_enabled(&self, enabled: bool) {
        {
            let mut ui = self.optical_ui.write();
            ui.correction_enabled = enabled;
        }
        if self.sync_optical_translation_from_ui() { self.recompute_gyro(); }
    }
    pub fn set_stab_reconstruction_enabled(&self, enabled: bool) {
        {
            let mut ui = self.optical_ui.write();
            ui.stab_enabled = enabled;
        }
        self.sync_optical_translation_from_ui();
        self.recompute_gyro();
    }
    pub fn stab_reconstruction_info(&self) -> serde_json::Value {
        let gyro = self.gyro.read();
        let ui = self.optical_ui.read();
        let s = gyro.optical_stab.as_ref();
        serde_json::json!({
            "available": s.is_some(), "enabled": s.is_some_and(|s| s.enabled), "requested": ui.stab_enabled,
            "stale": s.is_some_and(|s| s.enabled && !s.applies),
            "frames": s.map_or(0, |s| s.frames), "measured_frames": s.map_or(0, |s| s.measured_frames),
            "max_deg": s.map_or(0.0, |s| s.max_deg), "cutoff_hz": s.map_or(0.0, |s| s.cutoff_hz),
            "analyzed_without": s.is_none() && gyro.has_optical_results(),
            "has_motion": gyro.has_motion(), "ignore_file_motion": gyro.ignores_file_motion(),
        })
    }
    pub fn clear_optical_correction(&self) {
        self.invalidate_optical_measurements();
        { let mut gyro = self.gyro.write(); gyro.optical_translation = None; gyro.optical_stab = None; gyro.optical_residual = None; }
        self.set_optical_correction(None);
    }
    /// Drops the kept measurements and moves `optical_generation` on: an analysis still running stops, and a refit
    /// still running finds nothing to replace. For everything after which what they measure is for something else
    fn invalidate_optical_measurements(&self) {
        let mut kept = self.optical_measurements.write();
        self.optical_generation.fetch_add(1, SeqCst);
        *kept = None;
    }
    /// The context a correction applies in, as things are now, see `optical_analysis::context_checksum`
    fn optical_context(&self) -> u64 {
        use synchronization::optical_analysis::{ context_checksum, measurement_params };
        context_checksum(&measurement_params(self))
    }
    /// Brings the correction up to date with its context: a sync, a lens profile or a frame timing other than the ones
    /// it was measured with switches it off (and back on, when they come back), without `integrate` hearing of it. The
    /// recomputes call this; true when it switched
    pub fn refresh_optical_correction(&self) -> bool {
        {
            let gyro = self.gyro.read();
            if !gyro.has_optical_results() { return false; }
        }
        let context = self.optical_context();
        let mut gyro = self.gyro.write();
        gyro.optical_context = context;
        let translation_changed = gyro.optical_translation.as_ref().is_some_and(|t| t.applies != gyro.optical_translation_applies());
        let stab_changed = gyro.optical_stab.as_ref().is_some_and(|s| s.applies != gyro.optical_stab_applies());
        let residual_changed = gyro.optical_residual.as_ref().is_some_and(|r| r.applies != gyro.optical_residual_applies());
        if gyro.optical_correction_applies() == gyro.optical_correction_applied && !translation_changed && !stab_changed && !residual_changed { return false; }
        gyro.integrate();
        drop(gyro);
        self.invalidate_smoothing();
        true
    }
    /// See `GyroSource::set_ignore_file_motion`. True when anything changed
    pub fn set_ignore_file_motion(&self, ignore: bool) -> bool {
        let mut gyro = self.gyro.write();
        if !gyro.set_ignore_file_motion(ignore) { return false; }
        self.keyframes.write().update_gyro(&gyro);
        drop(gyro);
        self.invalidate_smoothing();
        true
    }
    /// Keeps what an analysis measured and fits the correction to it with the current settings. When what's loaded
    /// changed since the analysis started (another file, a project, Clear: `optical_generation`), they're dropped
    /// instead, as "Cancelled"
    pub fn set_optical_measurements(&self, m: synchronization::optical_analysis::OpticalMeasurements) -> Result<(), String> {
        self.set_optical_measurements_with_cancel(m, &AtomicBool::new(false))
    }
    /// Fits and keeps measurements, unless the analysis was cancelled before the commit.
    pub fn set_optical_measurements_with_cancel(&self, mut m: synchronization::optical_analysis::OpticalMeasurements, cancel_flag: &AtomicBool) -> Result<(), String> {
        let generation = m.generation;
        let cancelled = || cancel_flag.load(SeqCst) || self.optical_generation.load(SeqCst) != generation;
        if cancelled() { return Err("Cancelled".into()); }
        let mut stab_error = None;
        let reconstruction = if m.stab_requested && !m.stab_bands.is_empty() {
            let quats = {
                let mut gyro = self.gyro.read().clone();
                gyro.strip_rotation_corrections();
                gyro.quaternions
            };
            let processing_device=self.params.read().current_device;
            match synchronization::optical_analysis::solve_stab_on_device(&m, &quats, &gyro_source::StabReconConfig::resolved(), processing_device, cancelled) {
                Ok(s) => Some(s),
                Err(error) => { ::log::warn!("Failed to reconstruct in-camera stabilization: {}", error); stab_error = Some(error); None }
            }
        } else {
            if m.stab_requested { ::log::info!("No usable in-camera stabilization measurements, no reconstruction installed"); }
            None
        };
        if m.stab_requested && reconstruction.is_none() {
            return Err(stab_error.unwrap_or_else(|| "Not enough of the image could be tracked".into()));
        }
        let reconstruction_checksum = if let Some(replay) = m.translation_replay.take() {
            let reconstruction = reconstruction.as_ref().ok_or_else(|| "Not enough of the image could be tracked".to_string())?;
            m.translation_samples = replay.measure(reconstruction, &cancelled)?;
            ::log::info!("Optical translation measured after reconstruction: samples={}", m.translation_samples.len());
            reconstruction.measurement_checksum()
        } else { 0 };
        let make_translation = |m: &synchronization::optical_analysis::OpticalMeasurements| -> Result<Option<gyro_source::OpticalTranslation>, String> {
            if !(m.translation_requested && m.translation_samples.iter().any(|s| s.confidence > 0.0)) {
                if m.translation_requested { ::log::info!("No usable optical translation measurements, no translation result installed"); }
                return Ok(None);
            }
            let settings = self.optical_ui.read().translation_settings;
            let mut t = gyro_source::OpticalTranslation::new_with_cancel(m.translation_samples.clone(), settings, &cancelled)
                .ok_or_else(|| "Cancelled".to_string())?;
            t.quats_checksum = m.quats_checksum; t.context_checksum = m.context_checksum;
            t.reconstruction_checksum = reconstruction_checksum;
            // Older cores must not apply conditioned samples without their sensor-response dependency.
            if reconstruction_checksum != 0 { t.geometry_version = gyro_source::optical_translation::CONDITIONED_GEOMETRY_VERSION; }
            t.frames = m.frames; t.measured_frames = m.translation_samples.iter().filter(|s| s.confidence > 0.0).count();
            Ok(Some(t))
        };
        let translation = make_translation(&m)?;
        // A file with motion data: the correction is the residual rotation, measured once the reconstruction and the
        // translation it sits on are known, against the render they give with the current settings
        let residual = match m.residual_replay.take() {
            Some(replay) => {
                let render = {
                    let copy = self.get_cloned();
                    let ui = *self.optical_ui.read();
                    {
                        let mut gyro = copy.gyro.write();
                        gyro.optical_stab = reconstruction.clone();
                        gyro.optical_translation = translation.clone();
                        gyro.optical_correction = None;
                        gyro.optical_residual = None;
                        gyro.optical_context = self.optical_context();
                        follow_optical_ui(&mut gyro, &ui);
                    }
                    copy.recompute_gyro();
                    copy.recompute_blocking();
                    ComputeParams::from_manager(&copy)
                };
                if cancelled() { return Err("Cancelled".into()); }
                Some(replay.measure(reconstruction.as_ref(), translation.as_ref(), &render, m.quats_checksum, m.context_checksum, &cancelled)?)
            }
            None => None,
        };
        let m = Arc::new(m);
        loop {
            let settings = *self.optical_settings.read();
            // The band-fitted correction is the one of a file without motion data (or with it ignored): the analysis
            // measured the motion itself. With motion data the residual rotation takes its place
            let correction = if !m.video_base.is_empty() && residual.is_none() && (!m.stab_requested || !m.bands.is_empty()) {
                match synchronization::optical_analysis::solve(&m, &settings) {
                    Ok(c) => Some(c),
                    Err(error) if m.stab_requested => { ::log::warn!("Failed to fit optical rotation correction: {}", error); None },
                    Err(error) => return Err(error),
                }
            } else { None };
            if cancelled() { return Err("Cancelled".into()); }
            if reconstruction.is_none() && correction.is_none() && translation.is_none() && residual.is_none() {
                return Err(stab_error.unwrap_or_else(|| "Not enough of the image could be tracked".into()));
            }
            #[cfg(test)]
            tests::OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| { if let Some(hook) = hook.take() { hook(); } });
            let context = self.optical_context();
            let mut kept = self.optical_measurements.write();
            let mut gyro = self.gyro.write();
            let current_settings = self.optical_settings.read();
            if cancelled() { return Err("Cancelled".into()); }
            if *current_settings != settings { continue; }
            gyro.optical_stab = reconstruction.clone();
            gyro.optical_translation = translation.clone();
            gyro.optical_residual = residual.clone();
            *kept = Some(m.clone());
            gyro.optical_context = context;
            gyro.set_optical_correction(correction);
            follow_optical_ui(&mut gyro, &self.optical_ui.read());
            break;
        }
        self.recompute_gyro();
        self.refresh_optical_correction();
        Ok(())
    }
    /// The kept measurements, as long as the correction they gave still sits on what they were measured on: the same
    /// quaternions (uncorrected), in the same context
    fn valid_optical_measurements(&self) -> Option<Arc<synchronization::optical_analysis::OpticalMeasurements>> {
        let m = self.optical_measurements.read().clone()?;
        let gyro = self.gyro.read();
        (gyro.optical_correction.is_some() && m.quats_checksum == gyro.optical_uncorrected_checksum && m.context_checksum == gyro.optical_context).then_some(m)
    }
    pub fn set_optical_correction_per_frame(&self, value: bool) {
        let mut settings = self.optical_settings.write();
        if settings.per_frame == value { return; }
        settings.per_frame = value;
        self.optical_generation.fetch_add(1, SeqCst);
        drop(settings);
        *self.optical_measurements.write() = None;
    }
    /// Sets the strength; true when the correction should be refitted to it, see `refit_optical_correction`
    pub fn set_optical_correction_strength(&self, strength: f64) -> bool {
        let settings = { let mut s = self.optical_settings.write(); s.strength = strength.clamp(0.0, 1.0); *s };
        let differs = self.gyro.read().optical_correction.as_ref().map(|c| c.settings != settings).unwrap_or_default();
        differs && self.valid_optical_measurements().is_some()
    }
    /// Refits the correction to the kept measurements with the current settings (a fraction of a second for a long
    /// clip, so not on the UI thread). False when there's nothing to refit, or the settings moved on meanwhile. Only
    /// ever replaces the correction these very measurements gave: never one that Clear, another file or another
    /// analysis put there while it was fitting
    pub fn refit_optical_correction(&self) -> Result<bool, String> {
        let Some(m) = self.valid_optical_measurements() else { return Ok(false) };
        let settings = *self.optical_settings.read();
        let mut c = synchronization::optical_analysis::solve(&m, &settings)?;
        {
            let kept = self.optical_measurements.read();
            if !kept.as_ref().is_some_and(|k| Arc::ptr_eq(k, &m)) { return Ok(false); }
            #[cfg(test)]
            tests::OPTICAL_REFIT_BEFORE_COMMIT.with(|hook| { if let Some(hook) = hook.take() { hook(); } });
            let mut gyro = self.gyro.write();
            // Validate under the commit locks so an older fit cannot replace a newer strength.
            let current_settings = self.optical_settings.read();
            if *current_settings != settings { return Ok(false); }
            let Some(fitted) = &gyro.optical_correction else { return Ok(false) };
            c.enabled = fitted.enabled;
            gyro.set_optical_correction(Some(c));
        }
        self.recompute_gyro();
        Ok(true)
    }
    /// State of the correction measured from the video, for the UI
    pub fn optical_correction_info(&self) -> serde_json::Value {
        // Read out under the lock, which is let go of before `valid_optical_measurements` takes it again: a second read
        // of a parking_lot lock this thread holds deadlocks as soon as a writer queues up in between
        let (mut info, fitted_with) = {
            let gyro = self.gyro.read();
            let (ignore_file_motion, has_motion) = (gyro.ignores_file_motion(), gyro.has_motion());
            if let Some(r) = gyro.optical_residual.as_ref().filter(|_| gyro.optical_correction.is_none()) {
                // The residual rotation of a file with motion data: its strength is chosen by the analysis
                return serde_json::json!({
                    "available": true,
                    "enabled": r.enabled,
                    "stale": r.enabled && !r.applies,
                    "frames": r.frames,
                    "measured_frames": r.measured_frames,
                    "rms_deg": r.rms_deg,
                    "from_video": false,
                    "residual": true,
                    "sigma_deg": r.sigma_deg,
                    "tau_s": r.tau_s,
                    "scores": r.scores,
                    "ignore_file_motion": ignore_file_motion,
                    "has_motion": has_motion,
                });
            }
            match &gyro.optical_correction {
                Some(c) => (serde_json::json!({
                    "available": true,
                    "enabled": c.enabled,
                    // Enabled but not applied: measured on other quaternions (another integration method or filter) or
                    // in another context (sync, lens, frame timing) than the ones there now
                    "stale": c.enabled && !gyro.optical_correction_applied,
                    "frames": c.frames,
                    "measured_frames": c.measured_frames,
                    "rms_deg": c.rms_deg,
                    "strength": c.settings.strength,
                    // The file had no motion data: the analysis measured all of it
                    "from_video": !c.video_base.is_empty(),
                    // A correction of the motion data fitted with a strength, from before the residual rotation
                    "legacy_strength": c.video_base.is_empty(),
                    "ignore_file_motion": ignore_file_motion,
                    "has_motion": has_motion,
                }), Some(c.settings)),
                None => (serde_json::json!({ "available": false, "ignore_file_motion": ignore_file_motion, "has_motion": has_motion }), None),
            }
        };
        info["per_frame"] = self.optical_settings.read().per_frame.into();
        if let Some(settings) = fitted_with {
            // Fitted with another strength than the one set, and the measurements to refit aren't here any more (a
            // project loaded from disk keeps only the correction): only another analysis applies the new one
            let current_settings = *self.optical_settings.read();
            info["outdated"] = (settings != current_settings && self.valid_optical_measurements().is_none()).into();
        }
        info
    }

    pub fn set_translation_stabilization_enabled(&self, enabled: bool) {
        self.optical_ui.write().translation_enabled = enabled;
        if self.sync_optical_translation_from_ui() { self.recompute_gyro(); }
        self.invalidate_zooming();
    }
    pub fn set_translation_reference(&self, reference: f64) {
        self.optical_ui.write().translation_settings.reference = reference.clamp(0.0, 2.0);
        self.sync_optical_translation_from_ui();
        self.invalidate_zooming();
    }
    pub fn set_translation_smoothness(&self, seconds: f64) {
        self.optical_ui.write().translation_settings.smoothness_s = seconds.clamp(0.1, 10.0);
        self.sync_optical_translation_from_ui();
        self.invalidate_zooming();
    }
    pub fn set_translation_along_axis(&self, along_axis: bool) {
        self.optical_ui.write().translation_settings.along_axis = along_axis;
        self.sync_optical_translation_from_ui();
        self.invalidate_zooming();
    }
    pub fn set_translation_auto(&self, auto: bool) {
        self.optical_ui.write().translation_settings.auto = auto;
        self.sync_optical_translation_from_ui();
        self.invalidate_zooming();
    }
    fn sync_optical_translation_from_ui(&self) -> bool {
        #[cfg(test)]
        tests::TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| { if let Some(hook) = hook.take() { hook(); } });
        let mut gyro = self.gyro.write();
        follow_optical_ui(&mut gyro, &self.optical_ui.read())
    }

    fn refresh_translation_settings(gyro: &RwLock<GyroSource>, ui: &RwLock<OpticalUi>, cancelled: &dyn Fn() -> bool) -> bool {
        if cancelled() { return false; }
        let (mut result, old_key, settings, path, path_key) = {
            let gyro = gyro.read();
            let ui = ui.read();
            let Some(result) = &gyro.optical_translation else { return true; };
            let (path, path_key) = result.output_path(&gyro);
            if result.settings == ui.translation_settings && result.output_path_checksum == path_key { return true; }
            (result.clone(), result.content_checksum(), ui.translation_settings, path, path_key)
        };
        result.settings = settings;
        if !result.rebuild_with_output_path(gyro_source::TranslationConfig::resolved().track_age_k, &path, path_key, cancelled) { return false; }
        if cancelled() { return false; }
        let mut gyro = gyro.write();
        let ui = ui.read();
        if cancelled() || ui.translation_settings != settings { return false; }
        if result.output_path(&gyro).1 != path_key { return false; }
        let Some(current) = gyro.optical_translation.as_mut() else { return false; };
        if current.content_checksum() != old_key { return false; }
        result.enabled = current.enabled;
        result.applies = current.applies;
        *current = result;
        true
    }

    /// Rotation smoothing has finished; publish the matching translation before zoom reads it.
    fn refresh_translation_for_zoom(params: &mut ComputeParams, ui: &RwLock<OpticalUi>, cancelled: &dyn Fn() -> bool) -> bool {
        if !Self::refresh_translation_settings(&params.gyro, ui, cancelled) { return false; }
        params.optical_translation_checksum = if params.apply_optical_translation {
            params.gyro.read().optical_translation.as_ref().map_or(0, |t| t.checksum())
        } else { 0 };
        true
    }
    pub fn translation_stabilization_info(&self) -> serde_json::Value {
        let (translation, ui, analyzed_without, has_motion, ignore_file_motion) = {
            let gyro = self.gyro.read();
            (gyro.optical_translation.clone(), *self.optical_ui.read(),
                (gyro.optical_correction.is_some() || gyro.optical_residual.is_some()) && gyro.optical_translation.is_none(),
                gyro.has_motion(), gyro.ignores_file_motion())
        };
        let mut info = serde_json::json!({
            "available": translation.is_some(), "enabled": translation.as_ref().is_some_and(|t| t.enabled),
            "requested": ui.translation_enabled, "stale": translation.as_ref().is_some_and(|t| t.enabled && !t.applies),
            "frames": translation.as_ref().map_or(0, |t| t.frames),
            "measured_frames": translation.as_ref().map_or(0, |t| t.measured_frames),
            "max_shift_pct": 0.0,
            "analyzed_without": analyzed_without, "has_motion": has_motion, "ignore_file_motion": ignore_file_motion,
        });
        if let Some(t) = translation.filter(|t| t.is_active()) {
            // ComputeParams reads gyro itself, so the snapshot above must release its guard first.
            let params = ComputeParams::from_manager(self);
            let short_side = params.width.min(params.height) as f64;
            if short_side > 0.0 && params.scaled_fps > 0.0 {
                let times: Vec<_> = {
                    let gyro = params.gyro.read();
                    let md = gyro.file_metadata.read();
                    (0..params.frame_count).map(|frame| {
                        let frame_time = frame as f64 * 1000.0 / params.scaled_fps;
                        let time = frame_time + md.frame_time_offset(frame);
                        (frame_time, time, gyro.org_quat_at_timestamp(time))
                    }).collect()
                };
                let config = gyro_source::TranslationConfig::resolved();
                let mut maximum = 0.0f64;
                for (frame, (frame_time, time, source)) in times.iter().enumerate() {
                    let (mut k, ..) = stabilization::FrameTransform::get_lens_data_at_timestamp(&params, *frame_time, false);
                    stabilization::FrameTransform::dequantize_camera_matrix(&params, frame, &mut k);
                    let focal = k[(0, 0)];
                    if focal.is_finite() && focal > 0.0 {
                        maximum = maximum.max(t.camera_shift_at(source, *time, short_side, focal, false, &config).xy().norm() * focal / short_side * 100.0);
                    }
                }
                info["max_shift_pct"] = maximum.into();
            }
        }
        info
    }

    pub fn set_imu_rotation(&self, pitch_deg: f64, roll_deg: f64, yaw_deg: f64) {
        // Diagnostic for the mounting-rotation chain: records who sets what and
        // when, so a missing mounting rotation can be traced to either "never
        // set" or "set then overwritten".
        ::log::info!(
            target: "video.load",
            "set_imu_rotation pitch={} roll={} yaw={}",
            pitch_deg,
            roll_deg,
            yaw_deg
        );
        self.gyro
            .write()
            .imu_transforms
            .set_imu_rotation(pitch_deg, roll_deg, yaw_deg);
    }
    pub fn set_acc_rotation(&self, pitch_deg: f64, roll_deg: f64, yaw_deg: f64) {
        self.gyro
            .write()
            .imu_transforms
            .set_acc_rotation(pitch_deg, roll_deg, yaw_deg);
    }
    pub fn set_imu_orientation(&self, orientation: String) {
        self.gyro.write().imu_transforms.imu_orientation = Some(orientation);
    }
    pub fn set_imu_bias(&self, bx: f64, by: f64, bz: f64) {
        self.gyro.write().imu_transforms.gyro_bias = Some([bx, by, bz]);
    }
    pub fn recompute_gyro(&self) {
        self.gyro.write().apply_transforms();
        self.invalidate_smoothing();
    }
    pub fn set_sync_lpf(&self, lpf: f64) {
        let params = self.params.read();
        self.pose_estimator.lowpass_filter(lpf, params.fps);
    }

    pub fn set_lens_param(&self, param: &str, value: f64) {
        let mut lens = self.lens.write();
        // Bounds guards, one per target field. These used to be a single `&&`
        // chain covering both fields, which meant a lens without 4 distortion
        // coefficients could not have its camera matrix edited either - fx/fy/
        // cx/cy writes were dropped along with k1..k4. That combination is
        // exactly what the synthetic camera_db lenses produce (valid 3x3 matrix,
        // empty coefficients), so on those bodies every field in the Lens
        // profile panel silently did nothing while still kicking off a
        // recompute. Keep the two conditions independent.
        let matrix_ok = lens.fisheye_params.camera_matrix.len() == 3
            && lens.fisheye_params.camera_matrix[0].len() == 3
            && lens.fisheye_params.camera_matrix[1].len() == 3
            && lens.fisheye_params.camera_matrix[2].len() == 3;
        let coeffs_ok = lens.fisheye_params.distortion_coeffs.len() >= 4;
        let applied = match param {
            "fx" if matrix_ok => {
                lens.fisheye_params.camera_matrix[0][0] = value;
                true
            }
            "fy" if matrix_ok => {
                lens.fisheye_params.camera_matrix[1][1] = value;
                true
            }
            "cx" if matrix_ok => {
                lens.fisheye_params.camera_matrix[0][2] = value;
                true
            }
            "cy" if matrix_ok => {
                lens.fisheye_params.camera_matrix[1][2] = value;
                true
            }
            "k1" if coeffs_ok => {
                lens.fisheye_params.distortion_coeffs[0] = value;
                true
            }
            "k2" if coeffs_ok => {
                lens.fisheye_params.distortion_coeffs[1] = value;
                true
            }
            "k3" if coeffs_ok => {
                lens.fisheye_params.distortion_coeffs[2] = value;
                true
            }
            "k4" if coeffs_ok => {
                lens.fisheye_params.distortion_coeffs[3] = value;
                true
            }
            _ => false,
        };
        if !applied {
            // Never drop a write silently: the recompute below runs either way,
            // so without this the UI looks responsive while nothing changed.
            ::log::warn!(
                target: "lens",
                "set_lens_param('{param}') dropped: matrix_ok={matrix_ok} coeffs_ok={coeffs_ok} (matrix rows={}, coeffs={})",
                lens.fisheye_params.camera_matrix.len(),
                lens.fisheye_params.distortion_coeffs.len()
            );
        }
        drop(lens);
        self.invalidate_smoothing();
    }

    // Batched setter for the 4 OpenCV fisheye distortion coefficients.
    // Acquires the lens lock once and invalidates smoothing once, so that the
    // single-slider UI in LensProfile.qml triggers exactly one stabilization
    // recompute per slider tick instead of four.
    //
    // If the lens profile starts with an empty distortion_coeffs vec (e.g. a
    // camera-telemetry-driven workflow where no calibrated coefficients were
    // populated), the vec is resized to length 4 with zeros before writing,
    // so the slider always takes effect rather than silently no-oping.
    pub fn set_distortion_coeffs(&self, k1: f64, k2: f64, k3: f64, k4: f64) {
        let mut lens = self.lens.write();
        if lens.fisheye_params.distortion_coeffs.len() < 4 {
            lens.fisheye_params.distortion_coeffs.resize(4, 0.0);
        }
        lens.fisheye_params.distortion_coeffs[0] = k1;
        lens.fisheye_params.distortion_coeffs[1] = k2;
        lens.fisheye_params.distortion_coeffs[2] = k3;
        lens.fisheye_params.distortion_coeffs[3] = k4;
        self.invalidate_smoothing();
    }

    pub fn set_user_focal_length(&self, focal_length_mm: f64) {
        let (w, h, frame_count, fps) = {
            let p = self.params.read();
            (p.size.0, p.size.1, p.frame_count, p.fps)
        };
        let gyro = self.gyro.read();
        let mut md = gyro.file_metadata.0.write();
        let lens_upfl = md.unit_pixel_focal_length;
        if let Some(upfl) = lens_upfl {
            let pfl = (focal_length_mm * upfl) as f32;

            if md.lens_params.is_empty() {
                // Create lens_params entries for all frames
                for i in 0..frame_count {
                    let timestamp_us = (i as f64 * 1000000.0 / fps).round() as i64;
                    md.lens_params.insert(
                        timestamp_us,
                        gyro_source::LensParams {
                            pixel_focal_length: Some((pfl, pfl)),
                            ..Default::default()
                        },
                    );
                }
            } else {
                for (_ts, params) in md.lens_params.iter_mut() {
                    params.pixel_focal_length = Some((pfl, pfl));
                }
            }
        }
        let metadata_snapshot_after = md.thin();
        drop(md);
        drop(gyro);

        // Update the synthetic lens profile
        let mut l = self.lens.write();
        populate_lens_metadata_fields(&mut l, &metadata_snapshot_after, (w, h));
        l.focal_length = Some(focal_length_mm);
        if let Some(upfl) = lens_upfl {
            let pfl = focal_length_mm * upfl;
            l.fisheye_params.camera_matrix = vec![
                [pfl, 0.0, w as f64 / 2.0],
                [0.0, pfl, h as f64 / 2.0],
                [0.0, 0.0, 1.0],
            ];
        }
        l.calib_dimension = crate::lens_profile::Dimensions { w, h };
        l.orig_dimension = crate::lens_profile::Dimensions { w, h };
        drop(l);
        self.invalidate_smoothing();
    }

    pub fn set_lens_group_config_json(&self, json: &str) {
        let configs = niyien_lens_presets::lens_group_configs_from_json(json);
        // Persist normalized JSON (not the raw input — raw input may be stale or malformed).
        let normalized = niyien_lens_presets::lens_group_config_to_json(&configs);
        // Deliberately does NOT drop the project lens: editing the global table is
        // an edit of L1-L6, not of the loaded project. Only `clear()` (new video)
        // drops it.
        *self.lens_group_config.write() = configs;
        settings::set(
            "lens_group_configs_v1",
            serde_json::Value::String(normalized),
        );
        settings::flush();
    }

    pub fn set_lens_group_manual_edit(&self, enabled: bool) {
        // Deliberately does NOT drop the project lens — see set_lens_group_config_json.
        self.lens_group_manual_edit.store(enabled, SeqCst);
        settings::set("lens_group_manual_edit", serde_json::Value::Bool(enabled));
        settings::flush();
    }

    pub fn get_lens_group_manual_edit(&self) -> bool {
        self.lens_group_manual_edit.load(SeqCst)
    }

    pub fn has_project_lens(&self) -> bool {
        self.project_lens.read().is_some()
    }

    /// `Now` dropdown payload. Empty string when no project is loaded.
    pub fn get_project_lens_display_json(&self) -> String {
        niyien_lens_presets::project_lens_display_to_json(self.project_lens.read().as_ref())
    }

    /// Re-derive the project lens from the current main-preview state, so `Now`
    /// keeps describing what the project file on disk contains instead of the lens
    /// it was loaded with. Called after a successful project save.
    ///
    /// No-op when no project lens is established: saving is not importing, so a
    /// plain video that never had a project loaded does not gain a `Now` entry.
    pub fn refresh_project_lens_from_current(&self) {
        if self.project_lens.read().is_none() {
            return;
        }
        let lens_index = {
            let gyro = self.gyro.read();
            let md = gyro.file_metadata.read();
            niyien_lens_presets::extract_lens_index(&md.additional_data)
        };
        let lens_correction_amount = self.params.read().lens_correction_amount;
        let refreshed = niyien_lens_presets::project_lens_from_lens_profile(
            &self.lens.read(),
            lens_index,
            lens_correction_amount,
        );
        *self.project_lens.write() = Some(refreshed);
    }

    fn lens_group_baseline_for_build(&self, applies_anamorphic: bool) -> LensProfile {
        let current = self.lens.read().clone();
        let mut backup = self.pre_anamorphic_backup.write();
        if applies_anamorphic {
            if backup.is_none() {
                *backup = Some(current.clone());
            }
            backup.clone().unwrap_or(current)
        } else {
            backup.take().unwrap_or(current)
        }
    }

    fn lens_group_preview_baseline_for_build(&self) -> LensProfile {
        self.pre_anamorphic_backup
            .read()
            .clone()
            .unwrap_or_else(|| self.lens.read().clone())
    }

    /// Apply one lens group config (focal length + anamorphic squeeze) to the main
    /// stabilizer so the live canvas preview reflects the edit. This mirrors the
    /// per-job reapply path in render_queue.rs (reapply_lens_group_config) but
    /// targets the main `self.lens` instead of a queue job's stab.
    ///
    /// Returns the new output dimension if one was pushed (so the UI can sync the
    /// Export settings' output width/height NumberFields).
    pub fn apply_lens_group_to_main(&self, lens_index: usize) -> Option<(usize, usize)> {
        let cfg = {
            let all = self.lens_group_config.read();
            all.get(lens_index).cloned()
        };
        let cfg = cfg?;

        self.apply_lens_group_config_to_main(lens_index, &cfg)
    }

    /// Put the lens the loaded `.gyroflow` came with back on the main preview —
    /// what selecting the `Now` dropdown entry does.
    ///
    /// The profile is written back verbatim rather than rebuilt from the project's
    /// focal length / anamorphic values: rebuilding recomputes the camera matrix
    /// from the *current* metadata and drops `lens_group_override`, so the guard
    /// that keeps per-frame telemetry from overwriting a user-owned matrix would be
    /// silently lost (`frame_transform.rs::get_lens_data_at_timestamp`).
    ///
    /// Returns the output dimension pushed, mirroring `apply_lens_group_to_main` so
    /// the caller can sync the Export panel's width/height the same way.
    pub fn restore_project_lens_to_main(&self) -> Option<(usize, usize)> {
        let project = self.project_lens.read().clone()?;

        let (size, video_rotation) = {
            let p = self.params.read();
            ((p.size.0, p.size.1), p.video_rotation)
        };

        let out_dim = project.profile.output_dimension.clone();
        *self.lens.write() = project.profile;
        // The whole lens is being replaced, so the baseline captured when anamorphic
        // was first enabled no longer describes anything reachable.
        *self.pre_anamorphic_backup.write() = None;
        self.set_lens_correction_amount(project.lens_correction_amount);
        self.invalidate_smoothing();

        // Same sensor-space -> display-space swap as apply_lens_group_config_to_main:
        // handing set_output_size a sensor-space request for a rotated clip yields a
        // landscape target for portrait content.
        let display_dim = match out_dim {
            Some(od) => rotated_output_dim((od.w, od.h), video_rotation),
            None => rotated_output_dim(size, video_rotation),
        };
        self.set_output_size(display_dim.0, display_dim.1);
        Some(display_dim)
    }

    pub fn apply_lens_group_config_json_to_main(
        &self,
        json: &str,
        lens_index: usize,
    ) -> Option<(usize, usize)> {
        let configs = niyien_lens_presets::lens_group_configs_from_json(json);
        let cfg = configs.get(lens_index)?;
        self.apply_lens_group_config_to_main(lens_index, cfg)
    }

    fn apply_lens_group_config_to_main(
        &self,
        _lens_index: usize,
        cfg: &LensGroupConfig,
    ) -> Option<(usize, usize)> {
        let manual_edit = self.lens_group_manual_edit.load(SeqCst);
        let (metadata_snapshot, size, video_rotation) = {
            let gyro = self.gyro.read();
            let md = gyro.file_metadata.read().clone();
            let p = self.params.read();
            (md, (p.size.0, p.size.1), p.video_rotation)
        };
        if size.0 == 0 || size.1 == 0 {
            return None;
        }
        // Manual edit ON forces the group manual focal over auto in the main
        // preview (focal-length-user-override design D10). Queue paths keep
        // their own per-job forcing rules and do not go through here.
        let cfg_for_build = niyien_lens_presets::effective_lens_group_config_for_build(
            manual_edit,
            manual_edit,
            cfg,
            &metadata_snapshot,
        );
        let applies_anamorphic = cfg_for_build
            .as_ref()
            .map(|cfg| cfg.anamorphic_enabled)
            .unwrap_or(false);

        // 1. Resolve the baseline lens that build_lens_profile should use as fallback:
        //    - Entering anamorphic for the first time: snapshot current lens → backup,
        //      baseline = that snapshot. Subsequent anamorphic edits also start from it
        //      so different presets don't stack on top of each other.
        //    - Exiting anamorphic (cfg.anamorphic_enabled=false and a backup exists):
        //      baseline = the backup, and clear the backup. This ensures fx/fy/cx/cy +
        //      distortion_coeffs + distortion_model all revert to their pre-anamorphic
        //      values rather than keeping the previous preset's distortion parameters.
        //    - No anamorphic state ever (cfg=false, backup=None): baseline = current.
        let baseline = self.lens_group_baseline_for_build(applies_anamorphic);

        // 2. Rebuild the lens profile from baseline + cfg.
        //    build_lens_profile already has the correct distortion semantics:
        //    - anamorphic preset WITH distortion_coeffs → use preset's
        //    - anamorphic preset WITHOUT distortion_coeffs → keep baseline's
        //    - no anamorphic (cfg.anamorphic_enabled=false) → keep baseline's
        //    (baseline = the lens captured before the first anamorphic edit, restored
        //    from pre_anamorphic_backup when exiting anamorphic.)
        if let Some(profile) = niyien_lens_presets::build_lens_profile(
            &metadata_snapshot,
            size,
            cfg_for_build.as_ref(),
            Some(&baseline),
            None,
        ) {
            let out_dim = profile.output_dimension.clone();
            *self.lens.write() = profile;
            self.invalidate_smoothing();

            // Per-group lens correction: anamorphic ON uses the slider value (default 100),
            // anamorphic OFF always reverts to 100. This matches the user expectation that
            // turning off anamorphic fully clears the group-specific correction override.
            let correction_percent = niyien_lens_presets::effective_lens_correction_amount_percent(
                &cfg,
                applies_anamorphic,
            );
            self.set_lens_correction_amount(correction_percent / 100.0);

            if let Some(od) = out_dim {
                // LensProfile.output_dimension is sensor-space; swap to display-space
                // when video_rotation is 90/270 so the render target / Export panel
                // dimensions reflect the displayed orientation.
                let display_dim = rotated_output_dim((od.w, od.h), video_rotation);
                self.set_output_size(display_dim.0, display_dim.1);
                return Some(display_dim);
            } else {
                // Revert to the source video's dimensions when the config has no
                // anamorphic output dim. `size` is params.size, i.e. sensor-space,
                // so it needs the same swap as the branch above: set_output_size
                // clamps the request against the rotation-swapped input bounds, so
                // handing it a sensor-space request for a rotated clip produces a
                // landscape target (3840x2160 becomes 2160x1214 on a 90-degree 4K
                // clip), which stretches the preview and writes the wrong export
                // resolution.
                let display_dim = rotated_output_dim(size, video_rotation);
                self.set_output_size(display_dim.0, display_dim.1);
                return Some(display_dim);
            }
        }
        None
    }
    pub fn preview_lens_group_config_json(&self, json: &str, lens_index: usize) -> Option<String> {
        let configs = niyien_lens_presets::lens_group_configs_from_json(json);
        let Some(cfg) = configs.get(lens_index) else {
            return None;
        };

        let manual_edit = self.lens_group_manual_edit.load(SeqCst);
        let (metadata_snapshot, size) = {
            let gyro = self.gyro.read();
            let md = gyro.file_metadata.read();
            let metadata_snapshot = md.clone();
            drop(md);
            drop(gyro);

            let p = self.params.read();
            (metadata_snapshot, (p.size.0, p.size.1))
        };
        // Mirror apply_lens_group_to_main: Manual edit ON forces the group
        // manual focal in the main-preview panel preview too (design D10).
        let cfg_for_build = niyien_lens_presets::effective_lens_group_config_for_build(
            manual_edit,
            manual_edit,
            cfg,
            &metadata_snapshot,
        );

        let baseline = self.lens_group_preview_baseline_for_build();
        niyien_lens_presets::build_lens_profile(
            &metadata_snapshot,
            size,
            cfg_for_build.as_ref(),
            Some(&baseline),
            None,
        )
        .and_then(|profile| profile.get_json().ok())
    }
    /// The lens group panel's L1-L6 readback. This is deliberately the *global*
    /// table and nothing else: the panel reads through here and writes back
    /// through `set_lens_group_config_json`, so any other source leaking in here
    /// would be written back into the user's persisted table on the next edit.
    /// Project-local lens data is exposed separately through
    /// `get_project_lens_display_json`.
    pub fn get_lens_group_config_json(&self) -> String {
        niyien_lens_presets::lens_group_config_to_json(&self.lens_group_config.read())
    }
    pub fn clear_lens_group_config(&self) {
        *self.project_lens.write() = None;
        *self.lens_group_config.write() = niyien_lens_presets::default_lens_group_configs();
    }
    pub fn set_lens_group_status(&self, statuses: Vec<LensGroupStatus>) {
        *self.lens_group_status.write() = statuses;
    }
    pub fn clear_lens_group_status(&self) {
        *self.lens_group_status.write() = niyien_lens_presets::default_lens_group_statuses();
    }
    pub fn get_lens_group_status_json(&self) -> String {
        niyien_lens_presets::lens_group_status_to_json(&self.lens_group_status.read())
    }
    pub fn get_lens_presets_json(&self) -> String {
        niyien_lens_presets::load_presets_json()
    }

    pub fn set_gpu_decoding(&self, v: bool) {
        self.gpu_decoding.store(v, SeqCst);
    }
    pub fn set_smoothing_method(&self, index: usize) -> serde_json::Value {
        let mut smooth = self.smoothing.write();
        smooth.set_current(index);
        let parameters = smooth.current().get_parameters_json();
        let linked_smoothness = (smooth.current_id() == smoothing::OPTIMAL_ID)
            .then(|| smooth.current().get_parameter("smoothness"));
        drop(smooth);
        if let Some(value) = linked_smoothness {
            self.params.write().update_linked_max_zoom(value);
        }
        self.invalidate_smoothing();
        parameters
    }
    pub fn set_smoothing_param(&self, name: &str, val: f64) {
        let mut smooth = self.smoothing.write();
        smooth.current_mut().set_parameter(name, val);
        let linked_smoothness = (name == "smoothness" && smooth.current_id() == smoothing::OPTIMAL_ID)
            .then(|| smooth.current().get_parameter("smoothness"));
        drop(smooth);
        if let Some(value) = linked_smoothness {
            self.params.write().update_linked_max_zoom(value);
        }
        self.invalidate_smoothing();
    }
    pub fn reset_smoothing_max_zoom(&self) {
        let smooth = self.smoothing.read();
        let optimal = smooth.current_id() == smoothing::OPTIMAL_ID;
        let Some(limit) = smooth.method_zoom_limit() else { return };
        drop(smooth);
        let keyframed = self.is_keyframed(&KeyframeType::MaxZoom);
        let mut params = self.params.write();
        params.max_zoom = Some(limit);
        params.max_zoom_linked = optimal && !params.fixed_zoom && !keyframed;
        drop(params);
        self.invalidate_smoothing();
    }
    pub fn set_horizon_lock(
        &self,
        lock_percent: f64,
        roll: f64,
        lock_pitch: bool,
        pitch: f64,
        automatic_lock: bool,
        turn_threshold: f64,
        turn_smoothing_ms: f64,
        turn_multiplier: f64,
        tilt_accel_limit: f64,
    ) {
        let switched_to_default = {
            let mut smooth = self.smoothing.write();
            let was_enabled = smooth.horizon_lock.lock_enabled;
            smooth.horizon_lock.set_horizon(
                lock_percent,
                roll,
                lock_pitch,
                pitch,
                automatic_lock,
                turn_threshold,
                turn_smoothing_ms,
                turn_multiplier,
                tilt_accel_limit,
            );
            // Automatically fall back from Optimal path to Default when enabling horizon lock
            // so the tight Optimal zoom budget does not fight horizon leveling.
            if !was_enabled
                && smooth.horizon_lock.lock_enabled
                && smooth.current_id() == smoothing::OPTIMAL_ID
            {
                smooth.set_current(smoothing::DEFAULT_ID);
                true
            } else {
                false
            }
        };
        if switched_to_default {
            self.reset_smoothing_max_zoom();
        }
        self.invalidate_smoothing();
    }
    pub fn set_use_gravity_vectors(&self, v: bool) {
        self.gyro.write().set_use_gravity_vectors(v);
        self.invalidate_smoothing();
    }
    pub fn set_horizon_lock_integration_method(&self, v: i32) {
        self.gyro.write().set_horizon_lock_integration_method(v);
        self.invalidate_smoothing();
    }
    pub fn get_smoothing_max_angles(&self) -> (f64, f64, f64) {
        self.gyro.read().max_angles
    }
    pub fn get_smoothing_status(&self) -> serde_json::Value {
        self.gyro.read().smoothing_status.clone()
    }
    pub fn get_smoothing_algs(&self) -> Vec<String> {
        self.smoothing.read().get_names()
    }

    pub fn get_cloned(&self) -> StabilizationManager {
        let (mut gyro, ui) = { let gyro = self.gyro.read(); (gyro.clone(), *self.optical_ui.read()) };
        if follow_optical_ui(&mut gyro, &ui) { gyro.integrate(); }
        let cloned = StabilizationManager {
            params: Arc::new(RwLock::new(self.params.read().clone())),
            gyro: Arc::new(RwLock::new(gyro)),
            lens: Arc::new(RwLock::new(self.lens.read().clone())),
            keyframes: Arc::new(RwLock::new(self.keyframes.read().clone())),
            smoothing: Arc::new(RwLock::new(self.smoothing.read().clone())),
            input_file: Arc::new(RwLock::new(self.input_file.read().clone())),
            lens_group_config: self.lens_group_config.clone(),
            project_lens: Arc::new(RwLock::new(self.project_lens.read().clone())),
            lens_group_status: self.lens_group_status.clone(),
            lens_group_manual_edit: self.lens_group_manual_edit.clone(),
            lens_profile_db: self.lens_profile_db.clone(),
            gpu_decoding: self.gpu_decoding.clone(),
            optical_settings: Arc::new(RwLock::new(*self.optical_settings.read())),
            optical_ui: Arc::new(RwLock::new(ui)),

            // NOT cloned:
            // optical_measurements: they take a lot of memory, and a clone has nothing to refit
            // stabilization
            // pose_estimator
            // lens_calibrator
            // current_compute_id
            // smoothing_checksum
            // zooming_checksum
            // prevent_recompute
            // camera_id
            ..Default::default()
        };
        let has_translation = cloned.gyro.read().optical_translation.is_some();
        if has_translation { cloned.recompute_blocking(); }
        cloned
    }
    pub fn set_render_params(&self, size: (usize, usize), output_size: (usize, usize)) {
        self.params.write().framebuffer_inverted = false;
        self.params.write().fov_overview = false;
        self.params.write().show_safe_area = false;
        self.stabilization
            .write()
            .kernel_flags
            .set(KernelParamsFlags::DRAWING_ENABLED, false);
        self.set_size(size.0, size.1);
        self.set_output_size(output_size.0, output_size.1);

        self.recompute_undistortion();
    }

    pub fn clear(&self) {
        self.invalidate_optical_measurements();
        self.params.write().clear();
        self.invalidate_ongoing_computations();
        self.invalidate_smoothing();
        *self.input_file.write() = InputFile::default();
        *self.camera_id.write() = None;

        *self.gyro.write() = GyroSource::new();
        self.keyframes.write().clear();

        // Drop the anamorphic baseline snapshot so a new project doesn't inherit the
        // previous video's distortion coefficients when the user toggles anamorphic on.
        *self.pre_anamorphic_backup.write() = None;
        // The only place the project lens is dropped. Panel edits and Manual-edit
        // toggles deliberately leave it alone — see set_lens_group_config_json.
        *self.project_lens.write() = None;

        self.pose_estimator.clear();
    }

    pub fn override_video_fps(&self, fps: f64, recompute: bool) {
        {
            let mut params = self.params.write();
            if !apply_effective_frame_rate(&mut params, fps) {
                return;
            }
            self.gyro.write().init_from_params(&params);
            self.keyframes.write().timestamp_scale = params.fps_scale;
        }

        if recompute {
            self.stabilization
                .write()
                .set_compute_params(stabilization::ComputeParams::from_manager(self));

            self.invalidate_smoothing();
        }
    }

    pub fn list_gpu_devices<F: Fn(Vec<gpu::ProcessingDeviceInfo>) + Send + Sync + 'static>(
        &self,
        cb: F,
    ) {
        let stab = self.stabilization.clone();
        run_threaded(move || {
            let list = stab.read().list_devices();

            log::info!("GPU list: {:?}", &list);

            *stabilization::GPU_LIST.write() =
                list.iter().map(|device| device.list_name.clone()).collect();

            cb(list);
        });
    }

    pub fn initialize_processing_device(
        &self,
        saved_physical_id: &str,
        saved_list_name: &str,
    ) -> Option<gpu::ProcessingDeviceInfo> {
        let list = self.stabilization.read().list_devices();
        *stabilization::GPU_LIST.write() =
            list.iter().map(|device| device.list_name.clone()).collect();

        let (selected, reason) =
            gpu::select_processing_device(&list, saved_physical_id, saved_list_name)?;
        let selected = selected.clone();
        self.set_device(selected.raw_index as i32);
        log::info!(
            target: "gpu",
            "processing_device selected raw_index={} physical_id={} display_name={} backend={} reason={}",
            selected.raw_index,
            selected.physical_id,
            selected.display_name,
            selected.backend,
            reason,
        );
        Some(selected)
    }

    pub fn export_gyroflow_file(
        &self,
        url: &str,
        typ: GyroflowProjectType,
        additional_data: &str,
    ) -> Result<(), GyroflowCoreError> {
        let data = self.export_gyroflow_data(typ, additional_data, Some(url))?;
        filesystem::write(url, data.as_bytes())?;

        self.input_file.write().project_file_url = Some(url.to_string());

        Ok(())
    }
    pub fn export_gyroflow_data(
        &self,
        typ: GyroflowProjectType,
        additional_data: &str,
        _project_url: Option<&str>,
    ) -> Result<String, GyroflowCoreError> {
        let gyro = self.gyro.read();
        let params = self.params.read();
        let record_frame_rate = gyro.file_metadata.read().record_frame_rate;

        // A project describes the source video, not an NLE's rescaled input
        // buffer. Keep host-only coordinate state out of the version-4 format.
        let input_size_scale = self.lens.read().input_size_scale();
        let source_size = (
            (params.size.0 as f64 / input_size_scale[0]).round() as usize,
            (params.size.1 as f64 / input_size_scale[1]).round() as usize,
        );

        let (smoothing_name, smoothing_params, horizon_amount, horizon_lock) = {
            let smoothing_lock = self.smoothing.read();
            let smoothing = smoothing_lock.current();

            let parameters = smoothing_lock.project_parameters();
            let mut horizon_amount = smoothing_lock.horizon_lock.horizonlockpercent;
            if !smoothing_lock.horizon_lock.lock_enabled {
                horizon_amount = 0.0;
            }

            (
                smoothing.get_name(),
                parameters,
                horizon_amount,
                smoothing_lock.horizon_lock.clone(),
            )
        };

        let input_file = self.input_file.read().clone();

        let trim_ranges_ms = params
            .trim_ranges
            .iter()
            .map(|(a, b)| (a * params.duration_ms, b * params.duration_ms))
            .collect::<Vec<_>>();

        // Bake the current source's display anchor (= video track elst.media_time)
        // into the saved offsets: subtract anchor from both keys (us) and values (ms).
        // Mirrored on import (lib.rs::import_gyroflow_data adds the *current*
        // source's anchor back). No-op when anchor is None / 0.
        let display_anchor_us = params.video_display_anchor_us.unwrap_or(0);
        let display_anchor_ms = display_anchor_us as f64 / 1000.0;
        let baked_offsets: std::collections::BTreeMap<i64, f64> = if display_anchor_us == 0 {
            gyro.file_offsets().clone()
        } else {
            gyro.file_offsets()
                .iter()
                .map(|(k, v)| (k - display_anchor_us, v - display_anchor_ms))
                .collect()
        };
        if display_anchor_us != 0 {
            ::log::info!(
                "Display anchor baked into export: -{} us; {} offsets",
                display_anchor_us,
                baked_offsets.len()
            );
        }

        let optical_settings = *self.optical_settings.read();
        let optical_ui = *self.optical_ui.read();
        let mut obj = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "app_version": env!("CARGO_PKG_VERSION").to_string(),
            "videofile": input_file.url,
            "calibration_data": self.lens.read().get_json_value().unwrap_or_else(|_| serde_json::json!({})),
            "date": time::OffsetDateTime::now_local().map(|v| v.date().to_string()).unwrap_or_default(),

            "image_sequence_start": input_file.image_sequence_start,
            "image_sequence_fps": input_file.image_sequence_fps,
            "background_color": params.background.as_slice(),
            "background_mode":  params.background_mode as i32,
            "background_margin":          params.background_margin,
            "background_margin_feather":  params.background_margin_feather,
            "light_refraction_coefficient": params.light_refraction_coefficient,

            "video_info": {
                "width":       source_size.0,
                "height":      source_size.1,
                "rotation":    params.video_rotation,
                "num_frames":  params.frame_count,
                "fps":         params.fps,
                "duration_ms": params.duration_ms,
                "fps_scale":   params.fps_scale,
                "record_frame_rate": record_frame_rate,
                "vfr_fps":     params.get_scaled_fps(),
                "vfr_duration_ms": params.get_scaled_duration_ms(),
                "created_at"   : params.video_created_at,
                "timezone"     : params.video_timezone,
            },
            "stabilization": {
                "fov":                    params.fov,
                "method":                 smoothing_name,
                "smoothing_params":       smoothing_params,
                "frame_readout_time":     params.frame_readout_time.abs(),
                "frame_readout_direction": params.frame_readout_direction,
                "adaptive_zoom_window":   params.adaptive_zoom_window,
                "adaptive_zoom_center_offset": params.adaptive_zoom_center_offset,
                "adaptive_zoom_method":   params.adaptive_zoom_method,
                "additional_rotation":    params.additional_rotation,
                "additional_translation": params.additional_translation,
                "lens_correction_amount": params.lens_correction_amount,
                "horizon_lock_amount":    horizon_amount,
                "horizon_lock_roll":      horizon_lock.horizonroll,
                "horizon_lock_pitch_enabled": horizon_lock.lock_pitch,
                "horizon_lock_pitch":     horizon_lock.horizonpitch,
                "automatic_lock":         horizon_lock.automatic_lock,
                "turn_threshold":         horizon_lock.turn_threshold,
                "turn_smoothing_ms":      horizon_lock.turn_smoothing_ms,
                "turn_multiplier":        horizon_lock.turn_multiplier,
                "tilt_accel_limit":        horizon_lock.tilt_accel_limit.is_finite().then_some(horizon_lock.tilt_accel_limit), // null means no limit
                "use_gravity_vectors":    gyro.use_gravity_vectors,
                "horizon_lock_integration_method": gyro.horizon_lock_integration_method,
                "video_speed":                   params.video_speed,
                "video_speed_affects_smoothing": params.video_speed_affects_smoothing,
                "video_speed_affects_zooming":   params.video_speed_affects_zooming,
                "video_speed_affects_zooming_limit": params.video_speed_affects_zooming_limit,
                "max_zoom":               params.max_zoom,
                "max_zoom_iterations":    params.max_zoom_iterations,
                "frame_offset":           params.frame_offset,
                "focal_length_smoothing_enabled":  params.focal_length_smoothing_enabled,
                "focal_length_max_zoom_rate":      params.focal_length_max_zoom_rate,
                "lens_metadata_delay_frames":      params.lens_metadata_delay_frames,
                "lens_breathing_enabled":          params.lens_breathing_enabled,
            },
            "gyro_source": {
                "filepath":           gyro.file_url,
                "all_metadata":       gyro.all_metadata,
                "lpf":                gyro.imu_transforms.imu_lpf,
                "mf":                 gyro.imu_transforms.imu_mf,
                "rotation":           gyro.imu_transforms.imu_rotation_angles,
                "acc_rotation":       gyro.imu_transforms.acc_rotation_angles,
                "imu_orientation":    gyro.imu_transforms.imu_orientation,
                "gyro_bias":          gyro.imu_transforms.gyro_bias,
                "integration_method": gyro.integration_method,
                "sample_index":       gyro.file_load_options.sample_index,
                "detected_source":    gyro.file_metadata.read().detected_source,
                "optical_correction_enabled": (gyro.optical_correction.is_some() || gyro.optical_residual.is_some()).then_some(optical_ui.correction_enabled),
                "optical_correction_strength": optical_settings.strength,
                "translation_stabilization_enabled": optical_ui.translation_enabled,
                "translation_reference": optical_ui.translation_settings.reference,
                "translation_smoothness": optical_ui.translation_settings.smoothness_s,
                "translation_along_axis": optical_ui.translation_settings.along_axis,
                "translation_auto": optical_ui.translation_settings.auto,
                "ignore_file_motion": gyro.ignores_file_motion(),
            },

            "offsets": &baked_offsets, // timestamp (us), offset value (ms); baked with -display_anchor_us
            "keyframes": self.keyframes.read().serialize(),

            // "trim_ranges": params.trim_ranges,
            "trim_ranges_ms": trim_ranges_ms,
        });
        if params.fixed_zoom || params.adaptive_zoom_window < -0.9 {
            obj["stabilization"]["fixed_zoom"] = params.fixed_zoom.into();
        }
        if !optical_settings.per_frame || gyro.ignores_file_motion() || gyro.optical_correction.is_some() {
            obj["gyro_source"]["optical_correction_per_frame"] = optical_settings.per_frame.into();
        }

        util::merge_json(
            &mut obj,
            &serde_json::from_str(additional_data).unwrap_or_default(),
        );

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if let serde_json::Value::Object(ref mut obj) = obj {
            obj.insert(
                "videofile_bookmark".into(),
                serde_json::Value::String(filesystem::apple::create_bookmark(
                    &input_file.url,
                    false,
                    _project_url,
                )),
            );
            if let Some(serde_json::Value::Object(obj)) = obj.get_mut("gyro_source") {
                obj.insert(
                    "filepath_bookmark".into(),
                    serde_json::Value::String(filesystem::apple::create_bookmark(
                        &gyro.file_url,
                        false,
                        _project_url,
                    )),
                );
            }
            if let Some(serde_json::Value::Object(obj)) = obj.get_mut("output") {
                if let Some(output_folder) = obj
                    .get("output_folder")
                    .and_then(|x| x.as_str())
                    .filter(|x| !x.is_empty())
                {
                    obj.insert(
                        "output_folder_bookmark".into(),
                        serde_json::Value::String(filesystem::apple::create_bookmark(
                            output_folder,
                            true,
                            _project_url,
                        )),
                    );
                }
            }
        }

        if let Some(serde_json::Value::Object(obj)) = obj.get_mut("gyro_source") {
            // Before the guard below: it reads the same lock, and a second read of a parking_lot lock this thread holds
            // deadlocks as soon as a writer queues up in between
            let with_motion = if typ == GyroflowProjectType::Simple { None } else { gyro.file_metadata_with_ignored_motion() };
            let file_metadata = gyro.file_metadata.read();

            // The analysis took a pass over every frame, so it's kept with the project whatever its type
            if let Some(c) = gyro.optical_correction.as_ref().and_then(util::compress_to_base91_cbor) {
                obj.insert("optical_correction".into(), serde_json::Value::String(c));
            }
            if let Some(t) = gyro.optical_translation.as_ref().and_then(util::compress_to_base91_cbor) {
                obj.insert("optical_translation".into(), serde_json::Value::String(t));
            }
            if let Some(r) = gyro.optical_residual.as_ref().and_then(util::compress_to_base91_cbor) {
                obj.insert("optical_residual_rotation".into(), serde_json::Value::String(r));
            }

            if typ == GyroflowProjectType::Simple {
                if let Ok(val) = serde_json::to_value(file_metadata.thin()) {
                    obj.insert("file_metadata".into(), val);
                }
            } else {
                // With the file's motion data also while it's set aside, for when it's used again
                if let Some(q) = util::compress_to_base91_cbor(with_motion.as_ref().unwrap_or(&*file_metadata)) {
                    obj.insert("file_metadata".into(), serde_json::Value::String(q));
                }
            }

            if typ == GyroflowProjectType::WithProcessedData {
                // Export focal length arrays for smoothing (for new plugins that support it)
                if !params.focal_lengths.is_empty() {
                    util::compress_to_base91_cbor(&params.focal_lengths).and_then(|s| {
                        obj.insert("focal_lengths".into(), serde_json::Value::String(s))
                    });
                }
                if !params.smoothed_focal_lengths.is_empty() {
                    util::compress_to_base91_cbor(&params.smoothed_focal_lengths).and_then(|s| {
                        obj.insert(
                            "smoothed_focal_lengths".into(),
                            serde_json::Value::String(s),
                        )
                    });
                }

                let mut imu_timestamps = Vec::with_capacity(gyro.quaternions.len());
                let mut imu_timestamps_final = Vec::with_capacity(gyro.quaternions.len());
                for (t, _) in &gyro.quaternions {
                    let mut timestamp_ms = *t as f64 / 1000.0;
                    timestamp_ms += gyro.offset_at_gyro_timestamp(timestamp_ms);

                    imu_timestamps.push(timestamp_ms);

                    let frame = ((timestamp_ms - params.frame_readout_time / 2.0)
                        * (params.get_scaled_fps() / 1000.0))
                        .ceil() as usize;
                    imu_timestamps_final.push(
                        timestamp_ms
                            - file_metadata.frame_time_offset(frame),
                    );
                }
                util::compress_to_base91_cbor(&imu_timestamps).and_then(|s| {
                    obj.insert("synced_imu_timestamps".into(), serde_json::Value::String(s))
                });
                util::compress_to_base91_cbor(&imu_timestamps_final).and_then(|s| {
                    obj.insert(
                        "synced_imu_timestamps_with_per_frame_offset".into(),
                        serde_json::Value::String(s),
                    )
                });
                util::compress_to_base91_cbor(&gyro.quaternions).and_then(|s| {
                    obj.insert(
                        "integrated_quaternions".into(),
                        serde_json::Value::String(s),
                    )
                });
                util::compress_to_base91_cbor(&gyro.smoothed_quaternions).and_then(|s| {
                    obj.insert("smoothed_quaternions".into(), serde_json::Value::String(s))
                });
                util::compress_to_base91_cbor(&params.fovs).and_then(|s| {
                    obj.insert("adaptive_zoom_fovs".into(), serde_json::Value::String(s))
                });
            }
        }

        Ok(serde_json::to_string_pretty(&obj)?)
    }

    pub fn get_new_videofile_url(
        org_video_url: &str,
        gf_file_url: Option<&str>,
        sequence_start: u32,
    ) -> String {
        if gf_file_url.is_some() && !filesystem::exists(org_video_url) {
            ::log::debug!("get_new_videofile_url: {org_video_url}");
            let folder = filesystem::get_folder(gf_file_url.unwrap());
            let filename = filesystem::get_filename(org_video_url);
            let mut filename_replaced = filename.clone();

            if let Some(num_pos) = filename.find('%') {
                if let Some(d_pos) = filename[num_pos + 1..].find('d') {
                    if d_pos <= 5 {
                        let num_str = &filename[num_pos + 1..num_pos + 1 + d_pos];
                        if let Ok(num) = num_str.parse::<u32>() {
                            let new_num = format!("{:01$}", sequence_start, num as usize);
                            let from = format!("%{}d", num_str);
                            filename_replaced = filename.replace(&from, &new_num);
                        }
                    }
                }
            }
            if filesystem::exists_in_folder(&folder, &filename_replaced) {
                return filesystem::get_file_url(&folder, &filename, false);
            }
        }
        org_video_url.to_string()
    }

    pub fn import_gyroflow_file<F: Fn(f64)>(
        &self,
        url: &str,
        blocking: bool,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
        is_plugin: bool,
    ) -> std::result::Result<serde_json::Value, GyroflowCoreError> {
        self.import_gyroflow_file_with_policy(
            url,
            blocking,
            progress_cb,
            cancel_flag,
            is_plugin,
            ExternalIoPolicy::Allow,
        )
    }
    pub fn import_gyroflow_file_with_policy<F: Fn(f64)>(
        &self,
        url: &str,
        blocking: bool,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
        is_plugin: bool,
        external_io_policy: ExternalIoPolicy,
    ) -> std::result::Result<serde_json::Value, GyroflowCoreError> {
        let data = filesystem::read(url)?;

        let mut is_preset = false;
        let result = self.import_gyroflow_data_with_policy(
            &data,
            blocking,
            Some(url),
            progress_cb,
            cancel_flag,
            &mut is_preset,
            is_plugin,
            external_io_policy,
        );
        if external_io_policy == ExternalIoPolicy::Allow && !is_preset && result.is_ok() {
            self.input_file.write().project_file_url = Some(url.to_string());
        }
        result
    }
    pub fn import_gyroflow_data<F: Fn(f64)>(
        &self,
        data: &[u8],
        blocking: bool,
        url: Option<&str>,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
        is_preset: &mut bool,
        is_plugin: bool,
    ) -> std::result::Result<serde_json::Value, GyroflowCoreError> {
        self.import_gyroflow_data_with_policy(
            data,
            blocking,
            url,
            progress_cb,
            cancel_flag,
            is_preset,
            is_plugin,
            ExternalIoPolicy::Allow,
        )
    }
    pub fn import_gyroflow_data_with_policy<F: Fn(f64)>(
        &self,
        data: &[u8],
        blocking: bool,
        url: Option<&str>,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
        is_preset: &mut bool,
        is_plugin: bool,
        external_io_policy: ExternalIoPolicy,
    ) -> std::result::Result<serde_json::Value, GyroflowCoreError> {
        let allow_external_io = external_io_policy == ExternalIoPolicy::Allow;
        let mut obj: serde_json::Value = serde_json::from_slice(&data)?;
        let source = &obj["gyro_source"];
        let legacy_reconstruction = source["stab_reconstruction_enabled"].as_bool() == Some(true)
            || source["optical_stab_reconstruction"].is_string();
        if let Some(source) = obj.get_mut("gyro_source").and_then(serde_json::Value::as_object_mut) {
            source.remove("stab_reconstruction_enabled");
            source.remove("optical_stab_reconstruction");
        }
        if legacy_reconstruction {
            ::log::warn!(target: "video.load", "Legacy stabilization reconstruction was skipped; importing the remaining project settings");
        }
        let mut load_options = gyro_source::FileLoadOptions::default();
        if let serde_json::Value::Object(ref mut obj) = obj {
            let mut output_size = None;
            // The `Now` entry / restore snapshot is established at the very end of
            // this function, not here in the `calibration_data` branch: the lens
            // correction amount it captures lives in the `stabilization` section,
            // which is applied later, so capturing early would snapshot the
            // pre-import value.
            let mut has_calibration_data = false;
            let imported_lens = obj.get("calibration_data").and_then(|value| {
                let mut lens = LensProfile::default();
                lens.load_from_json_value(value)?;
                Some(lens)
            });
            let has_authored_lens_geometry = imported_lens.as_ref().is_some_and(LensProfile::has_projection_geometry);
            let saved_readout_time = obj.get("stabilization")
                .and_then(|value| value.get("frame_readout_time"))
                .and_then(|value| value.as_f64());
            let mut restored_video_lens = false;
            load_options.project_version = obj.get("version").and_then(|x| x.as_u64()).unwrap_or(2);
            let mut org_video_url = obj
                .get("videofile")
                .and_then(|x| x.as_str())
                .unwrap_or(&"")
                .to_string();
            if !org_video_url.is_empty() && !org_video_url.contains("://") {
                org_video_url = filesystem::path_to_url(&org_video_url);
                if let Some(videofile) = obj.get_mut("videofile") {
                    *videofile = serde_json::Value::String(org_video_url.clone());
                }
            }
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            if allow_external_io
                && let Some(v) = obj
                    .get("videofile_bookmark")
                    .and_then(|x| x.as_str())
                    .filter(|x| !x.is_empty())
            {
                let (resolved, _is_stale) = filesystem::apple::resolve_bookmark(v, url);
                if !resolved.is_empty() {
                    org_video_url = resolved;
                }
            }

            let full_data_included = blocking && Self::project_has_motion_data(&data);

            let sequence_start = obj
                .get("image_sequence_start")
                .and_then(|x| x.as_i64())
                .unwrap_or_default() as u32;

            let video_url = if !allow_external_io {
                String::new()
            } else if full_data_included {
                org_video_url.clone()
            } else {
                Self::get_new_videofile_url(&org_video_url, url, sequence_start)
            };
            if let Some(videofile) = obj.get_mut("videofile") {
                *videofile = serde_json::Value::String(video_url.clone());
            }
            *is_preset = org_video_url.is_empty();
            if !*is_preset {
                // A project replaces what an analysis still running measures, and what the last one measured
                self.invalidate_optical_measurements();
            }

            if let Some(vid_info) = obj.get("video_info") {
                let loaded_record_frame_rate = {
                    let gyro = self.gyro.read();
                    gyro.file_metadata.read().record_frame_rate
                };
                let mut params = self.params.write();
                if let Some(w) = vid_info.get("width").and_then(|x| x.as_u64()) {
                    if let Some(h) = vid_info.get("height").and_then(|x| x.as_u64()) {
                        params.size = (w as usize, h as usize);
                    }
                }
                output_size = Some(params.size);
                if let Some(v) = vid_info.get("rotation").and_then(|x| x.as_f64()) {
                    params.video_rotation = v;
                }
                if let Some(v) = vid_info.get("num_frames").and_then(|x| x.as_u64()) {
                    params.frame_count = v as usize;
                }
                if let Some(v) = vid_info.get("fps").and_then(|x| x.as_f64()) {
                    params.fps = v;
                }
                if let Some(v) = vid_info.get("duration_ms").and_then(|x| x.as_f64()) {
                    params.duration_ms = v;
                }
                if let Some(v) = vid_info.get("fps_scale") {
                    params.set_fps_scale(v.as_f64());
                }
                if params.fps_scale.is_none() {
                    let record_fps = vid_info
                        .get("record_frame_rate")
                        .and_then(|x| x.as_f64())
                        .or(loaded_record_frame_rate);
                    if let Some(record_fps) = record_fps {
                        apply_effective_frame_rate(&mut params, record_fps);
                    }
                }

                self.gyro.write().init_from_params(&params);
                self.keyframes.write().timestamp_scale = params.fps_scale;
            }
            let mut ignore_file_motion = None;
            if let Some(serde_json::Value::Object(obj)) = obj.get_mut("gyro_source") {
                let mut org_gyro_url = obj
                    .get("filepath")
                    .and_then(|x| x.as_str())
                    .unwrap_or(&"")
                    .to_string();
                if !org_gyro_url.is_empty() && !org_gyro_url.contains("://") {
                    org_gyro_url = filesystem::path_to_url(&org_gyro_url);
                    if let Some(filepath) = obj.get_mut("filepath") {
                        *filepath = serde_json::Value::String(org_gyro_url.clone());
                    }
                }
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                if allow_external_io
                    && let Some(v) = obj
                        .get("filepath_bookmark")
                        .and_then(|x| x.as_str())
                        .filter(|x| !x.is_empty())
                {
                    let (resolved, _is_stale) = filesystem::apple::resolve_bookmark(v, url);
                    if !resolved.is_empty() {
                        org_gyro_url = resolved;
                    }
                }
                let gyro_url = if !allow_external_io {
                    String::new()
                } else if full_data_included {
                    org_gyro_url.clone()
                } else {
                    Self::get_new_videofile_url(&org_gyro_url, url.clone(), sequence_start)
                };
                if let Some(fp) = obj.get_mut("filepath") {
                    *fp = serde_json::Value::String(gyro_url.clone());
                }
                use crate::gyro_source::TimeIMU;

                let is_compressed = obj
                    .get("raw_imu")
                    .map(|x| x.is_string())
                    .unwrap_or_default();
                let is_main_video = org_gyro_url == org_video_url
                    || obj.get("all_metadata").and_then(|x| x.as_bool()).unwrap_or_default();

                let built_in_gyro: std::io::Result<crate::gyro_source::FileMetadata> =
                    util::decompress_from_base91_cbor(
                        obj.get("file_metadata")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    );
                let embedded_video_metadata = !*is_preset
                    && (is_main_video || org_gyro_url.is_empty())
                    && built_in_gyro.is_ok();
                let install_geometry_without_motion = embedded_video_metadata && {
                    let gyro = self.gyro.read();
                    !gyro.has_motion() && !gyro.ignores_file_motion()
                };

                let gyro_file_exists = allow_external_io && filesystem::exists(&gyro_url);
                ::log::info!(
                    "[import_gyroflow] gyro_source: org_gyro_url='{}', gyro_url='{}', is_main_video={}, is_compressed={}, built_in_gyro_has_motion={}, has_raw_imu={}, has_quats={}, file_exists={}, blocking={}",
                    filesystem::get_filename(&org_gyro_url),
                    filesystem::get_filename(&gyro_url),
                    is_main_video,
                    is_compressed,
                    built_in_gyro
                        .as_ref()
                        .map(|x| x.has_motion())
                        .unwrap_or(false),
                    obj.contains_key("raw_imu"),
                    obj.contains_key("quaternions"),
                    gyro_file_exists,
                    blocking
                );

                if embedded_video_metadata && !has_authored_lens_geometry {
                    let md = built_in_gyro.as_ref().unwrap();
                    if md.has_motion() || !self.lens.read().has_projection_geometry() {
                        // A failed lookup or a pixels-per-mm scale alone cannot replace an active calibration.
                        if let Some(profile) = self.video_lens_profile(md, &video_url, !is_plugin, None)
                            .filter(LensProfile::has_projection_geometry) {
                            *self.lens.write() = profile;
                        }
                    }
                    restored_video_lens = self.lens.read().has_projection_geometry();
                    let gopro_corrected_readout = md.detected_source.as_deref()
                        .map_or(false, |source| source.starts_with("GoPro "));
                    if saved_readout_time.is_none() && !gopro_corrected_readout {
                        let lens = self.lens.read();
                        if let Some(readout) = lens.frame_readout_time.or(md.frame_readout_time).filter(|v| v.is_finite()) {
                            let mut params = self.params.write();
                            params.frame_readout_time = readout.abs();
                            params.frame_readout_direction = lens.frame_readout_direction
                                .unwrap_or(if readout < 0.0 { ReadoutDirection::BottomToTop } else { md.frame_readout_direction });
                        }
                    }
                }

                // Embedded camera geometry is also needed by projects without motion samples.
                if (!org_gyro_url.is_empty() && org_gyro_url != org_video_url)
                    || built_in_gyro
                        .as_ref()
                        .map(|x| x.has_motion())
                        .unwrap_or_default()
                    || (install_geometry_without_motion && !(blocking && gyro_file_exists))
                {
                    let mut raw_imu = Vec::new();
                    let mut quaternions = TimeQuat::default();
                    let mut image_orientations = None;
                    let mut gravity_vectors = None;
                    if is_compressed {
                        if let Some(bytes) = util::decompress_from_base91(
                            obj.get("raw_imu")
                                .and_then(|x| x.as_str())
                                .unwrap_or_default(),
                        ) {
                            if let Ok(data) = bincode::serde::decode_from_slice::<Vec<TimeIMU>, _>(
                                &bytes,
                                bincode::config::legacy(),
                            ) {
                                raw_imu = data.0;
                            }
                        }
                        if let Some(bytes) = util::decompress_from_base91(
                            obj.get("quaternions")
                                .and_then(|x| x.as_str())
                                .unwrap_or_default(),
                        ) {
                            if let Ok(data) = bincode::serde::decode_from_slice::<TimeQuat, _>(
                                &bytes,
                                bincode::config::legacy(),
                            ) {
                                quaternions = data.0;
                            }
                        }
                        if let Some(bytes) = util::decompress_from_base91(
                            obj.get("image_orientations")
                                .and_then(|x| x.as_str())
                                .unwrap_or_default(),
                        ) {
                            if let Ok(data) = bincode::serde::decode_from_slice::<TimeQuat, _>(
                                &bytes,
                                bincode::config::legacy(),
                            ) {
                                image_orientations = Some(data.0);
                            }
                        }
                        if let Some(bytes) = util::decompress_from_base91(
                            obj.get("gravity_vectors")
                                .and_then(|x| x.as_str())
                                .unwrap_or_default(),
                        ) {
                            if let Ok(data) = bincode::serde::decode_from_slice::<TimeVec, _>(
                                &bytes,
                                bincode::config::legacy(),
                            ) {
                                gravity_vectors = Some(data.0);
                            }
                        }
                    } else {
                        if let Some(ri) = obj.get("raw_imu") {
                            if ri.is_array() {
                                raw_imu = serde_json::from_value(ri.clone()).unwrap_or_default();
                            }
                        }
                        quaternions = obj
                            .get("quaternions")
                            .and_then(|x| x.as_object())
                            .and_then(|x| {
                                let mut ret = TimeQuat::new();
                                for (k, v) in x {
                                    if let Ok(ts) = k.parse::<i64>() {
                                        if let Some(v) = v.as_array() {
                                            let v = v
                                                .into_iter()
                                                .filter_map(|vv| vv.as_f64())
                                                .collect::<Vec<f64>>();
                                            if v.len() == 4 {
                                                let quat = Quat64::from_quaternion(
                                                    nalgebra::Quaternion::from_vector(
                                                        Vector4::new(v[0], v[1], v[2], v[3]),
                                                    ),
                                                );
                                                ret.insert(ts, quat);
                                            }
                                        }
                                    }
                                }
                                if !ret.is_empty() { Some(ret) } else { None }
                            })
                            .unwrap_or_default();
                    }

                    if !raw_imu.is_empty() {
                        ::log::info!(
                            "[import_gyroflow] → branch A: embedded raw_imu ({} samples, {} quats)",
                            raw_imu.len(),
                            quaternions.len()
                        );
                        let md = crate::gyro_source::FileMetadata {
                            imu_orientation: obj
                                .get("imu_orientation")
                                .and_then(|x| x.as_str().map(|x| x.to_string()))
                                .or_else(|| built_in_gyro.as_ref().ok().and_then(|md| md.imu_orientation.clone())),
                            detected_source: obj.get("detected_source")
                                .and_then(|x| x.as_str().map(str::to_owned))
                                .or_else(|| built_in_gyro.as_ref().ok().and_then(|md| md.detected_source.clone()))
                                .or_else(|| Some("Gyroflow file".into())),
                            quaternions,
                            gravity_vectors,
                            image_orientations,
                            raw_imu,
                            ..built_in_gyro.as_ref().ok().cloned().unwrap_or_default()
                        };

                        let mut gyro = self.gyro.write();
                        gyro.load_from_telemetry(md);
                    } else if let Ok(ref md) = built_in_gyro {
                        ::log::info!(
                            "[import_gyroflow] → branch B: built_in_gyro (raw_imu={}, quats={}, has_motion={})",
                            md.raw_imu.len(),
                            md.quaternions.len(),
                            md.has_motion()
                        );
                        let mut gyro = self.gyro.write();
                        ::log::info!(
                            "[import_gyroflow] → branch B: gyro.duration_ms={}, imu_orientation={:?}",
                            gyro.duration_ms,
                            md.imu_orientation
                        );
                        gyro.load_from_telemetry(built_in_gyro.unwrap());
                        {
                            let fm = gyro.file_metadata.read();
                            ::log::info!(
                                "[import_gyroflow] → branch B after load: raw_imu={}, quats={}, self.raw_imu_len={}",
                                fm.raw_imu.len(),
                                gyro.quaternions.len(),
                                gyro.raw_imu(&fm).len()
                            );
                        }
                    } else if gyro_file_exists && blocking {
                        ::log::info!(
                            "[import_gyroflow] → branch C: load from file '{}'",
                            filesystem::get_filename(&gyro_url)
                        );
                        let mut file = filesystem::open_file(&gyro_url, false, false)?;
                        let filesize = file.size;
                        if let Err(e) = self.load_gyro_data(
                            file.get_file(),
                            filesize,
                            &gyro_url,
                            is_main_video,
                            &load_options,
                            progress_cb,
                            cancel_flag,
                        ) {
                            ::log::warn!("Failed to load gyro data from {:?}: {:?}", gyro_url, e);
                        }
                    } else {
                        ::log::warn!(
                            "[import_gyroflow] → branch D: no gyro loaded! file_exists={} blocking={}",
                            gyro_file_exists,
                            blocking
                        );
                    }
                } else if gyro_file_exists && blocking {
                    ::log::info!(
                        "[import_gyroflow] → branch E: is_main_video load from file '{}'",
                        filesystem::get_filename(&gyro_url)
                    );
                    let mut file = filesystem::open_file(&gyro_url, false, false)?;
                    let filesize = file.size;
                    if let Err(e) = self.load_gyro_data(
                        file.get_file(),
                        filesize,
                        &gyro_url,
                        is_main_video,
                        &load_options,
                        progress_cb,
                        cancel_flag,
                    ) {
                        ::log::warn!("Failed to load gyro data from {:?}: {:?}", gyro_url, e);
                    }
                } else {
                    ::log::warn!("[import_gyroflow] → branch F: skipped gyro loading entirely");
                }

                let mut gyro = self.gyro.write();
                if !org_gyro_url.is_empty() { gyro.all_metadata = is_main_video; }
                if allow_external_io && !org_gyro_url.is_empty() {
                    gyro.file_url = gyro_url.clone();
                } else if !allow_external_io {
                    gyro.file_url.clear();
                }

                if let Some(v) = obj.get("lpf").and_then(|x| x.as_f64()) {
                    gyro.imu_transforms.imu_lpf = v;
                }
                if let Some(v) = obj.get("mf").and_then(|x| x.as_i64()) {
                    gyro.imu_transforms.imu_mf = v as _;
                }
                if let Some(v) = obj.get("integration_method").and_then(|x| x.as_u64()) {
                    gyro.integration_method = v as usize;
                }
                if let Some(v) = obj.get("imu_orientation").and_then(|x| x.as_str()) {
                    gyro.imu_transforms.imu_orientation = Some(v.to_string());
                }
                // `rotation`/`acc_rotation` are exported as `null` when unset. Only
                // apply values that parse as [f64; 3]: defaulting null to (0,0,0)
                // would explicitly clear a mounting rotation that was already
                // applied to this stab (e.g. by the mounting preset selector).
                if let Some(v) = obj.get("rotation") {
                    if let Ok(v) = serde_json::from_value::<[f64; 3]>(v.clone()) {
                        gyro.imu_transforms.set_imu_rotation(v[0], v[1], v[2]);
                    }
                }
                if let Some(v) = obj.get("acc_rotation") {
                    if let Ok(v) = serde_json::from_value::<[f64; 3]>(v.clone()) {
                        gyro.imu_transforms.set_acc_rotation(v[0], v[1], v[2]);
                    }
                }
                if let Some(v) = obj.get("gyro_bias") {
                    gyro.imu_transforms.gyro_bias = serde_json::from_value(v.clone()).ok();
                }
                if let Some(v) = obj.get("optical_correction_strength").and_then(|x| x.as_f64()) {
                    self.optical_settings.write().strength = v;
                }
                if let Some(v) = obj.get("optical_correction_per_frame").and_then(|x| x.as_bool()) {
                    self.optical_settings.write().per_frame = v;
                } else if !*is_preset {
                    self.optical_settings.write().per_frame = obj.get("optical_correction").and_then(|v| v.as_str()).is_none();
                }
                {
                    let mut ui = self.optical_ui.write();
                    if legacy_reconstruction { ui.stab_enabled = false; }
                    if let Some(v) = obj.get("optical_correction_enabled").and_then(|x| x.as_bool()) { ui.correction_enabled = v; }
                    if let Some(v) = obj.get("translation_stabilization_enabled").and_then(|x| x.as_bool()) { ui.translation_enabled = v; }
                    if let Some(v) = obj.get("translation_reference").and_then(|x| x.as_f64()) { ui.translation_settings.reference = v.clamp(0.0, 2.0); }
                    if let Some(v) = obj.get("translation_smoothness").and_then(|x| x.as_f64()) { ui.translation_settings.smoothness_s = v.clamp(0.1, 10.0); }
                    if let Some(v) = obj.get("translation_along_axis").and_then(|x| x.as_bool()) { ui.translation_settings.along_axis = v; }
                    if let Some(v) = obj.get("translation_auto").and_then(|x| x.as_bool()) { ui.translation_settings.auto = v; }
                    else if ["translation_stabilization_enabled", "translation_reference", "translation_smoothness", "translation_along_axis"].iter().any(|key| obj.contains_key(*key)) {
                        // Projects and presets with manual controls predate the automatic option.
                        ui.translation_settings.auto = false;
                    }
                }
                if !*is_preset || legacy_reconstruction { gyro.optical_stab = None; }
                if !*is_preset {
                    gyro.optical_residual = None;
                    if let Some(value) = obj.get("optical_residual_rotation") {
                        match util::decompress_from_base91_cbor::<gyro_source::OpticalResidualRotation>(value.as_str().unwrap_or_default()) {
                            Ok(r) => gyro.optical_residual = Some(r),
                            Err(error) => ::log::warn!("Failed to load the residual rotation: {:?}", error),
                        }
                    }
                    gyro.optical_translation = None;
                    if let Some(value) = obj.get("optical_translation") {
                        match util::decompress_from_base91_cbor::<gyro_source::OpticalTranslation>(value.as_str().unwrap_or_default()) {
                            Ok(mut translation) => {
                                {
                                    let mut ui = self.optical_ui.write();
                                    // Partial older projects rendered with the payload's settings. Preserve those
                                    // for missing controls, while explicit top-level values remain authoritative.
                                    if obj.get("translation_reference").and_then(|x| x.as_f64()).is_none() { ui.translation_settings.reference = translation.settings.reference; }
                                    if obj.get("translation_smoothness").and_then(|x| x.as_f64()).is_none() { ui.translation_settings.smoothness_s = translation.settings.smoothness_s; }
                                    if obj.get("translation_along_axis").and_then(|x| x.as_bool()).is_none() { ui.translation_settings.along_axis = translation.settings.along_axis; }
                                    if obj.get("translation_auto").and_then(|x| x.as_bool()).is_none() { ui.translation_settings.auto = translation.settings.auto; }
                                    translation.settings = ui.translation_settings;
                                }
                                translation.validate_geometry();
                                gyro.optical_translation = Some(translation);
                            }
                            Err(error) => ::log::warn!("Failed to load optical translation: {:?}", error),
                        }
                    }
                }
                ignore_file_motion = obj.get("ignore_file_motion").and_then(|x| x.as_bool());
                if let Some(value) = obj.get("optical_correction") {
                    match util::decompress_from_base91_cbor::<gyro_source::OpticalCorrection>(value.as_str().unwrap_or_default()) {
                        Ok(mut correction) => {
                            // Legacy gyro corrections have no reconstruction dependency fingerprint.
                            // A stored video_base alone does not make a gyro correction a visual input.
                            let visual_trajectory = !correction.video_base.is_empty()
                                && ignore_file_motion.unwrap_or_else(|| !gyro.has_motion());
                            if legacy_reconstruction && !visual_trajectory {
                                gyro.set_optical_correction(None);
                                self.optical_ui.write().correction_enabled = false;
                                obj.insert("optical_correction_enabled".into(), serde_json::Value::Bool(false));
                            } else {
                                if let Some(v) = obj.get("optical_correction_enabled").and_then(|x| x.as_bool()) {
                                    correction.enabled = v;
                                }
                                gyro.set_optical_correction(Some(correction));
                            }
                        }
                        Err(error) => ::log::warn!("Failed to load optical correction: {:?}", error),
                    }
                }

                follow_optical_ui(&mut gyro, &self.optical_ui.read());
                gyro.apply_transforms();

                {
                    // The curves of a project file only stand in until the next recompute: they may come from another build
                    // (older ones stored millimetres, the renderer projects with output pixels) or from other lens metadata
                    // or settings than the ones loaded now. The base curve they'd be derived from is not stored, so the
                    // next recompute extracts it (and derives the curves it computed itself) from the loaded data
                    let mut params = self.params.write();
                    if let Ok(fls) = util::decompress_from_base91_cbor::<Vec<Option<f64>>>(
                        obj.get("focal_lengths")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    ) {
                        params.focal_lengths = fls;
                    }
                    if let Ok(fls) = util::decompress_from_base91_cbor::<Vec<Option<f64>>>(
                        obj.get("smoothed_focal_lengths")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    ) {
                        params.smoothed_focal_lengths = fls;
                    }
                    params.focal_length_base.clear();
                    params.focal_length_base_key = 0;
                }

                obj.remove("raw_imu");
                obj.remove("quaternions");
                obj.remove("smoothed_quaternions");
                obj.remove("image_orientations");
                obj.remove("gravity_vectors");
                obj.remove("file_metadata");
                obj.remove("focal_lengths");
                obj.remove("smoothed_focal_lengths");
                obj.remove("optical_correction");
                obj.remove("optical_translation");
                obj.remove("optical_residual_rotation");
            }
            if let Some(mut lens) = imported_lens {
                if restored_video_lens && !has_authored_lens_geometry {
                    // Queue sync, output and shutter settings can be saved on a lens with no matrix.
                    let mut restored = self.lens.write();
                    if let Some(sync) = lens.sync_settings.take() { restored.sync_settings = Some(sync); }
                    if let Some(size) = lens.output_dimension.take() { restored.output_dimension = Some(size); }
                    restored.global_shutter |= lens.global_shutter;
                    if let Some(readout) = lens.frame_readout_time.filter(|v| v.is_finite()) {
                        restored.frame_readout_time = Some(readout);
                    }
                    if lens.frame_readout_direction.is_some() {
                        restored.frame_readout_direction = lens.frame_readout_direction;
                    } else if lens.frame_readout_time.is_some_and(|v| v < 0.0) {
                        restored.frame_readout_direction = Some(ReadoutDirection::BottomToTop);
                    }
                }
                if !*is_preset {
                    let mut params = self.params.write();
                    if saved_readout_time.is_none() {
                        if let Some(readout) = lens.frame_readout_time.filter(|v| v.is_finite()) {
                            params.frame_readout_time = readout.abs();
                            if readout < 0.0 { params.frame_readout_direction = ReadoutDirection::BottomToTop; }
                        }
                    }
                    if let Some(direction) = lens.frame_readout_direction {
                        params.frame_readout_direction = direction;
                    }
                }
                if has_authored_lens_geometry || !restored_video_lens {
                    let db = self.lens_profile_db.read();
                    lens.resolve_interpolations(&db);
                    *self.lens.write() = lens;
                }
                has_calibration_data = true;
            }
            if let Some(serde_json::Value::Object(obj)) = obj.get_mut("stabilization") {
                let project_import_gate = crate::settings::project_import_gate();
                let saved_method = obj.get("method").and_then(|x| x.as_str()).map(str::to_owned);
                if project_import_gate {
                    // Real projects retain supported saved methods; default presets keep the current method.
                    let keep_method = !*is_preset && matches!(saved_method.as_deref(), Some("Default" | "Optimal path"));
                    for (field, _) in crate::settings::GATED_PROJECT_STABILIZATION_FIELDS {
                        let explicit_crop = (*is_preset || keep_method || saved_method.is_none()) && matches!(*field,
                            "max_zoom" | "max_zoom_iterations" | "adaptive_zoom_window" | "adaptive_zoom_method"
                        );
                        if !explicit_crop && (*field != "method" || !keep_method) { obj.remove(*field); }
                    }
                }
                let mut params = self.params.write();
                if let Some(v) = obj.get("fov").and_then(|x| x.as_f64()) {
                    params.fov = v;
                }
                if let Some(v) = obj.get("frame_readout_time").and_then(|x| x.as_f64()) {
                    params.frame_readout_time = v;
                    if v < 0.0 {
                        params.frame_readout_direction = ReadoutDirection::BottomToTop;
                    }
                }
                if let Some(v) = obj.get("frame_readout_direction").and_then(|x| x.as_i64()) {
                    params.frame_readout_direction = (v as i32).into();
                }
                if let Some(v) = obj.get("frame_readout_direction").and_then(|x| x.as_str()) {
                    params.frame_readout_direction = v.into();
                }
                if let Some(v) = obj.get("adaptive_zoom_window").and_then(|x| x.as_f64()) {
                    params.adaptive_zoom_window = v;
                }
                if let Some(v) = obj.get("lens_correction_amount").and_then(|x| x.as_f64()) {
                    params.lens_correction_amount = v;
                }
                if let Some(v) = obj.get("frame_offset").and_then(|x| x.as_i64()) {
                    params.frame_offset = v as i32;
                }
                if let Some(v) = obj.get("horizontal_rs").and_then(|x| x.as_bool()) {
                    if v {
                        params.frame_readout_direction = if params.frame_readout_time < 0.0 {
                            ReadoutDirection::RightToLeft
                        } else {
                            ReadoutDirection::LeftToRight
                        };
                    }
                }
                if let Some(v) = obj.get("max_zoom") {
                    if v.is_null() {
                        params.max_zoom = None;
                        params.max_zoom_linked = false;
                    } else if let Some(v) = v.as_f64() {
                        params.max_zoom = Some(v);
                        params.max_zoom_linked = false;
                    }
                }
                if let Some(v) = obj.get("fixed_zoom").and_then(|x| x.as_bool()) {
                    params.fixed_zoom = v;
                    if v { params.max_zoom_linked = false; }
                } else if !*is_preset { params.fixed_zoom = false; }
                if let Some(v) = obj.get("max_zoom_iterations").and_then(|x| x.as_i64()) {
                    params.max_zoom_iterations = v as _;
                }

                if let Some(v) = obj.get("video_speed").and_then(|x| x.as_f64()) {
                    params.video_speed = v;
                }
                if let Some(v) = obj
                    .get("video_speed_affects_smoothing")
                    .and_then(|x| x.as_bool())
                {
                    params.video_speed_affects_smoothing = v;
                }
                if let Some(v) = obj
                    .get("video_speed_affects_zooming")
                    .and_then(|x| x.as_bool())
                {
                    params.video_speed_affects_zooming = v;
                }
                if let Some(v) = obj
                    .get("video_speed_affects_zooming_limit")
                    .and_then(|x| x.as_bool())
                {
                    params.video_speed_affects_zooming_limit = v;
                }

                if let Some(center_offs) = obj
                    .get("adaptive_zoom_center_offset")
                    .and_then(|x| x.as_array())
                {
                    params.adaptive_zoom_center_offset = (
                        center_offs
                            .get(0)
                            .and_then(|x| x.as_f64())
                            .unwrap_or_default(),
                        center_offs
                            .get(1)
                            .and_then(|x| x.as_f64())
                            .unwrap_or_default(),
                    );
                }
                if let Some(x) = obj.get("additional_rotation").and_then(|x| x.as_array()) {
                    params.additional_rotation = (
                        x.get(0).and_then(|x| x.as_f64()).unwrap_or_default(),
                        x.get(1).and_then(|x| x.as_f64()).unwrap_or_default(),
                        x.get(2).and_then(|x| x.as_f64()).unwrap_or_default(),
                    );
                }
                if let Some(x) = obj.get("additional_translation").and_then(|x| x.as_array()) {
                    params.additional_translation = (
                        x.get(0).and_then(|x| x.as_f64()).unwrap_or_default(),
                        x.get(1).and_then(|x| x.as_f64()).unwrap_or_default(),
                        x.get(2).and_then(|x| x.as_f64()).unwrap_or_default(),
                    );
                }
                if let Some(zooming_method) =
                    obj.get("adaptive_zoom_method").and_then(|x| x.as_i64())
                {
                    params.adaptive_zoom_method = zooming_method as i32;
                }

                if let Some(method) = obj.get("method").and_then(|x| x.as_str()) {
                    let method_idx = self
                        .get_smoothing_algs()
                        .iter()
                        .enumerate()
                        .find(|(_, m)| method == m.as_str())
                        .map(|(idx, _)| idx)
                        .unwrap_or(smoothing::OPTIMAL_ID);

                    self.smoothing.write().set_current(method_idx);
                }

                let mut smoothing = self.smoothing.write();
                let smoothing_alg = smoothing.current_mut();
                if project_import_gate {
                    // Identical parameter names can have different meanings across algorithms.
                    if *is_preset && saved_method.as_deref() == Some("Default") && smoothing_alg.get_name() == "Optimal path" {
                        obj.remove("smoothing_params");
                    } else {
                        let accepted: Vec<String> = smoothing_alg.get_parameters_json()
                            .as_array()
                            .map(|arr| arr.iter().filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(str::to_owned)).collect())
                            .unwrap_or_default();
                        if let Some(serde_json::Value::Array(list)) = obj.get_mut("smoothing_params") {
                            list.retain(|p| p.get("name").and_then(|n| n.as_str()).is_some_and(|n| accepted.iter().any(|a| a == n)));
                        }
                    }
                }
                let empty_vec = Vec::new();
                let smoothing_params = obj
                    .get("smoothing_params")
                    .and_then(|x| x.as_array())
                    .unwrap_or(&empty_vec);
                for param in smoothing_params {
                    (|| -> Option<()> {
                        let name = param.get("name").and_then(|x| x.as_str())?;
                        let value = param.get("value").and_then(|x| x.as_f64())?;
                        smoothing_alg.set_parameter(name, value);
                        Some(())
                    })();
                }
                if smoothing_alg.get_name() == "Optimal path" {
                    params.update_linked_max_zoom(smoothing_alg.get_parameter("smoothness"));
                }
                if let Some(horizon_amount) =
                    obj.get("horizon_lock_amount").and_then(|x| x.as_f64())
                {
                    if let Some(horizon_roll) =
                        obj.get("horizon_lock_roll").and_then(|x| x.as_f64())
                    {
                        let horizon_pitch_enabled = obj
                            .get("horizon_lock_pitch_enabled")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        let horizon_pitch = obj
                            .get("horizon_lock_pitch")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(0.0);
                        let turn_threshold = obj
                            .get("turn_threshold")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(5.0);
                        let turn_smoothing_ms = obj
                            .get("turn_smoothing_ms")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(500.0);
                        let turn_multiplier = obj
                            .get("turn_multiplier")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(1.0);
                        let tilt_accel_limit = obj
                            .get("tilt_accel_limit")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(f64::INFINITY);
                        let automatic_lock = obj
                            .get("automatic_lock")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        smoothing.horizon_lock.set_horizon(
                            horizon_amount,
                            horizon_roll,
                            horizon_pitch_enabled,
                            horizon_pitch,
                            automatic_lock,
                            turn_threshold,
                            turn_smoothing_ms,
                            turn_multiplier,
                            tilt_accel_limit,
                        );
                    }
                }
                if let Some(v) = obj.get("use_gravity_vectors").and_then(|x| x.as_bool()) {
                    self.gyro.write().set_use_gravity_vectors(v);
                }
                if let Some(v) = obj
                    .get("horizon_lock_integration_method")
                    .and_then(|x| x.as_i64())
                {
                    self.gyro
                        .write()
                        .set_horizon_lock_integration_method(v as i32);
                }

                if let Some(v) = obj
                    .get("focal_length_smoothing_enabled")
                    .and_then(|x| x.as_bool())
                {
                    params.focal_length_smoothing_enabled = v;
                }
                if let Some(v) = obj
                    .get("focal_length_max_zoom_rate")
                    .and_then(|x| x.as_f64())
                {
                    params.focal_length_max_zoom_rate = v.clamp(0.01, 10.0);
                }
                if let Some(v) = obj
                    .get("lens_metadata_delay_frames")
                    .and_then(|x| x.as_i64())
                {
                    params.lens_metadata_delay_frames = v.clamp(-30, 30) as i32;
                }
                if let Some(v) = obj.get("lens_breathing_enabled").and_then(|x| x.as_bool()) {
                    params.lens_breathing_enabled = v;
                }

                obj.remove("adaptive_zoom_fovs");
            }
            if let Some(serde_json::Value::Object(obj)) = obj.get_mut("output") {
                if let Some(w) = obj.get("output_width").and_then(|x| x.as_u64()) {
                    if let Some(h) = obj.get("output_height").and_then(|x| x.as_u64()) {
                        output_size = Some((w as usize, h as usize));
                        if *is_preset {
                            self.input_file.write().preset_output_size =
                                Some((w as usize, h as usize));
                        }
                    }
                }
                if is_plugin {
                    if let Some(i) = obj.get("interpolation").and_then(|x| x.as_str()) {
                        self.stabilization.write().interpolation = i.into();
                    }
                }
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                if allow_external_io
                    && let Some(v) = obj
                        .get("output_folder_bookmark")
                        .and_then(|x| x.as_str())
                        .filter(|x| !x.is_empty())
                {
                    let (resolved, _is_stale) = filesystem::apple::resolve_bookmark(v, url);
                    if !resolved.is_empty() {
                        filesystem::folder_access_granted(&resolved);
                        obj.insert("output_folder".into(), serde_json::Value::String(resolved));
                    }
                }
            }

            if let Some(serde_json::Value::Object(offsets)) = obj.get("offsets") {
                // Unbake: add the *current* source's display anchor (= video
                // track elst.media_time) to each (key, value). Mirrors the
                // bake performed in export_gyroflow_data. When current source
                // has no elst (CRM, most other containers), or the file was
                // saved on a non-anchor source, this is a no-op.
                let current_anchor_us = self.params.read().video_display_anchor_us.unwrap_or(0);
                let current_anchor_ms = current_anchor_us as f64 / 1000.0;

                let parsed: BTreeMap<i64, f64> = offsets
                    .iter()
                    .filter_map(|(k, v)| {
                        let k_us: i64 = k.parse().ok()?;
                        let v_ms: f64 = v.as_f64()?;
                        Some((k_us + current_anchor_us, v_ms + current_anchor_ms))
                    })
                    .collect();

                if current_anchor_us != 0 {
                    ::log::info!(
                        "Display anchor un-baked on import: +{} us (current source elst); {} offsets",
                        current_anchor_us,
                        parsed.len()
                    );
                }

                let mut gyro = self.gyro.write();
                gyro.set_offsets(parsed);
                self.keyframes.write().update_gyro(&gyro);
            }
            if let Some(v) = ignore_file_motion {
                self.set_ignore_file_motion(v);
            }
            obj.remove("offsets");

            if let Some(keyframes) = obj.get("keyframes") {
                let explicit_max_zoom = {
                    let mut manager = self.keyframes.write();
                    manager.deserialize(keyframes);
                    manager.is_keyframed(&KeyframeType::MaxZoom)
                };
                if explicit_max_zoom {
                    self.params.write().max_zoom_linked = false;
                }
            }

            if let Some(start) = obj.get("trim_start").and_then(|x| x.as_f64()) {
                if let Some(end) = obj.get("trim_end").and_then(|x| x.as_f64()) {
                    self.params.write().trim_ranges = vec![(start, end)];
                }
            }

            let duration_ms = self.params.read().duration_ms.max(1.0);
            if let Some(ranges) = obj.get("trim_ranges_ms").and_then(|x| x.as_array()) {
                let ranges = ranges
                    .iter()
                    .filter_map(|x| {
                        let x = x.as_array()?;
                        if x.len() == 2 {
                            let mut end_range = x[1].as_f64()?;
                            if end_range < 0.0 {
                                end_range = duration_ms + end_range;
                            }
                            Some((x[0].as_f64()? / duration_ms, end_range / duration_ms))
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();
                self.params.write().trim_ranges = ranges;
            } else if let Some(ranges) = obj.get("trim_ranges").and_then(|x| x.as_array()) {
                // Deprecated
                let ranges = ranges
                    .iter()
                    .filter_map(|x| {
                        let x = x.as_array()?;
                        if x.len() == 2 {
                            Some((x[0].as_f64()?, x[1].as_f64()?))
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();
                self.params.write().trim_ranges = ranges;
            }

            {
                let mut params = self.params.write();
                if let Some(v) = obj.get("background_color").and_then(|x| x.as_array()) {
                    if v.len() == 4 {
                        params.background = nalgebra::Vector4::new(
                            v[0].as_f64().unwrap_or_default() as f32,
                            v[1].as_f64().unwrap_or_default() as f32,
                            v[2].as_f64().unwrap_or_default() as f32,
                            v[3].as_f64().unwrap_or_default() as f32,
                        );
                    }
                }
                if let Some(v) = obj.get("background_mode").and_then(|x| x.as_i64()) {
                    params.background_mode = stabilization_params::BackgroundMode::from(v as i32);
                }
                if let Some(v) = obj.get("background_margin").and_then(|x| x.as_f64()) {
                    params.background_margin = v;
                }
                if let Some(v) = obj
                    .get("background_margin_feather")
                    .and_then(|x| x.as_f64())
                {
                    params.background_margin_feather = v;
                }
                if let Some(v) = obj
                    .get("light_refraction_coefficient")
                    .and_then(|x| x.as_f64())
                {
                    params.light_refraction_coefficient = v;
                }
            }

            {
                let mut input_file = self.input_file.write();
                if *is_preset {
                    if let Some(name) = obj.get("name").and_then(|x| x.as_str()) {
                        input_file.preset_name = Some(name.into());
                    } else if let Some(url) = url {
                        input_file.preset_name =
                            Some(filesystem::get_filename(url).replace(".gyroflow", ""));
                    } else {
                        input_file.preset_name = Some("Untitled".into());
                    }
                }
                if let Some(seq_start) = obj.get("image_sequence_start").and_then(|x| x.as_i64()) {
                    input_file.image_sequence_start = seq_start as i32;
                }
                if let Some(seq_fps) = obj.get("image_sequence_fps").and_then(|x| x.as_f64()) {
                    input_file.image_sequence_fps = seq_fps;
                }
                if allow_external_io && !org_video_url.is_empty() {
                    if full_data_included {
                        input_file.url = org_video_url;
                    } else if filesystem::can_open_file(&video_url) {
                        input_file.url = video_url;
                    }
                } else if !allow_external_io {
                    input_file.url.clear();
                    input_file.project_file_url = None;
                }
            }

            if blocking {
                self.recompute_gyro();

                if let Some(output_size) = output_size {
                    if output_size.0 > 0 && output_size.1 > 0 {
                        self.set_output_size(output_size.0, output_size.1);
                    }
                }
                self.init_size();
                self.recompute_blocking();
            }

            if restored_video_lens && self.lens.read().fisheye_params.camera_matrix.len() == 3 {
                // The controller uses this section to announce the effective lens to the UI.
                obj.insert("calibration_data".into(), self.lens.read().get_json_value()?);
            }

            // Establish the project lens once every section has been applied, so the
            // captured lens correction amount is the project's rather than whatever
            // was in effect before the import.
            //
            // Presets are excluded: they travel through the same import path and a
            // user-authored preset may well carry `calibration_data`, but a preset is
            // not a project and must not produce a `Now` entry.
            // A real project always defines this state, so importing one without
            // calibration data clears whatever a previous project left behind.
            if !*is_preset {
                *self.project_lens.write() = has_calibration_data.then(|| {
                    let lens_index = {
                        let gyro = self.gyro.read();
                        let md = gyro.file_metadata.read();
                        niyien_lens_presets::extract_lens_index(&md.additional_data)
                    };
                    let lens_correction_amount = self.params.read().lens_correction_amount;
                    niyien_lens_presets::project_lens_from_lens_profile(
                        &self.lens.read(),
                        lens_index,
                        lens_correction_amount,
                    )
                });
            }
        }
        if legacy_reconstruction {
            // Returned to the importer only; exports are built from the restored manager.
            obj["legacy_reconstruction_skipped"] = serde_json::Value::Bool(true);
        }
        Ok(obj)
    }

    pub fn project_has_motion_data(data: &[u8]) -> bool {
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_slice(&data) {
            if let Some(serde_json::Value::Object(obj)) = obj.get("gyro_source") {
                let built_in_gyro: std::io::Result<crate::gyro_source::FileMetadata> =
                    util::decompress_from_base91_cbor(
                        obj.get("file_metadata")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    );
                if built_in_gyro
                    .as_ref()
                    .map(|x| x.has_motion())
                    .unwrap_or_default()
                {
                    return true;
                }

                // Compatibility with older formats
                let is_compressed = obj
                    .get("raw_imu")
                    .map(|x| x.is_string())
                    .unwrap_or_default();
                if is_compressed {
                    if let Some(bytes) = util::decompress_from_base91(
                        obj.get("raw_imu")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    ) {
                        if let Ok(data) = bincode::serde::decode_from_slice::<
                            Vec<crate::gyro_source::TimeIMU>,
                            _,
                        >(
                            &bytes, bincode::config::legacy()
                        ) {
                            if !data.0.is_empty() {
                                return true;
                            }
                        }
                    }
                    if let Some(bytes) = util::decompress_from_base91(
                        obj.get("quaternions")
                            .and_then(|x| x.as_str())
                            .unwrap_or_default(),
                    ) {
                        if let Ok(data) = bincode::serde::decode_from_slice::<TimeQuat, _>(
                            &bytes,
                            bincode::config::legacy(),
                        ) {
                            if !data.0.is_empty() {
                                return true;
                            }
                        }
                    }
                } else {
                    if let Some(ri) = obj.get("raw_imu") {
                        if let Some(ri) = ri.as_array() {
                            if !ri.is_empty() {
                                return true;
                            }
                        }
                    }
                    if let Some(x) = obj.get("quaternions").and_then(|x| x.as_object()) {
                        if !x.is_empty() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    pub fn load_video_file<T: Read + Seek>(
        &self,
        stream: &mut T,
        filesize: usize,
        url: &str,
        mut metadata: Option<telemetry_parser::util::VideoMetadata>,
        is_plugin: bool,
    ) -> Result<telemetry_parser::util::VideoMetadata, GyroflowCoreError> {
        if metadata.is_none() {
            metadata = Some(util::get_video_metadata(stream, filesize, url)?);
        }
        let metadata = metadata.unwrap();
        log::info!("Loading video file: {metadata:?}");

        if metadata.width > 0
            && metadata.height > 0
            && metadata.duration_s > 0.0
            && metadata.fps > 0.0
        {
            let video_size = (metadata.width as usize, metadata.height as usize);
            // Floating point multiplication can put a whole frame count a few ulps above its integer.
            let frame_count = (metadata.duration_s * metadata.fps - 1e-6).ceil().max(1.0) as usize;

            self.init_from_video_data(
                metadata.duration_s * 1000.0,
                metadata.fps,
                frame_count,
                video_size,
            );
            self.set_video_rotation(((360 - metadata.rotation) % 360) as f64);
            *self.camera_id.write() = None;
            let _ = self.load_gyro_data(
                stream,
                filesize,
                url,
                true,
                &Default::default(),
                |_| (),
                Arc::new(AtomicBool::new(false)),
            );

            let has_builtin_profile = {
                let gyro = self.gyro.read();
                let file_metadata = gyro.file_metadata.read();
                file_metadata
                    .lens_profile
                    .as_ref()
                    .map(|y| y.is_object())
                    .unwrap_or_default()
            };

            let id_str = self
                .camera_id
                .read()
                .as_ref()
                .map(|v| v.get_identifier_for_autoload())
                .unwrap_or_default();
            if !id_str.is_empty() && !has_builtin_profile {
                let mut db = self.lens_profile_db.read();
                if !db.loaded {
                    drop(db);
                    {
                        let mut db = self.lens_profile_db.write();
                        db.load_all();
                    }
                    db = self.lens_profile_db.read();
                }
                if db.contains_id(&id_str) {
                    match self.load_lens_profile(&id_str) {
                        Ok(_) => {
                            let (fr, frd) = {
                                let lens = self.lens.read();
                                (lens.frame_readout_time, lens.frame_readout_direction)
                            };
                            if let Some(fr) = fr {
                                let mut params = self.params.write();
                                params.frame_readout_time = fr.abs();
                                params.frame_readout_direction = frd.unwrap_or(if fr < 0.0 {
                                    ReadoutDirection::BottomToTop
                                } else {
                                    ReadoutDirection::TopToBottom
                                });
                            }
                        }
                        Err(e) => {
                            log::error!("An error occured: {e:?}");
                            return Err(e);
                        }
                    }
                }
            }
            let mut output_width = metadata.width;
            let mut output_height = metadata.height;
            if let Some(output_dim) = self.lens.read().output_dimension.clone() {
                output_width = output_dim.w;
                output_height = output_dim.h;
            }
            let (output_width, output_height) = rotated_output_dim(
                (output_width, output_height), self.params.read().video_rotation,
            );
            self.set_size(video_size.0, video_size.1);
            self.set_output_size(output_width, output_height);

            // Apply default preset
            let local_path =
                lens_profile_database::LensProfileDatabase::get_path().join("default.gyroflow");
            let settings_path = settings::data_dir()
                .join("lens_profiles")
                .join("default.gyroflow");
            let default_preset = if settings_path.exists() { settings_path } else { local_path };
            if let Ok(data) = filesystem::read_to_string(default_preset.to_str().unwrap()) {
                let data = settings::prepare_default_preset(&data);
                let _ = self.import_gyroflow_data(
                    data.as_bytes(),
                    true,
                    Some(default_preset.to_str().unwrap()),
                    |_| (),
                    Arc::new(AtomicBool::new(false)),
                    &mut true,
                    is_plugin,
                );
            }
        }
        Ok(metadata)
    }

    pub fn set_device(&self, i: i32) {
        self.params.write().current_device = i;
        let mut l = self.stabilization.write();
        l.set_device(i as isize);
    }

    pub fn set_keyframe(&self, typ: &KeyframeType, timestamp_us: i64, value: f64) {
        self.keyframes.write().set(typ, timestamp_us, value);
        self.keyframes_updated(typ);
    }
    pub fn set_keyframe_easing(&self, typ: &KeyframeType, timestamp_us: i64, easing: Easing) {
        self.keyframes.write().set_easing(typ, timestamp_us, easing);
        self.keyframes_updated(typ);
    }
    pub fn keyframe_easing(&self, typ: &KeyframeType, timestamp_us: i64) -> Option<Easing> {
        self.keyframes.read().easing(typ, timestamp_us)
    }
    pub fn set_keyframe_timestamp(&self, typ: &KeyframeType, id: u32, timestamp_us: i64) {
        self.keyframes.write().set_timestamp(typ, id, timestamp_us);
        self.keyframes_updated(typ);
    }
    pub fn keyframe_id(&self, typ: &KeyframeType, timestamp_us: i64) -> Option<u32> {
        self.keyframes.read().id(typ, timestamp_us)
    }
    pub fn remove_keyframe(&self, typ: &KeyframeType, timestamp_us: i64) {
        self.keyframes.write().remove(typ, timestamp_us);
        self.keyframes_updated(typ);
    }
    pub fn clear_keyframes_type(&self, typ: &KeyframeType) {
        self.keyframes.write().clear_type(typ);
        self.keyframes_updated(typ);
    }
    pub fn keyframe_value_at_video_timestamp(
        &self,
        typ: &KeyframeType,
        timestamp_ms: f64,
    ) -> Option<f64> {
        self.keyframes
            .read()
            .value_at_video_timestamp(typ, timestamp_ms)
    }
    pub fn is_keyframed(&self, typ: &KeyframeType) -> bool {
        self.keyframes.read().is_keyframed(typ)
    }
    fn keyframes_updated(&self, typ: &KeyframeType) {
        match typ {
            KeyframeType::MaxZoom => {
                self.params.write().max_zoom_linked = false;
                self.invalidate_smoothing();
            }
            KeyframeType::VideoRotation
            | KeyframeType::ZoomingSpeed
            | KeyframeType::AdditionalTranslationX
            | KeyframeType::AdditionalTranslationY
            | KeyframeType::AdditionalTranslationZ
            | KeyframeType::ZoomingCenterX
            | KeyframeType::ZoomingCenterY => self.invalidate_zooming(),

            KeyframeType::LockHorizonAmount
            | KeyframeType::LockHorizonRoll
            | KeyframeType::LockHorizonPitchEnabled
            | KeyframeType::LockHorizonPitch
            | KeyframeType::AdditionalRotationX
            | KeyframeType::AdditionalRotationY
            | KeyframeType::AdditionalRotationZ
            | KeyframeType::SmoothingParamTimeConstant
            | KeyframeType::SmoothingParamTimeConstant2
            | KeyframeType::SmoothingParamSmoothness
            | KeyframeType::SmoothingParamPitch
            | KeyframeType::SmoothingParamRoll
            | KeyframeType::SmoothingParamYaw => self.invalidate_smoothing(),
            _ => {}
        }
    }

    pub fn get_optimal_sync_points(
        &self,
        target_sync_points: usize,
        initial_offset: f64,
    ) -> Vec<f64> {
        let dur_ms = self.params.read().get_scaled_duration_ms();
        let trim_ranges = {
            let params = self.params.read();
            if params.trim_ranges.is_empty() {
                vec![(
                    (0.0 - initial_offset) / 1000.0,
                    (dur_ms - initial_offset) / 1000.0,
                )]
            } else {
                params
                    .trim_ranges
                    .iter()
                    .map(|x| {
                        (
                            (x.0 * dur_ms - initial_offset) / 1000.0,
                            (x.1 * dur_ms - initial_offset) / 1000.0,
                        )
                    })
                    .collect()
            }
        };

        if let Some(mut optsync) = synchronization::optimsync::OptimSync::new(&self.gyro.read()) {
            let (points, rank, ratio, rank_window_center_offset_ms) =
                optsync.run(target_sync_points, trim_ranges);
            {
                let mut sync_data = self.sync_data.write();
                sync_data.rank = rank;
                sync_data.ratio = ratio;
                sync_data.rank_window_center_offset_ms = rank_window_center_offset_ms;
            }
            // Diagnostics: pair each OptimSync ts with its (ts + initial_offset)/dur_ms
            // fraction so the [0, 1] filter's drops are traceable.
            let pre: Vec<(f64, f64)> = points
                .iter()
                .map(|x| (*x, (x + initial_offset) / dur_ms))
                .collect();
            let kept: Vec<f64> = pre
                .iter()
                .filter(|(_, v)| *v >= 0.0 && *v <= 1.0)
                .map(|(_, v)| *v)
                .collect();
            log::info!(
                "[get_optimal] dur_ms={:.1} initial_offset_ms={:.1} | optimsync_returned={} kept_after_fract_filter={} | (ts_ms, fract): {:?}",
                dur_ms,
                initial_offset,
                points.len(),
                kept.len(),
                pre
            );
            kept
        } else {
            Vec::new()
        }
    }
}

pub fn timestamp_at_frame(frame: i32, fps: f64) -> f64 {
    frame as f64 * 1000.0 / fps
}
pub fn frame_at_timestamp(timestamp_ms: f64, fps: f64) -> i32 {
    (timestamp_ms * (fps / 1000.0)).round() as i32
}

pub fn run_threaded<F>(cb: F)
where
    F: FnOnce() + Send + 'static,
{
    THREAD_POOL.spawn(cb);
}

/// `recompute_blocking` checksum gate. Default on; `GYROFLOW_SMOOTH_BLOCKING_GATE=0|off|false|no`
/// restores the pre-gate unconditional recompute of all three legs.
fn smooth_blocking_gate_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let (enabled, source) = match std::env::var("GYROFLOW_SMOOTH_BLOCKING_GATE") {
            Ok(v) => {
                let off = matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "off" | "false" | "no"
                );
                (!off, "env")
            }
            Err(_) => (true, "default"),
        };
        ::log::info!(
            target: "lifecycle",
            "smooth blocking gate resolved: enabled={enabled} source={source}"
        );
        enabled
    })
}

use std::str::FromStr;
#[derive(Debug, Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]
pub enum GyroflowProjectType {
    Simple,
    WithGyroData,
    WithProcessedData,
}
impl FromStr for GyroflowProjectType {
    type Err = serde_json::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(&format!("\"{}\"", s))
    }
}
impl ToString for GyroflowProjectType {
    fn to_string(&self) -> String {
        format!("{:?}", self)
    }
}

#[derive(thiserror::Error, Debug)]
pub enum GyroflowCoreError {
    #[error("No stabilization data at {0}. Make sure you called `ensure_ready_for_processing`")]
    NoStabilizationData(i64),

    #[error("Buffer too small")]
    BufferTooSmall,

    #[error("Size too small")]
    SizeTooSmall,

    #[error("Size mismatch ({0:?} != ({1:?})")]
    SizeMismatch((usize, usize), (usize, usize)),

    #[error("Invalid stride: {0} must be greater than width ({1})")]
    InvalidStride(i32, i32),

    #[error("Input buffer is empty")]
    InputBufferEmpty,

    #[error("Output buffer is empty")]
    OutputBufferEmpty,

    #[error("Failed to find cached wgpu in process_pixels. Key: {0}")]
    NoCachedWgpuInstance(String),

    #[error("Unsupported file format {0}")]
    UnsupportedFormat(String),

    #[error("Invalid data")]
    InvalidData,

    #[error("JSON error {0:?}")]
    JSONError(#[from] serde_json::Error),

    #[error("Filesystem error {0:?}")]
    FilesystemError(#[from] crate::filesystem::FilesystemError),

    #[error("IO error {0:?}")]
    IOError(#[from] std::io::Error),

    #[error("Unknown error")]
    Unknown,

    #[error("Previous operation still running ({0} ops in flight)")]
    LifecycleBusy(usize),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    thread_local! {
        pub(super) static TRANSLATION_SETTER_BEFORE_SYNC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
        pub(super) static OPTICAL_REFIT_BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
        pub(super) static OPTICAL_MEASUREMENTS_BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
    }

    #[test]
    fn plugin_external_io_deny_ignores_project_video_and_gyro_paths() {
        let temp = tempfile::tempdir().unwrap();
        let video_path = temp.path().join("readable-video-sentinel.mp4");
        let gyro_path = temp.path().join("readable-gyro-sentinel.gcsv");
        std::fs::write(&video_path, b"video sentinel must not be read").unwrap();
        std::fs::write(&gyro_path, b"gyro sentinel must not be read").unwrap();

        let project = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "videofile": video_path,
            "gyro_source": {
                "filepath": gyro_path
            }
        });
        let manager = StabilizationManager::default();
        let mut is_preset = false;

        manager
            .import_gyroflow_data_with_policy(
                project.to_string().as_bytes(),
                true,
                None,
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                true,
                ExternalIoPolicy::Deny,
            )
            .unwrap();

        assert!(!is_preset);
        assert!(manager.input_file.read().url.is_empty());
        assert!(manager.gyro.read().file_url.is_empty());
    }

    #[test]
    fn existing_import_entry_retains_external_io_allow_default() {
        let temp = tempfile::tempdir().unwrap();
        let video_path = temp.path().join("readable-video-sentinel.mp4");
        let gyro_path = temp.path().join("readable-gyro-sentinel.gcsv");
        std::fs::write(&video_path, b"video sentinel").unwrap();
        std::fs::write(&gyro_path, b"gyro sentinel").unwrap();
        let project = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "videofile": video_path,
            "gyro_source": {
                "filepath": gyro_path
            }
        });
        let manager = StabilizationManager::default();
        let mut is_preset = false;

        manager
            .import_gyroflow_data(
                project.to_string().as_bytes(),
                false,
                None,
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                true,
            )
            .unwrap();

        assert!(!is_preset);
        assert!(!manager.input_file.read().url.is_empty());
        assert!(!manager.gyro.read().file_url.is_empty());
    }

    // smoothing-perf-recompute-gating: recompute_blocking checksum gate tests.
    // A sentinel entry planted into smoothed_quaternions detects whether the
    // smoothing leg actually ran (a rerun rebuilds the map, dropping it).

    fn manager_with_synthetic_gyro() -> StabilizationManager {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.fps = 30.0;
            params.size = (1920, 1080);
            params.output_size = (1920, 1080);
            // frame_count = 0 keeps the zoom leg a no-op (empty timestamps)
            // and makes gyro windowing fall back to the full quats range.
            params.frame_count = 0;
            params.duration_ms = 1000.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.duration_ms = 1000.0;
            for i in 0..100i64 {
                gyro.quaternions.insert(
                    i * 10_000,
                    crate::gyro_source::Quat64::from_euler_angles(0.0, 0.0, i as f64 * 0.001),
                );
            }
        }
        manager
    }

    fn optical_project_manager() -> StabilizationManager {
        let manager = manager_with_synthetic_gyro();
        // These fixtures exercise the saved manual settings; new sessions use automatic parameters.
        manager.set_translation_auto(false);
        {
            let mut p = manager.params.write();
            p.duration_ms = 10_000.0;
        }
        manager.input_file.write().url = "file:///optical-project-fixture.mp4".into();
        {
            let mut gyro = manager.gyro.write();
            gyro.duration_ms = 10_000.0;
            let mut metadata = crate::gyro_source::FileMetadata::default();
            metadata.quaternions = (0..1000i64).map(|i| (i * 10_000,
                crate::gyro_source::Quat64::from_euler_angles(0.01 * (i as f64 * 0.03).sin(), 0.0, i as f64 * 0.001))).collect();
            gyro.load_from_telemetry(metadata);
            gyro.integrate();
        }
        manager
    }

    fn optical_export(manager: &StabilizationManager) -> serde_json::Value {
        serde_json::from_str(&manager.export_gyroflow_data(
            GyroflowProjectType::WithGyroData, "{}", None).unwrap()).unwrap()
    }

    #[test]
    fn project_restores_all_metadata_for_a_separate_motion_file() {
        let source = optical_project_manager();
        {
            let mut gyro = source.gyro.write();
            gyro.file_url = "file:///separate-motion-file.gcsv".into();
            gyro.all_metadata = true;
            gyro.file_metadata.write().per_frame_time_offsets = vec![2.0, 4.0];
        }
        let project = optical_export(&source);
        assert_eq!(project["gyro_source"]["all_metadata"], true);
        let restored = optical_import(&project);
        assert!(restored.gyro.read().all_metadata);
        assert_eq!(restored.gyro.read().file_metadata.read().frame_time_offset(10), 4.0);
        let mut legacy = project;
        legacy["gyro_source"].as_object_mut().unwrap().remove("all_metadata");
        assert!(!optical_import(&legacy).gyro.read().all_metadata);
    }

    #[test]
    fn loading_unknown_video_drops_previous_camera_and_avoids_a_rounding_frame() {
        let manager = StabilizationManager::default();
        *manager.camera_id.write() = Some(CameraIdentifier { brand: "Sony".into(), model: "previous".into(), ..Default::default() });
        let mut metadata = telemetry_parser::util::VideoMetadata::default();
        metadata.width = 1920;
        metadata.height = 1080;
        metadata.duration_s = 13.847166666666666;
        metadata.fps = 29.970029970029973;
        manager.load_video_file(&mut std::io::Cursor::new(Vec::<u8>::new()), 0, "file:///unknown-video.mp4", Some(metadata), false).unwrap();
        assert_eq!(manager.params.read().frame_count, 415);
        assert!(manager.camera_id.read().is_none());
    }

    #[test]
    fn project_without_correction_exports_new_fields_only() {
        use std::hash::{Hash, Hasher};
        let manager = optical_project_manager();
        // Keep this golden project's original explicit setting; test the new default separately.
        manager.set_smoothing_method(1);
        manager.set_translation_along_axis(false);
        manager.gyro.write().set_offset(2_000_000, 12.0);
        let mut project = optical_export(&manager);
        fn contains_correction(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::Object(obj) => obj.contains_key("optical_correction") || obj.values().any(contains_correction),
                serde_json::Value::Array(arr) => arr.iter().any(contains_correction),
                _ => false,
            }
        }
        assert!(!contains_correction(&project));
        assert_eq!(project["offsets"], serde_json::to_value(manager.gyro.read().get_offsets()).unwrap());
        let fields = project["gyro_source"].as_object_mut().unwrap();
        assert_eq!(fields.get("all_metadata"), Some(&serde_json::json!(false)));
        fields.retain(|key, _| key != "all_metadata");
        let enabled = fields.remove("optical_correction_enabled");
        let strength = fields.remove("optical_correction_strength");
        let ignored = fields.remove("ignore_file_motion");
        assert!(!fields.contains_key("stab_reconstruction_enabled"));
        assert_eq!(fields.remove("translation_stabilization_enabled"), Some(serde_json::json!(false)));
        assert_eq!(fields.remove("translation_reference"), Some(serde_json::json!(1.0)));
        assert_eq!(fields.remove("translation_smoothness"), Some(serde_json::json!(1.0)));
        assert_eq!(fields.remove("translation_along_axis"), Some(serde_json::json!(false)));
        assert_eq!(fields.remove("translation_auto"), Some(serde_json::json!(false)));
        // The horizon persistence fix adds these defaults; keep the rest of this golden unchanged.
        let horizon = project["stabilization"].as_object_mut().unwrap();
        assert_eq!(horizon.get("automatic_lock"), Some(&serde_json::json!(false)));
        assert_eq!(horizon.get("turn_threshold"), Some(&serde_json::json!(5.0)));
        assert_eq!(horizon.get("turn_smoothing_ms"), Some(&serde_json::json!(500.0)));
        assert_eq!(horizon.get("turn_multiplier"), Some(&serde_json::json!(1.0)));
        assert_eq!(horizon.get("tilt_accel_limit"), Some(&serde_json::Value::Null));
        horizon.retain(|key, _| !matches!(key.as_str(), "automatic_lock" | "turn_threshold" | "turn_smoothing_ms" | "turn_multiplier" | "tilt_accel_limit"));
        project.as_object_mut().unwrap().remove("date");
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        project.to_string().hash(&mut hash);
        // Captured before Task 7 from this fixture, using the same toolchain and DefaultHasher.
        assert_eq!(hash.finish(), 12249153544779550370);
        assert_eq!(enabled, Some(serde_json::Value::Null));
        assert_eq!(strength, Some(serde_json::json!(0.5)));
        assert_eq!(ignored, Some(serde_json::json!(false)));
    }

    #[test]
    fn horizon_lock_settings_round_trip_in_projects_and_presets() {
        let source = optical_project_manager();
        source.set_horizon_lock(87.0, 2.5, true, -4.0, true, 8.5, 730.0, 1.4, 7.5);
        for typ in [GyroflowProjectType::Simple, GyroflowProjectType::WithGyroData, GyroflowProjectType::WithProcessedData] {
            let data = source.export_gyroflow_data(typ, "{}", None).unwrap();
            let project: serde_json::Value = serde_json::from_str(&data).unwrap();
            assert_eq!(project["stabilization"]["automatic_lock"], true);
            assert_eq!(project["stabilization"]["turn_smoothing_ms"], 730.0);
            for preset in [false, true] {
                let mut input = project.clone();
                if preset { input["videofile"] = "".into(); }
                let target = StabilizationManager::default();
                let mut is_preset = false;
                target.import_gyroflow_data(input.to_string().as_bytes(), false, None, |_| (),
                    Arc::new(AtomicBool::new(false)), &mut is_preset, true).unwrap();
                assert_eq!(is_preset, preset);
                let actual = target.smoothing.read();
                let expected = source.smoothing.read();
                assert_eq!(actual.horizon_lock.get_checksum(), expected.horizon_lock.get_checksum());
                assert_eq!(actual.horizon_lock.automatic_lock, expected.horizon_lock.automatic_lock);
            }
        }
    }

    #[test]
    fn horizon_lock_unlimited_and_legacy_projects_keep_defaults() {
        let source = optical_project_manager();
        source.set_horizon_lock(100.0, 0.0, false, 0.0, true, 5.0, 500.0, 1.0, f64::INFINITY);
        let project = optical_export(&source);
        assert_eq!(project["stabilization"].get("tilt_accel_limit"), Some(&serde_json::Value::Null));
        let restored = optical_import(&project);
        assert_eq!(restored.smoothing.read().horizon_lock.tilt_accel_limit, f64::INFINITY);
        for null_fields in [false, true] {
            let mut legacy = project.clone();
            let fields = legacy["stabilization"].as_object_mut().unwrap();
            for key in ["automatic_lock", "turn_threshold", "turn_smoothing_ms", "turn_multiplier", "tilt_accel_limit"] {
                if null_fields { fields.insert(key.into(), serde_json::Value::Null); }
                else { fields.remove(key); }
            }
            let restored = optical_import(&legacy);
            let lock = restored.smoothing.read();
            assert!(!lock.horizon_lock.automatic_lock);
            assert_eq!(lock.horizon_lock.turn_threshold, 5.0);
            assert_eq!(lock.horizon_lock.turn_smoothing_ms, 500.0);
            assert_eq!(lock.horizon_lock.turn_multiplier, 1.0);
            assert_eq!(lock.horizon_lock.tilt_accel_limit, f64::INFINITY);
        }
    }

    #[test]
    fn enabling_horizon_lock_switches_optimal_path_to_default() {
        let manager = StabilizationManager::default();
        assert_eq!(manager.smoothing.read().current_id(), smoothing::OPTIMAL_ID);
        assert_eq!(manager.params.read().max_zoom, Some(120.0));
        assert!(manager.params.read().max_zoom_linked);

        // Enabling horizon lock while on Optimal path switches to Default and resets zoom budget to 180%.
        manager.set_horizon_lock(100.0, 0.0, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        assert_eq!(manager.smoothing.read().current_id(), smoothing::DEFAULT_ID);
        assert_eq!(manager.smoothing.read().current().get_name(), "Default");
        assert!(manager.smoothing.read().horizon_lock.lock_enabled);
        assert_eq!(manager.params.read().max_zoom, Some(180.0));
        assert!(!manager.params.read().max_zoom_linked);

        // Explicitly choosing Optimal path while horizon lock is already enabled stays on Optimal path
        // when adjusting horizon parameters.
        manager.set_smoothing_method(smoothing::OPTIMAL_ID);
        manager.reset_smoothing_max_zoom();
        manager.set_horizon_lock(80.0, 2.5, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        assert_eq!(manager.smoothing.read().current_id(), smoothing::OPTIMAL_ID);
        assert_eq!(manager.params.read().max_zoom, Some(120.0));

        // Disabling and re-enabling horizon lock switches back to Default again.
        manager.set_horizon_lock(0.0, 0.0, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        assert_eq!(manager.smoothing.read().current_id(), smoothing::OPTIMAL_ID);
        manager.set_horizon_lock(90.0, 0.0, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        assert_eq!(manager.smoothing.read().current_id(), smoothing::DEFAULT_ID);
        assert_eq!(manager.params.read().max_zoom, Some(180.0));

        // Other smoothing methods are not replaced when enabling horizon lock.
        manager.set_horizon_lock(0.0, 0.0, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        manager.set_smoothing_method(2); // Plain 3D
        manager.set_horizon_lock(100.0, 0.0, false, 0.0, false, 5.0, 500.0, 1.0, f64::INFINITY);
        assert_eq!(manager.smoothing.read().current_id(), 2);
    }

    fn optical_import(project: &serde_json::Value) -> StabilizationManager {
        let restored = StabilizationManager::default();
        let mut is_preset = false;
        restored.import_gyroflow_data(project.to_string().as_bytes(), true, None, |_| (),
            Arc::new(AtomicBool::new(false)), &mut is_preset, true).unwrap();
        assert!(!is_preset);
        restored
    }

    fn optical_fixture_correction(manager: &StabilizationManager) -> gyro_source::OpticalCorrection {
        use synchronization::optical_analysis::{context_checksum, measurement_params};
        gyro_source::OpticalCorrection {
            enabled: true,
            start_us: 0.0,
            spacing_us: 100_000.0,
            coeffs: (0..103).map(|i| [0.002 * (i as f32 * 0.3).sin(), 0.00137, -0.000713]).collect(),
            quats_checksum: gyro_source::optical_correction::checksum(&manager.gyro.read().quaternions),
            context_checksum: context_checksum(&measurement_params(manager)),
            frames: 300,
            measured_frames: 299,
            ..Default::default()
        }
    }

    fn optical_fixture_measurements(manager: &StabilizationManager, generation: u64) -> synchronization::optical_analysis::OpticalMeasurements {
        use synchronization::optical_analysis::{context_checksum, measurement_params, OpticalMeasurements, solver::BandMeasurement};
        let delta = |t: f64| nalgebra::Vector3::new(0.002 * (t * 1e-6 * std::f64::consts::TAU * 5.0).sin(), 0.0, 0.0);
        let mut bands = Vec::new();
        for pair in 0..30 {
            for row in 0..6 {
                let ta = pair as f64 * 1_000_000.0 / 30.0 + row as f64 * 10_000.0 / 6.0;
                let tb = ta + 1_000_000.0 / 30.0;
                bands.push(BandMeasurement { pair, ta_us: ta, tb_us: tb, rho: delta(ta) - delta(tb),
                    info: nalgebra::Matrix3::identity(), m: nalgebra::Matrix3::identity() });
            }
        }
        OpticalMeasurements { bands, stab_requested: false, stab_pairs: Vec::new(), stab_bands: Vec::new(), translation_requested: false, translation_samples: Vec::new(), translation_replay: None, residual_replay: None, scaled_fps: 30.0,
            quats_checksum: gyro_source::optical_correction::checksum(&manager.gyro.read().quaternions),
            context_checksum: context_checksum(&measurement_params(manager)),
            // A band-fitted correction comes from an analysis that measured the motion itself; with the file's motion
            // data loaded it's still fitted against the quaternions, which these fixtures exercise
            video_base: (0..=100i64).map(|i| (i * 100_000, [1.0, 0.0, 0.0, 0.0])).collect(), frames: 31, measured_frames: 30, generation }
    }

    fn translation_samples(n: usize) -> Vec<gyro_source::TranslationSample> {
        (0..n).map(|i| gyro_source::TranslationSample {
            timestamp_us: (i as f64 * 1_000_000.0 / 30.0).round() as i64,
            position: [0.01 * (i as f32 * std::f32::consts::TAU * 3.0 / 30.0).sin(), 0.0, 0.0],
            ref_inv_depth: 1.0, confidence: 1.0, track_age_s: 2.0, segment: 0, depth_segment: 0,
            camera_to_world: [1.0, 0.0, 0.0, 0.0], focal_length_over_short_side: 1.0,
            layer_motion: [0.01 * ((i as f32 * std::f32::consts::TAU * 3.0 / 30.0).sin()
                - ((i as f32 - 1.0) * std::f32::consts::TAU * 3.0 / 30.0).sin()), 0.0],
            far_beta: 1.0, auto_beta: 1.0, weight: 1.0, layer_scale_rate: 0.0, observed_scale_rate: Some(0.0),
        }).collect()
    }

    fn install_translation(manager: &StabilizationManager) {
        let mut m = optical_fixture_measurements(manager, manager.optical_generation.load(SeqCst));
        m.translation_requested = true;
        m.translation_samples = translation_samples(m.frames);
        manager.set_optical_measurements(m).unwrap();
    }

    fn optical_fixture_stab(manager: &StabilizationManager) -> gyro_source::OpticalStabReconstruction {
        let mut s = gyro_source::OpticalStabReconstruction::default();
        s.enabled = true; s.start_us = -100_000.0; s.spacing_us = 100_000.0;
        s.coeffs = vec![[0.001, -0.0003, 0.0001]; 103]; s.cutoff_hz = 0.3;
        let quats = { let mut gyro = manager.gyro.read().clone(); if gyro.optical_correction.take().is_some() { gyro.integrate(); } gyro.quaternions };
        s.quats_checksum = gyro_source::optical_correction::checksum(&quats);
        s.context_checksum = manager.optical_context(); s.frames = 300; s.measured_frames = 299;
        s.rebuild(&quats, &gyro_source::StabReconConfig::DEFAULT);
        s
    }
    fn install_stab(manager: &StabilizationManager) {
        let s = optical_fixture_stab(manager);
        manager.gyro.write().optical_stab = Some(s);
        manager.set_stab_reconstruction_enabled(true);
        manager.refresh_optical_correction();
    }
    /// A residual rotation measured on what the manager has now: its uncorrected motion, context, the reconstruction
    /// that applies and the translation measurement
    fn install_residual(manager: &StabilizationManager) {
        use gyro_source::optical_residual;
        let context = manager.optical_context();
        let residual = {
            let gyro = manager.gyro.read();
            let mut uncorrected = gyro.clone();
            uncorrected.strip_rotation_corrections();
            optical_residual::OpticalResidualRotation {
                version: optical_residual::VERSION, enabled: true, start_us: 0.0, spacing_us: 5000.0,
                d_w: optical_residual::quantize(&(0..2001).map(|k| [1e-3 * (k as f32 * 0.05).sin(), 5e-4 * (k as f32 * 0.03).cos(), 0.0]).collect::<Vec<_>>()),
                ranges_us: vec![(0.0, 10_000_000.0)], sigma_deg: 0.02, tau_s: 0.1,
                quats_checksum: gyro_source::optical_correction::checksum(&uncorrected.quaternions), context_checksum: context,
                reconstruction_checksum: gyro.translation_reconstruction_checksum(context, gyro.optical_stab.as_ref().is_some_and(|s| s.enabled)),
                translation_checksum: optical_residual::translation_fingerprint(gyro.optical_translation.as_ref()),
                frames: 300, measured_frames: 299, rms_deg: 0.05, ..Default::default()
            }
        };
        manager.set_optical_correction_enabled(true);
        manager.gyro.write().optical_residual = Some(residual);
        manager.recompute_gyro();
        manager.refresh_optical_correction();
    }

    #[test]
    fn residual_rotation_round_trips_through_the_project() {
        let manager = optical_project_manager();
        let uncorrected = manager.gyro.read().quaternions.clone();
        install_residual(&manager); manager.recompute_blocking();
        let corrected = manager.gyro.read().quaternions.clone();
        assert!(manager.gyro.read().optical_residual.as_ref().unwrap().applies);
        assert_ne!(corrected, uncorrected);
        for typ in [GyroflowProjectType::Simple, GyroflowProjectType::WithGyroData, GyroflowProjectType::WithProcessedData] {
            let p: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(typ, "{}", None).unwrap()).unwrap();
            assert!(p["gyro_source"]["optical_residual_rotation"].is_string());
            assert_eq!(p["gyro_source"]["optical_correction_enabled"], true);
        }
        let project = optical_export(&manager);
        let restored = optical_import(&project); restored.recompute_blocking();
        let gyro = restored.gyro.read();
        assert!(gyro.optical_residual.as_ref().unwrap().applies, "applies without another analysis");
        assert_eq!(gyro.quaternions, corrected, "the same correction as before saving");
        // Saved again, the field is the same
        drop(gyro);
        assert_eq!(optical_export(&restored)["gyro_source"]["optical_residual_rotation"], project["gyro_source"]["optical_residual_rotation"]);
    }

    #[test]
    fn a_project_without_the_residual_rotation_loads_as_before() {
        let manager = optical_project_manager();
        let quats = manager.gyro.read().quaternions.clone();
        let project = optical_export(&manager);
        assert!(project["gyro_source"].get("optical_residual_rotation").is_none());
        let restored = optical_import(&project); restored.recompute_blocking();
        assert!(restored.gyro.read().optical_residual.is_none());
        assert_eq!(restored.gyro.read().quaternions, quats);
    }

    #[test]
    fn residual_rotation_follows_its_reconstruction_sync_and_switch() {
        let manager = optical_project_manager();
        install_stab(&manager);
        let uncorrected = manager.gyro.read().quaternions.clone();
        install_residual(&manager);
        let applies = |m: &StabilizationManager| { m.refresh_optical_correction(); m.gyro.read().optical_residual.as_ref().unwrap().applies };
        assert!(applies(&manager));
        assert!(manager.optical_ui.read().stab_enabled && manager.optical_ui.read().correction_enabled, "both stay on");
        // Measured with this reconstruction: without it the correction waits, kept
        manager.set_stab_reconstruction_enabled(false);
        assert!(!applies(&manager));
        assert_eq!(manager.optical_correction_info()["stale"], true);
        manager.set_stab_reconstruction_enabled(true);
        assert!(applies(&manager));
        // Another sync: stale until it comes back
        manager.gyro.write().set_offset(5_000_000, 12.0);
        assert!(!applies(&manager));
        manager.gyro.write().remove_offset(5_000_000);
        assert!(applies(&manager));
        // Switched off, the motion data is used as it is
        manager.set_optical_correction_enabled(false);
        manager.recompute_blocking();
        assert!(!manager.gyro.read().optical_residual.as_ref().unwrap().applies);
        assert_eq!(manager.gyro.read().quaternions, uncorrected);
    }

    #[test]
    fn residual_rotation_of_zero_strength_changes_nothing() {
        let manager = optical_project_manager();
        let quats = manager.gyro.read().quaternions.clone();
        install_residual(&manager);
        if let Some(r) = manager.gyro.write().optical_residual.as_mut() { r.sigma_deg = 0.0; r.d_w.clear(); }
        manager.recompute_gyro(); manager.recompute_blocking();
        assert!(manager.gyro.read().optical_residual.as_ref().unwrap().applies);
        assert_eq!(manager.gyro.read().quaternions, quats);
    }
    fn stab_install_measurements(m: &StabilizationManager) -> synchronization::optical_analysis::OpticalMeasurements {
        use synchronization::optical_analysis::sensor;
        let mut measurements = optical_fixture_measurements(m, m.optical_generation.load(SeqCst));
        measurements.bands.clear(); measurements.stab_requested = true;
        let gyro = m.gyro.read();
        let times: Vec<_> = (0..31).map(|i| i as f64 * 1e6 / 30.0).collect();
        let truth = gyro_source::optical_stab::prior(&gyro.quaternions, 0.3, &times);
        for (i, t) in times.windows(2).enumerate() {
            let pair = sensor::tests::physical_pair(i * 2 + 7, t[0], t[1],
                GyroSource::clamped_quat_at_gyro_timestamp(&gyro.quaternions, t[0] / 1000.0),
                GyroSource::clamped_quat_at_gyro_timestamp(&gyro.quaternions, t[1] / 1000.0), truth[i], truth[i + 1]);
            for band in 0..6 {
                let indices: Vec<_> = pair.points.iter().enumerate().filter_map(|(i, p)| (p.band == band).then_some(i)).collect();
                if let Some(b) = sensor::fit_band_shift(&pair, &indices) { measurements.stab_bands.push(b); }
            }
            measurements.stab_pairs.push(pair);
        }
        measurements
    }
    fn failing_stab_measurements(m: &StabilizationManager, failure: &str) -> synchronization::optical_analysis::OpticalMeasurements {
        let mut measurements = stab_install_measurements(m);
        measurements.bands = optical_fixture_measurements(m, measurements.generation).bands;
        match failure {
            "missing_bands" => measurements.stab_bands.clear(),
            "changed_motion" => measurements.quats_checksum ^= 1,
            "missing_points" => measurements.stab_pairs.clear(),
            _ => panic!("Unknown reconstruction failure fixture"),
        }
        assert!(synchronization::optical_analysis::solve(&measurements, &m.optical_settings.read()).is_ok());
        measurements
    }
    #[test]
    fn optical_stab_failure_reports_error_instead_of_disabled_correction() {
        for failure in ["missing_bands", "changed_motion", "missing_points"] {
            let m = optical_project_manager();
            m.set_stab_reconstruction_enabled(true);
            let error = m.set_optical_measurements(failing_stab_measurements(&m, failure)).unwrap_err();
            assert_eq!(error, if failure == "changed_motion" {
                "Motion data changed after analysis; analyze again"
            } else { "Not enough of the image could be tracked" });
            let gyro = m.gyro.read();
            assert!(gyro.optical_stab.is_none());
            assert!(gyro.optical_correction.is_none());
            assert!(gyro.optical_translation.is_none());
            assert!(m.optical_measurements.read().is_none());
        }
    }
    #[test]
    fn optical_stab_failure_keeps_previous_results_and_measurements() {
        for failure in ["missing_bands", "changed_motion", "missing_points"] {
            let m = optical_project_manager();
            install_translation(&m);
            install_stab(&m);
            let before = optical_export(&m)["gyro_source"].clone();
            let before_quats = m.gyro.read().quaternions.clone();
            let kept = m.optical_measurements.read().clone().unwrap();
            assert!(m.set_optical_measurements(failing_stab_measurements(&m, failure)).is_err());
            assert_eq!(optical_export(&m)["gyro_source"], before);
            assert_eq!(m.gyro.read().quaternions, before_quats);
            assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
            assert!(Arc::ptr_eq(m.optical_measurements.read().as_ref().unwrap(), &kept));
        }
    }
    #[test]
    fn optical_stab_install_is_independent_and_keeps_measurement_fingerprints() {
        let m = optical_project_manager(); m.set_stab_reconstruction_enabled(true);
        let measurements = stab_install_measurements(&m);
        let context = measurements.context_checksum; let checksum = measurements.quats_checksum;
        OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new({
            let m = m.clone(); move || m.set_offset(5_000_000, 12.0)
        }))));
        m.set_optical_measurements(measurements).unwrap();
        assert!(m.gyro.read().optical_correction.is_none());
        { let gyro = m.gyro.read(); let s = gyro.optical_stab.as_ref().unwrap();
            assert_eq!(s.context_checksum, context); assert_eq!(s.quats_checksum, checksum); assert!(!s.is_active()); }
        m.remove_offset(5_000_000); m.refresh_optical_correction();
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        let mut missing = stab_install_measurements(&m); missing.stab_bands.clear();
        assert!(m.set_optical_measurements(missing).is_err());
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
    }
    #[test]
    fn optical_stab_install_rejects_changed_quaternions_and_cancellation() {
        let m = optical_project_manager(); m.set_stab_reconstruction_enabled(true);
        let measurements = stab_install_measurements(&m);
        let original = m.gyro.read().file_metadata.read().quaternions.clone();
        m.gyro.write().file_metadata.write().quaternions.values_mut().for_each(|q| *q *= Quat64::from_euler_angles(0.0, 0.01, 0.0));
        m.recompute_gyro(); assert!(m.set_optical_measurements(measurements).is_err());
        assert!(m.gyro.read().optical_stab.is_none());
        m.gyro.write().file_metadata.write().quaternions = original.clone(); m.recompute_gyro();
        let measurements = stab_install_measurements(&m);
        OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new({
            let m = m.clone(); move || { m.gyro.write().file_metadata.write().quaternions.values_mut().for_each(|q| *q *= Quat64::from_euler_angles(0.0, 0.01, 0.0)); m.recompute_gyro(); }
        }))));
        m.set_optical_measurements(measurements).unwrap(); assert!(!m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        m.gyro.write().file_metadata.write().quaternions = original; m.recompute_gyro(); m.refresh_optical_correction();
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        let measurements = stab_install_measurements(&m);
        let flag = Arc::new(AtomicBool::new(false));
        OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new({ let flag = flag.clone(); move || flag.store(true, SeqCst) }))));
        assert_eq!(m.set_optical_measurements_with_cancel(measurements, &flag).unwrap_err(), "Cancelled");
    }
    #[test]
    fn optical_stab_and_correction_requests_coexist_without_results() {
        let m = optical_project_manager();
        for operation in 0..3 {
            TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| hook.replace(Some(Box::new({
                let m = m.clone(); move || match operation { 0 => m.set_translation_stabilization_enabled(true),
                    1 => m.set_optical_correction_enabled(true), _ => m.set_stab_reconstruction_enabled(true) }
            }))));
            match operation { 0 | 1 => m.set_stab_reconstruction_enabled(true), _ => m.set_optical_correction_enabled(true) }
            // The residual rotation is measured after the reconstruction: neither request turns the other off
            let ui = *m.optical_ui.read();
            assert!(ui.stab_enabled && ui.correction_enabled && ui.translation_enabled);
        }
        m.set_translation_stabilization_enabled(true); m.set_optical_correction_enabled(true);
        assert!(m.optical_ui.read().translation_enabled && m.optical_ui.read().correction_enabled);
    }
    #[test]
    fn optical_stab_delayed_public_install_applies_the_latest_request() {
        let manager = Arc::new(optical_project_manager());
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager); install_stab(&manager);
        let correction = optical_fixture_correction(&manager);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| hook.replace(Some(Box::new(move || {
                ready_tx.send(()).unwrap(); resume_rx.recv().unwrap();
            }))));
            worker_manager.set_optical_correction(Some(correction));
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        manager.set_stab_reconstruction_enabled(true);
        resume_tx.send(()).unwrap(); worker.join().unwrap();
        let ui = *manager.optical_ui.read();
        let gyro = manager.gyro.read();
        assert!(ui.stab_enabled && ui.correction_enabled && ui.translation_enabled);
        assert!(gyro.optical_stab.as_ref().unwrap().enabled);
        assert!(gyro.optical_correction.as_ref().unwrap().enabled);
        assert!(gyro.optical_translation.as_ref().unwrap().enabled);
    }

    #[test]
    #[serial]
    fn legacy_reconstruction_import_restores_project_settings() {
        settings::set_project_import_gate(true);
        let mut project = optical_export(&optical_project_manager());
        project["calibration_data"] = serde_json::json!({
            "name": "", "camera_brand": "Nikon", "camera_model": "ZR", "lens_model": "VIVITAR_50_1.7",
            "calib_dimension": {"w":4040,"h":2276}, "orig_dimension": {"w":4040,"h":2276},
            "fisheye_params": {"camera_matrix":[[5626.740707918525,0.0,2020.0],[0.0,5626.740707918525,1138.0],[0.0,0.0,1.0]],"distortion_coeffs":[]},
            "frame_readout_time":9.3, "focal_length":50.0
        });
        project["stabilization"]["method"] = "Default".into();
        let saved = serde_json::json!([
            {"name":"smoothness","value":0.15}, {"name":"smoothness_pitch","value":0.5},
            {"name":"smoothness_yaw","value":5.0}, {"name":"smoothness_roll","value":0.5},
            {"name":"per_axis","value":0.0}, {"name":"trim_range_only","value":0.0},
            {"name":"max_smoothness","value":1.0}, {"name":"alpha_0_1s","value":0.15}
        ]);
        project["stabilization"]["smoothing_params"] = saved.clone();
        project["stabilization"]["max_zoom"] = 180.0.into();
        project["stabilization"]["max_zoom_iterations"] = 12.into();
        project["offsets"] = serde_json::json!({"2000000":-1497.5389815469714,"8000000":-1501.3123369761072});
        for source in [serde_json::json!({"stab_reconstruction_enabled": true}), serde_json::json!({"optical_stab_reconstruction": "old"})] {
            let mut input = project.clone();
            input["gyro_source"].as_object_mut().unwrap().extend(source.as_object().unwrap().clone());
            let bytes = input.to_string();
            let manager = StabilizationManager::default();
            let returned = manager.import_gyroflow_data(bytes.as_bytes(), true, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false).unwrap();
            assert_eq!(returned["legacy_reconstruction_skipped"], true);
            assert!(returned["gyro_source"].get("optical_stab_reconstruction").is_none());
            assert!(returned["gyro_source"].get("stab_reconstruction_enabled").is_none());
            assert_eq!(manager.lens.read().fisheye_params.camera_matrix[0][0], 5626.740707918525);
            assert_eq!(manager.gyro.read().get_offsets(), &BTreeMap::from([(2_000_000,-1497.5389815469714),(8_000_000,-1501.3123369761072)]));
            assert_eq!(manager.params.read().max_zoom, Some(180.0));
            assert_eq!(manager.params.read().max_zoom_iterations, 12);
            let smoothing = manager.smoothing.read();
            assert_eq!(smoothing.current().get_name(), "Default");
            for value in saved.as_array().unwrap() {
                assert_eq!(smoothing.current().get_parameter(value["name"].as_str().unwrap()), value["value"].as_f64().unwrap());
            }
            drop(smoothing);
            assert!(!manager.optical_ui.read().stab_enabled);
            assert!(manager.gyro.read().optical_stab.is_none());
            assert!(optical_export(&manager).get("legacy_reconstruction_skipped").is_none());
            assert_eq!(input.to_string(), bytes);
        }
        settings::set_project_import_gate(false);
    }

    #[test]
    #[serial]
    fn legacy_reconstruction_preset_does_not_enable_the_retired_mode_or_migrate_smoothness() {
        settings::set_project_import_gate(true);
        let manager = optical_project_manager();
        install_stab(&manager);
        let original = manager.gyro.read().quaternions.clone();
        let project = serde_json::json!({"videofile":"", "gyro_source":{"stab_reconstruction_enabled":true},
            "stabilization":{"method":"Default","smoothing_params":[{"name":"smoothness","value":0.15},{"name":"alpha_0_1s","value":0.15}]}});
        let mut preset = false;
        manager.import_gyroflow_data(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut preset, false).unwrap();
        assert!(preset);
        assert_eq!(manager.smoothing.read().current().get_name(), "Optimal path");
        assert_eq!(manager.smoothing.read().current().get_parameter("smoothness"), 0.5);
        assert!(!manager.optical_ui.read().stab_enabled);
        assert!(manager.gyro.read().optical_stab.is_none());
        assert_eq!(manager.gyro.read().quaternions, original);
        settings::set_project_import_gate(false);
    }

    #[test]
    #[serial]
    fn legacy_reconstruction_keeps_independent_translation_but_not_conditioned_results() {
        let source = optical_project_manager();
        source.set_optical_correction_enabled(false);
        source.set_translation_stabilization_enabled(true);
        install_translation(&source);
        let mut project = optical_export(&source);
        project["gyro_source"]["stab_reconstruction_enabled"] = true.into();
        project["gyro_source"]["optical_stab_reconstruction"] = "old".into();
        project["gyro_source"]["optical_correction_enabled"] = true.into();
        let mut correction = optical_fixture_correction(&source);
        // Old gyro analyses can also contain a video_base; the saved input route stays authoritative.
        correction.video_base = vec![(0,[1.0,0.0,0.0,0.0]),(10_000_000,[1.0,0.0,0.0,0.0])];
        project["gyro_source"]["optical_correction"] = util::compress_to_base91_cbor(&correction).unwrap().into();
        let original = source.gyro.read().optical_translation.clone().unwrap();
        for dependency in [0, 123] {
            let mut translation = original.clone();
            translation.reconstruction_checksum = dependency;
            if dependency != 0 { translation.geometry_version = gyro_source::optical_translation::CONDITIONED_GEOMETRY_VERSION; }
            project["gyro_source"]["optical_translation"] = util::compress_to_base91_cbor(&translation).unwrap().into();
            let restored = optical_import(&project);
            assert!(restored.optical_ui.read().translation_enabled);
            assert!(!restored.optical_ui.read().correction_enabled);
            let gyro = restored.gyro.read();
            assert!(gyro.optical_stab.is_none());
            assert!(gyro.optical_correction.is_none());
            let imported = gyro.optical_translation.as_ref().unwrap();
            assert_eq!(imported.reconstruction_checksum, dependency);
            assert_eq!(imported.is_active(), dependency == 0);
        }
    }

    #[test]
    #[serial]
    fn legacy_reconstruction_does_not_discard_an_independent_visual_trajectory() {
        let source = optical_project_manager();
        let mut correction = optical_fixture_correction(&source);
        correction.video_base = vec![(0,[1.0,0.0,0.0,0.0]),(10_000_000,[1.0,0.0,0.0,0.0])];
        source.set_optical_correction(Some(correction.clone()));
        source.set_ignore_file_motion(true);
        let mut project = optical_export(&source);
        project["gyro_source"]["stab_reconstruction_enabled"] = true.into();
        let restored = optical_import(&project);
        let gyro = restored.gyro.read();
        assert!(gyro.ignores_file_motion());
        let imported = gyro.optical_correction.as_ref().unwrap();
        assert!(imported.enabled);
        assert_eq!(imported.video_base, correction.video_base);
    }

    #[test]
    #[ignore]
    #[serial]
    fn legacy_reconstruction_real_project_import() {
        let path = std::env::var("GYROFLOW_LEGACY_PROJECT_FIXTURE").expect("set the read-only project fixture");
        let bytes = std::fs::read(&path).unwrap();
        let original: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let manager = StabilizationManager::default();
        settings::set_project_import_gate(true);
        let returned = manager.import_gyroflow_data_with_policy(&bytes, true, None, |_| (),
            Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
        settings::set_project_import_gate(false);
        assert_eq!(returned["legacy_reconstruction_skipped"], true);
        assert_eq!(manager.lens.read().fisheye_params.camera_matrix[0][0], 5626.740707918525);
        assert_eq!(manager.lens.read().focal_length, Some(50.0));
        let smoothing = manager.smoothing.read();
        assert_eq!(smoothing.current().get_name(), original["stabilization"]["method"].as_str().unwrap());
        for value in original["stabilization"]["smoothing_params"].as_array().unwrap() {
            assert_eq!(smoothing.current().get_parameter(value["name"].as_str().unwrap()), value["value"].as_f64().unwrap());
        }
        drop(smoothing);
        assert_eq!(manager.params.read().max_zoom, Some(180.0));
        assert_eq!(manager.params.read().max_zoom_iterations, 12);
        assert_eq!(manager.gyro.read().get_offsets().len(), 2);
        assert!(!manager.optical_ui.read().stab_enabled);
        assert!(manager.gyro.read().optical_stab.is_none());
        assert!(manager.gyro.read().optical_correction.is_none());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        if let Ok(path) = std::env::var("GYROFLOW_LEGACY_IMPORT_REPORT") {
            std::fs::write(path, serde_json::to_vec_pretty(&returned).unwrap()).unwrap();
        }
    }

    #[test]
    fn export_omits_retired_reconstruction_curves() {
        let manager = optical_project_manager(); install_stab(&manager); manager.recompute_blocking();
        for typ in [GyroflowProjectType::Simple, GyroflowProjectType::WithGyroData, GyroflowProjectType::WithProcessedData] {
            let p: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(typ, "{}", None).unwrap()).unwrap();
            assert!(p["gyro_source"].get("optical_stab_reconstruction").is_none());
            assert!(p["gyro_source"].get("stab_reconstruction_enabled").is_none());
        }
        let cloned = manager.get_cloned(); manager.clear_optical_correction(); cloned.recompute_blocking();
        assert!(cloned.gyro.read().optical_stab.as_ref().unwrap().is_active());
        assert!(manager.gyro.read().optical_stab.is_none());
    }
    #[test]
    fn ticking_stab_keeps_the_rotation_correction() {
        // The residual rotation is measured after the reconstruction: neither switches the other off any more
        let m = optical_project_manager(); m.set_translation_stabilization_enabled(true); install_translation(&m); install_stab(&m);
        let ui = *m.optical_ui.read(); assert!(ui.stab_enabled && ui.translation_enabled && ui.correction_enabled);
        assert!(m.gyro.read().optical_correction.as_ref().unwrap().enabled);
        assert!(m.gyro.read().optical_translation.as_ref().unwrap().enabled);
        assert!(!m.gyro.read().optical_translation.as_ref().unwrap().is_active());
        m.set_translation_stabilization_enabled(true); assert!(m.optical_ui.read().stab_enabled);
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().enabled);
        m.set_stab_reconstruction_enabled(true); let c = optical_fixture_correction(&m); m.set_optical_correction(Some(c));
        assert!(m.optical_ui.read().correction_enabled && m.optical_ui.read().stab_enabled);
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().enabled);
    }
    #[test]
    fn combined_translation_tracks_its_reconstruction_dependency() {
        let m = optical_project_manager(); m.set_translation_stabilization_enabled(true); install_translation(&m); install_stab(&m);
        assert!(!m.gyro.read().optical_translation.as_ref().unwrap().is_active());
        {
            let mut gyro = m.gyro.write();
            // Use the lossless response payload so a project round trip has the same measurement dependency.
            let s = gyro.optical_stab.as_mut().unwrap();
            s.response = vec![gyro_source::ResponseTap { lag_us: 0.0, h: [0.1; 9] }];
            s.coeffs.clear();
            s.end_us = 10_000_000.0;
            let dependency = s.measurement_checksum();
            gyro.optical_translation.as_mut().unwrap().reconstruction_checksum = dependency;
            gyro.optical_translation.as_mut().unwrap().geometry_version = gyro_source::optical_translation::CONDITIONED_GEOMETRY_VERSION;
        }
        m.recompute_gyro(); m.recompute_blocking();
        assert!(m.gyro.read().optical_translation.as_ref().unwrap().is_active());
        {
            let restored = m.get_cloned();
            restored.recompute_blocking();
            let gyro = restored.gyro.read();
            assert!(gyro.optical_translation.as_ref().unwrap().is_active());
            assert!(gyro.optical_stab.as_ref().unwrap().is_active());
        }
        m.set_stab_reconstruction_enabled(false);
        assert!(!m.gyro.read().optical_translation.as_ref().unwrap().is_active());
        m.set_stab_reconstruction_enabled(true);
        assert!(m.gyro.read().optical_translation.as_ref().unwrap().is_active());
        m.set_translation_stabilization_enabled(false);
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        m.set_translation_stabilization_enabled(true);
        m.gyro.write().optical_stab.as_mut().unwrap().response[0].h[0] += 0.01;
        m.refresh_optical_correction();
        assert!(!m.gyro.read().optical_translation.as_ref().unwrap().is_active());
    }
    #[test]
    fn stab_goes_stale_with_the_sync_and_comes_back() {
        let m = optical_project_manager(); install_stab(&m); assert_eq!(m.stab_reconstruction_info()["stale"], false);
        m.set_offset(5_000_000, 12.0); m.refresh_optical_correction(); assert_eq!(m.stab_reconstruction_info()["stale"], true);
        m.remove_offset(5_000_000); m.refresh_optical_correction(); assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        m.set_ignore_file_motion(true); assert!(!m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        m.set_ignore_file_motion(false); m.refresh_optical_correction(); assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        let original = m.gyro.read().file_metadata.read().quaternions.clone();
        m.gyro.write().file_metadata.write().quaternions.clear(); m.refresh_optical_correction();
        assert!(!m.gyro.read().optical_stab.as_ref().unwrap().is_active());
        m.gyro.write().file_metadata.write().quaternions = original; m.recompute_gyro(); m.refresh_optical_correction();
        assert!(m.gyro.read().optical_stab.as_ref().unwrap().is_active());
    }
    #[test]
    fn ordinary_gyro_uses_optimal_path_without_ignoring_motion() {
        let manager = optical_project_manager();
        manager.recompute_blocking();
        assert!(!manager.gyro.read().smoothed_quaternions.is_empty());
        let p = optical_export(&manager);
        assert_eq!(p["stabilization"]["method"], "Optimal path");
        assert_eq!(p["gyro_source"]["ignore_file_motion"], false);
        assert!(p["gyro_source"].get("optical_correction").is_none());
    }

    #[test]
    fn translation_result_round_trips_through_the_project() {
        let manager = optical_project_manager();
        manager.params.write().frame_count = 31;
        manager.set_translation_stabilization_enabled(true);
        manager.set_translation_reference(0.7);
        manager.set_translation_smoothness(2.0);
        manager.set_translation_along_axis(true);
        install_translation(&manager);
        manager.recompute_blocking();
        for typ in [GyroflowProjectType::Simple, GyroflowProjectType::WithGyroData, GyroflowProjectType::WithProcessedData] {
            let project: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(typ, "{}", None).unwrap()).unwrap();
            assert!(project["gyro_source"]["optical_translation"].is_string());
        }
        let restored = optical_import(&optical_export(&manager));
        restored.recompute_blocking();
        {
            let gyro = restored.gyro.read();
            let result = gyro.optical_translation.as_ref().unwrap();
            assert!(result.enabled && result.applies);
            assert_eq!(result.settings, manager.optical_ui.read().translation_settings);
            assert_eq!(result.samples, manager.gyro.read().optical_translation.as_ref().unwrap().samples);
            assert_eq!(result.frames, 31);
            assert_eq!(result.measured_frames, 31);
            assert!(result.shift_at(100.0).norm() > 0.0);
        }
        assert_eq!(*restored.optical_ui.read(), *manager.optical_ui.read());
        let info = restored.translation_stabilization_info();
        assert_eq!(info["available"], true);
        assert_eq!(info["requested"], true);
        assert!(info["max_shift_pct"].as_f64().unwrap() > 0.0);
        assert!(info["max_shift_pct"].as_f64().unwrap() <= 4.0);
    }

    #[test]
    fn translation_auto_round_trips_and_older_projects_stay_manual() {
        assert!(StabilizationManager::default().optical_ui.read().translation_settings.auto);
        let manager = optical_project_manager();
        assert!(!manager.optical_ui.read().translation_settings.auto);
        manager.set_translation_stabilization_enabled(true);
        manager.set_translation_auto(true);
        install_translation(&manager);
        let project = optical_export(&manager);
        assert_eq!(project["gyro_source"]["translation_auto"], true);
        let restored = optical_import(&project);
        assert!(restored.optical_ui.read().translation_settings.auto);
        assert!(restored.gyro.read().optical_translation.as_ref().unwrap().settings.auto);
        // A project written before the option keeps the manual parameters, also when its payload says otherwise
        let mut older = project.clone();
        older["gyro_source"].as_object_mut().unwrap().remove("translation_auto");
        assert!(optical_import(&older).optical_ui.read().translation_settings.auto, "missing key: the payload's setting");
        older["gyro_source"]["translation_auto"] = false.into();
        assert!(!optical_import(&older).optical_ui.read().translation_settings.auto, "explicit key wins");
        let manual = optical_project_manager();
        let mut without = optical_export(&manual);
        without["gyro_source"].as_object_mut().unwrap().remove("translation_auto");
        assert!(!optical_import(&without).optical_ui.read().translation_settings.auto);
    }

    #[test]
    fn translation_axis_defaults_on_and_explicit_project_false_wins() {
        let manager = optical_project_manager();
        assert!(manager.optical_ui.read().translation_settings.along_axis);
        let mut project = optical_export(&manager);
        project["gyro_source"]["translation_along_axis"] = false.into();
        let restored = optical_import(&project);
        assert!(!restored.optical_ui.read().translation_settings.along_axis);
        assert_eq!(optical_export(&restored)["gyro_source"]["translation_along_axis"], false);
    }

    #[test]
    fn translation_recompute_routes_share_the_same_curve() {
        let manager = optical_project_manager();
        manager.params.write().frame_count = 90;
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        // Start every route from the same serialized project, including its stored gyro precision.
        let manager = optical_import(&optical_export(&manager));
        let cloned = manager.get_cloned();
        let imported = optical_import(&optical_export(&manager));
        let threaded = manager.get_cloned();
        threaded.invalidate_smoothing();
        run_threaded_recompute(&threaded);
        let original = manager.gyro.read().optical_translation.clone().unwrap();
        assert!(original.output_path_checksum != 0 && original.is_active());
        for (name, other) in [("clone", cloned), ("import", imported), ("threaded", threaded)] {
            let result = other.gyro.read().optical_translation.clone().unwrap();
            assert!(result.is_active(), "{name}");
            for sample in &original.samples {
                let time = sample.timestamp_us as f64 / 1000.0;
                assert_eq!(original.shift_at(time), result.shift_at(time), "{name} at {time}");
            }
        }
    }

    #[test]
    fn translation_threaded_rotation_change_rebuilds_curve_and_zoom() {
        let manager = optical_project_manager();
        manager.params.write().frame_count = 90;
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.set_smoothing_param("smoothness", 0.05);
        run_threaded_recompute(&manager);
        let before = manager.gyro.read().optical_translation.clone().unwrap();
        let zoom_before = manager.zooming_checksum.load(SeqCst);
        manager.params.write().fovs.fill(0.123);
        manager.set_smoothing_param("smoothness", 0.8);
        run_threaded_recompute(&manager);
        let after = manager.gyro.read().optical_translation.clone().unwrap();
        assert!(after.rebuild_count > before.rebuild_count);
        assert_ne!(after.output_path_checksum, before.output_path_checksum);
        assert!((after.shift_at(500.0) - before.shift_at(500.0)).norm() > 1e-9);
        assert_ne!(manager.zooming_checksum.load(SeqCst), zoom_before);
        assert!(manager.params.read().fovs.iter().any(|f| *f != 0.123));
        let mut compute = ComputeParams::from_manager(&manager);
        compute.calculate_camera_fovs();
        assert_eq!(compute.optical_translation_checksum, after.checksum());
    }

    #[test]
    fn translation_threaded_unchanged_path_skips_curve_rebuild() {
        let manager = optical_project_manager();
        manager.params.write().frame_count = 90;
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        run_threaded_recompute(&manager);
        let before = manager.gyro.read().optical_translation.clone().unwrap();
        let zoom_before = manager.zooming_checksum.load(SeqCst);
        run_threaded_recompute(&manager);
        let after = manager.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(after.rebuild_count, before.rebuild_count);
        assert_eq!(after.checksum(), before.checksum());
        assert_eq!(after.shift_at(500.0), before.shift_at(500.0));
        assert_eq!(manager.zooming_checksum.load(SeqCst), zoom_before);
    }

    #[test]
    fn translation_parameter_rebuild_publishes_only_the_current_settings() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        let old = manager.gyro.read().optical_translation.as_ref().unwrap().clone();
        manager.set_translation_smoothness(2.0);
        assert_eq!(manager.gyro.read().optical_translation.as_ref().unwrap().settings, old.settings);
        let calls = std::cell::Cell::new(0);
        let complete = StabilizationManager::refresh_translation_settings(&manager.gyro, &manager.optical_ui, &|| {
            calls.set(calls.get()+1);
            if calls.get() == 3 { manager.set_translation_reference(0.4); }
            false
        });
        assert!(!complete);
        assert_eq!(manager.gyro.read().optical_translation.as_ref().unwrap().content_checksum(), old.content_checksum());
        manager.recompute_blocking();
        let gyro = manager.gyro.read();
        let result = gyro.optical_translation.as_ref().unwrap();
        assert_eq!(result.settings, manager.optical_ui.read().translation_settings);
        assert_eq!(result.samples, old.samples);
    }

    #[test]
    fn translation_legacy_geometry_requires_analysis_and_keeps_the_payload() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        let mut project = optical_export(&manager);
        let mut legacy = serde_json::to_value(manager.gyro.read().optical_translation.as_ref().unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("geometry_version");
        for sample in legacy["samples"].as_array_mut().unwrap() {
            sample.as_object_mut().unwrap().remove("camera_to_world");
            sample.as_object_mut().unwrap().remove("focal_length_over_short_side");
        }
        project["gyro_source"]["optical_translation"] = crate::util::compress_to_base91_cbor(&legacy).unwrap().into();
        let restored = optical_import(&project);
        restored.recompute_blocking();
        let info = restored.translation_stabilization_info();
        assert_eq!(info["available"], true);
        assert_eq!(info["stale"], true);
        assert_eq!(info["max_shift_pct"], 0.0);
        assert_eq!(restored.gyro.read().optical_translation.as_ref().unwrap().samples.len(), 31);
    }

    #[test]
    fn translation_setters_only_touch_the_zoom() {
        let manager = optical_project_manager();
        install_translation(&manager);
        manager.recompute_blocking();
        let smoothing = manager.smoothing_checksum.load(SeqCst);
        let quats = manager.gyro.read().quaternions.clone();
        for setter in [0, 1, 2, 3] {
            manager.zooming_checksum.store(123, SeqCst);
            manager.smoothing_invalidated.store(false, SeqCst);
            match setter {
                0 => manager.set_translation_reference(0.5),
                1 => manager.set_translation_smoothness(2.0),
                2 => manager.set_translation_along_axis(true),
                _ => manager.set_translation_stabilization_enabled(true),
            }
            assert_eq!(manager.smoothing_checksum.load(SeqCst), smoothing);
            assert!(!manager.smoothing_invalidated.load(SeqCst));
            assert_eq!(manager.zooming_checksum.load(SeqCst), 0);
            assert_eq!(manager.gyro.read().quaternions, quats);
        }
        assert!(StabilizationManager::refresh_translation_settings(&manager.gyro, &manager.optical_ui, &|| false));
        let result = manager.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(result.settings.reference, 0.5);
        assert_eq!(result.settings.smoothness_s, 2.0);
        assert!(result.settings.along_axis && result.enabled);
        manager.set_translation_reference(3.0);
        manager.set_translation_smoothness(0.0);
        assert!(StabilizationManager::refresh_translation_settings(&manager.gyro, &manager.optical_ui, &|| false));
        assert_eq!(manager.optical_ui.read().translation_settings.reference, 2.0);
        assert_eq!(manager.gyro.read().optical_translation.as_ref().unwrap().settings.smoothness_s, 0.1);
    }

    #[test]
    fn translation_goes_stale_with_the_sync_and_comes_back() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        assert_eq!(manager.translation_stabilization_info()["stale"], false);
        manager.set_offset(5_000_000, 12.0);
        manager.recompute_blocking();
        assert_eq!(manager.translation_stabilization_info()["stale"], true);
        assert!(!manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        manager.remove_offset(5_000_000);
        manager.recompute_blocking();
        assert_eq!(manager.translation_stabilization_info()["stale"], false);
        assert!(manager.gyro.read().optical_translation.as_ref().unwrap().applies);
    }

    #[test]
    fn only_ticking_translation_leaves_the_rotation_correction_off() {
        let manager = optical_project_manager();
        manager.set_optical_correction_enabled(false);
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        let gyro = manager.gyro.read();
        assert!(!gyro.optical_correction.as_ref().unwrap().enabled);
        assert!(!gyro.optical_correction_applied);
        assert!(gyro.optical_translation.as_ref().unwrap().enabled);
        assert!(gyro.optical_translation.as_ref().unwrap().applies);
    }

    #[test]
    fn clear_drops_the_translation_too() {
        let manager = optical_project_manager();
        install_translation(&manager);
        manager.clear_optical_correction();
        assert!(manager.gyro.read().optical_translation.is_none());
        assert!(manager.optical_measurements.read().is_none());
    }

    #[test]
    fn cloned_manager_carries_the_translation() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        manager.set_translation_reference(0.7);
        install_translation(&manager);
        let cloned = manager.get_cloned();
        assert_eq!(*cloned.optical_ui.read(), *manager.optical_ui.read());
        assert!(!Arc::ptr_eq(&cloned.optical_ui, &manager.optical_ui));
        manager.clear_optical_correction();
        manager.set_translation_reference(0.1);
        cloned.recompute_blocking();
        let gyro = cloned.gyro.read();
        let result = gyro.optical_translation.as_ref().unwrap();
        assert!(result.enabled && result.applies);
        assert_eq!(result.settings.reference, 0.7);
        assert_eq!(cloned.optical_ui.read().translation_settings.reference, 0.7);
    }

    #[test]
    fn translation_requires_a_positive_confidence_measurement() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        for samples in [Vec::new(), translation_samples(31).into_iter().map(|mut s| { s.confidence = 0.0; s }).collect()] {
            install_translation(&manager);
            let mut m = optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst));
            m.translation_requested = true;
            m.translation_samples = samples;
            manager.set_optical_measurements(m).unwrap();
            assert!(manager.gyro.read().optical_translation.is_none());
            assert!(manager.gyro.read().optical_correction.is_some());
            assert_eq!(manager.translation_stabilization_info()["analyzed_without"], true);
        }
        install_translation(&manager);
        manager.set_optical_measurements(optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst))).unwrap();
        assert!(manager.gyro.read().optical_translation.is_none());
    }

    #[test]
    fn translation_stops_while_file_motion_is_ignored() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        assert!(manager.set_ignore_file_motion(true));
        assert!(!manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        let restored = optical_import(&optical_export(&manager));
        restored.recompute_blocking();
        assert!(!restored.gyro.read().optical_translation.as_ref().unwrap().applies);
        assert_eq!(restored.translation_stabilization_info()["ignore_file_motion"], true);
        assert!(manager.set_ignore_file_motion(false));
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_translation.as_ref().unwrap().applies);
    }

    #[test]
    fn translation_refreshes_without_a_rotation_result_and_requires_motion() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.set_optical_correction(None);
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        manager.set_offset(5_000_000, 12.0);
        assert!(manager.refresh_optical_correction());
        assert!(!manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        manager.remove_offset(5_000_000);
        assert!(manager.refresh_optical_correction());
        assert!(manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        manager.gyro.write().file_metadata.write().quaternions.clear();
        assert!(manager.refresh_optical_correction());
        assert!(!manager.gyro.read().optical_translation.as_ref().unwrap().applies);
        assert_eq!(manager.translation_stabilization_info()["has_motion"], false);
    }

    #[test]
    fn translation_import_ignores_bad_results_and_presets() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        let mut project = optical_export(&manager);
        project["gyro_source"]["optical_translation"] = serde_json::json!("invalid");
        let restored = optical_import(&project);
        assert!(restored.gyro.read().optical_translation.is_none());
        assert!(restored.optical_ui.read().translation_enabled);
        assert!(restored.gyro.read().optical_correction.is_some());
        let mut preset = optical_export(&manager);
        preset["videofile"] = serde_json::json!("");
        let restored = StabilizationManager::default();
        let mut is_preset = false;
        let result = restored.import_gyroflow_data(preset.to_string().as_bytes(), true, None, |_| (),
            Arc::new(AtomicBool::new(false)), &mut is_preset, true).unwrap();
        assert!(is_preset);
        assert!(restored.gyro.read().optical_translation.is_none());
        assert!(result["gyro_source"].get("optical_translation").is_none());
        assert!(restored.optical_ui.read().translation_enabled);
    }

    #[test]
    fn translation_clone_during_setting_update_matches_its_ui_and_export() {
        let manager = Arc::new(optical_project_manager());
        manager.set_optical_correction_enabled(false);
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        let original = manager.gyro.read().optical_translation.clone().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| hook.replace(Some(Box::new(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            }))));
            worker_manager.set_translation_reference(0.0);
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        let cloned = manager.get_cloned();
        let source_still_old = manager.gyro.read().optical_translation.as_ref().unwrap().settings == original.settings;
        resume_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(source_still_old, "cloning must not synchronize the source manager");
        let result = cloned.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(result.settings, cloned.optical_ui.read().translation_settings);
        assert!(result.shift_at(100.0).norm() > 0.0, "zero reference still compensates retained rotation");
        assert_eq!(result.quats_checksum, original.quats_checksum);
        assert_eq!(result.context_checksum, original.context_checksum);
        cloned.recompute_blocking();
        let without = cloned.get_cloned();
        without.gyro.write().optical_translation = None;
        assert_ne!(stabilization::FrameTransform::at_timestamp(&ComputeParams::from_manager(&cloned), 100.0, 0).matrices,
            stabilization::FrameTransform::at_timestamp(&ComputeParams::from_manager(&without), 100.0, 0).matrices);
        let project = optical_export(&cloned);
        let payload: gyro_source::OpticalTranslation = util::decompress_from_base91_cbor(project["gyro_source"]["optical_translation"].as_str().unwrap()).unwrap();
        assert_eq!(payload.settings.reference, project["gyro_source"]["translation_reference"].as_f64().unwrap());
        let reopened = optical_import(&project);
        assert_eq!(reopened.gyro.read().optical_translation.as_ref().unwrap().settings, result.settings);
        assert!(reopened.gyro.read().optical_translation.as_ref().unwrap().shift_at(100.0).norm() > 0.0);
    }

    #[test]
    fn translation_project_import_uses_final_ui_settings_over_payload() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        let original = manager.gyro.read().optical_translation.clone().unwrap();
        assert!(original.shift_at(100.0).norm() > 0.0);
        let mut project = optical_export(&manager);
        project["gyro_source"]["translation_reference"] = 0.0.into();
        project["gyro_source"]["translation_smoothness"] = 2.5.into();
        project["gyro_source"]["translation_along_axis"] = true.into();
        let restored = optical_import(&project);
        let result = restored.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(result.settings, restored.optical_ui.read().translation_settings);
        assert_eq!(result.settings.reference, 0.0);
        let mut rotation_only = result.clone();
        for sample in &mut rotation_only.samples { sample.weight = 0.0; }
        let (path, key) = rotation_only.output_path(&restored.gyro.read());
        rotation_only.rebuild_with_output_path(2.0, &path, key, &|| false);
        assert_eq!(result.shift_at(100.0), rotation_only.shift_at(100.0));
        assert_eq!(result.samples, original.samples);
        assert_eq!(result.quats_checksum, original.quats_checksum);
        assert_eq!(result.context_checksum, original.context_checksum);
    }

    #[test]
    fn translation_project_import_preserves_missing_controls_from_payload() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        manager.set_translation_reference(0.7);
        manager.set_translation_smoothness(2.5);
        manager.set_translation_along_axis(true);
        install_translation(&manager);
        let original = manager.gyro.read().optical_translation.clone().unwrap();
        let mut project = optical_export(&manager);
        project["gyro_source"]["translation_reference"] = serde_json::Value::Null;
        project["gyro_source"].as_object_mut().unwrap().remove("translation_smoothness");
        project["gyro_source"]["translation_along_axis"] = false.into();
        let restored = optical_import(&project);
        let settings = gyro_source::OpticalTranslationSettings { along_axis: false, ..original.settings };
        let result = restored.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(result.settings, settings);
        assert_eq!(restored.optical_ui.read().translation_settings, settings);
        let mut expected = original.clone();
        expected.settings = settings;
        let (path, key) = expected.output_path(&restored.gyro.read());
        expected.rebuild_with_output_path(2.0, &path, key, &|| false);
        assert_eq!(result.shift_at(100.0), expected.shift_at(100.0));
        assert_eq!(result.quats_checksum, original.quats_checksum);
        assert_eq!(result.context_checksum, original.context_checksum);
    }

    #[test]
    fn translation_concurrent_setting_setters_apply_the_latest_ui() {
        let manager = Arc::new(optical_project_manager());
        install_translation(&manager);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| hook.replace(Some(Box::new(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            }))));
            worker_manager.set_translation_reference(0.5);
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        manager.set_translation_smoothness(2.0);
        manager.set_translation_along_axis(true);
        resume_tx.send(()).unwrap();
        worker.join().unwrap();
        let ui = *manager.optical_ui.read();
        manager.recompute_blocking();
        let result = manager.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(ui.translation_settings.reference, 0.5);
        assert_eq!(ui.translation_settings.smoothness_s, 2.0);
        assert!(ui.translation_settings.along_axis);
        assert_eq!(result.settings, ui.translation_settings);
        let mut rebuilt = result.clone();
        let (path, key) = rebuilt.output_path(&manager.gyro.read());
        rebuilt.rebuild_with_output_path(2.0, &path, key, &|| false);
        assert_eq!(result.shift_at(100.0), rebuilt.shift_at(100.0));
    }

    #[test]
    fn translation_concurrent_enabled_setters_apply_the_latest_ui() {
        let manager = Arc::new(optical_project_manager());
        install_translation(&manager);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            TRANSLATION_SETTER_BEFORE_SYNC.with(|hook| hook.replace(Some(Box::new(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            }))));
            worker_manager.set_translation_stabilization_enabled(true);
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        manager.set_translation_stabilization_enabled(false);
        resume_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(!manager.optical_ui.read().translation_enabled);
        assert!(!manager.gyro.read().optical_translation.as_ref().unwrap().enabled);
        assert_eq!(manager.translation_stabilization_info()["enabled"], false);
    }

    #[test]
    fn translation_preset_updates_the_retained_result_from_ui() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        manager.recompute_blocking();
        let original = manager.gyro.read().optical_translation.clone().unwrap();
        assert!(original.enabled && original.applies);
        let payload = gyro_source::OpticalTranslation::new(translation_samples(5), Default::default());
        let preset = serde_json::json!({
            "title": "Gyroflow data file", "version": 4, "videofile": "",
            "gyro_source": {
                "translation_stabilization_enabled": false, "translation_reference": 0.4,
                "translation_smoothness": 2.5, "translation_along_axis": true,
                "optical_translation": util::compress_to_base91_cbor(&payload).unwrap(),
            },
        });
        let mut is_preset = false;
        let imported = manager.import_gyroflow_data(preset.to_string().as_bytes(), true, None, |_| (),
            Arc::new(AtomicBool::new(false)), &mut is_preset, true).unwrap();
        assert!(is_preset);
        assert!(imported["gyro_source"].get("optical_translation").is_none());
        manager.recompute_blocking();
        let ui = *manager.optical_ui.read();
        let result = manager.gyro.read().optical_translation.clone().unwrap();
        assert!(!ui.translation_enabled);
        assert_eq!(ui.translation_settings.reference, 0.4);
        assert_eq!(ui.translation_settings.smoothness_s, 2.5);
        assert!(ui.translation_settings.along_axis);
        assert!(!result.enabled);
        assert_eq!(result.settings, ui.translation_settings);
        assert_eq!(result.samples, original.samples);
        assert_eq!(result.quats_checksum, original.quats_checksum);
        assert_eq!(result.context_checksum, original.context_checksum);
        let without = manager.get_cloned();
        without.gyro.write().optical_translation = None;
        let with_params = ComputeParams::from_manager(&manager);
        let without_params = ComputeParams::from_manager(&without);
        assert_eq!(stabilization::FrameTransform::at_timestamp(&with_params, 100.0, 0).matrices,
            stabilization::FrameTransform::at_timestamp(&without_params, 100.0, 0).matrices);
    }

    #[test]
    fn translation_measured_before_a_sync_change_is_installed_stale() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        let generation = manager.optical_generation.load(SeqCst);
        let mut m = optical_fixture_measurements(&manager, generation);
        m.translation_requested = true;
        m.translation_samples = translation_samples(m.frames);
        let measured_context = m.context_checksum;
        manager.set_offset(5_000_000, 12.0);
        assert_eq!(manager.optical_generation.load(SeqCst), generation);
        manager.set_optical_measurements(m).unwrap();
        manager.recompute_blocking();
        let gyro = manager.gyro.read();
        let result = gyro.optical_translation.as_ref().unwrap();
        assert_eq!(result.context_checksum, measured_context);
        assert_ne!(result.context_checksum, gyro.optical_context);
        assert!(!result.applies);
        drop(gyro);
        assert_eq!(manager.translation_stabilization_info()["stale"], true);
        manager.remove_offset(5_000_000);
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_translation.as_ref().unwrap().applies);
    }

    #[test]
    fn translation_cancel_preserves_the_installed_result() {
        let manager = optical_project_manager();
        manager.set_translation_stabilization_enabled(true);
        install_translation(&manager);
        let before = manager.gyro.read().optical_translation.clone().unwrap();
        let kept = manager.optical_measurements.read().clone().unwrap();
        let m = optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst));
        let cancel = Arc::new(AtomicBool::new(false));
        let hook_cancel = cancel.clone();
        OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new(move || {
            hook_cancel.store(true, SeqCst);
        }))));
        assert_eq!(manager.set_optical_measurements_with_cancel(m, &cancel), Err("Cancelled".into()));
        assert!(Arc::ptr_eq(manager.optical_measurements.read().as_ref().unwrap(), &kept));
        let after = manager.gyro.read().optical_translation.clone().unwrap();
        assert_eq!(serde_json::to_value(&after).unwrap(), serde_json::to_value(&before).unwrap());
        assert_eq!(after.applies, before.applies);
        assert_eq!(after.shift_at(100.0), before.shift_at(100.0));
    }

    #[test]
    fn correction_round_trips_through_the_project_and_applies() {
        let manager = optical_project_manager();
        assert!(!manager.set_optical_correction_strength(0.73));
        let mut correction = optical_fixture_correction(&manager);
        correction.settings.strength = 0.73;
        let step = correction.coeffs.iter().flatten().fold(0.0f64, |max, c| max.max((*c as f64).abs())) / 32767.0;
        manager.set_optical_correction(Some(correction));
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_correction_applied);
        for typ in [GyroflowProjectType::Simple, GyroflowProjectType::WithGyroData, GyroflowProjectType::WithProcessedData] {
            let project: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(typ, "{}", None).unwrap()).unwrap();
            assert!(project["gyro_source"]["optical_correction"].is_string());
        }
        let restored = optical_import(&optical_export(&manager));
        assert!(restored.optical_measurements.read().is_none());
        restored.recompute_blocking();
        let gyro = restored.gyro.read();
        assert!(gyro.optical_correction_applied);
        let c = gyro.optical_correction.as_ref().unwrap();
        assert!(c.enabled);
        assert_eq!(c.settings.strength, manager.optical_settings.read().strength);
        let original = manager.gyro.read();
        assert_eq!(gyro.quaternions.len(), original.quaternions.len());
        for (ts, q) in &original.quaternions {
            let error = q.angle_to(&gyro.quaternions[ts]);
            assert!(error <= 2.0 * step, "timestamp={ts} error={error} step={step}");
        }
    }

    #[test]
    fn video_only_correction_round_trips_through_the_project() {
        let manager = optical_project_manager();
        manager.gyro.write().clear();
        let mut correction = optical_fixture_correction(&manager);
        correction.video_base = (0..301).map(|i| {
            let q = gyro_source::Quat64::from_euler_angles(0.0, 0.0, i as f64 * 0.001);
            ((i as f64 * 1_000_000.0 / 30.0).round() as i64, [q.w as f32, q.i as f32, q.j as f32, q.k as f32])
        }).collect();
        correction.quats_checksum = gyro_source::optical_correction::checksum(&correction.base_quats());
        manager.set_optical_correction(Some(correction));
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_correction_applied);
        let restored = optical_import(&optical_export(&manager));
        restored.recompute_blocking();
        assert!(restored.gyro.read().optical_correction_applied);
        assert_eq!(restored.optical_correction_info()["from_video"], true);
        assert!(!restored.gyro.read().quaternions.is_empty());
    }

    #[test]
    fn refresh_reapplies_after_the_context_returns() {
        let manager = optical_project_manager();
        manager.set_optical_correction(Some(optical_fixture_correction(&manager)));
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_correction_applied);
        manager.gyro.write().set_offset(5_000_000, 12.0);
        manager.recompute_blocking();
        assert!(!manager.gyro.read().optical_correction_applied);
        assert_eq!(manager.optical_correction_info()["stale"], true);
        manager.gyro.write().remove_offset(5_000_000);
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_correction_applied);
    }

    #[test]
    fn measurements_from_an_old_generation_are_cancelled() {
        let manager = optical_project_manager();
        let old = manager.optical_generation.load(SeqCst);
        let measurements = optical_fixture_measurements(&manager, old);
        assert!(synchronization::optical_analysis::solve(&measurements, &Default::default()).is_ok());
        manager.clear_optical_correction();
        assert!(manager.optical_generation.load(SeqCst) > old);
        assert_eq!(manager.set_optical_measurements(measurements), Err("Cancelled".into()));
        assert!(manager.gyro.read().optical_correction.is_none());
        assert!(manager.optical_measurements.read().is_none());
    }

    #[test]
    fn refit_replaces_the_correction_with_the_new_strength() {
        let manager = optical_project_manager();
        manager.set_optical_measurements(optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst))).unwrap();
        manager.set_optical_correction_enabled(false);
        assert!(manager.set_optical_correction_strength(0.9));
        assert_eq!(manager.refit_optical_correction(), Ok(true));
        let gyro = manager.gyro.read();
        let correction = gyro.optical_correction.as_ref().unwrap();
        assert_eq!(correction.settings.strength, 0.9);
        assert!(!correction.enabled);
    }

    #[test]
    fn optical_commit_stale_refit_cannot_overwrite_latest_strength() {
        let manager = Arc::new(optical_project_manager());
        manager.set_optical_measurements(optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst))).unwrap();
        manager.set_optical_correction_enabled(false);
        assert!(manager.set_optical_correction_strength(0.2));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let old = std::thread::spawn(move || {
            OPTICAL_REFIT_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            }))));
            worker_manager.refit_optical_correction()
        });
        ready_rx.recv().unwrap();
        assert!(manager.set_optical_correction_strength(0.9));
        let latest_result = manager.refit_optical_correction();
        let latest = manager.gyro.read().optical_correction.clone().unwrap();
        resume_tx.send(()).unwrap();
        let old_result = old.join().unwrap();
        assert_eq!(latest_result, Ok(true));
        let gyro = manager.gyro.read();
        let installed = gyro.optical_correction.as_ref().unwrap();
        assert_eq!(installed.settings.strength, 0.9, "the older worker must not replace the latest fit");
        assert_eq!(installed.coeffs, latest.coeffs);
        assert!(!installed.enabled);
        assert_eq!(old_result, Ok(false));
    }

    #[test]
    fn optical_commit_cancel_after_fit_preserves_installed_state() {
        let manager = optical_project_manager();
        manager.set_optical_measurements(optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst))).unwrap();
        manager.set_optical_correction_enabled(false);
        let kept = manager.optical_measurements.read().clone().unwrap();
        let before = manager.gyro.read().clone();
        let mut measurements = optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst));
        measurements.frames += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let hook_cancel = cancel.clone();
        OPTICAL_MEASUREMENTS_BEFORE_COMMIT.with(|hook| hook.replace(Some(Box::new(move || {
            hook_cancel.store(true, SeqCst);
        }))));
        let result = manager.set_optical_measurements_with_cancel(measurements, &cancel);
        assert_eq!(result, Err("Cancelled".into()));
        assert!(Arc::ptr_eq(manager.optical_measurements.read().as_ref().unwrap(), &kept));
        let after = manager.gyro.read();
        assert_eq!(serde_json::to_value(&after.optical_correction).unwrap(), serde_json::to_value(&before.optical_correction).unwrap());
        assert_eq!(after.optical_context, before.optical_context);
        assert_eq!(after.optical_uncorrected_checksum, before.optical_uncorrected_checksum);
        assert_eq!(after.optical_correction_applied, before.optical_correction_applied);
        assert_eq!(after.quaternions, before.quaternions);
        assert_eq!(after.smoothed_quaternions, before.smoothed_quaternions);
    }

    #[test]
    fn strength_change_without_measurements_reports_outdated() {
        let manager = optical_project_manager();
        manager.set_optical_correction(Some(optical_fixture_correction(&manager)));
        let restored = optical_import(&optical_export(&manager));
        restored.recompute_blocking();
        assert!(restored.optical_measurements.read().is_none());
        assert!(!restored.set_optical_correction_strength(0.9));
        assert_eq!(restored.optical_correction_info()["outdated"], true);
    }

    #[test]
    fn ignored_motion_round_trips_through_the_project() {
        let manager = optical_project_manager();
        let offsets = BTreeMap::from([(2_000_000, 12.0), (8_000_000, -3.0)]);
        manager.gyro.write().set_offsets(offsets.clone());
        assert!(manager.set_ignore_file_motion(true));
        let project = optical_export(&manager);
        let metadata: gyro_source::FileMetadata = util::decompress_from_base91_cbor(project["gyro_source"]["file_metadata"].as_str().unwrap()).unwrap();
        assert!(metadata.has_motion());
        assert_eq!(project["offsets"], serde_json::to_value(&offsets).unwrap());
        assert_eq!(project["gyro_source"]["ignore_file_motion"], true);
        let restored = optical_import(&project);
        let gyro = restored.gyro.read();
        assert!(gyro.ignores_file_motion());
        assert_eq!(gyro.file_offsets(), &offsets);
        assert!(!gyro.has_motion());
    }

    #[test]
    fn baked_offsets_use_file_offsets_while_ignored() {
        let manager = optical_project_manager();
        manager.params.write().video_display_anchor_us = Some(40_000);
        manager.gyro.write().set_offsets(BTreeMap::from([(2_000_000, 12.0), (8_000_000, -3.0)]));
        assert!(manager.set_ignore_file_motion(true));
        let project = optical_export(&manager);
        assert_eq!(project["offsets"], serde_json::json!({"1960000": -28.0, "7960000": -43.0}));
    }

    #[test]
    fn cloned_manager_keeps_its_correction_after_clear() {
        let manager = optical_project_manager();
        manager.set_optical_measurements(optical_fixture_measurements(&manager, manager.optical_generation.load(SeqCst))).unwrap();
        manager.recompute_blocking();
        assert!(manager.gyro.read().optical_correction_applied);
        assert!(manager.set_optical_correction_strength(0.9));
        assert_eq!(manager.refit_optical_correction(), Ok(true));
        let settings = *manager.optical_settings.read();
        let job = manager.get_cloned();
        assert!(job.optical_measurements.read().is_none());
        manager.clear_optical_correction();
        assert!(!manager.set_optical_correction_strength(0.1));
        assert!(manager.optical_measurements.read().is_none());
        assert!(job.gyro.read().optical_correction.is_some());
        job.recompute_blocking();
        assert!(job.gyro.read().optical_correction_applied);
        assert_eq!(*job.optical_settings.read(), settings);
    }

    const SMOOTHING_SENTINEL_TS: i64 = 987_654_321;
    fn plant_smoothing_sentinel(manager: &StabilizationManager) {
        manager.gyro.write().smoothed_quaternions.insert(
            SMOOTHING_SENTINEL_TS,
            crate::gyro_source::Quat64::identity(),
        );
    }
    fn smoothing_sentinel_alive(manager: &StabilizationManager) -> bool {
        manager
            .gyro
            .read()
            .smoothed_quaternions
            .contains_key(&SMOOTHING_SENTINEL_TS)
    }

    #[test]
    fn blocking_gate_size_only_change_skips_smoothing() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        assert!(!m.gyro.read().smoothed_quaternions.is_empty());
        plant_smoothing_sentinel(&m);
        m.params.write().output_size = (1280, 720);
        m.recompute_blocking();
        assert!(
            smoothing_sentinel_alive(&m),
            "size-only change must not rerun smoothing"
        );
    }

    #[test]
    fn blocking_gate_unchanged_inputs_skip_smoothing() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        plant_smoothing_sentinel(&m);
        m.recompute_blocking();
        assert!(smoothing_sentinel_alive(&m));
    }

    #[test]
    fn blocking_gate_smoothing_param_change_reruns_smoothing() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        plant_smoothing_sentinel(&m);
        m.smoothing
            .write()
            .current_mut()
            .set_parameter("smoothness", 0.123);
        m.recompute_blocking();
        assert!(
            !smoothing_sentinel_alive(&m),
            "smoothing param change must rerun smoothing"
        );
    }

    #[test]
    fn blocking_gate_invalidate_smoothing_forces_rerun() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        plant_smoothing_sentinel(&m);
        m.invalidate_smoothing();
        m.recompute_blocking();
        assert!(!smoothing_sentinel_alive(&m));
    }

    #[test]
    fn blocking_gate_lazy_invalidated_flag_forces_rerun_and_clears() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        plant_smoothing_sentinel(&m);
        m.invalidate_blocking_smoothing();
        m.recompute_blocking();
        assert!(!smoothing_sentinel_alive(&m));
        assert!(!m.smoothing_invalidated.load(SeqCst));
        assert!(!m.zooming_invalidated.load(SeqCst));
        assert!(!m.undistortion_invalidated.load(SeqCst));
    }

    #[test]
    fn blocking_gate_publishes_ledger_for_threaded_path() {
        let m = manager_with_synthetic_gyro();
        m.recompute_blocking();
        let gyro_checksum = m.gyro.read().get_checksum();
        let mut compute_params = ComputeParams::from_manager(&m);
        compute_params.calculate_camera_fovs();
        let state = m.smoothing.read().get_state_checksum(gyro_checksum, &compute_params);
        assert_eq!(
            m.smoothing_checksum.load(SeqCst),
            state,
            "threaded gate must see fresh accounts after a blocking recompute"
        );
    }

    #[test]
    fn stretch_setters_invalidate_smoothing_and_zoom_ledgers() {
        for set_stretch in [
            StabilizationManager::set_input_horizontal_stretch,
            StabilizationManager::set_input_vertical_stretch,
        ] {
            let manager = StabilizationManager::default();
            manager.smoothing_checksum.store(123, SeqCst);
            manager.zooming_checksum.store(456, SeqCst);

            set_stretch(&manager, 1.5);

            assert_eq!(manager.smoothing_checksum.load(SeqCst), 0);
            assert_eq!(manager.zooming_checksum.load(SeqCst), 0);
        }
    }

    fn manager_for_stretch_bake(stretch: (f64, f64)) -> StabilizationManager {
        let manager = manager_with_synthetic_gyro();
        let normalized = (
            if stretch.0 > 0.01 { stretch.0 } else { 1.0 },
            if stretch.1 > 0.01 { stretch.1 } else { 1.0 },
        );
        let calib_size = (
            (1920.0 * normalized.0).round() as usize,
            (1080.0 * normalized.1).round() as usize,
        );
        let mut lens = LensProfile::default();
        lens.calib_dimension = crate::lens_profile::Dimensions {
            w: calib_size.0,
            h: calib_size.1,
        };
        lens.orig_dimension = lens.calib_dimension.clone();
        lens.fisheye_params.camera_matrix = vec![
            [3500.0, 0.0, calib_size.0 as f64 / 2.0],
            [0.0, 3500.0, calib_size.1 as f64 / 2.0],
            [0.0, 0.0, 1.0],
        ];
        lens.fisheye_params.distortion_coeffs = vec![0.0; 4];
        lens.set_input_stretch(stretch.0, stretch.1);
        *manager.lens.write() = lens;
        manager
    }

    fn scalar_camera_fov_bits(manager: &StabilizationManager) -> u64 {
        let mut params = stabilization::ComputeParams::from_manager(manager);
        params.calculate_camera_fovs();
        assert_eq!(params.camera_diagonal_fovs.len(), 1);
        params.camera_diagonal_fovs[0].to_bits()
    }

    #[test]
    fn stretch_bake_preserves_static_horizontal_and_vertical_fov_signatures() {
        for stretch in [(1.33, 1.0), (1.5, 1.0), (1.0, 1.5)] {
            let manager = manager_for_stretch_bake(stretch);
            let before = scalar_camera_fov_bits(&manager);

            manager.disable_lens_stretch(true);

            assert_eq!(
                scalar_camera_fov_bits(&manager),
                before,
                "stretch {stretch:?}"
            );
        }
    }

    #[test]
    fn fractional_vertical_bake_detects_scaled_fy_signature_change() {
        let manager = manager_for_stretch_bake((1.0, 1.33));
        let before = scalar_camera_fov_bits(&manager);

        manager.disable_lens_stretch(true);

        assert_eq!(manager.params.read().size, (1920, 1436));
        assert_ne!(scalar_camera_fov_bits(&manager), before);
    }

    #[test]
    fn stretch_bake_normalizes_invalid_axis_without_collapsing_size() {
        let manager = manager_for_stretch_bake((0.0, 1.5));

        manager.disable_lens_stretch(true);

        assert_eq!(manager.params.read().size, (1920, 1620));
        let lens = manager.lens.read();
        assert_eq!(lens.horizontal_stretch_normalized(), 1.0);
        assert_eq!(lens.vertical_stretch_normalized(), 1.0);
        assert_eq!(lens.input_vertical_stretch, 1.5);
    }

    #[test]
    fn applied_stretch_is_not_counted_twice_when_constraining_output() {
        for stretch in [(1.8, 1.0), (1.0, 1.5), (1.8, 1.5)] {
            for rotation in [0.0, 90.0, 180.0, 270.0] {
                for requested in [(8000, 1000), (1000, 8000), (1920, 1080)] {
                    let a = manager_for_stretch_bake(stretch);
                    let b = manager_for_stretch_bake(stretch);
                    a.params.write().video_rotation = rotation;
                    b.params.write().video_rotation = rotation;
                    a.set_output_size(requested.0, requested.1);
                    b.disable_lens_stretch(true);
                    b.set_output_size(requested.0, requested.1);
                    assert_eq!(a.params.read().output_size, b.params.read().output_size,
                        "stretch={stretch:?} rotation={rotation} requested={requested:?}");
                }
            }
        }
    }

    #[test]
    fn host_input_coordinates_do_not_change_exported_v4_project() {
        for stretch in [(1.8, 1.0), (1.0, 1.33), (1.8, 1.5)] {
            for adjust_size in [false, true] {
                let manager = manager_for_stretch_bake(stretch);
                manager.input_file.write().url = "file:///source.mp4".into();
                manager.gyro.write().file_metadata.write().lens_positions =
                    (0..404).map(|i| (i * 20000, 137.0)).collect();
                manager.recompute_blocking();
                let before: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(
                    GyroflowProjectType::WithGyroData, "{}", None).unwrap()).unwrap();
                manager.disable_lens_stretch(adjust_size);
                manager.init_size();
                manager.recompute_blocking();
                let after: serde_json::Value = serde_json::from_str(&manager.export_gyroflow_data(
                    GyroflowProjectType::WithGyroData, "{}", None).unwrap()).unwrap();
                assert_eq!(before, after, "stretch={stretch:?} adjust_size={adjust_size}");
                assert_eq!(after["version"], 4);
                assert!(after["calibration_data"].get("input_stretch_applied").is_none());
                assert!(after["calibration_data"].get("input_stretch_size_scale").is_none());

                // Reload the exported source project, then adapt it for another host.
                // The host's scale must be applied once, not inherited from the save.
                let restored = StabilizationManager::default();
                let mut is_preset = false;
                restored.import_gyroflow_data(after.to_string().as_bytes(), true, None, |_| (),
                    Arc::new(AtomicBool::new(false)), &mut is_preset, false).unwrap();
                assert_eq!(restored.params.read().size, (1920, 1080));
                assert_eq!(restored.lens.read().applied_input_stretch(), [1.0, 1.0]);
                restored.disable_lens_stretch(adjust_size);
                assert_eq!(restored.params.read().size, manager.params.read().size);
            }
        }
    }

    #[test]
    fn blocking_gate_real_stretch_change_reruns_smoothing() {
        let manager = manager_for_stretch_bake((1.0, 1.0));
        manager.recompute_blocking();
        plant_smoothing_sentinel(&manager);

        manager.set_input_horizontal_stretch(1.5);
        manager.recompute_blocking();

        assert!(!smoothing_sentinel_alive(&manager));
    }

    #[test]
    fn blocking_gate_dynamic_lens_stretch_change_reruns_smoothing() {
        let manager = manager_for_stretch_bake((1.0, 1.0));
        manager.gyro.write().file_metadata.write().lens_params = BTreeMap::from([
            (
                0,
                gyro_source::LensParams {
                    pixel_focal_length: Some((3500.0, 3500.0)),
                    ..Default::default()
                },
            ),
            (
                100_000,
                gyro_source::LensParams {
                    pixel_focal_length: Some((3600.0, 3600.0)),
                    ..Default::default()
                },
            ),
        ]);
        manager.recompute_blocking();
        plant_smoothing_sentinel(&manager);

        manager.set_input_vertical_stretch(1.5);
        manager.recompute_blocking();

        assert!(!smoothing_sentinel_alive(&manager));
    }

    #[test]
    fn blocking_gate_static_fov_equivalent_bake_reuses_smoothing() {
        let manager = manager_for_stretch_bake((1.5, 1.0));
        manager.recompute_blocking();
        plant_smoothing_sentinel(&manager);
        let before = scalar_camera_fov_bits(&manager);

        manager.disable_lens_stretch(true);
        assert_eq!(scalar_camera_fov_bits(&manager), before);
        manager.recompute_blocking();

        assert!(smoothing_sentinel_alive(&manager));
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RecomputeSignature {
        fovs: Vec<u64>,
        minimal_fovs: Vec<u64>,
        smoothed_quaternions: Vec<(i64, [u64; 4])>,
    }

    fn manager_for_recompute_regression(
        stretch: (f64, f64),
        max_zoom: f64,
        max_zoom_iterations: usize,
    ) -> StabilizationManager {
        let manager = manager_for_stretch_bake(stretch);
        {
            let mut params = manager.params.write();
            params.frame_count = 30;
            params.duration_ms = 1000.0;
        }
        manager.set_max_zoom(max_zoom, max_zoom_iterations);
        manager
    }

    fn recompute_signature(manager: &StabilizationManager) -> RecomputeSignature {
        let params = manager.params.read();
        let fovs = params.fovs.iter().map(|value| value.to_bits()).collect();
        let minimal_fovs = params
            .minimal_fovs
            .iter()
            .map(|value| value.to_bits())
            .collect();
        drop(params);

        let smoothed_quaternions = manager
            .gyro
            .read()
            .smoothed_quaternions
            .iter()
            .map(|(timestamp, quat)| {
                (
                    *timestamp,
                    [
                        quat.w.to_bits(),
                        quat.i.to_bits(),
                        quat.j.to_bits(),
                        quat.k.to_bits(),
                    ],
                )
            })
            .collect();

        RecomputeSignature {
            fovs,
            minimal_fovs,
            smoothed_quaternions,
        }
    }

    fn assert_recompute_output_is_finite(manager: &StabilizationManager, case: &str) {
        let params = manager.params.read();
        assert_eq!(params.fovs.len(), params.frame_count, "case={case}");
        assert_eq!(params.minimal_fovs.len(), params.frame_count, "case={case}");
        assert!(
            params
                .fovs
                .iter()
                .all(|value| value.is_finite() && *value > 0.0),
            "case={case} fovs={:?}",
            params.fovs
        );
        assert!(
            params
                .minimal_fovs
                .iter()
                .all(|value| value.is_finite() && *value > 0.0),
            "case={case} minimal_fovs={:?}",
            params.minimal_fovs
        );
        drop(params);

        let gyro = manager.gyro.read();
        assert!(!gyro.smoothed_quaternions.is_empty(), "case={case}");
        assert!(
            gyro.smoothed_quaternions.values().all(|quat| {
                quat.w.is_finite() && quat.i.is_finite() && quat.j.is_finite() && quat.k.is_finite()
            }),
            "case={case}"
        );
    }

    fn run_threaded_recompute(manager: &StabilizationManager) {
        let (tx, rx) = std::sync::mpsc::channel();
        let compute_id = manager.recompute_threaded(move |result| {
            tx.send(result).unwrap();
        });
        assert_eq!(
            // This compares output, not speed: keep the receiver alive until the worker finishes.
            rx.recv().unwrap(),
            (compute_id, false)
        );
    }

    fn baseline_zoom_inputs(manager: &StabilizationManager) -> (Vec<f64>, f64) {
        manager.recompute_smoothness();
        let mut compute = stabilization::ComputeParams::from_manager(manager);
        compute.calculate_camera_fovs();
        let (fovs, _, _) =
            StabilizationManager::recompute_adaptive_zoom_static(&compute, &manager.params);
        let params = manager.params.read();
        let scaling_factor = (params.size.0 as f64
            * compute.lens.horizontal_stretch_normalized().max(1.0))
            / params.output_size.0.max(1) as f64;
        (fovs, scaling_factor)
    }

    #[test]
    fn non_anamorphic_default_smoothing_keeps_same_output_with_preskipped_max_zoom() {
        let disabled = manager_for_recompute_regression((1.0, 1.0), 0.0, 5);
        disabled.recompute_blocking();

        let enabled = manager_for_recompute_regression((1.0, 1.0), 300.0, 5);
        let (baseline_fovs, scaling_factor) = baseline_zoom_inputs(&enabled);
        assert!(max_zoom_preskip_allows_skip(
            &baseline_fovs,
            300.0,
            None,
            scaling_factor
        ));
        enabled.recompute_blocking();

        assert_eq!(
            recompute_signature(&enabled),
            recompute_signature(&disabled)
        );
        assert_recompute_output_is_finite(&enabled, "identity-max-zoom-enabled");
    }

    #[test]
    fn anamorphic_blocking_and_threaded_recompute_are_bit_exact() {
        for stretch in [(1.5, 1.0), (1.0, 1.5)] {
            for max_zoom in [0.0, 70.0] {
                let blocking = manager_for_recompute_regression(stretch, max_zoom, 5);
                blocking.recompute_blocking();

                let threaded = manager_for_recompute_regression(stretch, max_zoom, 5);
                run_threaded_recompute(&threaded);

                assert_eq!(
                    recompute_signature(&threaded),
                    recompute_signature(&blocking),
                    "stretch={stretch:?} max_zoom={max_zoom}"
                );
                assert_recompute_output_is_finite(
                    &threaded,
                    &format!("threaded-stretch={stretch:?}-max={max_zoom}"),
                );
            }
        }
    }

    #[test]
    fn max_zoom_preskip_distinguishes_disabled_skipped_and_active_inputs() {
        assert!(!max_zoom_preskip_allows_skip(&[], 300.0, None, 1.0));
        assert!(!max_zoom_preskip_allows_skip(&[0.9], 0.0, None, 1.0));
        assert!(max_zoom_preskip_allows_skip(&[0.9, 1.0], 300.0, None, 1.0));
        assert!(!max_zoom_preskip_allows_skip(&[0.9, 1.0], 100.0, None, 1.0));
    }

    #[test]
    fn anamorphic_max_zoom_regression_cases_remain_finite() {
        let cases = [
            ("disabled", 0.0, 5, None),
            ("pre-skipped", 300.0, 5, Some(true)),
            ("reachable", 100.75, 5, Some(false)),
            ("stalled", 51.0, 5, Some(false)),
            ("iteration-cap", 70.0, 1, Some(false)),
        ];

        for (case, max_zoom, iterations, expected_preskip) in cases {
            let manager = manager_for_recompute_regression((1.5, 1.0), max_zoom, iterations);
            if let Some(expected_preskip) = expected_preskip {
                let (baseline_fovs, scaling_factor) = baseline_zoom_inputs(&manager);
                assert_eq!(
                    max_zoom_preskip_allows_skip(&baseline_fovs, max_zoom, None, scaling_factor),
                    expected_preskip,
                    "case={case} baseline_min={:?} scaling={scaling_factor}",
                    baseline_fovs.iter().copied().reduce(f64::min)
                );
            }

            manager.recompute_blocking();
            assert_recompute_output_is_finite(&manager, case);
            if max_zoom > 0.0 {
                let params = manager.params.read();
                let scaling_factor = (params.size.0 as f64
                    * manager.lens.read().horizontal_stretch_normalized().max(1.0))
                    / params.output_size.0.max(1) as f64;
                let fov_limit = 1.0 / ((max_zoom / 100.0) * scaling_factor);
                let min_fov = params.fovs.iter().copied().reduce(f64::min).unwrap();
                match case {
                    "pre-skipped" | "reachable" => assert!(
                        min_fov >= fov_limit,
                        "case={case} min_fov={min_fov} fov_limit={fov_limit}"
                    ),
                    "stalled" | "iteration-cap" => assert!(
                        min_fov < fov_limit,
                        "case={case} min_fov={min_fov} fov_limit={fov_limit}"
                    ),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn max_zoom_threshold_is_applied_once_per_path() {
        let source = include_str!("lib.rs");
        let production = &source[..source.find("#[cfg(test)]").unwrap()];
        assert_eq!(
            production
                .matches("let thresholds = [0.95, 0.9, 0.85, 0.8];")
                .count(),
            1
        );
        assert_eq!(
            production
                .matches("params.smoothing_fov_limit_per_frame[i] *=")
                .count(),
            1
        );
        // One step per iteration in each of the synchronous and async paths
        assert_eq!(
            production
                .matches("limiter.step(&mut params, iter)")
                .count(),
            2
        );
    }

    fn max_zoom_step_params(fovs: Vec<f64>) -> ComputeParams {
        ComputeParams {
            smoothing_fov_limit_per_frame: vec![1.0; fovs.len()],
            fovs,
            scaled_fps: 30.0,
            video_speed: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn max_zoom_step_sizes_from_the_measured_response() {
        // Limit 100% at scaling 1: fov_limit = 1.0. Where reachable the floor is crop 0.8, so 0.2 of the
        // smoothing's part of the crop may stay
        let mut params = max_zoom_step_params(vec![0.8, 1.0, 0.5, 0.995, 0.7]);
        let mut limiter = MaxZoomLimiter::new(100.0, 1.0, vec![1.25, 1.25, 0.9, 1.25, 1.25]);
        assert_eq!(limiter.step(&mut params, 0), MaxZoomStep::Relaxed);
        // First step: the original fov / fov_limit capped by the threshold; the frame at the limit is left alone
        assert_eq!(params.smoothing_fov_limit_per_frame, vec![0.8, 1.0, 0.5, 0.95, 0.7]);

        // The smoothing's part of the crop responds as limit^2 on frame 0 and as limit^0.5 on frame 4
        let part0 = (1.0 / 0.8 - 0.8) * 0.8f64.powi(2);
        let part4 = (1.0 / 0.7 - 0.8) * 0.7f64.sqrt();
        params.fovs = vec![1.0 / (0.8 + part0), 1.0, 0.5, 1.0, 1.0 / (0.8 + part4)];
        assert_eq!(limiter.step(&mut params, 1), MaxZoomStep::Relaxed);
        let limits = &params.smoothing_fov_limit_per_frame;
        // Measured exponent 2: lands on the limit
        assert!((limits[0] - 0.8 * (0.2 / part0).sqrt()).abs() < 1e-9, "{limits:?}");
        // A measured exponent below 1 counts as 1
        assert!((limits[4] - 0.7 * (0.2 / part4)).abs() < 1e-9, "{limits:?}");
        // Above the limit even without smoothing: no smoothing left
        assert_eq!(limits[2], 0.0);
        // Back under the limit: not stepped again
        assert_eq!(limits[3], 0.95);

        // Without a floor every frame counts as reachable
        let mut params = max_zoom_step_params(vec![0.8, 1.0, 0.5, 0.995]);
        let mut limiter = MaxZoomLimiter::new(100.0, 1.0, Vec::new());
        assert_eq!(limiter.step(&mut params, 1), MaxZoomStep::Relaxed);
        assert_eq!(params.smoothing_fov_limit_per_frame, vec![0.8, 1.0, 0.5, 0.9]);
    }

    #[test]
    fn max_zoom_step_stops_when_weaker_smoothing_cannot_help() {
        let mut params = max_zoom_step_params(vec![1.0, 1.1]);
        let mut limiter = MaxZoomLimiter::new(100.0, 1.0, vec![1.25, 1.25]);
        assert_eq!(limiter.step(&mut params, 0), MaxZoomStep::Converged);

        // A step that didn't shrink the excess ends the loop without relaxing again
        let mut params = max_zoom_step_params(vec![0.8, 0.9]);
        let mut limiter = MaxZoomLimiter::new(100.0, 1.0, vec![1.25, 1.25]);
        assert_eq!(limiter.step(&mut params, 0), MaxZoomStep::Relaxed);
        let relaxed = params.smoothing_fov_limit_per_frame.clone();
        params.fovs = vec![0.8, 0.95];
        assert_eq!(limiter.step(&mut params, 1), MaxZoomStep::Relaxed);
        let relaxed_again = params.smoothing_fov_limit_per_frame.clone();
        assert!(relaxed_again[1] < relaxed[1]);
        params.fovs = vec![0.75, 0.95];
        assert_eq!(limiter.step(&mut params, 2), MaxZoomStep::Stalled { frames: 2 });
        assert_eq!(params.smoothing_fov_limit_per_frame, relaxed_again);
    }

    #[test]
    fn max_zoom_below_the_floor_ends_at_the_floor() {
        // Pure roll ramp: without smoothing the zoom is about 100.37%. Limits below that end there, with no
        // smoothing, like a limit just above it does; they never fall back to stronger smoothing and more zoom
        let floor = {
            let manager = manager_for_recompute_regression((1.5, 1.0), 51.0, 5);
            let compute = stabilization::ComputeParams::from_manager(&manager);
            let horizon_lock = manager.smoothing.read().horizon_lock.clone();
            let fovs = StabilizationManager::max_zoom_floor_fovs(&compute, &manager.gyro, horizon_lock, &manager.params);
            fovs.into_iter().reduce(f64::min).unwrap()
        };
        for (max_zoom, iterations) in [(100.75, 5), (100.5, 5), (100.2, 5), (70.0, 5), (51.0, 12)] {
            let blocking = manager_for_recompute_regression((1.5, 1.0), max_zoom, iterations);
            blocking.recompute_blocking();
            let threaded = manager_for_recompute_regression((1.5, 1.0), max_zoom, iterations);
            run_threaded_recompute(&threaded);
            assert_eq!(recompute_signature(&threaded), recompute_signature(&blocking), "max_zoom={max_zoom}");
            assert_recompute_output_is_finite(&blocking, &format!("max_zoom={max_zoom}"));

            let scaling_factor = 1.5;
            let min_fov = blocking.params.read().fovs.iter().copied().reduce(f64::min).unwrap();
            let fov_limit = 1.0 / ((max_zoom / 100.0) * scaling_factor);
            assert!(min_fov >= fov_limit.min(floor) - 1e-9, "max_zoom={max_zoom} min_fov={min_fov} floor={floor}");
            if fov_limit > floor {
                assert!((min_fov - floor).abs() < 1e-6, "max_zoom={max_zoom} min_fov={min_fov} floor={floor}");
            }
        }
    }

    #[test]
    #[ignore = "manual release acceptance; set GYROFLOW_ANAMORPHIC_FIXTURE"]
    #[serial]
    fn manual_anamorphic_fixture_ab_and_plugin_bake() {
        let fixture = std::env::var("GYROFLOW_ANAMORPHIC_FIXTURE")
            .expect("set GYROFLOW_ANAMORPHIC_FIXTURE to an approved .gyroflow project");
        let data = std::fs::read(&fixture).unwrap();
        assert!(StabilizationManager::project_has_motion_data(&data));

        crate::smooth_diag::force_enabled_for_test(true);
        crate::log_context::LogContext::set_session_id("anamorphic-actual".into());
        let actual = StabilizationManager::default();
        let mut is_preset = false;
        actual
            .import_gyroflow_data(
                &data,
                true,
                Some(&fixture),
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                false,
            )
            .unwrap();
        assert!(!is_preset);

        let (lens_params_len, lens_positions_len) = {
            let gyro = actual.gyro.read();
            let metadata = gyro.file_metadata.read();
            (metadata.lens_params.len(), metadata.lens_positions.len())
        };
        assert_eq!(
            lens_positions_len, 0,
            "plugin stretch bake is intentionally rejected for lens_positions"
        );

        let actual_stretch = {
            let lens = actual.lens.read();
            (
                lens.horizontal_stretch_normalized(),
                lens.vertical_stretch_normalized(),
            )
        };
        assert_ne!(actual_stretch, (1.0, 1.0));
        assert_recompute_output_is_finite(&actual, "real-fixture-actual");

        let identity = actual.get_cloned();
        {
            let mut lens = identity.lens.write();
            lens.input_horizontal_stretch = 1.0;
            lens.input_vertical_stretch = 1.0;
            lens.input_horizontal_stretch_raw = Some(1.0);
            lens.input_vertical_stretch_raw = Some(1.0);
        }
        identity.invalidate_smoothing();
        identity.input_file.write().url = "anamorphic-identity-1x".into();
        crate::log_context::LogContext::set_session_id("anamorphic-identity-1x".into());
        identity.recompute_blocking();
        assert_recompute_output_is_finite(&identity, "real-fixture-identity");

        let plugin_bake = actual.get_cloned();
        let actual_camera_fov = scalar_camera_fov_bits(&actual);
        plugin_bake.disable_lens_stretch(true);
        assert_eq!(scalar_camera_fov_bits(&plugin_bake), actual_camera_fov);
        plugin_bake.invalidate_zooming();
        plugin_bake.input_file.write().url = "anamorphic-plugin-bake".into();
        crate::log_context::LogContext::set_session_id("anamorphic-plugin-bake".into());
        plugin_bake.recompute_blocking();
        assert_recompute_output_is_finite(&plugin_bake, "real-fixture-plugin-bake");

        let actual_signature = recompute_signature(&actual);
        let identity_signature = recompute_signature(&identity);
        let plugin_signature = recompute_signature(&plugin_bake);
        assert_ne!(actual_camera_fov, scalar_camera_fov_bits(&identity));
        assert_ne!(
            actual_signature.smoothed_quaternions,
            identity_signature.smoothed_quaternions
        );

        let (max_fov_delta, max_minimal_fov_delta) = {
            let actual_params = actual.params.read();
            let plugin_params = plugin_bake.params.read();
            (
                actual_params
                    .fovs
                    .iter()
                    .zip(plugin_params.fovs.iter())
                    .map(|(left, right)| (left - right).abs())
                    .reduce(f64::max)
                    .unwrap(),
                actual_params
                    .minimal_fovs
                    .iter()
                    .zip(plugin_params.minimal_fovs.iter())
                    .map(|(left, right)| (left - right).abs())
                    .reduce(f64::max)
                    .unwrap(),
            )
        };
        let max_quaternion_delta_deg = {
            let actual_gyro = actual.gyro.read();
            let plugin_gyro = plugin_bake.gyro.read();
            actual_gyro
                .smoothed_quaternions
                .iter()
                .filter_map(|(timestamp, left)| {
                    plugin_gyro
                        .smoothed_quaternions
                        .get(timestamp)
                        .map(|right| (left.inverse() * right).angle().to_degrees())
                })
                .reduce(f64::max)
                .unwrap()
        };
        let plugin_bake_comparison = serde_json::json!({
            "camera_fov_bit_exact": true,
            "fov_final_bit_exact": actual_signature.fovs == plugin_signature.fovs,
            "minimal_fov_bit_exact": actual_signature.minimal_fovs == plugin_signature.minimal_fovs,
            "smoothed_quaternions_bit_exact": actual_signature.smoothed_quaternions
                == plugin_signature.smoothed_quaternions,
            "max_fov_delta": max_fov_delta,
            "max_minimal_fov_delta": max_minimal_fov_delta,
            "max_quaternion_delta_deg": max_quaternion_delta_deg,
        });

        let metrics = |manager: &StabilizationManager| {
            let mut compute = stabilization::ComputeParams::from_manager(manager);
            compute.calculate_camera_fovs();
            let camera_fov_deg = compute.camera_diagonal_fovs[0];
            let params = manager.params.read();
            let min_fov_final = params.fovs.iter().copied().reduce(f64::min).unwrap();
            let max_fov_final = params.fovs.iter().copied().reduce(f64::max).unwrap();
            drop(params);
            let max_quaternion_delta_deg = manager
                .gyro
                .read()
                .smoothed_quaternions
                .values()
                .map(|quat| quat.angle().to_degrees())
                .reduce(f64::max)
                .unwrap();
            serde_json::json!({
                "camera_fov_deg": camera_fov_deg,
                "min_fov_final": min_fov_final,
                "max_fov_final": max_fov_final,
                "max_quaternion_delta_deg": max_quaternion_delta_deg,
            })
        };
        eprintln!(
            "ANAMORPHIC_ACCEPTANCE {}",
            serde_json::json!({
                "fixture": fixture,
                "frame_count": actual.params.read().frame_count,
                "lens_params_len": lens_params_len,
                "lens_positions_len": lens_positions_len,
                "actual_stretch": actual_stretch,
                "actual": metrics(&actual),
                "identity_1x": metrics(&identity),
                "plugin_bake": metrics(&plugin_bake),
                "plugin_bake_comparison": plugin_bake_comparison,
            })
        );
        assert!(max_fov_delta < 1e-4, "max_fov_delta={max_fov_delta}");
        assert!(
            max_minimal_fov_delta < 1e-4,
            "max_minimal_fov_delta={max_minimal_fov_delta}"
        );
        assert!(
            max_quaternion_delta_deg < 1e-9,
            "max_quaternion_delta_deg={max_quaternion_delta_deg}"
        );
        crate::smooth_diag::force_enabled_for_test(false);
    }

    // Operation lifecycle primitive tests (§1.9-1.13).

    #[test]
    fn wait_until_idle_returns_idle_when_counter_zero() {
        let manager = StabilizationManager::default();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let outcome = manager.wait_until_idle(&cancel_flag, Duration::from_millis(2000));
        let elapsed = start.elapsed();
        assert_eq!(outcome, WaitOutcome::Idle);
        // Should return within roughly one poll cycle (~20 ms); allow 200 ms slack.
        assert!(elapsed < Duration::from_millis(200), "took {:?}", elapsed);
        assert!(cancel_flag.load(SeqCst));
    }

    #[test]
    fn stale_video_load_guard_breaker_releases_only_old_guards() {
        let manager = StabilizationManager::default();
        let threshold = Duration::from_secs(60);

        // No guard parked → no-op.
        assert!(!manager.try_break_stale_video_load_guard_with_threshold(threshold));

        // Freshly parked guard → not broken, counter intact.
        let g = OpGuard::enter(&manager.in_flight_count);
        *manager.video_load_guard.lock() = Some((g, Instant::now()));
        assert_eq!(manager.in_flight_count.load(SeqCst), 1);
        assert!(!manager.try_break_stale_video_load_guard_with_threshold(threshold));
        assert_eq!(manager.in_flight_count.load(SeqCst), 1);

        // Same guard re-parked with an aged timestamp → broken, counter drains.
        // checked_sub can fail close to process start on some platforms; the
        // fresh-guard assertions above already ran, so skipping is safe.
        if let Some(parked_at) = Instant::now().checked_sub(Duration::from_secs(90)) {
            let (g, _) = manager.video_load_guard.lock().take().unwrap();
            *manager.video_load_guard.lock() = Some((g, parked_at));
            assert!(manager.try_break_stale_video_load_guard_with_threshold(threshold));
            assert_eq!(manager.in_flight_count.load(SeqCst), 0);
            assert!(manager.video_load_guard.lock().is_none());
            // Idempotent: a second call finds nothing to break.
            assert!(!manager.try_break_stale_video_load_guard_with_threshold(threshold));
        } else {
            drop(manager.video_load_guard.lock().take());
        }
    }

    #[test]
    fn stale_video_load_guard_breaker_zero_threshold_is_guarded_by_caller() {
        // `try_break_stale_video_load_guard` (public entry) treats a resolved
        // threshold of 0 as "breaker disabled" BEFORE calling the
        // threshold-injectable body — because for the body itself,
        // elapsed >= ZERO always holds and would break a fresh guard.
        // This test pins the body's ordering semantics that make the
        // caller-side 0-guard necessary.
        let manager = StabilizationManager::default();
        let g = OpGuard::enter(&manager.in_flight_count);
        *manager.video_load_guard.lock() = Some((g, Instant::now()));
        assert!(manager.try_break_stale_video_load_guard_with_threshold(Duration::ZERO));
        assert_eq!(manager.in_flight_count.load(SeqCst), 0);
    }

    #[test]
    fn op_guard_decrements_on_drop_through_panic_unwind() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_panic = counter.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = OpGuard::enter(&counter_for_panic);
            assert_eq!(counter_for_panic.load(SeqCst), 1);
            panic!("simulated mid-op failure");
        }));
        assert!(result.is_err());
        assert_eq!(counter.load(SeqCst), 0);
    }

    #[test]
    fn op_guard_concurrent_enter_three_threads() {
        let counter = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mid_barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let counter = counter.clone();
            let barrier = barrier.clone();
            let mid_barrier = mid_barrier.clone();
            handles.push(std::thread::spawn(move || {
                let _g = OpGuard::enter(&counter);
                barrier.wait();
                mid_barrier.wait();
            }));
        }
        barrier.wait();
        assert_eq!(counter.load(SeqCst), 3);
        mid_barrier.wait();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(counter.load(SeqCst), 0);
    }

    #[test]
    fn op_guard_double_drop_saturates_at_zero() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            let _g = OpGuard::enter(&counter);
            assert_eq!(counter.load(SeqCst), 1);
        }
        assert_eq!(counter.load(SeqCst), 0);
        // Construct a guard pointing at the already-zero counter and drop it
        // without a corresponding enter. fetch_update with None on zero is a
        // no-op; the counter MUST NOT wrap to usize::MAX.
        let stray = OpGuard(counter.clone());
        drop(stray);
        assert_eq!(counter.load(SeqCst), 0);
        let stray2 = OpGuard(counter.clone());
        drop(stray2);
        assert_eq!(counter.load(SeqCst), 0);
    }

    #[test]
    fn wait_until_idle_times_out_and_keeps_cancel_flag_set() {
        let manager = StabilizationManager::default();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let _g = OpGuard::enter(&manager.in_flight_count);
        assert_eq!(manager.in_flight_count.load(SeqCst), 1);
        let start = Instant::now();
        let outcome = manager.wait_until_idle(&cancel_flag, Duration::from_millis(100));
        let elapsed = start.elapsed();
        match outcome {
            WaitOutcome::Timeout { remaining } => assert_eq!(remaining, 1),
            other => panic!("expected Timeout, got {:?}", other),
        }
        // Slept at least the timeout duration (with the 20 ms grain slack).
        assert!(
            elapsed >= Duration::from_millis(80),
            "elapsed={:?}",
            elapsed
        );
        // cancel_flag MUST remain set on timeout.
        assert!(cancel_flag.load(SeqCst));
    }

    #[test]
    fn apply_main_video_telemetry_falls_back_to_synthetic_when_lens_id_is_missing() {
        let manager = StabilizationManager::default();
        manager.params.write().size = (1920, 1080);
        manager.lens_profile_db.write().loaded = true;

        let mut md = gyro_source::FileMetadata {
            lens_profile: Some(serde_json::Value::String("missing-profile-id".to_owned())),
            unit_pixel_focal_length: Some(100.0),
            frame_readout_time: Some(12.5),
            frame_readout_direction: ReadoutDirection::BottomToTop,
            camera_identifier: Some(CameraIdentifier {
                brand: "Nikon".to_owned(),
                model: "ZR".to_owned(),
                lens_model: "NIKKOR Z 24-120mm f/4 S".to_owned(),
                camera_setting: "4K".to_owned(),
                ..Default::default()
            }),
            lens_params: BTreeMap::from([(
                0,
                gyro_source::LensParams {
                    focal_length: Some(35.0),
                    pixel_focal_length: Some((3500.0, 3500.0)),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        manager.apply_main_video_telemetry(&mut md, "missing-profile", false);

        let lens = manager.lens.read();
        assert_eq!(lens.calibrated_by, "NiYien");
        assert_eq!(lens.camera_brand, "Nikon");
        assert_eq!(lens.camera_model, "ZR");
        assert_eq!(lens.lens_model, "NIKKOR Z 24-120mm f/4 S");
        assert_eq!(lens.frame_readout_time, Some(12.5));
        assert_eq!(
            lens.frame_readout_direction,
            Some(ReadoutDirection::BottomToTop)
        );
        assert_eq!(lens.fisheye_params.camera_matrix[0], [3500.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 3500.0, 540.0]);
    }

    fn import_embedded_video_lens(md: &gyro_source::FileMetadata, calibration: Option<serde_json::Value>, filepath: &str) -> StabilizationManager {
        let manager = StabilizationManager::default();
        manager.lens_group_manual_edit.store(false, SeqCst);
        *manager.lens_group_config.write() = niyien_lens_presets::default_lens_group_configs();
        let mut project = serde_json::json!({
            "version": 4,
            "videofile": "file:///unavailable/video.mov",
            "video_info": { "width": 1920, "height": 1080, "fps": 29.97, "num_frames": 30, "duration_ms": 1001.0, "rotation": 270.0 },
            "gyro_source": { "filepath": filepath, "file_metadata": util::compress_to_base91_cbor(md).unwrap() }
        });
        if let Some(calibration) = calibration { project["calibration_data"] = calibration; }
        let imported = manager.import_gyroflow_data_with_policy(
            project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)),
            &mut false, false, ExternalIoPolicy::Deny,
        ).unwrap();
        if manager.lens.read().fisheye_params.camera_matrix.len() == 3 {
            assert_eq!(imported["calibration_data"]["fisheye_params"]["camera_matrix"], manager.lens.read().get_json_value().unwrap()["fisheye_params"]["camera_matrix"]);
            assert_eq!(imported["calibration_data"]["distortion_model"], manager.lens.read().get_json_value().unwrap()["distortion_model"]);
        }
        manager
    }

    #[test]
    fn embedded_video_lens_without_motion_builds_physical_geometry() {
        let md = gyro_source::FileMetadata {
            detected_source: Some("Nikon ZR".into()),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(50.0), ..Default::default() }),
            unit_pixel_focal_length: Some(112.5),
            frame_readout_time: Some(9.3),
            frame_rate: Some(60.0), record_frame_rate: Some(120.0),
            additional_data: serde_json::json!({ "lens_index": 0 }),
            ..Default::default()
        };
        for calibration in [None, Some(serde_json::json!({})), Some(serde_json::to_value(LensProfile::default()).unwrap())] {
            let manager = import_embedded_video_lens(&md, calibration, "");
            let measurement = synchronization::optical_analysis::measurement_params(&manager);
            let render = stabilization::ComputeParams::from_manager(&manager);
            for params in [&measurement, &render] {
                let matrix = stabilization::FrameTransform::get_lens_data_at_timestamp(params, 0.0, false).0;
                assert_eq!(matrix[(0, 0)], 5625.0);
                assert_eq!(matrix[(1, 1)], 5625.0);
                assert_eq!(params.frame_readout_time, 9.3);
            }
            let params = manager.params.read();
            assert_eq!(params.fps, 29.97);
            assert_eq!(params.fps_scale, None);
            assert_eq!(params.video_rotation, 270.0);
            assert!(!manager.gyro.read().file_metadata.read().has_motion());
        }
    }

    #[test]
    fn embedded_video_lens_preserves_native_geometry_with_inactive_group() {
        let mut native = LensProfile::default();
        native.calib_dimension = lens_profile::Dimensions { w: 1920, h: 1080 };
        native.orig_dimension = native.calib_dimension.clone();
        native.fisheye_params.camera_matrix = vec![[3500.0, 0.0, 951.0], [0.0, 3550.0, 533.0], [0.0, 0.0, 1.0]];
        native.fisheye_params.distortion_coeffs = vec![0.01; 24];
        native.distortion_model = Some("sony".into());
        let mut md = gyro_source::FileMetadata {
            detected_source: Some("Sony test camera".into()),
            lens_profile: Some(native.get_json_value().unwrap()),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(50.0), ..Default::default() }),
            unit_pixel_focal_length: Some(100.0),
            frame_readout_time: Some(13.313),
            additional_data: serde_json::json!({ "lens_index": 0 }),
            ..Default::default()
        };
        for with_motion in [false, true] {
            if with_motion { md.quaternions = BTreeMap::from([(0, Quat64::identity()), (1000000, Quat64::identity())]); }
            let manager = import_embedded_video_lens(&md, None, "file:///unavailable/video.mov");
            assert_eq!(manager.lens.read().fisheye_params.camera_matrix, native.fisheye_params.camera_matrix);
            assert_eq!(manager.lens.read().distortion_model, native.distortion_model);
            let params = synchronization::optical_analysis::measurement_params(&manager);
            let (matrix, coeffs, ..) = stabilization::FrameTransform::get_lens_data_at_timestamp(&params, 0.0, false);
            assert_eq!(matrix[(0, 0)], 3500.0);
            assert_eq!(matrix[(1, 1)], 3550.0);
            assert_eq!(coeffs, [0.01; 24]);
            assert_eq!(params.frame_readout_time, 13.313);
        }
        let manager = StabilizationManager::default();
        manager.params.write().size = (1920, 1080);
        manager.lens_group_manual_edit.store(false, SeqCst);
        *manager.lens_group_config.write() = niyien_lens_presets::default_lens_group_configs();
        manager.apply_main_video_telemetry(&mut md, "video.mov", false);
        assert_eq!(manager.lens.read().fisheye_params.camera_matrix, native.fisheye_params.camera_matrix);
    }

    #[test]
    fn embedded_video_lens_keeps_authored_calibration_and_external_motion_priority() {
        let md = gyro_source::FileMetadata {
            unit_pixel_focal_length: Some(100.0),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(50.0), ..Default::default() }),
            ..Default::default()
        };
        for calibration in [
            serde_json::json!({ "fisheye_params": { "camera_matrix": [[2000.0,0.0,960.0],[0.0,2100.0,540.0],[0.0,0.0,1.0]] }, "lens_group_override": true }),
            serde_json::json!({ "distortion_model": "poly5", "fisheye_params": { "distortion_coeffs": [0.1,0.0,0.0,0.0] } }),
            serde_json::json!({ "digital_lens": "gopro_superview" }),
            serde_json::json!({ "lens_group_override": true }),
        ] {
            let manager = import_embedded_video_lens(&md, Some(calibration.clone()), "");
            let mut expected = LensProfile::default();
            expected.load_from_json_value(&calibration);
            expected.resolve_interpolations(&manager.lens_profile_db.read());
            assert_eq!(manager.lens.read().get_json_value().unwrap(), expected.get_json_value().unwrap());
        }
        let external = import_embedded_video_lens(&md, None, "file:///unavailable/external.gcsv");
        assert!(external.lens.read().fisheye_params.camera_matrix.is_empty());
        let mut canon = md.clone();
        canon.detected_source = Some("Canon test camera".into());
        let manager = import_embedded_video_lens(&canon, None, "");
        assert!(manager.lens.read().fisheye_params.camera_matrix.is_empty());
        let mut unknown = md;
        unknown.unit_pixel_focal_length = None;
        let manager = import_embedded_video_lens(&unknown, None, "");
        assert!(manager.lens.read().fisheye_params.camera_matrix.is_empty());
    }

    #[test]
    fn embedded_video_lens_does_not_replace_loaded_motion_with_geometry_only_metadata() {
        let manager = StabilizationManager::default();
        manager.params.write().duration_ms = 1000.0;
        manager.gyro.write().init_from_params(&manager.params.read());
        let original = gyro_source::FileMetadata {
            detected_source: Some("Sony original".into()),
            quaternions: BTreeMap::from([(0, Quat64::identity()), (1000000, Quat64::identity())]),
            ..Default::default()
        };
        manager.gyro.write().load_from_telemetry(original.clone());
        manager.lens.write().fisheye_params.camera_matrix = vec![[3000.0,0.0,960.0],[0.0,3100.0,540.0],[0.0,0.0,1.0]];
        let metadata = gyro_source::FileMetadata {
            unit_pixel_focal_length: Some(100.0),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(50.0), ..Default::default() }),
            ..Default::default()
        };
        let project = serde_json::json!({
            "version": 4, "videofile": "file:///unavailable/video.mov",
            "gyro_source": { "filepath": "", "file_metadata": util::compress_to_base91_cbor(&metadata).unwrap() }
        });
        manager.import_gyroflow_data_with_policy(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
        assert_eq!(manager.gyro.read().file_metadata.read().quaternions, original.quaternions);
        assert_eq!(manager.gyro.read().file_metadata.read().detected_source, original.detected_source);
        assert_eq!(manager.lens.read().fisheye_params.camera_matrix[0][0], 3000.0);
        assert_eq!(manager.lens.read().fisheye_params.camera_matrix[1][1], 3100.0);
    }

    #[test]
    fn lens_import_audit_keeps_job_settings_when_filling_a_matrix() {
        let md = gyro_source::FileMetadata {
            unit_pixel_focal_length: Some(100.0),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(35.0), ..Default::default() }),
            ..Default::default()
        };
        let sync = serde_json::json!({"do_autosync": true, "initial_offset": 1.75, "search_size": 4.0});
        let calibration = serde_json::json!({"sync_settings": sync, "global_shutter": true,
            "output_dimension": {"w":1280,"h":720}, "frame_readout_time": 0.0});
        let manager = import_embedded_video_lens(&md, Some(calibration), "");
        let effective = manager.lens.read().get_json_value().unwrap();
        assert_eq!(effective["fisheye_params"]["camera_matrix"][0][0], 3500.0);
        assert_eq!(effective["sync_settings"], sync);
        assert_eq!(effective["global_shutter"], true);
        assert_eq!(effective["output_dimension"], serde_json::json!({"w":1280,"h":720}));
    }

    #[test]
    fn lens_import_audit_geometry_only_project_can_resume_ignored_gyro() {
        let manager = optical_project_manager();
        manager.gyro.write().set_offset(1_000_000, 12.0);
        let expected = manager.gyro.read().file_metadata.read().quaternions.clone();
        assert!(!expected.is_empty());
        manager.set_ignore_file_motion(true);
        let md = gyro_source::FileMetadata { unit_pixel_focal_length: Some(100.0), ..Default::default() };
        let project = serde_json::json!({"version":4, "videofile":"file:///optical-project-fixture.mp4",
            "gyro_source":{"filepath":"", "ignore_file_motion":false, "file_metadata":util::compress_to_base91_cbor(&md).unwrap()}});
        manager.import_gyroflow_data_with_policy(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
        let gyro = manager.gyro.read();
        assert_eq!(gyro.file_metadata.read().quaternions.len(), expected.len());
        assert_eq!(gyro.file_metadata.read().quaternions, expected);
        assert_eq!(gyro.get_offsets().get(&1_000_000), Some(&12.0));
    }

    #[test]
    fn lens_import_audit_unusable_metadata_preserves_loaded_calibration() {
        let manager = optical_project_manager();
        let calibration = serde_json::json!({"fisheye_params":{"camera_matrix":[[2200,0,960],[0,2210,540],[0,0,1]]}});
        manager.lens.write().load_from_json_value(&calibration).unwrap();
        let md = gyro_source::FileMetadata {
            quaternions: manager.gyro.read().file_metadata.read().quaternions.clone(),
            unit_pixel_focal_length: Some(100.0), ..Default::default()
        };
        let project = serde_json::json!({"version":4, "videofile":"file:///optical-project-fixture.mp4",
            "gyro_source":{"filepath":"", "file_metadata":util::compress_to_base91_cbor(&md).unwrap()}});
        manager.import_gyroflow_data_with_policy(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
        assert_eq!(manager.lens.read().fisheye_params.camera_matrix,
                   vec![[2200.,0.,960.],[0.,2210.,540.],[0.,0.,1.]]);
    }

    #[test]
    fn lens_import_audit_plugin_uses_project_geometry_independent_of_desktop_groups() {
        let md = gyro_source::FileMetadata {
            unit_pixel_focal_length: Some(100.0),
            camera_identifier: Some(CameraIdentifier { focal_length: Some(35.0), ..Default::default() }),
            additional_data: serde_json::json!({"lens_index":0}),
            ..Default::default()
        };
        let project = serde_json::json!({
            "version":4, "videofile":"file:///clip.mov",
            "video_info":{"width":1920,"height":1080,"duration_ms":1000,"fps":30,"num_frames":30},
            "gyro_source":{"filepath":"","file_metadata":util::compress_to_base91_cbor(&md).unwrap()},
            "calibration_data":{"frame_readout_time":-8.0}
        });
        for (plugin, expected_fx) in [(false, 5000.0), (true, 3500.0)] {
            let manager = StabilizationManager::default();
            manager.lens_group_config.write()[0].focal_length_mm = Some(50.0);
            manager.lens_group_manual_edit.store(true, SeqCst);
            manager.import_gyroflow_data_with_policy(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, plugin, ExternalIoPolicy::Deny).unwrap();
            assert_eq!(manager.lens.read().fisheye_params.camera_matrix[0][0], expected_fx);
            let params = manager.params.read();
            assert_eq!(params.frame_readout_time, 8.0);
            assert_eq!(params.frame_readout_direction, ReadoutDirection::BottomToTop);
            assert_eq!(manager.lens.read().frame_readout_direction, Some(ReadoutDirection::BottomToTop));
        }
    }

    #[test]
    fn embedded_video_lens_legacy_motion_keeps_camera_metadata_and_saved_readout() {
        let metadata = gyro_source::FileMetadata {
            detected_source: Some("Sony original".into()),
            unit_pixel_focal_length: Some(100.0), frame_readout_time: Some(13.313),
            lens_params: BTreeMap::from([(0, gyro_source::LensParams {
                focal_length: Some(50.0), pixel_focal_length: Some((3500.0,3550.0)), ..Default::default()
            })]),
            ..Default::default()
        };
        for (lens_readout, stabilization, expected_readout) in [
            (Some(8.0), serde_json::json!({}), 8.0),
            (Some(0.0), serde_json::json!({}), 0.0),
            (None, serde_json::json!({}), 13.313),
            (Some(8.0), serde_json::json!({ "frame_readout_time": 4.0 }), 4.0),
        ] {
            let manager = StabilizationManager::default();
            let project = serde_json::json!({
                "version": 4, "videofile": "file:///unavailable/video.mov",
                "video_info": { "width": 1920, "height": 1080, "fps": 30.0, "duration_ms": 1000.0 },
                "stabilization": stabilization,
                "calibration_data": { "frame_readout_time": lens_readout, "frame_readout_direction": "BottomToTop" },
                "gyro_source": { "filepath": "file:///unavailable/video.mov",
                    "file_metadata": util::compress_to_base91_cbor(&metadata).unwrap(),
                    "raw_imu": [{ "timestamp_ms": 0.0, "gyro": [0.0,0.0,0.0] }, { "timestamp_ms": 1000.0, "gyro": [0.0,0.0,0.0] }]
                }
            });
            manager.import_gyroflow_data_with_policy(project.to_string().as_bytes(), false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
            assert_eq!(manager.gyro.read().file_metadata.read().lens_params.len(), 1);
            assert_eq!(manager.gyro.read().file_metadata.read().detected_source, metadata.detected_source);
            assert_eq!(manager.params.read().frame_readout_time, expected_readout);
            assert_eq!(manager.lens.read().frame_readout_time, Some(lens_readout.unwrap_or(13.313)));
            assert_eq!(manager.lens.read().frame_readout_direction, Some(ReadoutDirection::BottomToTop));
            assert_eq!(manager.params.read().frame_readout_direction, ReadoutDirection::BottomToTop);
            let params = synchronization::optical_analysis::measurement_params(&manager);
            let matrix = stabilization::FrameTransform::get_lens_data_at_timestamp(&params, 0.0, false).0;
            assert_eq!(matrix[(0,0)], 3500.0);
            assert_eq!(matrix[(1,1)], 3550.0);
        }
    }

    #[test]
    #[ignore = "requires real project fixtures through GYROFLOW_LENS_GEOMETRY_PROJECTS"]
    fn embedded_video_lens_real_projects() {
        for path in std::env::var("GYROFLOW_LENS_GEOMETRY_PROJECTS").unwrap().split(';') {
            let data = std::fs::read(path).unwrap();
            let manager = StabilizationManager::default();
            manager.lens_group_manual_edit.store(false, SeqCst);
            *manager.lens_group_config.write() = niyien_lens_presets::default_lens_group_configs();
            manager.import_gyroflow_data_with_policy(&data, false, None, |_| (), Arc::new(AtomicBool::new(false)), &mut false, false, ExternalIoPolicy::Deny).unwrap();
            let measurement = synchronization::optical_analysis::measurement_params(&manager);
            let render = stabilization::ComputeParams::from_manager(&manager);
            let mut samples = Vec::new();
            for ts in [0.0, measurement.scaled_duration_ms / 2.0, measurement.scaled_duration_ms - 20.0] {
                let measured = stabilization::FrameTransform::get_lens_data_at_timestamp(&measurement, ts, false);
                let rendered = stabilization::FrameTransform::get_lens_data_at_timestamp(&render, ts, false);
                assert_eq!(measured, rendered);
                assert!(measured.0[(0, 0)] > 0.0 && measured.0[(1, 1)] > 0.0);
                samples.push(serde_json::json!({ "timestamp_ms": ts, "fx": measured.0[(0,0)], "fy": measured.0[(1,1)] }));
            }
            assert!(!manager.lens.read().fisheye_params.camera_matrix.is_empty());
            println!("LENS_GEOMETRY_SMOKE {}", serde_json::json!({ "project": path, "lens": manager.lens.read().get_json_value().unwrap(), "readout_ms": render.frame_readout_time, "samples": samples, "lens_params": manager.gyro.read().file_metadata.read().lens_params.len() }));
        }
    }

    #[test]
    fn apply_main_video_telemetry_without_lens_group_does_not_mutate_shared_config() {
        let source = include_str!("lib.rs");
        let start = source
            .find("pub fn apply_main_video_telemetry_without_lens_group")
            .expect("helper function exists");
        let end = source[start..]
            .find("pub fn autoload_lens_from_camera_id")
            .expect("next function exists");
        let body = &source[start..start + end];

        assert!(!body.contains("lens_group_config.write()"));
        assert!(!body.contains("lens_group_manual_edit.swap"));
        assert!(!body.contains("lens_group_manual_edit.store"));
    }

    #[test]
    fn set_user_focal_length_populates_empty_lens_identity_and_readout() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.frame_count = 1;
            params.fps = 30.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                unit_pixel_focal_length: Some(100.0),
                frame_readout_time: Some(10.0),
                frame_readout_direction: ReadoutDirection::BottomToTop,
                camera_identifier: Some(CameraIdentifier {
                    brand: "Nikon".to_owned(),
                    model: "ZR".to_owned(),
                    lens_model: "NIKKOR Z 24-120mm f/4 S".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .into();
        }

        manager.set_user_focal_length(24.0);

        let lens = manager.lens.read();
        assert_eq!(lens.calibrated_by, "NiYien");
        assert_eq!(lens.camera_brand, "Nikon");
        assert_eq!(lens.camera_model, "ZR");
        assert_eq!(lens.lens_model, "NIKKOR Z 24-120mm f/4 S");
        assert_eq!(lens.frame_readout_time, Some(10.0));
        assert_eq!(
            lens.frame_readout_direction,
            Some(ReadoutDirection::BottomToTop)
        );
        assert_eq!(lens.focal_length, Some(24.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [2400.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 2400.0, 540.0]);
    }

    #[test]
    fn set_user_focal_length_invalidates_smoothing_and_zooming() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.frame_count = 1;
            params.fps = 30.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }
        manager.smoothing_checksum.store(123, SeqCst);
        manager.zooming_checksum.store(456, SeqCst);

        manager.set_user_focal_length(24.0);

        assert_eq!(manager.smoothing_checksum.load(SeqCst), 0);
        assert_eq!(manager.zooming_checksum.load(SeqCst), 0);
    }

    #[test]
    fn set_user_focal_length_does_not_make_lens_group_treat_video_as_auto_focal() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.frame_count = 1;
            params.fps = 30.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }

        manager.set_user_focal_length(24.0);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(50.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
    }

    #[test]
    fn lens_group_config_json_normalizes_all_persistent_fields() {
        let configs = niyien_lens_presets::lens_group_configs_from_json(
            r#"[{
                "lens_index": 2,
                "focal_length_mm": 35.0,
                "anamorphic_enabled": true,
                "preset_id": "sirui_saturn_35mm_t2_9_1_60x",
                "squeeze_direction": "vertical",
                "squeeze_ratio": 1.6,
                "lens_correction_amount": 42.0
            }]"#,
        );
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let group = value.as_array().unwrap()[2].as_object().unwrap();

        assert_eq!(group["lens_index"], 2);
        assert_eq!(group["focal_length_mm"], 35.0);
        assert_eq!(group["anamorphic_enabled"], true);
        assert_eq!(group["preset_id"], "sirui_saturn_35mm_t2_9_1_60x");
        assert_eq!(group["squeeze_direction"], "vertical");
        assert_eq!(group["squeeze_ratio"], 1.6);
        assert_eq!(group["lens_correction_amount"], 42.0);
    }

    #[test]
    #[serial]
    fn set_lens_group_config_json_flushes_normalized_value_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file.clone(), || {
            let manager = StabilizationManager::default();
            manager.set_lens_group_config_json(
                r#"[{
                    "lens_index": 2,
                    "focal_length_mm": 35.0,
                    "anamorphic_enabled": true,
                    "preset_id": "sirui_saturn_35mm_t2_9_1_60x",
                    "squeeze_direction": "vertical",
                    "squeeze_ratio": 1.6,
                    "lens_correction_amount": 42.0
                }]"#,
            );

            let settings_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&settings_file).unwrap()).unwrap();
            let stored = settings_json["lens_group_configs_v1"].as_str().unwrap();
            let groups: Vec<niyien_lens_presets::LensGroupConfig> =
                serde_json::from_str(stored).unwrap();

            assert_eq!(groups[2].focal_length_mm, Some(35.0));
            assert!(groups[2].anamorphic_enabled);
            assert_eq!(
                groups[2].preset_id.as_deref(),
                Some("sirui_saturn_35mm_t2_9_1_60x")
            );
            assert_eq!(
                groups[2].squeeze_direction,
                Some(niyien_lens_presets::SqueezeDirection::Vertical)
            );
            assert_eq!(groups[2].squeeze_ratio, Some(1.6));
            assert_eq!(groups[2].lens_correction_amount, Some(42.0));
        });
    }

    #[test]
    #[serial]
    fn set_lens_group_manual_edit_flushes_value_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file.clone(), || {
            let manager = StabilizationManager::default();
            manager.set_lens_group_manual_edit(true);

            let settings_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&settings_file).unwrap()).unwrap();
            assert_eq!(settings_json["lens_group_manual_edit"], true);
        });
    }

    #[test]
    #[serial]
    fn new_manager_restores_stored_lens_group_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let mut configs = niyien_lens_presets::default_lens_group_configs();
            configs[3].focal_length_mm = Some(45.0);
            configs[3].anamorphic_enabled = true;
            configs[3].squeeze_direction = Some(niyien_lens_presets::SqueezeDirection::Vertical);
            configs[3].squeeze_ratio = Some(1.33);
            settings::set(
                "lens_group_configs_v1",
                serde_json::Value::String(niyien_lens_presets::lens_group_config_to_json(&configs)),
            );
            settings::set("lens_group_manual_edit", serde_json::Value::Bool(true));
            settings::flush();

            let manager = StabilizationManager::default();
            let restored = manager.lens_group_config.read().clone();

            assert_eq!(restored[3].focal_length_mm, Some(45.0));
            assert!(restored[3].anamorphic_enabled);
            assert_eq!(
                restored[3].squeeze_direction,
                Some(niyien_lens_presets::SqueezeDirection::Vertical)
            );
            assert_eq!(restored[3].squeeze_ratio, Some(1.33));
            assert!(manager.get_lens_group_manual_edit());
        });
    }

    fn manager_with_effective_lens_group_profile(config: LensGroupConfig) -> StabilizationManager {
        let manager = StabilizationManager::default();
        let size = (1920, 1080);
        {
            let mut params = manager.params.write();
            params.size = size;
            params.frame_count = 1;
            params.fps = 30.0;
            params.duration_ms = 1000.0 / 30.0;
        }

        let metadata = gyro_source::FileMetadata {
            additional_data: serde_json::json!({ "lens_index": config.lens_index }),
            unit_pixel_focal_length: Some(100.0),
            ..Default::default()
        };
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = metadata.clone().into();
        }

        let profile =
            niyien_lens_presets::build_lens_profile(&metadata, size, Some(&config), None, None)
                .unwrap();
        *manager.lens.write() = profile;
        manager
    }

    fn export_project_json(manager: &StabilizationManager) -> serde_json::Value {
        let data = manager
            .export_gyroflow_data(GyroflowProjectType::Simple, "{}", None)
            .unwrap();
        serde_json::from_str(&data).unwrap()
    }

    #[test]
    fn export_gyroflow_data_writes_manual_focal_lens_group_profile() {
        let manager = manager_with_effective_lens_group_profile(LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            ..Default::default()
        });

        let project = export_project_json(&manager);
        let calibration = &project["calibration_data"];

        assert_eq!(calibration["focal_length"], 35.0);
        assert_eq!(
            calibration["fisheye_params"]["camera_matrix"],
            serde_json::json!([[3500.0, 0.0, 960.0], [0.0, 3500.0, 540.0], [0.0, 0.0, 1.0]])
        );
    }

    #[test]
    fn export_gyroflow_data_writes_focal_source_guard() {
        // focal-length-override-effective: project consumers (NLE plugins, project
        // reload) need the guard to keep the exported camera matrix instead of
        // rebuilding it from the embedded per-frame telemetry focal.
        let manager = manager_with_effective_lens_group_profile(LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            ..Default::default()
        });

        let project = export_project_json(&manager);
        assert_eq!(project["calibration_data"]["lens_group_override"], true);
    }

    #[test]
    fn export_gyroflow_data_writes_anamorphic_preset_calibration_data() {
        niyien_lens_presets::test_presets::with_presets(vec![niyien_lens_presets::AnamorphicPreset {
            id: "sirui_saturn_35mm_t2_9_1_60x".into(),
            name: "Sirui Saturn 35mm T2.9 1.60x".into(),
            focal_length_mm: Some(35.0),
            squeeze_ratio: 1.6,
            distortion_coeffs: vec![0.02, 0.26, -0.25, 0.0],
            distortion_model: "opencv_fisheye".into(),
        }], || {
            let manager = manager_with_effective_lens_group_profile(LensGroupConfig {
                lens_index: 0,
                focal_length_mm: Some(35.0),
                anamorphic_enabled: true,
                preset_id: Some("sirui_saturn_35mm_t2_9_1_60x".to_owned()),
                squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
                ..Default::default()
            });

            let project = export_project_json(&manager);
            let calibration = &project["calibration_data"];

            assert_eq!(calibration["lens_model"], "Sirui Saturn 35mm T2.9 1.60x");
            assert_eq!(calibration["input_horizontal_stretch"], 1.6);
            assert_eq!(calibration["input_vertical_stretch"], 1.0);
            assert_eq!(
                calibration["calib_dimension"],
                serde_json::json!({ "w": 3072, "h": 1080 })
            );
            assert_eq!(
                calibration["orig_dimension"],
                serde_json::json!({ "w": 3072, "h": 1080 })
            );
            assert_eq!(
                calibration["output_dimension"],
                serde_json::json!({ "w": 3072, "h": 1080 })
            );
            assert_eq!(calibration["distortion_model"], "opencv_fisheye");
            assert_eq!(
                calibration["fisheye_params"]["camera_matrix"],
                serde_json::json!([[3500.0, 0.0, 1536.0], [0.0, 3500.0, 540.0], [0.0, 0.0, 1.0]])
            );
            assert_eq!(
                calibration["fisheye_params"]["distortion_coeffs"]
                    .as_array()
                    .unwrap()
                    .len(),
                4
            );
        });
    }

    #[test]
    fn export_gyroflow_data_writes_manual_anamorphic_calibration_data() {
        let manager = manager_with_effective_lens_group_profile(LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            anamorphic_enabled: true,
            squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
            squeeze_ratio: Some(1.5),
            ..Default::default()
        });

        let project = export_project_json(&manager);
        let calibration = &project["calibration_data"];

        assert_eq!(calibration["lens_model"], "Manual anamorphic 1.50x H");
        assert_eq!(calibration["input_horizontal_stretch"], 1.5);
        assert_eq!(calibration["input_vertical_stretch"], 1.0);
        assert_eq!(
            calibration["output_dimension"],
            serde_json::json!({ "w": 2880, "h": 1080 })
        );
        assert_eq!(
            calibration["fisheye_params"]["camera_matrix"],
            serde_json::json!([[3500.0, 0.0, 1440.0], [0.0, 3500.0, 540.0], [0.0, 0.0, 1.0]])
        );
    }

    #[test]
    fn import_gyroflow_data_restores_exported_anamorphic_lens_profile() {
        let source = manager_with_effective_lens_group_profile(LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            anamorphic_enabled: true,
            preset_id: Some("sirui_saturn_35mm_t2_9_1_60x".to_owned()),
            squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
            ..Default::default()
        });
        let data = source
            .export_gyroflow_data(GyroflowProjectType::Simple, "{}", None)
            .unwrap();

        let target = StabilizationManager::default();
        let mut is_preset = false;
        target
            .import_gyroflow_data(
                data.as_bytes(),
                false,
                None,
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                false,
            )
            .unwrap();

        let source_lens = source.lens.read().clone();
        let target_lens = target.lens.read().clone();
        assert_eq!(target_lens.lens_model, source_lens.lens_model);
        assert_eq!(
            target_lens.input_horizontal_stretch,
            source_lens.input_horizontal_stretch
        );
        assert_eq!(
            target_lens
                .output_dimension
                .as_ref()
                .map(|dim| (dim.w, dim.h)),
            source_lens
                .output_dimension
                .as_ref()
                .map(|dim| (dim.w, dim.h))
        );
        assert_eq!(
            target_lens.fisheye_params.camera_matrix,
            source_lens.fisheye_params.camera_matrix
        );
    }

    #[test]
    #[serial]
    fn import_gyroflow_data_does_not_mutate_global_lens_group_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let project_source = manager_with_effective_lens_group_profile(LensGroupConfig {
                lens_index: 1,
                focal_length_mm: Some(50.0),
                anamorphic_enabled: true,
                squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
                squeeze_ratio: Some(1.5),
                ..Default::default()
            });
            let data = project_source
                .export_gyroflow_data(GyroflowProjectType::Simple, "{}", None)
                .unwrap();

            let target = StabilizationManager::default();
            target.set_lens_group_config_json(
                r#"[{
                    "lens_index": 0,
                    "focal_length_mm": 35.0
                }]"#,
            );
            target.set_lens_group_manual_edit(true);
            let configs_before = target.lens_group_config.read().clone();
            let settings_configs_before = settings::get_str("lens_group_configs_v1", "");
            let manual_edit_before = target.get_lens_group_manual_edit();

            let mut is_preset = false;
            target
                .import_gyroflow_data(
                    data.as_bytes(),
                    false,
                    None,
                    |_| (),
                    Arc::new(AtomicBool::new(false)),
                    &mut is_preset,
                    false,
                )
                .unwrap();

            assert_eq!(*target.lens_group_config.read(), configs_before);
            assert_eq!(
                settings::get_str("lens_group_configs_v1", ""),
                settings_configs_before
            );
            assert_eq!(target.get_lens_group_manual_edit(), manual_edit_before);
            assert!(settings::get_bool("lens_group_manual_edit", false));
        });
    }

    #[test]
    #[serial]
    fn project_import_gate_pins_the_smoothing_algorithm_but_keeps_ungated_fields() {
        // Mirrors the sidecars written next to a card of already-synced clips:
        // "Fixed camera" holds a world-fixed orientation, so every frame drifts
        // out of the source and the preview goes black.
        let project = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "videofile": "",
            "stabilization": {
                "fov": 1.25,
                "method": "Fixed camera",
                "smoothing_params": [
                    { "name": "roll",  "value": 0.0 },
                    { "name": "pitch", "value": 0.0 },
                    { "name": "yaw",   "value": 0.0 }
                ]
            }
        })
        .to_string();

        let import = |target: &StabilizationManager| {
            let mut is_preset = false;
            target
                .import_gyroflow_data(
                    project.as_bytes(),
                    false,
                    None,
                    |_| (),
                    Arc::new(AtomicBool::new(false)),
                    &mut is_preset,
                    false,
                )
                .unwrap();
        };

        // Gate off is what the NLE plugins and the CLI see: a project is applied
        // verbatim, because applying it is the whole reason they were handed one.
        settings::set_project_import_gate(false);
        let ungated = StabilizationManager::default();
        import(&ungated);
        assert_eq!(
            ungated.smoothing.read().current().get_name(),
            "Fixed camera"
        );

        // Gate on is the desktop app: the project cannot move a global the user
        // has no way to see or change back.
        settings::set_project_import_gate(true);
        let gated = StabilizationManager::default();
        import(&gated);
        assert_eq!(gated.smoothing.read().current().get_name(), "Optimal path");
        // Fields that are not backed by a persisted setting still load.
        assert_eq!(gated.params.read().fov, 1.25);

        settings::set_project_import_gate(false);
    }

    #[test]
    #[serial]
    fn project_import_gate_drops_parameters_the_active_algorithm_rejects() {
        // Without the filtering these three become `Invalid parameter name`
        // errors on every load; a card full of such sidecars floods the incident
        // log exactly as it did before the gate existed.
        let project = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "videofile": "",
            "stabilization": {
                "method": "Fixed camera",
                "smoothing_params": [
                    { "name": "roll",       "value": 12.0 },
                    { "name": "smoothness", "value": 0.75 }
                ]
            }
        })
        .to_string();

        settings::set_project_import_gate(true);
        let target = StabilizationManager::default();
        let mut is_preset = false;
        target
            .import_gyroflow_data(
                project.as_bytes(),
                false,
                None,
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                false,
            )
            .unwrap();

        let smoothing = target.smoothing.read();
        // `smoothness` belongs to the default algorithm and must survive: it is
        // the value behind Simple mode's only stabilization control.
        assert_eq!(smoothing.current().get_parameter("smoothness"), 0.75);
        // `roll` belongs to Fixed camera and must not have been offered at all.
        assert_eq!(smoothing.current().get_parameter("roll"), 0.0);
        drop(smoothing);

        settings::set_project_import_gate(false);
    }

    #[test]
    fn session_smoothing_defaults_follow_the_approved_budget_nodes() {
        let target = StabilizationManager::default();
        assert_eq!(target.smoothing.read().current().get_name(), "Optimal path");
        assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.5);
        assert_eq!(target.params.read().max_zoom, Some(120.0));
        assert!(target.params.read().max_zoom_linked);
        target.set_max_zoom_iterations(8);
        for (smoothness, expected) in [(0.0, 120.0), (0.5, 120.0), (0.625, 135.0), (0.75, 150.0), (1.0, 150.0), (0.25, 120.0)] {
            target.set_smoothing_param("smoothness", smoothness);
            assert_eq!(target.params.read().max_zoom, Some(expected));
        }
        assert_eq!(target.params.read().max_zoom_iterations, 8);
        target.set_smoothing_method(1);
        target.set_smoothing_param("smoothness", 0.9);
        assert_eq!(target.params.read().max_zoom, Some(120.0));
        target.set_smoothing_method(smoothing::OPTIMAL_ID);
        assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.25);
        assert_eq!(target.params.read().max_zoom, Some(120.0));
    }

    #[test]
    fn session_smoothing_manual_zoom_fixed_zoom_and_keyframes_take_priority() {
        let target = StabilizationManager::default();
        target.set_max_zoom(143.0, 7);
        target.set_smoothing_param("smoothness", 1.0);
        assert_eq!(target.params.read().max_zoom, Some(143.0));
        assert!(!target.params.read().max_zoom_linked);
        let cloned = target.get_cloned();
        cloned.set_smoothing_param("smoothness", 0.625);
        assert_eq!(cloned.params.read().max_zoom, Some(143.0));
        cloned.clear();
        cloned.set_smoothing_param("smoothness", 0.75);
        assert_eq!(cloned.params.read().max_zoom, Some(143.0));
        assert!(!serde_json::to_value(&*cloned.params.read()).unwrap().as_object().unwrap().contains_key("max_zoom_linked"));

        let fixed = StabilizationManager::default();
        fixed.set_fixed_zoom(true);
        fixed.set_smoothing_param("smoothness", 1.0);
        assert_eq!(fixed.params.read().max_zoom, Some(120.0));
        assert!(!fixed.params.read().max_zoom_linked);

        let keyframed = StabilizationManager::default();
        keyframed.set_keyframe(&KeyframeType::MaxZoom, 0, 163.0);
        keyframed.set_smoothing_param("smoothness", 1.0);
        assert_eq!(keyframed.params.read().max_zoom, Some(120.0));
        assert_eq!(keyframed.keyframe_value_at_video_timestamp(&KeyframeType::MaxZoom, 0.0), Some(163.0));
        assert!(!keyframed.params.read().max_zoom_linked);

        let linked_clone = StabilizationManager::default().get_cloned();
        linked_clone.clear();
        linked_clone.set_smoothing_param("smoothness", 0.625);
        assert_eq!(linked_clone.params.read().max_zoom, Some(135.0));
    }

    #[test]
    fn session_smoothing_explicit_choices_reset_only_the_budget() {
        let target = StabilizationManager::default();
        target.set_max_zoom(143.0, 12);
        target.set_smoothing_param("smoothness", 0.625);
        target.set_smoothing_method(1);
        assert_eq!(target.params.read().max_zoom, Some(143.0));
        target.reset_smoothing_max_zoom();
        assert_eq!(target.params.read().max_zoom, Some(180.0));
        assert!(!target.params.read().max_zoom_linked);
        target.set_smoothing_param("smoothness", 0.153456);
        target.set_smoothing_param("alpha_0_1s", 0.15);
        target.set_smoothing_method(smoothing::OPTIMAL_ID);
        target.reset_smoothing_max_zoom();
        assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.625);
        assert_eq!(target.params.read().max_zoom, Some(135.0));
        assert!(target.params.read().max_zoom_linked);
        target.set_smoothing_param("smoothness", 0.75);
        assert_eq!(target.params.read().max_zoom, Some(150.0));
        target.set_smoothing_method(1);
        target.reset_smoothing_max_zoom();
        assert_eq!(target.params.read().max_zoom, Some(180.0));
        assert_eq!(target.params.read().max_zoom_iterations, 12);
        assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.153456);
        assert_eq!(target.smoothing.read().current().get_parameter("alpha_0_1s"), 0.15);
    }

    #[test]
    fn session_smoothing_budget_reset_keeps_fixed_zoom_and_max_zoom_keyframes() {
        let target = StabilizationManager::default();
        target.set_fixed_zoom(true);
        target.set_max_zoom(143.0, 7);
        target.reset_smoothing_max_zoom();
        assert_eq!(target.params.read().max_zoom, Some(120.0));
        assert!(target.params.read().fixed_zoom);
        assert!(!target.params.read().max_zoom_linked);
        target.set_fixed_zoom(false);
        target.set_keyframe(&KeyframeType::MaxZoom, 0, 163.0);
        target.set_smoothing_param("smoothness", 0.625);
        target.reset_smoothing_max_zoom();
        assert_eq!(target.params.read().max_zoom, Some(135.0));
        assert!(!target.params.read().max_zoom_linked);
        assert_eq!(target.keyframe_value_at_video_timestamp(&KeyframeType::MaxZoom, 0.0), Some(163.0));
    }

    #[test]
    #[serial]
    fn session_smoothing_saved_projects_keep_explicit_methods_and_crop_values() {
        let tmp = tempfile::tempdir().unwrap();
        settings::with_test_settings_file(tmp.path().join("settings.json"), || {
            for (method, smoothness) in [("Default", 0.15), ("Optimal path", 0.15), ("Optimal path", 0.7)] {
                let target = StabilizationManager::default();
                let project = serde_json::json!({
                    "title": "Gyroflow data file", "version": 4, "videofile": "file:///session-defaults.mp4",
                    "stabilization": {
                        "method": method, "smoothing_params": [{ "name": "smoothness", "value": smoothness }],
                        "max_zoom": 137.0, "max_zoom_iterations": 9,
                        "adaptive_zoom_window": -1.0, "adaptive_zoom_method": 0, "fixed_zoom": false
                    }
                });
                settings::set_project_import_gate(true);
                import_project(&target, &project);
                settings::set_project_import_gate(false);
                assert_eq!(target.smoothing.read().current().get_name(), method);
                assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), smoothness);
                target.set_smoothing_param("smoothness", 1.0);
                let params = target.params.read();
                assert_eq!(params.max_zoom, Some(137.0));
                assert_eq!(params.max_zoom_iterations, 9);
                assert_eq!(params.adaptive_zoom_window, -1.0);
                assert_eq!(params.adaptive_zoom_method, 0);
                assert!(!params.fixed_zoom);
                assert!(!params.max_zoom_linked);
            }
            let target = StabilizationManager::default();
            settings::set_project_import_gate(true);
            import_project(&target, &serde_json::json!({
                "title": "Gyroflow data file", "version": 4, "videofile": "file:///session-defaults.mp4",
                "stabilization": { "max_zoom": null }
            }));
            settings::set_project_import_gate(false);
            target.set_smoothing_param("smoothness", 1.0);
            assert_eq!(target.params.read().max_zoom, None);
            assert!(!target.params.read().max_zoom_linked);
        });
    }

    #[test]
    #[serial]
    fn session_smoothing_auto_defaults_are_filtered_but_explicit_presets_apply() {
        let tmp = tempfile::tempdir().unwrap();
        settings::with_test_settings_file(tmp.path().join("settings.json"), || {
            let preset = serde_json::json!({
                "title": "Gyroflow data file", "version": 4,
                "stabilization": {
                    "method": "Optimal path", "smoothing_params": [{ "name": "smoothness", "value": 0.15 }],
                    "max_zoom": 178.0, "max_zoom_iterations": 11, "adaptive_zoom_window": -1.0,
                    "adaptive_zoom_method": 0, "fixed_zoom": true, "fov": 1.3, "frame_readout_time": 8.0
                },
                "keyframes": { "MaxZoom": { "0": { "value": 178.0, "easing": "NoEasing" } } },
                "synchronization": { "search_size": 8 }, "calibration_data": { "lens_model": "session fixture" }
            });
            let filtered: serde_json::Value = serde_json::from_str(&settings::prepare_default_preset(&preset.to_string())).unwrap();
            assert_eq!(filtered["synchronization"], preset["synchronization"]);
            assert_eq!(filtered["calibration_data"], preset["calibration_data"]);
            assert!(filtered.get("keyframes").is_none());
            assert_eq!(settings::prepare_default_preset("invalid json"), "invalid json");

            let target = StabilizationManager::default();
            target.set_smoothing_param("smoothness", 0.625);
            target.set_keyframe(&KeyframeType::SmoothingParamSmoothness, 0, 0.625);
            settings::set_project_import_gate(true);
            import_project(&target, &filtered);
            settings::set_project_import_gate(false);
            assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.625);
            assert_eq!(target.params.read().max_zoom, Some(135.0));
            assert_eq!(target.params.read().adaptive_zoom_window, 4.0);
            assert_eq!(target.params.read().max_zoom_iterations, 5);
            assert!(!target.params.read().fixed_zoom);
            assert_eq!(target.params.read().fov, 1.0);
            assert_eq!(target.params.read().frame_readout_time, 8.0);
            assert!(target.is_keyframed(&KeyframeType::SmoothingParamSmoothness));

            settings::set_project_import_gate(true);
            import_project(&target, &preset);
            settings::set_project_import_gate(false);
            assert_eq!(target.smoothing.read().current().get_parameter("smoothness"), 0.15);
            assert_eq!(target.params.read().max_zoom, Some(178.0));
            assert_eq!(target.params.read().max_zoom_iterations, 11);
            assert_eq!(target.params.read().adaptive_zoom_window, -1.0);
            assert!(target.params.read().fixed_zoom);
            target.set_smoothing_param("smoothness", 1.0);
            assert_eq!(target.params.read().max_zoom, Some(178.0));
            assert!(!target.params.read().max_zoom_linked);
        });
    }

    fn import_desktop_smoothing_fixture(method: &str, preset: bool, initial: Option<(usize, f64)>) -> (String, f64, bool) {
        let tmp = tempfile::tempdir().unwrap();
        settings::with_test_settings_file(tmp.path().join("settings.json"), || {
            let target = StabilizationManager::default();
            if let Some((index, smoothness)) = initial {
                target.set_smoothing_method(index);
                target.set_smoothing_param("smoothness", smoothness);
            }
            let mut project = serde_json::json!({
                "title": "Gyroflow data file",
                "version": 4,
                "stabilization": {
                    "method": method,
                    "smoothing_params": [{ "name": "smoothness", "value": 0.15 }]
                }
            });
            if !preset { project["videofile"] = serde_json::json!("file:///C:/gyroflow-import-fixture.mp4"); }
            settings::set_project_import_gate(true);
            let mut is_preset = false;
            let result = target.import_gyroflow_data(
                project.to_string().as_bytes(), false, None, |_| (),
                Arc::new(AtomicBool::new(false)), &mut is_preset, false,
            );
            settings::set_project_import_gate(false);
            result.unwrap();
            let smoothing = target.smoothing.read();
            (smoothing.current().get_name(), smoothing.current().get_parameter("smoothness"), is_preset)
        })
    }

    #[test]
    #[serial]
    fn project_import_gate_preserves_saved_default_smoothing() {
        assert_eq!(import_desktop_smoothing_fixture("Default", false, None), ("Default".into(), 0.15, false));
    }

    #[test]
    #[serial]
    fn project_import_gate_keeps_optimal_parameters_for_default_preset() {
        assert_eq!(import_desktop_smoothing_fixture("Default", true, None), ("Optimal path".into(), 0.5, true));
        assert_eq!(import_desktop_smoothing_fixture("Default", true, Some((smoothing::OPTIMAL_ID, 0.7))), ("Optimal path".into(), 0.7, true));
    }

    #[test]
    #[serial]
    fn project_import_gate_applies_default_preset_to_default_method() {
        assert_eq!(import_desktop_smoothing_fixture("Default", true, Some((1, 0.5))), ("Default".into(), 0.15, true));
    }

    #[test]
    #[serial]
    fn project_import_gate_restores_saved_optimal_smoothing() {
        assert_eq!(import_desktop_smoothing_fixture("Optimal path", false, Some((1, 0.5))), ("Optimal path".into(), 0.15, false));
    }

    /// A `.gyroflow` whose calibration data describes `lens_model` with the given
    /// stretch. `extra` is merged into the top level (e.g. a `stabilization` block).
    fn project_json_with_calibration(
        lens_model: &str,
        focal_length: f64,
        horizontal_stretch: f64,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        // A non-empty `videofile` is what makes import classify the payload as a
        // real project rather than a preset. Tests that want a preset clear it.
        let mut project = serde_json::json!({
            "title": "Gyroflow data file",
            "version": 4,
            "videofile": "file:///video.mp4",
            "calibration_data": {
                "lens_model": lens_model,
                "focal_length": focal_length,
                "input_horizontal_stretch": horizontal_stretch,
                "input_vertical_stretch": 1.0,
                "fisheye_params": {
                    "camera_matrix": [
                        [1307.2340425531916, 0.0, 1277.0],
                        [0.0, 1307.2340425531916, 540.0],
                        [0.0, 0.0, 1.0]
                    ],
                    "distortion_coeffs": [-0.02, 1.0, -0.2, -6.0]
                }
            }
        });
        if let (Some(target), Some(extra)) = (project.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        project
    }

    fn import_project(target: &StabilizationManager, project: &serde_json::Value) -> bool {
        let mut is_preset = false;
        target
            .import_gyroflow_data(
                project.to_string().as_bytes(),
                false,
                None,
                |_| (),
                Arc::new(AtomicBool::new(false)),
                &mut is_preset,
                false,
            )
            .unwrap();
        is_preset
    }

    // The panel's L1-L6 readback is the global table and nothing else. Before this
    // change the project's lens replaced the whole table, so five groups read back
    // blank and the panel's next write persisted that blank table over the user's.
    #[test]
    #[serial]
    fn import_gyroflow_data_keeps_global_lens_group_readback_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            target.set_lens_group_config_json(
                r#"[
                    { "lens_index": 0, "focal_length_mm": 24.0 },
                    { "lens_index": 1, "focal_length_mm": 35.0 },
                    { "lens_index": 2, "focal_length_mm": 50.0 },
                    { "lens_index": 3, "focal_length_mm": 85.0 },
                    { "lens_index": 4, "focal_length_mm": 105.0 },
                    { "lens_index": 5, "focal_length_mm": 135.0 }
                ]"#,
            );
            target.set_lens_group_manual_edit(false);
            let global_configs_before = target.lens_group_config.read().clone();

            import_project(
                &target,
                &project_json_with_calibration(
                    "Sirui Atar 50mm 1.33x",
                    16.0,
                    1.33,
                    serde_json::json!({}),
                ),
            );

            let displayed = niyien_lens_presets::lens_group_configs_from_json(
                &target.get_lens_group_config_json(),
            );
            for (index, expected) in [24.0, 35.0, 50.0, 85.0, 105.0, 135.0].iter().enumerate() {
                assert_eq!(displayed[index].focal_length_mm, Some(*expected));
                assert!(!displayed[index].anamorphic_enabled);
            }
            assert_eq!(*target.lens_group_config.read(), global_configs_before);
            assert_eq!(
                settings::get_str("lens_group_configs_v1", ""),
                niyien_lens_presets::lens_group_config_to_json(&global_configs_before)
            );
            // The project's lens is reachable only through the separate channel.
            let project_lens = target.project_lens.read().clone().unwrap();
            assert_eq!(
                project_lens.preset_id.as_deref(),
                Some("sirui_astra_50mm_1_33x")
            );
            assert_eq!(project_lens.focal_length_mm, Some(16.0));
            assert!(project_lens.anamorphic_enabled);
            assert_eq!(project_lens.squeeze_ratio, Some(1.33));
            // A loaded project must not force the Manual edit toggle on.
            assert!(!target.get_lens_group_manual_edit());
            assert!(!settings::get_bool("lens_group_manual_edit", true));
        });
    }

    // Was "ignores focal-only calibration": an ordinary lens is the common case the
    // `Now` entry has to cover, so it now establishes a project lens too.
    #[test]
    #[serial]
    fn import_gyroflow_data_establishes_project_lens_for_non_anamorphic_project() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            import_project(
                &target,
                &project_json_with_calibration("Ordinary lens", 35.0, 1.0, serde_json::json!({})),
            );

            assert!(target.has_project_lens());
            let project_lens = target.project_lens.read().clone().unwrap();
            assert_eq!(project_lens.focal_length_mm, Some(35.0));
            assert!(!project_lens.anamorphic_enabled);
            assert_eq!(project_lens.preset_id, None);
        });
    }

    // Presets travel through the same import path. A user-authored preset can carry
    // calibration_data, but a preset is not a project and must not produce a `Now`.
    #[test]
    #[serial]
    fn import_gyroflow_data_skips_project_lens_for_preset() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            // An empty `videofile` is what makes import classify the payload as a
            // preset — and a user-authored preset may well carry calibration_data.
            let mut preset =
                project_json_with_calibration("Ordinary lens", 35.0, 1.0, serde_json::json!({}));
            preset["videofile"] = serde_json::Value::String(String::new());

            let is_preset = import_project(&target, &preset);

            assert!(is_preset);
            assert!(!target.has_project_lens());
            assert_eq!(target.get_project_lens_display_json(), "");
        });
    }

    // The lens correction amount lives in the `stabilization` section, which is
    // applied after `calibration_data`. Capturing the snapshot in the calibration
    // branch would grab the pre-import value.
    #[test]
    #[serial]
    fn import_gyroflow_data_captures_post_import_lens_correction_amount() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            target.set_lens_correction_amount(1.0);

            let mut project = project_json_with_calibration(
                "Ordinary lens",
                35.0,
                1.0,
                serde_json::json!({ "stabilization": { "lens_correction_amount": 0.25 } }),
            );
            // Non-preset: a project with a video file.
            project["videofile"] = serde_json::Value::String("file:///video.mp4".into());

            import_project(&target, &project);

            assert_eq!(target.params.read().lens_correction_amount, 0.25);
            assert_eq!(
                target
                    .project_lens
                    .read()
                    .as_ref()
                    .unwrap()
                    .lens_correction_amount,
                0.25
            );
        });
    }

    // The two former droppers: writing the global table and toggling Manual edit.
    // Both are edits of L1-L6, not of the loaded project.
    #[test]
    #[serial]
    fn project_lens_survives_global_config_write_and_manual_edit_toggle() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            target.set_lens_group_config_json(r#"[{ "lens_index": 0, "focal_length_mm": 35.0 }]"#);

            let mut project = project_json_with_calibration(
                "Sirui Atar 50mm 1.33x",
                16.0,
                1.33,
                serde_json::json!({}),
            );
            project["videofile"] = serde_json::Value::String("file:///video.mp4".into());
            import_project(&target, &project);
            assert!(target.has_project_lens());
            let display_before = target.get_project_lens_display_json();

            target.set_lens_group_config_json(r#"[{ "lens_index": 1, "focal_length_mm": 60.0 }]"#);
            assert!(target.has_project_lens());
            assert_eq!(target.get_project_lens_display_json(), display_before);

            target.set_lens_group_manual_edit(true);
            assert!(target.has_project_lens());
            target.set_lens_group_manual_edit(false);
            assert!(target.has_project_lens());
            assert_eq!(target.get_project_lens_display_json(), display_before);

            // Toggling the switch must not disturb the L1-L6 readback either.
            let displayed = niyien_lens_presets::lens_group_configs_from_json(
                &target.get_lens_group_config_json(),
            );
            assert_eq!(displayed[1].focal_length_mm, Some(60.0));
        });
    }

    #[test]
    #[serial]
    fn clear_drops_project_lens() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("settings.json");

        settings::with_test_settings_file(settings_file, || {
            let target = StabilizationManager::default();
            let mut project = project_json_with_calibration(
                "Sirui Atar 50mm 1.33x",
                16.0,
                1.33,
                serde_json::json!({}),
            );
            project["videofile"] = serde_json::Value::String("file:///video.mp4".into());
            import_project(&target, &project);
            assert!(target.has_project_lens());

            target.clear();

            assert!(!target.has_project_lens());
            assert_eq!(target.get_project_lens_display_json(), "");
        });
    }

    // The point of keeping the whole profile: rebuilding it from the display values
    // would recompute the camera matrix from current metadata and drop the guard
    // flag, so per-frame telemetry would silently take the matrix back over.
    #[test]
    fn restore_project_lens_to_main_restores_profile_guard_flag_and_correction() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }

        let mut project_profile = LensProfile::default();
        project_profile.focal_length = Some(45.0);
        project_profile.lens_group_override = true;
        project_profile.fisheye_params.camera_matrix = vec![
            [7748.879, 0.0, 960.0],
            [0.0, 7748.879, 540.0],
            [0.0, 0.0, 1.0],
        ];
        *manager.project_lens.write() = Some(niyien_lens_presets::project_lens_from_lens_profile(
            &project_profile,
            Some(1),
            0.25,
        ));

        // Stand in for "user switched to another lens group": a different lens on the
        // main preview, a stale anamorphic baseline, a different correction amount.
        *manager.lens.write() = LensProfile::default();
        *manager.pre_anamorphic_backup.write() = Some(LensProfile::default());
        manager.set_lens_correction_amount(1.0);
        manager.smoothing_checksum.store(123, SeqCst);

        assert_eq!(manager.restore_project_lens_to_main(), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(45.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0][0], 7748.879);
        assert!(lens.lens_group_override);
        drop(lens);
        assert!(manager.pre_anamorphic_backup.read().is_none());
        assert_eq!(manager.params.read().lens_correction_amount, 0.25);
        assert_eq!(manager.smoothing_checksum.load(SeqCst), 0);
    }

    #[test]
    fn restore_project_lens_to_main_is_a_noop_without_a_project() {
        let manager = StabilizationManager::default();
        assert_eq!(manager.restore_project_lens_to_main(), None);
    }

    // Saving writes the main preview's current lens to disk, so `Now` has to follow
    // it — otherwise switching back to `Now` would undo the save.
    #[test]
    fn refresh_project_lens_from_current_follows_the_saved_lens() {
        let manager = StabilizationManager::default();
        let mut original = LensProfile::default();
        original.focal_length = Some(45.0);
        *manager.project_lens.write() = Some(niyien_lens_presets::project_lens_from_lens_profile(
            &original,
            Some(1),
            1.0,
        ));

        let mut saved = LensProfile::default();
        saved.focal_length = Some(50.0);
        *manager.lens.write() = saved;

        manager.refresh_project_lens_from_current();

        assert_eq!(
            manager
                .project_lens
                .read()
                .as_ref()
                .unwrap()
                .focal_length_mm,
            Some(50.0)
        );
    }

    // Saving is not importing: a plain video that never had a project loaded must
    // not gain a `Now` entry just because the user pressed save.
    #[test]
    fn refresh_project_lens_from_current_is_a_noop_without_a_project() {
        let manager = StabilizationManager::default();
        let mut saved = LensProfile::default();
        saved.focal_length = Some(50.0);
        *manager.lens.write() = saved;

        manager.refresh_project_lens_from_current();

        assert!(!manager.has_project_lens());
    }

    #[test]
    fn export_gyroflow_data_does_not_emit_top_level_lens_group_config() {
        let manager = manager_with_effective_lens_group_profile(LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            anamorphic_enabled: true,
            squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
            squeeze_ratio: Some(1.5),
            ..Default::default()
        });

        let project = export_project_json(&manager);

        assert!(project.get("calibration_data").is_some());
        assert!(project.get("lens_group_config").is_none());
    }

    #[test]
    fn set_lens_param_invalidates_smoothing_and_zooming() {
        let manager = StabilizationManager::default();
        {
            let mut lens = manager.lens.write();
            lens.fisheye_params.camera_matrix =
                vec![[1000.0, 0.0, 960.0], [0.0, 1000.0, 540.0], [0.0, 0.0, 1.0]];
            lens.fisheye_params.distortion_coeffs = vec![0.0, 0.0, 0.0, 0.0];
        }
        manager.smoothing_checksum.store(123, SeqCst);
        manager.zooming_checksum.store(456, SeqCst);

        manager.set_lens_param("fx", 2400.0);

        assert_eq!(
            manager.lens.read().fisheye_params.camera_matrix[0][0],
            2400.0
        );
        assert_eq!(manager.smoothing_checksum.load(SeqCst), 0);
        assert_eq!(manager.zooming_checksum.load(SeqCst), 0);
    }

    #[test]
    fn preview_lens_group_config_builds_profile_without_persisting_config() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 2 }),
                unit_pixel_focal_length: Some(100.0),
                frame_readout_time: Some(10.0),
                camera_identifier: Some(CameraIdentifier {
                    brand: "Nikon".to_owned(),
                    model: "ZR".to_owned(),
                    lens_model: "NIKKOR Z 24-120mm f/4 S".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[2].focal_length_mm = Some(24.0);
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);
        let stored_configs_before = manager.lens_group_config.read().clone();

        let profile =
            LensProfile::from_json(&manager.preview_lens_group_config_json(&json, 2).unwrap())
                .unwrap();

        assert_eq!(profile.focal_length, Some(24.0));
        assert_eq!(
            profile.fisheye_params.camera_matrix[0],
            [2400.0, 0.0, 960.0]
        );
        assert_eq!(
            profile.fisheye_params.camera_matrix[1],
            [0.0, 2400.0, 540.0]
        );

        assert_eq!(manager.lens.read().focal_length, None);
        assert_eq!(*manager.lens_group_config.read(), stored_configs_before);
    }

    #[test]
    fn preview_lens_group_config_does_not_mutate_main_lens_or_backup() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);

        let profile =
            LensProfile::from_json(&manager.preview_lens_group_config_json(&json, 1).unwrap())
                .unwrap();

        assert_eq!(profile.focal_length, Some(50.0));
        assert_eq!(
            profile.fisheye_params.camera_matrix[0],
            [5000.0, 0.0, 1277.0]
        );
        assert_eq!(
            profile.fisheye_params.camera_matrix[1],
            [0.0, 5000.0, 540.0]
        );
        assert_eq!(manager.lens.read().focal_length, None);
        assert!(manager.pre_anamorphic_backup.read().is_none());
    }

    #[test]
    fn preview_lens_group_config_builds_anamorphic_manual_profile() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);

        manager.smoothing_checksum.store(123, SeqCst);
        manager.zooming_checksum.store(456, SeqCst);

        let profile =
            LensProfile::from_json(&manager.preview_lens_group_config_json(&json, 1).unwrap())
                .unwrap();

        assert_eq!(profile.focal_length, Some(50.0));
        assert_eq!(
            profile.fisheye_params.camera_matrix[0],
            [5000.0, 0.0, 1277.0]
        );
        assert_eq!(
            profile.fisheye_params.camera_matrix[1],
            [0.0, 5000.0, 540.0]
        );
        assert_eq!(manager.smoothing_checksum.load(SeqCst), 123);
        assert_eq!(manager.zooming_checksum.load(SeqCst), 456);
    }

    #[test]
    fn preview_lens_group_config_builds_anamorphic_auto_profile() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);

        let profile =
            LensProfile::from_json(&manager.preview_lens_group_config_json(&json, 1).unwrap())
                .unwrap();

        assert_eq!(profile.focal_length, Some(31.0));
        assert_eq!(
            profile.fisheye_params.camera_matrix[0],
            [3100.0, 0.0, 1277.0]
        );
        assert_eq!(
            profile.fisheye_params.camera_matrix[1],
            [0.0, 3100.0, 540.0]
        );
    }

    #[test]
    fn lens_group_preview_does_not_block_followup_main_apply() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.frame_count = 1;
            params.fps = 30.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut preview_configs = niyien_lens_presets::default_lens_group_configs();
        preview_configs[1].focal_length_mm = Some(50.0);
        let preview_json = niyien_lens_presets::lens_group_config_to_json(&preview_configs);
        let preview_profile = LensProfile::from_json(
            &manager
                .preview_lens_group_config_json(&preview_json, 1)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(preview_profile.focal_length, Some(50.0));

        let mut main_configs = niyien_lens_presets::default_lens_group_configs();
        main_configs[1].focal_length_mm = Some(30.0);
        *manager.lens_group_config.write() = main_configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(30.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [3000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 3000.0, 540.0]);
    }

    #[test]
    fn apply_lens_group_config_json_to_main_rebuilds_lens_and_invalidates_smoothing() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);
        manager.smoothing_checksum.store(123, SeqCst);
        manager.zooming_checksum.store(456, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(80.0);
        let json = niyien_lens_presets::lens_group_config_to_json(&configs);
        let stored_configs_before = manager.lens_group_config.read().clone();

        assert_eq!(
            manager.apply_lens_group_config_json_to_main(&json, 1),
            Some((1920, 1080))
        );

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(80.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [8000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 8000.0, 540.0]);
        drop(lens);
        assert_eq!(manager.smoothing_checksum.load(SeqCst), 0);
        assert_eq!(manager.zooming_checksum.load(SeqCst), 0);
        assert_eq!(*manager.lens_group_config.read(), stored_configs_before);
    }

    #[test]
    fn apply_lens_group_to_main_skips_when_no_video_loaded() {
        let manager = StabilizationManager::default();
        manager.lens_group_manual_edit.store(true, SeqCst);
        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[0].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        // No video loaded on the main preview (params.size == (0, 0)):
        // skip profile reconstruction instead of logging a missing-camera_db warning.
        assert_eq!(manager.apply_lens_group_to_main(0), None);
        assert!(manager.lens.read().fisheye_params.camera_matrix.is_empty());
    }

    // Builds the shape produced by `niyien_lens_presets::build_lens_profile`:
    // a valid 3x3 camera matrix with no distortion coefficients. That is what
    // camera_db-synthesised lenses look like (Sony a6400 and friends).
    fn manager_with_synthetic_lens() -> StabilizationManager {
        let manager = StabilizationManager::default();
        {
            let mut lens = manager.lens.write();
            lens.fisheye_params.camera_matrix = vec![
                [4000.0, 0.0, 1920.0],
                [0.0, 4000.0, 1080.0],
                [0.0, 0.0, 1.0],
            ];
            lens.fisheye_params.distortion_coeffs = Vec::new();
        }
        manager
    }

    #[test]
    fn set_lens_param_writes_matrix_without_distortion_coeffs() {
        // The guard used to require 4 distortion coefficients before allowing
        // ANY write, so on synthetic lenses fx/fy/cx/cy were silently dropped
        // and the Lens profile panel did nothing.
        let manager = manager_with_synthetic_lens();

        manager.set_lens_param("fx", 9999.0);
        manager.set_lens_param("fy", 8888.0);
        manager.set_lens_param("cx", 777.0);
        manager.set_lens_param("cy", 666.0);

        let lens = manager.lens.read();
        assert_eq!(lens.fisheye_params.camera_matrix[0][0], 9999.0);
        assert_eq!(lens.fisheye_params.camera_matrix[1][1], 8888.0);
        assert_eq!(lens.fisheye_params.camera_matrix[0][2], 777.0);
        assert_eq!(lens.fisheye_params.camera_matrix[1][2], 666.0);
    }

    #[test]
    fn set_lens_param_rejects_coeffs_when_vec_is_empty() {
        // Deliberate: growing the vec here would flip the
        // `distortion_coeffs.len() < 4` gate in FrameTransform and stop the
        // per-frame telemetry override. Coefficient edits keep going through
        // `set_distortion_coeffs`, which resizes on purpose.
        let manager = manager_with_synthetic_lens();

        manager.set_lens_param("k1", 0.5);

        let lens = manager.lens.read();
        assert!(lens.fisheye_params.distortion_coeffs.is_empty());
    }

    #[test]
    fn set_lens_param_still_writes_coeffs_on_calibrated_lens() {
        let manager = manager_with_synthetic_lens();
        {
            let mut lens = manager.lens.write();
            lens.fisheye_params.distortion_coeffs = vec![0.0; 4];
        }

        manager.set_lens_param("k1", 0.25);
        manager.set_lens_param("k4", -0.125);
        manager.set_lens_param("fx", 1234.0);

        let lens = manager.lens.read();
        assert_eq!(lens.fisheye_params.distortion_coeffs[0], 0.25);
        assert_eq!(lens.fisheye_params.distortion_coeffs[3], -0.125);
        assert_eq!(lens.fisheye_params.camera_matrix[0][0], 1234.0);
    }

    #[test]
    fn set_lens_param_drops_write_on_empty_camera_matrix() {
        // Bounds guard must still hold: indexing an empty matrix would panic.
        let manager = StabilizationManager::default();
        {
            let mut lens = manager.lens.write();
            lens.fisheye_params.camera_matrix = Vec::new();
            lens.fisheye_params.distortion_coeffs = vec![0.0; 4];
        }

        manager.set_lens_param("fx", 4321.0);

        let lens = manager.lens.read();
        assert!(lens.fisheye_params.camera_matrix.is_empty());
    }

    #[test]
    fn apply_lens_group_to_main_keeps_auto_focal_when_manual_edit_off() {
        // focal-length-user-override D10: with Manual edit OFF the pre-change
        // fill-only semantics stay byte-identical — auto focal wins.
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(false, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(31.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [3100.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 3100.0, 540.0]);
        assert!(!lens.lens_group_override);
    }

    #[test]
    fn apply_lens_group_to_main_forces_group_focal_when_manual_edit_on() {
        // focal-length-user-override D10: Manual edit ON is the main preview's
        // forcing signal — the group manual focal overrides the auto focal
        // even without anamorphic.
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(50.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
        assert!(lens.lens_group_override);
    }

    #[test]
    fn apply_lens_group_to_main_manual_edit_on_without_group_focal_keeps_auto() {
        // Manual edit ON with an empty group focal must NOT force anything —
        // the auto focal stays (指组即强制 semantics: forcing needs a value).
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);
        *manager.lens_group_config.write() = niyien_lens_presets::default_lens_group_configs();

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(31.0));
        assert!(!lens.lens_group_override);
    }

    // focal-length-override-effective: the no-anamorphic fallback in
    // apply_lens_group_config_to_main used to hand set_output_size the
    // sensor-space size. constrained_output_size clamps that against the
    // rotation-swapped input bounds, so a 90-degree 4K clip ended up with a
    // landscape 2160x1214 target: stretched preview and wrong export resolution.
    fn manager_for_rotated_lens_group_apply(
        size: (usize, usize),
        video_rotation: f64,
    ) -> StabilizationManager {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = size;
            params.video_rotation = video_rotation;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(28.0),
                        pixel_focal_length: Some((2800.0, 2800.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);
        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;
        manager
    }

    #[test]
    fn apply_lens_group_to_main_returns_display_space_dim_for_rotated_clip() {
        let manager = manager_for_rotated_lens_group_apply((3840, 2160), 90.0);

        assert_eq!(manager.apply_lens_group_to_main(1), Some((2160, 3840)));
        assert_eq!(manager.params.read().output_size, (2160, 3840));
    }

    #[test]
    fn apply_lens_group_to_main_does_not_transpose_at_180_degrees() {
        let manager = manager_for_rotated_lens_group_apply((3840, 2160), 180.0);

        assert_eq!(manager.apply_lens_group_to_main(1), Some((3840, 2160)));
        assert_eq!(manager.params.read().output_size, (3840, 2160));
    }

    #[test]
    fn apply_lens_group_to_main_keeps_source_dim_without_rotation() {
        let manager = manager_for_rotated_lens_group_apply((3840, 2160), 0.0);

        assert_eq!(manager.apply_lens_group_to_main(1), Some((3840, 2160)));
        assert_eq!(manager.params.read().output_size, (3840, 2160));
    }

    #[test]
    fn apply_lens_group_to_main_uses_manual_focal_when_only_pixel_focal_exists() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(false, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(50.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
        assert!(lens.lens_group_override);
    }

    #[test]
    fn apply_lens_group_to_main_fills_focal_without_anamorphic_when_manual_edit_off() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(false, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(50.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
        assert_eq!(lens.input_horizontal_stretch, 1.0);
        assert_eq!(lens.input_vertical_stretch, 1.0);
        assert!(lens.output_dimension.is_none());
        assert!(lens.lens_group_override);
    }

    #[test]
    fn apply_lens_group_to_main_uses_manual_focal_with_anamorphic_when_metadata_has_auto_focal() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((2554, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(50.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 1277.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
    }

    #[test]
    fn apply_lens_group_to_main_restores_auto_focal_after_anamorphic_is_disabled() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_ratio = Some(1.33);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((2554, 1080)));

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        {
            // focal-length-user-override D10: with Manual edit still ON, the
            // group manual focal stays forced after anamorphic is disabled.
            let lens = manager.lens.read();
            assert_eq!(lens.focal_length, Some(50.0));
            assert_eq!(lens.fisheye_params.camera_matrix[0], [5000.0, 0.0, 960.0]);
            assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 5000.0, 540.0]);
            assert!(lens.lens_group_override);
        }

        // Turning Manual edit OFF drops the forcing — the auto focal is
        // restored on the next apply (the pre-D10 restore contract).
        manager.lens_group_manual_edit.store(false, SeqCst);
        assert_eq!(manager.apply_lens_group_to_main(1), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.focal_length, Some(31.0));
        assert_eq!(lens.fisheye_params.camera_matrix[0], [3100.0, 0.0, 960.0]);
        assert_eq!(lens.fisheye_params.camera_matrix[1], [0.0, 3100.0, 540.0]);
        assert!(!lens.lens_group_override);
    }

    fn manager_with_sentinel_lens_group_baseline() -> StabilizationManager {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 0 }),
                unit_pixel_focal_length: Some(100.0),
                ..Default::default()
            }
            .into();
        }
        {
            let mut lens = manager.lens.write();
            lens.focal_length = Some(35.0);
            lens.fisheye_params.distortion_coeffs = vec![0.1, 0.2, 0.3, 0.4];
            lens.distortion_model = Some("poly5".to_owned());
        }
        manager.lens_group_manual_edit.store(true, SeqCst);
        manager
    }

    fn lens_group_config_for_restore_test(
        anamorphic_enabled: bool,
        preset_id: Option<&str>,
        squeeze_ratio: Option<f64>,
    ) -> LensGroupConfig {
        LensGroupConfig {
            lens_index: 0,
            focal_length_mm: Some(35.0),
            anamorphic_enabled,
            preset_id: preset_id.map(str::to_owned),
            squeeze_direction: Some(niyien_lens_presets::SqueezeDirection::Horizontal),
            squeeze_ratio,
            ..Default::default()
        }
    }

    #[test]
    fn apply_lens_group_to_main_restores_baseline_distortion_when_preset_switches_to_manual() {
        niyien_lens_presets::test_presets::with_presets(vec![niyien_lens_presets::AnamorphicPreset {
            id: "blazar_viper_35mm_1_50x".into(),
            name: "Blazar Viper 35mm 1.50x".into(),
            focal_length_mm: Some(35.0),
            squeeze_ratio: 1.5,
            distortion_coeffs: vec![0.02, 0.26, -0.25, 0.0],
            distortion_model: "opencv_fisheye".into(),
        }], || {
            let manager = manager_with_sentinel_lens_group_baseline();

            let mut configs = niyien_lens_presets::default_lens_group_configs();
            configs[0] =
                lens_group_config_for_restore_test(true, Some("blazar_viper_35mm_1_50x"), None);
            *manager.lens_group_config.write() = configs;

            assert_eq!(manager.apply_lens_group_to_main(0), Some((2880, 1080)));
            {
                let lens = manager.lens.read();
                assert_eq!(lens.distortion_model.as_deref(), Some("opencv_fisheye"));
                assert_eq!(
                    lens.fisheye_params.distortion_coeffs,
                    vec![0.02, 0.26, -0.25, 0.0]
                );
            }

            let mut configs = niyien_lens_presets::default_lens_group_configs();
            configs[0] = lens_group_config_for_restore_test(true, None, Some(1.5));
            *manager.lens_group_config.write() = configs;

            assert_eq!(manager.apply_lens_group_to_main(0), Some((2880, 1080)));

            let lens = manager.lens.read();
            assert_eq!(lens.input_horizontal_stretch, 1.5);
            assert_eq!(lens.input_vertical_stretch, 1.0);
            assert_eq!(
                lens.output_dimension.as_ref().map(|dim| (dim.w, dim.h)),
                Some((2880, 1080))
            );
            assert_eq!(lens.distortion_model.as_deref(), Some("poly5"));
            assert_eq!(
                lens.fisheye_params.distortion_coeffs,
                vec![0.1, 0.2, 0.3, 0.4]
            );
        });
    }

    #[test]
    fn apply_lens_group_to_main_restores_baseline_distortion_when_anamorphic_is_disabled() {
        let manager = manager_with_sentinel_lens_group_baseline();

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[0] =
            lens_group_config_for_restore_test(true, Some("blazar_viper_35mm_1_50x"), None);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(0), Some((2880, 1080)));

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[0] = lens_group_config_for_restore_test(false, None, None);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(0), Some((1920, 1080)));

        let lens = manager.lens.read();
        assert_eq!(lens.input_horizontal_stretch, 1.0);
        assert_eq!(lens.input_vertical_stretch, 1.0);
        assert!(lens.output_dimension.is_none());
        assert_eq!(lens.distortion_model.as_deref(), Some("poly5"));
        assert_eq!(
            lens.fisheye_params.distortion_coeffs,
            vec![0.1, 0.2, 0.3, 0.4]
        );
        assert!(manager.pre_anamorphic_backup.read().is_none());
    }

    #[test]
    fn apply_lens_group_to_main_swaps_output_for_rotated_vertical_anamorphic() {
        // 1920x1080 source with metadata rotation 90° displays as 1080x1920.
        // Vertical anamorphic 1.5x => sensor-space output_dimension = (1920, 1620),
        // which must be returned to QML / written into params.output_size as the
        // display-space swapped value (1620, 1920). The LensProfile itself stays
        // sensor-space so .gyroflow round-trips are preserved.
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.video_rotation = 90.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_direction = Some(niyien_lens_presets::SqueezeDirection::Vertical);
        configs[1].squeeze_ratio = Some(1.5);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1620, 1920)));
        assert_eq!(manager.params.read().output_size, (1620, 1920));

        let lens = manager.lens.read();
        assert_eq!(
            lens.output_dimension.as_ref().map(|d| (d.w, d.h)),
            Some((1920, 1620))
        );
    }

    #[test]
    fn apply_lens_group_to_main_swaps_output_for_270_rotation_horizontal_anamorphic() {
        // 1920x1080 source with metadata rotation 270° + horizontal anamorphic 1.33x.
        // Sensor-space output_dimension = (2554, 1080), display-space = (1080, 2554).
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.size = (1920, 1080);
            params.video_rotation = 270.0;
        }
        {
            let mut gyro = manager.gyro.write();
            gyro.file_metadata = gyro_source::FileMetadata {
                additional_data: serde_json::json!({ "lens_index": 1 }),
                unit_pixel_focal_length: Some(100.0),
                lens_params: BTreeMap::from([(
                    0,
                    gyro_source::LensParams {
                        focal_length: Some(31.0),
                        pixel_focal_length: Some((3100.0, 3100.0)),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }
            .into();
        }
        manager.lens_group_manual_edit.store(true, SeqCst);

        let mut configs = niyien_lens_presets::default_lens_group_configs();
        configs[1].focal_length_mm = Some(50.0);
        configs[1].anamorphic_enabled = true;
        configs[1].squeeze_direction = Some(niyien_lens_presets::SqueezeDirection::Horizontal);
        configs[1].squeeze_ratio = Some(1.33);
        *manager.lens_group_config.write() = configs;

        assert_eq!(manager.apply_lens_group_to_main(1), Some((1080, 2554)));
        assert_eq!(manager.params.read().output_size, (1080, 2554));

        let lens = manager.lens.read();
        assert_eq!(
            lens.output_dimension.as_ref().map(|d| (d.w, d.h)),
            Some((2554, 1080))
        );
    }

    #[test]
    fn rotated_output_dim_swaps_at_90_and_270_only() {
        assert_eq!(rotated_output_dim((1920, 1620), 0.0), (1920, 1620));
        assert_eq!(rotated_output_dim((1920, 1620), 90.0), (1620, 1920));
        assert_eq!(rotated_output_dim((3840, 3456), 90.0), (3456, 3840));
        assert_eq!(rotated_output_dim((1920, 1620), -90.0), (1620, 1920));
        assert_eq!(rotated_output_dim((1920, 1620), 180.0), (1920, 1620));
        assert_eq!(rotated_output_dim((2554, 1080), 270.0), (1080, 2554));
        assert_eq!(rotated_output_dim((2554, 1080), -270.0), (1080, 2554));
    }

    #[test]
    fn set_output_size_preserves_non_anamorphic_scaling_behavior() {
        assert_eq!(
            constrained_output_size((1920, 1080), (2554, 1080), 0.0, (1.0, 1.0)),
            Some((1920, 812))
        );
    }

    #[test]
    fn set_output_size_uses_anamorphic_effective_input_size() {
        assert_eq!(
            constrained_output_size((1920, 1080), (2554, 1080), 0.0, (1.33, 1.0)),
            Some((2554, 1080))
        );
    }

    // Tests for the lens-profile-empty-emit-guard change. The 4-OR guard
    // literal lives at 5 Controller emit sites; here we exercise the rule
    // shape against LensProfile state. Controller-level emit counting is not
    // covered (qmetaobject requires a Qt event loop) — manual test scenarios
    // in the change's tasks.md §5 cover the runtime side.

    fn lens_profile_emit_guard_passes(lens_loaded: bool, lens: &LensProfile) -> bool {
        lens_loaded
            || !lens.path_to_file.is_empty()
            || !lens.fisheye_params.camera_matrix.is_empty()
            || !lens.camera_brand.is_empty()
    }

    #[test]
    fn lens_profile_default_fails_emit_guard() {
        let lens = LensProfile::default();
        assert!(
            !lens_profile_emit_guard_passes(false, &lens),
            "default LensProfile + lens_loaded=false MUST fail the guard so a \
             calibration_data:{{}} import does not emit empty to QML",
        );
    }

    #[test]
    fn lens_profile_with_brand_passes_emit_guard() {
        let mut lens = LensProfile::default();
        lens.camera_brand = "Sony".to_string();
        assert!(
            lens_profile_emit_guard_passes(false, &lens),
            "partial-data lens (brand only, matrix empty) MUST pass the guard \
             so the QML side gets at least the brand label; QML's own shape \
             guard at LensProfile.qml:283 then protects against mtrx[0][0]",
        );
    }

    #[test]
    fn lens_profile_with_matrix_passes_emit_guard() {
        let mut lens = LensProfile::default();
        lens.fisheye_params.camera_matrix =
            vec![[1000.0, 0.0, 960.0], [0.0, 1000.0, 540.0], [0.0, 0.0, 1.0]];
        assert!(lens_profile_emit_guard_passes(false, &lens));
    }

    #[test]
    fn lens_profile_with_lens_loaded_passes_emit_guard() {
        // Edge case for reload_lens semantics: lens_loaded flag is treated as
        // intent-of-load even when fields are still empty. Preserved to keep
        // the new sites bit-identical with reload_lens (Design D1).
        let lens = LensProfile::default();
        assert!(lens_profile_emit_guard_passes(true, &lens));
    }

    // Disabled diagnostics must not advance the process-global snapshot sequence.
    #[test]
    #[serial]
    fn max_zoom_load_snapshot_seq_respects_opt_in() {
        let mut params = stabilization::ComputeParams::default();
        params.fovs = vec![0.9, 0.85, 0.8, 0.75, 0.7];
        let before = MAX_ZOOM_INVOKE_SEQ.load(SeqCst);
        emit_max_zoom_load_snapshot(&params, (1920, 1080), (1920, 1080), 180.0, 1.0, 5);
        emit_max_zoom_load_snapshot(&params, (1920, 1080), (1920, 1080), 180.0, 1.0, 5);
        let after = MAX_ZOOM_INVOKE_SEQ.load(SeqCst);
        assert_eq!(after, before + if zooming::zoom_diag::is_enabled() { 2 } else { 0 });
    }

    // mounting-rotation-propagation: importing a project whose gyro_source
    // rotation is null must not clear a rotation already applied to the stab.
    fn import_minimal_project(manager: &StabilizationManager, gyro_source: &str) {
        let data = format!(
            r#"{{ "version": 3, "videofile": "", "gyro_source": {} }}"#,
            gyro_source
        );
        let mut is_preset = false;
        let res = manager.import_gyroflow_data(
            data.as_bytes(),
            true,
            None,
            |_| (),
            Arc::new(AtomicBool::new(false)),
            &mut is_preset,
            false,
        );
        assert!(res.is_ok(), "{:?}", res.err());
    }

    #[test]
    fn import_null_rotation_preserves_existing_mounting_rotation() {
        let manager = StabilizationManager::default();
        {
            let mut gyro = manager.gyro.write();
            gyro.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
            gyro.imu_transforms.set_acc_rotation(0.0, 45.0, 0.0);
        }
        import_minimal_project(&manager, r#"{ "rotation": null, "acc_rotation": null }"#);
        let gyro = manager.gyro.read();
        assert_eq!(
            gyro.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
        assert_eq!(
            gyro.imu_transforms.acc_rotation_angles,
            Some([0.0, 45.0, 0.0])
        );
    }

    #[test]
    fn import_valid_rotation_still_applies() {
        let manager = StabilizationManager::default();
        import_minimal_project(&manager, r#"{ "rotation": [0.0, -90.0, 0.0] }"#);
        let gyro = manager.gyro.read();
        assert_eq!(
            gyro.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
    }

    #[test]
    fn import_all_zero_rotation_still_clears() {
        let manager = StabilizationManager::default();
        {
            let mut gyro = manager.gyro.write();
            gyro.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
        }
        import_minimal_project(&manager, r#"{ "rotation": [0.0, 0.0, 0.0] }"#);
        let gyro = manager.gyro.read();
        assert_eq!(gyro.imu_transforms.imu_rotation_angles, None);
    }

    #[test]
    fn export_builtin_motion_preserves_configured_mounting_rotation() {
        let manager = StabilizationManager::default();
        {
            let mut gyro = manager.gyro.write();
            gyro.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
            gyro.file_metadata.write().keep_video_gyro = true;
        }

        let project = export_project_json(&manager);

        assert_eq!(
            project["gyro_source"]["rotation"],
            serde_json::json!([0.0, -90.0, 0.0])
        );
    }

    // mounting-rotation-propagation: reloading gyro data must keep the user's
    // mounting rotation, while a direct clear() still resets everything.
    #[test]
    fn load_from_telemetry_preserves_mounting_rotation() {
        let manager = StabilizationManager::default();
        {
            let mut params = manager.params.write();
            params.duration_ms = 1000.0;
            params.fps = 30.0;
            params.frame_count = 30;
            params.size = (1920, 1080);
        }
        let mut gyro = manager.gyro.write();
        gyro.init_from_params(&manager.params.read());
        gyro.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
        gyro.imu_transforms.set_acc_rotation(0.0, 45.0, 0.0);

        let md = gyro_source::FileMetadata {
            duration_ms: 1000.0,
            raw_imu: vec![gyro_source::TimeIMU {
                timestamp_ms: 0.0,
                gyro: Some([0.0, 0.0, 0.0]),
                accl: None,
                magn: None,
            }],
            ..Default::default()
        };
        gyro.load_from_telemetry(md);
        // Both the exported angles and the actual transforms must survive the
        // reload; pre-change, clear() kept the angles but dropped the
        // transforms, so stabilization silently lost the mounting rotation.
        assert_eq!(
            gyro.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
        assert_eq!(
            gyro.imu_transforms.acc_rotation_angles,
            Some([0.0, 45.0, 0.0])
        );
        assert!(gyro.imu_transforms.imu_rotation.is_some());
        assert!(gyro.imu_transforms.acc_rotation.is_some());

        // Direct clear() keeps its reset semantics for the transforms.
        gyro.clear();
        assert!(gyro.imu_transforms.imu_rotation.is_none());
        assert!(gyro.imu_transforms.acc_rotation.is_none());
    }
}
