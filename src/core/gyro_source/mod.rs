// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>
// Ported from upstream gyroflow 322cb312 + eabdc789

mod canon;
mod camera_view;
mod file_metadata;
mod imu_transforms;
mod sony;
mod per_frame;
#[cfg(test)]
mod output_dimensions_tests;
#[cfg(test)]
mod sony_braw_tests;
#[cfg(test)]
mod gyroflow_proto_e2e_tests;
pub mod splines;
pub mod optical_correction;
pub mod optical_translation;
pub mod optical_stab;
pub mod optical_residual;
pub use optical_stab::{ OpticalStabReconstruction, ResponseTap, StabReconConfig };
pub use optical_correction::{ OpticalCorrection, OpticalCorrectionSettings };
pub use optical_residual::OpticalResidualRotation;
pub use optical_translation::{ OpticalTranslation, OpticalTranslationSettings, TranslationSample, TranslationConfig, TranslationRowMode };
pub use file_metadata::*;
pub use imu_transforms::*;
pub use sony::{MESH_REFINE_SKIP_PX, MESH_REFINE_THRESHOLD_PX,interpolate_mesh};

use nalgebra::*;
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::{Read, Seek};
use std::iter::zip;
use std::sync::{Arc, atomic::AtomicBool};
use telemetry_parser::tags_impl::{
    GetWithType, GroupId, GroupedTagMap, TagId, TimeQuaternion, TimeVector3,
};
use telemetry_parser::{Input, InputOptions, TagFilter, util};

use crate::camera_identifier::CameraIdentifier;
use crate::stabilization_params::ReadoutDirection;

use super::imu_integration::*;
use super::smoothing::SmoothingAlgorithm;
use crate::StabilizationParams;

const DEG2RAD: f64 = std::f64::consts::PI / 180.0;

pub type Quat64 = UnitQuaternion<f64>;
pub type TimeIMU = telemetry_parser::util::IMUData;
pub type TimeQuat = BTreeMap<i64, Quat64>; // key is timestamp_us
pub type TimeVec = BTreeMap<i64, Vector3<f64>>; // key is timestamp_us

const SENSEFLOW_NIYIEN_INIT_QUAT_WINDOW_MS: f64 = 1200.0;
const SENSEFLOW_NIYIEN_RAD2DEG: f32 = 57.295_78;

fn is_gyroflow_proto_parser_name(parser_name: &str) -> bool {
    matches!(parser_name, "GyroflowProtobuf" | "NiYienTelemetry")
}

fn sidecar_jsonl_cache_tag(native_path: &str) -> String {
    let path = std::path::Path::new(native_path);
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return String::from("none");
    };
    let is_video = matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "mkv" | "mxf" | "crm" | "braw" | "r3d" | "nev" | "mts" | "m2ts" | "insv" | "360" | "webm"
    );
    if !is_video {
        return String::from("none");
    }
    for sidecar_ext in ["jsonl", "JSONL"] {
        let candidate = path.with_extension(sidecar_ext);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            return format!("{}:{}", mtime_nanos, meta.len());
        }
    }
    String::from("none")
}

fn scale_sony_frame_readout_time(
    frame_readout_time: Option<f64>,
    original_sample_rate: f64,
    sample_rate: f64,
) -> Option<f64> {
    let frame_readout_time = frame_readout_time?;
    if !frame_readout_time.is_finite() {
        return None;
    }
    if !original_sample_rate.is_finite()
        || original_sample_rate <= 0.0
        || !sample_rate.is_finite()
        || sample_rate <= 0.0
    {
        return Some(frame_readout_time);
    }
    let scaled = frame_readout_time / original_sample_rate * sample_rate;
    if scaled.is_finite() {
        Some(scaled)
    } else {
        Some(frame_readout_time)
    }
}

fn extract_init_quaternion(
    additional_data: Option<&serde_json::Value>,
) -> Option<(f64, f64, f64, f64)> {
    let quat = additional_data?.get("init quart")?.get("v")?;

    Some((
        quat.get("w")?.as_f64()?,
        quat.get("x")?.as_f64()?,
        quat.get("y")?.as_f64()?,
        quat.get("z")?.as_f64()?,
    ))
}

fn senseflow_gyro_range(additional_data: Option<&serde_json::Value>) -> f32 {
    additional_data
        .and_then(|x| x.get("gyro_range"))
        .and_then(|x| x.as_f64())
        .map(|x| x as f32)
        .filter(|x| x.is_finite() && *x > f32::EPSILON)
        .unwrap_or(1000.0)
}

fn senseflow_telemetry_install_angles(
    additional_data: Option<&serde_json::Value>,
) -> Option<(i32, i32, i32)> {
    let Some(arr) = additional_data
        .and_then(|x| x.get("install_angle"))
        .and_then(|x| x.as_array())
    else {
        return None;
    };
    if arr.len() != 3 {
        return None;
    }
    let to_i32 = |idx: usize| -> Option<i32> { arr.get(idx)?.as_i64().map(|x| x as i32) };
    match (to_i32(0), to_i32(1), to_i32(2)) {
        (Some(pitch), Some(roll), Some(yaw)) => Some((pitch, roll, yaw)),
        _ => None,
    }
}

fn senseflow_install_angles(additional_data: Option<&serde_json::Value>) -> (i32, i32, i32) {
    senseflow_telemetry_install_angles(additional_data).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SenseFlowInstallAngleSource {
    Telemetry,
    JobMounting,
    Default,
}

impl SenseFlowInstallAngleSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::JobMounting => "job_mounting",
            Self::Default => "default",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedSenseFlowInstallAngles {
    angles: (i32, i32, i32),
    source: SenseFlowInstallAngleSource,
}

/// Selects exactly one mounting correction; telemetry and the job snapshot are
/// never composed.
///
/// Telemetry keeps authority even when it reports all-zero angles: a present
/// `install_angle` is an explicit device statement, not "unset". Note the
/// locked telemetry-parser never emits this key for SenseFlow, so production
/// currently always falls through to the job snapshot. If the parser ever
/// starts writing a zero placeholder, that fallback would be silently shut off.
///
/// An all-zero UI mounting reaches this function as `None`, not
/// `Some([0.0, 0.0, 0.0])`, because `IMUTransforms::set_imu_rotation` clears
/// `imu_rotation_angles` when every angle is zero. Top mounting is therefore
/// reported as `Default` rather than `JobMounting`; the effective angles are
/// identical either way.
fn resolve_senseflow_install_angles(
    additional_data: Option<&serde_json::Value>,
    job_mounting: Option<[f64; 3]>,
) -> ResolvedSenseFlowInstallAngles {
    if let Some(angles) = senseflow_telemetry_install_angles(additional_data) {
        return ResolvedSenseFlowInstallAngles {
            angles,
            source: SenseFlowInstallAngleSource::Telemetry,
        };
    }

    if let Some([pitch, roll, yaw]) = job_mounting.filter(|angles|
        angles.iter().all(|angle| angle.is_finite())) {
        return ResolvedSenseFlowInstallAngles {
            angles: (
                pitch.round() as i32,
                roll.round() as i32,
                yaw.round() as i32,
            ),
            source: SenseFlowInstallAngleSource::JobMounting,
        };
    }

    ResolvedSenseFlowInstallAngles {
        angles: (0, 0, 0),
        source: SenseFlowInstallAngleSource::Default,
    }
}

fn niyien_fast_inv_sqrt(x: f32) -> f32 {
    let x2 = x * 0.5;
    let mut y = x;
    let mut i = y.to_bits() as i32;
    i = 0x5f375a86 - (i >> 1);
    y = f32::from_bits(i as u32);
    y *= 1.5 - (x2 * y * y);
    y *= 1.5 - (x2 * y * y);
    y
}

#[derive(Clone, Debug)]
pub struct SenseFlowAutoRotationState {
    inited: bool,
    two_kp: f32,
    two_kp_fix: f32,
    q: [f32; 4],
    e_norm: f32,
    dot_e: f32,
    q0q0: f32,
    q0q1: f32,
    q0q2: f32,
    q1q1: f32,
    q1q3: f32,
    q2q2: f32,
    q2q3: f32,
    q3q3: f32,
    ex: f32,
    ey: f32,
    ez: f32,
}

impl Default for SenseFlowAutoRotationState {
    fn default() -> Self {
        Self {
            inited: false,
            two_kp: 10.0,
            two_kp_fix: 1.0,
            q: [1.0, 0.0, 0.0, 0.0],
            e_norm: 0.0,
            dot_e: 0.0,
            q0q0: 1.0,
            q0q1: 0.0,
            q0q2: 0.0,
            q1q1: 0.0,
            q1q3: 0.0,
            q2q2: 0.0,
            q2q3: 0.0,
            q3q3: 0.0,
            ex: 0.0,
            ey: 0.0,
            ez: 0.0,
        }
    }
}

impl SenseFlowAutoRotationState {
    pub fn reset_like_niyien(&mut self) {
        self.inited = false;
        self.two_kp = 15.0;
        self.e_norm = 1.0;
    }

    fn quat_normalize(&mut self) {
        let norm = niyien_fast_inv_sqrt(
            self.q[0] * self.q[0]
                + self.q[1] * self.q[1]
                + self.q[2] * self.q[2]
                + self.q[3] * self.q[3],
        );
        self.q[0] *= norm;
        self.q[1] *= norm;
        self.q[2] *= norm;
        self.q[3] *= norm;
    }

    fn quat_calc_dcm(&mut self) {
        self.q0q0 = self.q[0] * self.q[0];
        self.q0q1 = self.q[0] * self.q[1];
        self.q0q2 = self.q[0] * self.q[2];
        self.q1q1 = self.q[1] * self.q[1];
        self.q1q3 = self.q[1] * self.q[3];
        self.q2q2 = self.q[2] * self.q[2];
        self.q2q3 = self.q[2] * self.q[3];
        self.q3q3 = self.q[3] * self.q[3];
    }

    fn gyro_update(&mut self, gyro_raw_counts: [f32; 3], gyro_range: f32) {
        let half_t = 0.001_f32 * 0.5;
        let gyro_scale = gyro_range.to_radians() / 32768.0;
        let mut gx = gyro_raw_counts[0] * gyro_scale;
        let mut gy = gyro_raw_counts[1] * gyro_scale;
        let mut gz = gyro_raw_counts[2] * gyro_scale;

        if self.ex != 0.0 && self.ey != 0.0 && self.ez != 0.0 {
            gx += self.two_kp * self.ex;
            gy += self.two_kp * self.ey;
            gz += self.two_kp * self.ez;
        }

        gx *= half_t;
        gy *= half_t;
        gz *= half_t;

        let q = self.q;
        self.q[0] = q[0] + (-q[1] * gx - q[2] * gy - q[3] * gz);
        self.q[1] = q[1] + (q[0] * gx + q[2] * gz - q[3] * gy);
        self.q[2] = q[2] + (q[0] * gy - q[1] * gz + q[3] * gx);
        self.q[3] = q[3] + (q[0] * gz + q[1] * gy - q[2] * gx);
    }

    fn acc_update(&mut self, accl: [f32; 3]) {
        let mut ax = accl[0];
        let mut ay = accl[1];
        let mut az = accl[2];

        if !self.inited && self.e_norm < 0.00001 && self.dot_e > 0.2 {
            self.two_kp = self.two_kp_fix;
            self.inited = true;
        }

        if ax == 0.0 && ay == 0.0 && az == 0.0 {
            return;
        }

        self.quat_normalize();
        self.quat_calc_dcm();

        let acc_norm = ax * ax + ay * ay + az * az;
        let norm = niyien_fast_inv_sqrt(acc_norm);
        ax *= norm;
        ay *= norm;
        az *= norm;

        let vx = 2.0 * (self.q1q3 - self.q0q2);
        let vy = 2.0 * (self.q0q1 + self.q2q3);
        let vz = self.q0q0 - self.q1q1 - self.q2q2 + self.q3q3;

        self.ex = ay * vz - az * vy;
        self.ey = az * vx - ax * vz;
        self.ez = ax * vy - ay * vx;
        self.dot_e = ax * vx + ay * vy + az * vz;
        self.e_norm = self.ex * self.ex + self.ey * self.ey + self.ez * self.ez;
    }

    fn quaternion(&self) -> [f32; 4] {
        self.q
    }
}

#[derive(Clone, Copy, Debug)]
struct SenseFlowAutoRotationInfo {
    pitch_deg: f32,
    roll_deg: f32,
    pitch_quantized: i32,
    roll_quantized: i32,
    direction: i32,
    output_rotation: i32,
}

fn senseflow_auto_rotation_info_from_quat(
    quat: [f32; 4],
    install_angles: (i32, i32, i32),
) -> Option<SenseFlowAutoRotationInfo> {
    let [w, x, y, z] = quat;
    let norm_sq = w * w + x * x + y * y + z * z;
    if norm_sq <= f32::EPSILON {
        return None;
    }

    let dcm22 = 2.0 * (x * z - w * y);
    let dcm20 = -2.0 * (y * z + w * x);
    let dcm21 = -(1.0 - 2.0 * (x * x + y * y));

    let pitch_deg = dcm21.clamp(-1.0, 1.0).asin() * SENSEFLOW_NIYIEN_RAD2DEG;
    let roll_deg = dcm20.clamp(-1.0, 1.0).asin() * SENSEFLOW_NIYIEN_RAD2DEG;

    let pitch_quantized = if pitch_deg > 45.0 {
        90
    } else if pitch_deg < -45.0 {
        -90
    } else {
        0
    };

    let roll_quantized = if roll_deg > 45.0 {
        90
    } else if roll_deg < -45.0 {
        -90
    } else if dcm22 < -0.35 {
        -180
    } else {
        0
    };

    let mut direction = roll_quantized;
    if install_angles.2 == 90 {
        direction = -pitch_quantized;
    } else if install_angles.2 == -90 {
        direction = pitch_quantized;
    }

    let rotation = (direction - install_angles.1).rem_euclid(360);
    let output_rotation = if rotation < 45 || rotation > 315 {
        0
    } else if rotation < 135 {
        90
    } else if rotation < 225 {
        180
    } else {
        270
    };

    Some(SenseFlowAutoRotationInfo {
        pitch_deg,
        roll_deg,
        pitch_quantized,
        roll_quantized,
        direction,
        output_rotation,
    })
}

fn auto_rotation_from_init_quaternion(
    additional_data: Option<&serde_json::Value>,
) -> Option<SenseFlowAutoRotationInfo> {
    let (w, x, y, z) = extract_init_quaternion(additional_data)?;
    let install_angles = senseflow_install_angles(additional_data);
    senseflow_auto_rotation_info_from_quat([w as f32, x as f32, y as f32, z as f32], install_angles)
}

pub fn compute_auto_rotation(
    additional_data: Option<&serde_json::Value>,
    _raw_imu: &[TimeIMU],
    _duration_ms: f64,
    use_init_quat: bool,
) -> Option<i32> {
    if !use_init_quat {
        return None;
    }
    let info = auto_rotation_from_init_quaternion(additional_data)?;
    log::info!(
        "[auto_rotate niyien header] pitch={:.2} pitch_q={} roll={:.2} roll_q={} direction={} output_rotation={}",
        info.pitch_deg,
        info.pitch_quantized,
        info.roll_deg,
        info.roll_quantized,
        info.direction,
        info.output_rotation
    );
    Some(info.output_rotation)
}

pub fn compute_auto_rotation_for_segment_with_state(
    state: &mut SenseFlowAutoRotationState,
    raw_imu: &[TimeIMU],
    additional_data: Option<&serde_json::Value>,
    job_mounting: Option<[f64; 3]>,
    debug_label: &str,
) -> Option<i32> {
    if raw_imu.is_empty() {
        return None;
    }

    state.reset_like_niyien();

    let gyro_range = senseflow_gyro_range(additional_data);
    let gyro_raw_scale = 32768.0_f32 / gyro_range;
    let first_ts = raw_imu.first().map(|x| x.timestamp_ms).unwrap_or_default();
    let end_ts = first_ts + SENSEFLOW_NIYIEN_INIT_QUAT_WINDOW_MS;
    let resolved_install_angles =
        resolve_senseflow_install_angles(additional_data, job_mounting);

    let mut used_samples = 0usize;
    for sample in raw_imu
        .iter()
        .take_while(|sample| sample.timestamp_ms <= end_ts)
    {
        let (Some(gyro), Some(accl)) = (sample.gyro, sample.accl) else {
            continue;
        };
        state.gyro_update(
            [
                (gyro[0] as f32) * gyro_raw_scale,
                (gyro[1] as f32) * gyro_raw_scale,
                (gyro[2] as f32) * gyro_raw_scale,
            ],
            gyro_range,
        );
        state.acc_update([accl[0] as f32, accl[1] as f32, accl[2] as f32]);
        used_samples += 1;
    }

    if used_samples == 0 {
        return None;
    }

    let info = senseflow_auto_rotation_info_from_quat(
        state.quaternion(),
        resolved_install_angles.angles
    )?;
    log::info!(
        "[auto_rotate niyien segment] file='{}' samples={} pitch={:.2} pitch_q={} roll={:.2} roll_q={} direction={} mounting_source={} install_angles={:?} output_rotation={}",
        debug_label,
        used_samples,
        info.pitch_deg,
        info.pitch_quantized,
        info.roll_deg,
        info.roll_quantized,
        info.direction,
        resolved_install_angles.source.as_str(),
        resolved_install_angles.angles,
        info.output_rotation
    );
    Some(info.output_rotation)
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileLoadOptions {
    pub sample_index: Option<usize>,
    pub project_version: u64,
    /// The video's frame count bounds the per-frame metadata tables, not the motion file's duration.
    #[serde(skip)]
    pub video_frames: Option<usize>,
    #[serde(default)]
    pub header_only: bool,
    #[serde(default)]
    pub time_range_ms: Option<(f64, f64)>,
    /// Deep-match probe only: skip the built-in-gyro arbitration early-exit in
    /// `load_gyro_data` so an external IMU file can be probed against a
    /// `keep_video_gyro` main video. Every other caller must leave this false.
    #[serde(default)]
    pub bypass_builtin_gyro_arbitration: bool,
}

#[cfg(test)]
mod per_frame_rate_tests {
    use super::*;

    #[test]
    fn uniform_sensor_gaps_do_not_reduce_the_reported_sample_rate() {
        let continuous: Vec<f64> = (0..100).map(|i| i as f64).collect();
        let missing: Vec<f64> = (0..100).map(|i| i as f64 + if i >= 50 { 40.0 } else { 0.0 }).collect();
        assert_eq!(GyroSource::readings_per_second(continuous.iter().copied()), GyroSource::readings_per_second(missing.iter().copied()));
        let jittered = [0.0, 1.1, 2.0, 3.2, 9.0, 10.0];
        let expected = 6.0 / (10.0 * 7.0 / 6.0 / 1000.0);
        assert!((GyroSource::readings_per_second(jittered.into_iter()) - expected).abs() < 1e-9);
    }

    #[test]
    fn cancelling_a_parse_does_not_cache_its_partial_metadata() {
        struct CancelOnRead {
            stream: std::io::Cursor<Vec<u8>>,
            cancel: Arc<AtomicBool>,
        }
        impl Read for CancelOnRead {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let count = self.stream.read(bytes)?;
                self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(count)
            }
        }
        impl Seek for CancelOnRead {
            fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> { self.stream.seek(pos) }
        }
        let data = b"GYROFLOW IMU LOG\nversion,1.3\ntscale,0.001\ngscale,1\nascale,1\nt,gx,gy,gz,ax,ay,az\n0,0,0,0,0,0,1\n1,0,0,0,0,0,1\n2,0,0,0,0,0,1\n".to_vec();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut stream = CancelOnRead { stream: std::io::Cursor::new(data.clone()), cancel: cancel.clone() };
        let path = "cancelled-per-frame-fixture.gcsv";
        let result = GyroSource::parse_telemetry_file(&mut stream, data.len(), path, &Default::default(), (1920, 1080), 30.0, |_| (), cancel.clone());
        assert!(matches!(result, Err(crate::GyroflowCoreError::IOError(ref e)) if e.kind() == std::io::ErrorKind::Interrupted));
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        let metadata = GyroSource::parse_telemetry_file(&mut std::io::Cursor::new(data.clone()), data.len(), path, &Default::default(), (1920, 1080), 30.0, |_| (), cancel).unwrap();
        assert_eq!(metadata.raw_imu.len(), 3);
    }
}

pub fn get_camera_db_path() -> Option<String> {
    // 1. Updated package in writable app data directory (lens hot-update bundle)
    if let Some(path) = crate::distribution::resolve_package_subdir("lens", "camera_db") {
        return Some(path.to_string_lossy().into_owned());
    }
    // 2. Bundled with the executable / app bundle
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // 2a. Windows / Linux: camera_db sitting next to the executable
            let p = dir.join("camera_db");
            if p.is_dir() {
                return Some(p.to_string_lossy().into_owned());
            }
            // 2b. macOS .app bundle: Contents/MacOS/Gyroflow -> ../Resources/camera_db
            let mac_p = dir.join("../Resources/camera_db");
            if mac_p.is_dir() {
                return Some(mac_p.to_string_lossy().into_owned());
            }
            // 2c. Dev layout: target/debug|release/camera_db copied by build.rs via resources/
            let resources_p = dir.join("resources/camera_db");
            if resources_p.is_dir() {
                return Some(resources_p.to_string_lossy().into_owned());
            }
        }
    }
    // 3. build.rs populated snapshot in the repo's resources/ directory (development)
    let build_snapshot =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/camera_db");
    if build_snapshot.is_dir() {
        return Some(build_snapshot.to_string_lossy().into_owned());
    }
    // 4. Legacy: telemetry-parser sibling checkout (historical fallback)
    let dev_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../telemetry-parser/camera_db");
    if dev_path.is_dir() {
        return Some(dev_path.to_string_lossy().into_owned());
    }
    None
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct GyroSource {
    pub file_load_options: FileLoadOptions,

    pub duration_ms: f64,
    /// The video clock stays fixed when loading a longer or shorter external motion log.
    #[serde(skip)]
    video_duration_ms: f64,

    raw_imu: Vec<TimeIMU>,

    pub imu_transforms: IMUTransforms,

    pub integration_method: usize,

    pub quaternions: TimeQuat,
    pub smoothed_quaternions: TimeQuat,

    pub use_gravity_vectors: bool,
    pub horizon_lock_integration_method: i32,

    pub max_angles: (f64, f64, f64), // (pitch, yaw, roll) in deg

    pub smoothing_status: serde_json::Value,

    pub prevent_recompute: bool,

    pub file_metadata: ReadOnlyFileMetadata, // Once this is set, it's never modified

    offsets: BTreeMap<i64, f64>, // <microseconds timestamp, offset in milliseconds>
    offsets_linear: BTreeMap<i64, f64>, // <microseconds timestamp, offset in milliseconds> - linear fit
    offsets_adjusted: BTreeMap<i64, f64>, // <timestamp + offset, offset>

    pub file_url: String,
    /// The motion file was loaded as the video's metadata, including its frame timing.
    #[serde(default)]
    pub all_metadata: bool,

    /// Correction measured from the video, composed onto `quaternions` at the end of `integrate`
    #[serde(default)]
    pub optical_correction: Option<OpticalCorrection>,
    /// Whether the last `integrate` applied it: an enabled one that doesn't match the quaternions is stale
    #[serde(skip)]
    pub optical_correction_applied: bool,
    /// `optical_correction::checksum` of the quaternions the last `integrate` composed it onto, or would have
    #[serde(skip)]
    pub optical_uncorrected_checksum: u64,
    /// The context the correction applies in: what `optical_analysis::context_checksum` makes of the current sync, lens
    /// and frame timing. Kept up to date by `StabilizationManager::refresh_optical_correction`
    #[serde(skip)]
    pub optical_context: u64,
    /// The file's own motion data and sync points, set aside while the motion comes from the video instead, see
    /// `set_ignore_file_motion`
    #[serde(skip)]
    ignored_motion: Option<Arc<(FileMotion, BTreeMap<i64, f64>)>>,
    #[serde(skip)]
    pub optical_translation: Option<OpticalTranslation>,
    #[serde(skip)]
    pub optical_stab: Option<OpticalStabReconstruction>,
    /// The residual rotation of a file with motion data, composed after the reconstruction table, see
    /// `optical_residual`
    #[serde(skip)]
    pub optical_residual: Option<OpticalResidualRotation>,
}

impl GyroSource {
    pub fn new() -> Self {
        Self {
            integration_method: 2, // VQF
            use_gravity_vectors: false,
            horizon_lock_integration_method: 1, // VQF
            ..Default::default()
        }
    }

    pub fn has_motion(&self) -> bool {
        self.file_metadata.read().has_motion()
    }

    /// Sets the file's own motion data aside, and its sync points with it, so the motion comes from the video instead:
    /// "Analyze image optically" then measures all of it, as for a file without any. For motion data too broken to
    /// correct. Meanwhile everything reading motion data sees a file without any; the lens, the frame timing and the
    /// rest of the metadata stay. False brings them back. Returns whether anything changed
    pub fn set_ignore_file_motion(&mut self, ignore: bool) -> bool {
        if ignore == self.ignored_motion.is_some() { return false; }
        if ignore {
            let motion = self.file_metadata.take_motion();
            let offsets = std::mem::take(&mut self.offsets);
            self.clear_offsets();
            self.ignored_motion = Some(Arc::new((motion, offsets)));
            // Empty integrator results preserve old quaternions here; the ignored motion must not survive.
            self.quaternions.clear();
            self.smoothed_quaternions.clear();
        } else if let Some(ignored) = self.ignored_motion.take() {
            let (motion, offsets) = Arc::unwrap_or_clone(ignored);
            self.file_metadata.restore_motion(motion);
            self.set_offsets(offsets);
        }
        self.apply_transforms();
        true
    }
    pub fn ignores_file_motion(&self) -> bool {
        self.ignored_motion.is_some()
    }
    /// The sync points that belong to the file's motion data, also while it's set aside
    pub fn file_offsets(&self) -> &BTreeMap<i64, f64> {
        self.ignored_motion.as_ref().map(|x| &x.1).unwrap_or(&self.offsets)
    }
    /// The file's metadata with its motion data, when that's set aside (None otherwise: `file_metadata` has it)
    pub fn file_metadata_with_ignored_motion(&self) -> Option<FileMetadata> {
        self.ignored_motion.as_ref().map(|x| self.file_metadata.with_motion(&x.0))
    }

    /// Replaces the correction; the caller is responsible for reintegrating afterward.
    pub fn set_optical_correction(&mut self, correction: Option<OpticalCorrection>) {
        if self.optical_correction.as_ref().is_some_and(|c| !c.video_base.is_empty())
            && !self.file_metadata.read().has_motion()
        {
            // These quaternions came entirely from the correction being replaced.
            self.quaternions.clear();
            self.smoothed_quaternions.clear();
        }
        self.optical_correction = correction;
    }

    pub fn set_use_gravity_vectors(&mut self, v: bool) {
        if self.use_gravity_vectors != v {
            self.use_gravity_vectors = v;
            self.integrate();
        }
        self.use_gravity_vectors = v;
    }

    pub fn set_horizon_lock_integration_method(&mut self, v: i32) {
        if self.horizon_lock_integration_method != v {
            self.horizon_lock_integration_method = v;
            self.integrate();
        }
        self.horizon_lock_integration_method = v;
    }

    pub fn init_from_params(&mut self, stabilization_params: &StabilizationParams) {
        self.video_duration_ms = stabilization_params.get_scaled_duration_ms();
        self.duration_ms = self.video_duration_ms;
    }

    /// Trim all IMU data and quaternions to the given time range [start_us, end_us].
    /// Timestamps are in microseconds. If start > end, all data is cleared.
    pub fn trim_to_time_range(&mut self, start_us: i64, end_us: i64) {
        if start_us > end_us {
            self.raw_imu.clear();
            self.quaternions.clear();
            self.smoothed_quaternions.clear();
            self.duration_ms = 0.0;
            return;
        }

        let start_ms = start_us as f64 / 1000.0;
        let end_ms = end_us as f64 / 1000.0;

        // Filter raw_imu (timestamp_ms is f64, convert bounds to ms)
        self.raw_imu
            .retain(|sample| sample.timestamp_ms >= start_ms && sample.timestamp_ms <= end_ms);

        // Rebuild quaternions from BTreeMap range (keys are in microseconds)
        self.quaternions = self
            .quaternions
            .range(start_us..=end_us)
            .map(|(&k, &v)| (k, v))
            .collect();

        self.smoothed_quaternions = self
            .smoothed_quaternions
            .range(start_us..=end_us)
            .map(|(&k, &v)| (k, v))
            .collect();

        // Also trim file_metadata so that recompute/integrate won't restore untrimmed data
        {
            let mut fm = self.file_metadata.write();
            fm.raw_imu
                .retain(|sample| sample.timestamp_ms >= start_ms && sample.timestamp_ms <= end_ms);
            fm.quaternions = fm
                .quaternions
                .range(start_us..=end_us)
                .map(|(&k, &v)| (k, v))
                .collect();
            if let Some(ref mut gv) = fm.gravity_vectors {
                *gv = gv.range(start_us..=end_us).map(|(&k, &v)| (k, v)).collect();
            }
        }

        // Update duration
        self.duration_ms = end_ms - start_ms;
    }

    pub fn parse_telemetry_file<T: Read + Seek, P: AsRef<std::path::Path>, F: Fn(f64)>(
        stream: &mut T,
        filesize: usize,
        path: P,
        options: &FileLoadOptions,
        size: (usize, usize),
        fps: f64,
        progress_cb: F,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<FileMetadata, crate::GyroflowCoreError> {
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Telemetry loading cancelled").into());
        }
        let t_total = std::time::Instant::now();
        // path comes from QML/QUrl callers as a file:// URL (sometimes percent-
        // encoded, sometimes not). Normalize to a native filesystem path so the
        // same file always hits the same cache slot, and so std::fs::metadata
        // can resolve mtime for invalidation when the file is overwritten.
        let path_str = path.as_ref().to_string_lossy().to_string();
        let native_path = crate::filesystem::url_to_path(&path_str);
        let mtime = std::fs::metadata(&native_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Include the active `lens` package version so a runtime lens hot-update
        // (which can change camera_db model recognition) invalidates stale
        // telemetry cache entries for the same file on the next parse.
        let lens_pkg_version = crate::distribution::installed_package_version("lens");
        let sidecar_tag = sidecar_jsonl_cache_tag(&native_path);
        let key = format!(
            "{}|{}|{}|{}|{options:?}|{size:?}|{fps}|{lens_pkg_version}",
            native_path, mtime, filesize, sidecar_tag
        );
        log::info!(
            "[parse_telemetry] begin path='{}' filesize={} mtime={} header_only={} time_range_ms={:?} size={:?} fps={:.6}",
            native_path,
            filesize,
            mtime,
            options.header_only,
            options.time_range_ms,
            size,
            fps
        );
        static CACHE: RwLock<BTreeMap<String, FileMetadata>> = RwLock::new(BTreeMap::new());
        {
            let cache = CACHE.read();
            if let Some(md) = cache.get(&key) {
                log::info!(
                    "[parse_telemetry] cache hit: {} (mtime={}, elapsed_ms={:.1})",
                    native_path,
                    mtime,
                    t_total.elapsed().as_secs_f64() * 1000.0
                );
                return Ok(md.clone());
            }
        }

        let camera_db_path = crate::gyro_source::get_camera_db_path();
        log::info!("camera_db_path: {:?}", camera_db_path);
        let tpoptions = InputOptions {
            blackbox_gyro_only: true,
            tag_blacklist: [
                TagFilter::EntireGroup(GroupId::UnknownGroup(0xf000)),
                TagFilter::EntireGroup(GroupId::UnknownGroup(0x0)),
            ]
            .into(),
            camera_db_path,
            header_only: options.header_only,
            time_range_ms: options.time_range_ms,
            // Image sequences (CinemaDNG) carry no fps in the frame itself; the
            // fps-segmented camera_db tables (readout) need the sequence fps we
            // already know. Lookup-only on the parser side, no FrameRate tag.
            video_fps: (fps > 0.0).then_some(fps),
            ..Default::default()
        };
        let t_input = std::time::Instant::now();
        log::info!(
            "[parse_telemetry:input] begin path='{}' header_only={} time_range_ms={:?}",
            native_path,
            options.header_only,
            options.time_range_ms
        );
        let input_result = Input::from_stream_with_options(
            stream,
            filesize,
            &path,
            progress_cb,
            cancel_flag.clone(),
            tpoptions,
        );
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Telemetry loading cancelled").into());
        }
        let mut input = match input_result {
            Ok(input) => {
                log::info!(
                    "[parse_telemetry:input] end path='{}' elapsed_ms={:.1} camera_type='{}' camera_model={:?} samples={}",
                    native_path,
                    t_input.elapsed().as_secs_f64() * 1000.0,
                    input.camera_type(),
                    input.camera_model(),
                    input.samples.as_ref().map(|s| s.len()).unwrap_or_default()
                );
                input
            }
            Err(e) => {
                log::warn!(
                    "[parse_telemetry:input] error path='{}' elapsed_ms={:.1} error={}",
                    native_path,
                    t_input.elapsed().as_secs_f64() * 1000.0,
                    e
                );
                return Err(e.into());
            }
        };

        let camera_identifier =
            CameraIdentifier::from_telemetry_parser(&input, size.0, size.1, fps).ok();
        let is_gyroflow_proto = is_gyroflow_proto_parser_name(input.parser_name());
        let crm_proxy_scale = if is_gyroflow_proto { None } else { canon::cmt_proxy_scale(&input, size) };
        if let Some((pixel_scale, readout_scale)) = crm_proxy_scale {
            log::info!(target: "video.load", "Canon CMT proxy: size={size:?} pixel_scale={pixel_scale:.6} readout_canvas_scale={readout_scale:.6}");
        }
        // How the video shows the frame the file states its pixel quantities in, for the clip's readout time
        let mut video_mapping = None;
        let mut frame_readout_direction_tag = None;

        let mut detected_source = input.camera_type();
        if let Some(m) = input.camera_model() {
            detected_source.push(' ');
            detected_source.push_str(m);
        }

        // C1: classify RED bodies — Komodo / Komodo-X are the only RED models
        // whose internal IMU we trust. Identification only here; C2/C3 will
        // act on the flag (clear non-Komodo IMU, prefer Komodo IMU over external).
        let is_komodo = input.camera_type() == "RED"
            && input
                .camera_model()
                .map(|m| m.starts_with("KOMODO"))
                .unwrap_or(false);
        if input.camera_type() == "RED" {
            log::info!(
                "[red_classify] type={} model={:?} is_komodo={}",
                input.camera_type(),
                input.camera_model(),
                is_komodo
            );
        }

        let mut imu_orientation = None;
        let mut quaternions = TimeQuat::default();
        let mut gravity_vectors: Option<TimeVec> = None;
        let mut image_orientations = None;
        let mut lens_profile = None;
        let mut frame_rate = None;
        let mut record_frame_rate = None;
        let mut digital_zoom = None;
        let mut lens_positions = BTreeMap::new();
        let mut lens_params = BTreeMap::new();
        let mut unit_pixel_focal_length = None;
        let mut additional_data = serde_json::Value::Object(serde_json::Map::new());

        if input.camera_type() == "BlackBox" {
            if let Some(ref mut samples) = input.samples {
                let mut usable_logs = Vec::new();
                for info in samples.iter() {
                    log::info!(
                        "Blackbox log #{}: Timestamp {:.3} | Duration {:.3} | Data: {}",
                        info.sample_index + 1,
                        info.timestamp_ms / 1000.0,
                        info.duration_ms / 1000.0,
                        info.tag_map.is_some()
                    );
                    if info.tag_map.is_some() && info.duration_ms > 0.0 {
                        usable_logs.push(serde_json::Value::String(format!(
                            "{};{};{}",
                            info.sample_index, info.timestamp_ms, info.duration_ms
                        )));
                    }
                }
                if let Some(requested_index) = options.sample_index {
                    samples.retain(|x| x.sample_index as usize == requested_index);
                }
                additional_data.as_object_mut().unwrap().insert(
                    "usable_logs".to_owned(),
                    serde_json::Value::Array(usable_logs),
                );
            }
        }

        // Get IMU orientation and quaternions
        if let Some(ref samples) = input.samples {
            let mut quats = TimeQuat::new();
            let mut grav = Vec::<Vector3<f64>>::new();
            let mut iori_map = TimeQuat::new();
            let mut iori = Vec::<Quat64>::new();
            let mut crop_score = Vec::<f64>::new();
            let mut grav_is_usable = false;
            let mut lens_info = LensParams::default();
            for info in samples {
                let timestamp_us = (info.timestamp_ms * 1000.0).round() as i64;
                if let Some(ref tag_map) = info.tag_map {
                    let frame_mapping = FrameMapping::of(tag_map, size);
                    if let FrameMapping::Mapped { .. } = frame_mapping {
                        video_mapping.get_or_insert(frame_mapping);
                    }
                    if let Some(map) = tag_map.get(&GroupId::Quaternion) {
                        if let Some(arr) =
                            map.get_t(TagId::Data) as Option<&Vec<TimeQuaternion<f64>>>
                        {
                            for v in arr {
                                quats.insert(
                                    (v.t * 1000.0) as i64,
                                    Quat64::from_quaternion(Quaternion::from_parts(
                                        v.v.w,
                                        Vector3::new(v.v.x, v.v.y, v.v.z),
                                    )),
                                );
                            }
                        }
                    }
                    if let Some(im) = tag_map.get(&GroupId::Imager) {
                        if let Some(estimated) = im.get_t(TagId::Custom("readout_estimated".into())) as Option<&bool> {
                            additional_data["readout_estimated"] = (*estimated).into();
                        }
                        if input.camera_type() == "RED" {
                            lens_info.capture_area_size = Some((size.0 as f32, size.1 as f32));
                        }
                        if let Some(v) = im.get_t(TagId::FrameReadoutDirection) as Option<&i32> {
                            frame_readout_direction_tag = Some(*v);
                        }
                        if let Some(v) = im.get_t(TagId::PixelPitch) as Option<&(u32, u32)> {
                            lens_info.pixel_pitch = Some(*v);
                        }
                        // The sensor area the video shows: the frame's, unless the video is the file's other picture
                        let capture_origin = (im.get_t(TagId::CaptureAreaOrigin) as Option<&(f32, f32)>).copied();
                        if let Some(v) = im.get_t(TagId::CaptureAreaSize) as Option<&(f32, f32)> {
                            let (origin, area) = frame_mapping.capture_area(capture_origin.unwrap_or_default(), *v);
                            lens_info.capture_area_size = Some(area);
                            if capture_origin.is_some() {
                                lens_info.capture_area_origin = Some(origin);
                            }
                            // The Gyroflow protobuf's readout time is that of the rows it shows (`gyroflow.proto`,
                            // and the clip's readout time is turned into the video's rows' below), not the sensor's.
                            if is_gyroflow_proto {
                                lens_info.readout_span_rows = Some(area.1);
                            }
                        } else if let Some(v) = capture_origin {
                            lens_info.capture_area_origin = Some(v);
                        }
                        if let Some(v) = im.get_t(TagId::SensorSizePixels) as Option<&(u32, u32)> {
                            lens_info.sensor_size_px = Some(*v);
                        }
                        if let Some(w) = im.get_t(TagId::PixelWidth) as Option<&u32> {
                            if let Some(h) = im.get_t(TagId::PixelHeight) as Option<&u32> {
                                lens_info.capture_area_origin = Some((0.0, 0.0));
                                lens_info.sensor_size_px = Some((*w, *h));
                                lens_info.capture_area_size = Some((*w as f32, *h as f32));

                                if let Some(def) = tag_map.get(&GroupId::Default) {
                                    if let Some(sw) = def.get_t(TagId::SensorWidth) as Option<&f32>
                                    {
                                        if let Some(sh) =
                                            def.get_t(TagId::SensorHeight) as Option<&f32>
                                        {
                                            lens_info.pixel_pitch = Some((
                                                (*sw * 1000000.0 / *w as f32).round() as u32,
                                                (*sh * 1000000.0 / *h as f32).round() as u32,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(map) = tag_map.get(&GroupId::Lens) {
                        if let Some(v) = map.get_t(TagId::Data) as Option<&serde_json::Value> {
                            lens_profile = Some(v.clone());
                        }
                        if let Some(v) = map.get_t(TagId::Name) as Option<&String> {
                            lens_profile = Some(serde_json::Value::String(v.clone()));
                        }
                        if let Some(v) = map.get_t(TagId::FocalLength) as Option<&f32> {
                            if *v > 5.0 || is_gyroflow_proto {
                                lens_positions.insert(timestamp_us, *v as f64);
                                lens_info.focal_length = Some(*v);
                            }
                        }
                        if let Some(v) = map.get_t(TagId::FocusDistance) as Option<&f32> {
                            lens_info.focus_distance = Some(*v);
                        }
                        if let Some(v) = map.get_t(TagId::IrisFStop) as Option<&f32> {
                            lens_info.iris_fstop = Some( *v);
                        }
                        if let Some(v) = map.get_t(TagId::IrisTStop) as Option<&f32> {
                            lens_info.iris_tstop = Some(*v);
                        }
                        if let Some(v) = map.get_t(TagId::ZoomRingPosition) as Option<&f32> {
                            lens_info.zoom_ring_position = Some(*v);
                        }
                        // The frame's pixel quantities in the video's pixels (`FrameMapping`), preserving CMT proxy scaling on `AsIs`.
                        let (pfl_scale, pfl_valid) = match frame_mapping {
                            FrameMapping::AsIs => (crm_proxy_scale.map_or(1.0, |s| s.0 as f32), true),
                            FrameMapping::Mapped { .. } => (frame_mapping.scale() as f32, true),
                            FrameMapping::Unusable => (1.0, false),
                        };
                        if !pfl_valid {
                            lens_info.pixel_focal_length = None;
                        }
                        if let Some(v) = map.get_t(TagId::PixelFocalLength) as Option<&(f32, f32)> {
                            if pfl_valid {
                                lens_info.pixel_focal_length =
                                    Some((v.0 * pfl_scale, v.1 * pfl_scale));
                            }
                        }
                        if let Some(v) = map.get_t(TagId::PixelFocalLength) as Option<&f32> {
                            if pfl_valid && (*v > 5.0 || is_gyroflow_proto) {
                                lens_info.pixel_focal_length =
                                    Some((*v * pfl_scale, *v * pfl_scale));
                            }
                        }
                        if let Some(v) = map.get_t(TagId::PixelFocalLength) as Option<&Vec<f32>> {
                            match v.as_slice() {
                                [fx] if pfl_valid && (*fx > 5.0 || is_gyroflow_proto) => {
                                    lens_info.pixel_focal_length = Some((*fx * pfl_scale, *fx * pfl_scale))
                                }
                                [fx, fy, ..] if pfl_valid && ((*fx > 5.0 && *fy > 5.0) || is_gyroflow_proto) => {
                                    lens_info.pixel_focal_length =
                                        Some((*fx * pfl_scale, *fy * pfl_scale))
                                }
                                _ => {
                                }
                            }
                        }
                        if let Some(v) = map.get_t(TagId::PrincipalPoint) as Option<&(f32, f32)> {
                            lens_info.principal_point = Some(frame_mapping.point(*v));
                        } else if pfl_valid && map.contains_key(&TagId::PixelFocalLength) {
                            // Left out where it's the frame's centre, which isn't the video's when the video is the other picture
                            if let Some(v) = frame_mapping.default_principal_point() {
                                lens_info.principal_point = Some(v);
                            }
                        }
                        // Per-frame distortion coefficients for gyroflow.proto GenericPolynomial
                        if let Some(v) = map.get_t(TagId::DistortionCoefficients) as Option<&Vec<f64>> {
                            if !v.is_empty() {
                                lens_info.distortion_coefficients = v.clone();
                            }
                        }
                        if let Some(v) = map.get_t(TagId::Custom("unit_pixel_focal_length".into()))
                            as Option<&f64>
                        {
                            unit_pixel_focal_length = Some(*v * crm_proxy_scale.map_or(1.0, |s| s.0));
                        }
                    }
                    if lens_info.focal_length.is_none() {
                        if let Some(md) = tag_map.get(&GroupId::Custom("LensDistortion".into())) {
                            if let Some(v) = md.get_t(TagId::Data) as Option<&serde_json::Value> {
                                // lens.focal_length = v.get("focal_length_nm").and_then(|x| x.as_f64()).map(|x| (x / 1000000.0) as f32);
                                let focal_length_nm = v
                                    .get("focal_length_nm")
                                    .and_then(|x| x.as_f64())
                                    .unwrap_or_default();
                                let effective_sensor_height_nm = v
                                    .get("effective_sensor_height_nm")
                                    .and_then(|x| x.as_f64())
                                    .unwrap_or(1.0);

                                let focal_length_mm = focal_length_nm / 1_000_000.0;
                                let pixel_focal_length = if focal_length_mm > 5.0
                                    && effective_sensor_height_nm > 0.0
                                {
                                    ((focal_length_nm / effective_sensor_height_nm)
                                        * size.1 as f64) as f32
                                } else {
                                    0.0
                                };
                                if pixel_focal_length > 5.0 {
                                    lens_info.pixel_focal_length = Some((pixel_focal_length, pixel_focal_length));
                                }
                            }
                        }
                    }
                    if lens_info.has_descriptive_data()
                        || lens_info.has_projection_data()
                    {
                        lens_params.insert(timestamp_us, lens_info.clone());
                    }

                    if let Some(map) = tag_map.get(&GroupId::Default) {
                        if let Some(v) = map.get_t(TagId::FrameRate) as Option<&f64> {
                            frame_rate = Some(*v);
                        }
                        if let Some(v) = map.get_t(TagId::RecordFrameRate) as Option<&f64> {
                            record_frame_rate = Some(*v);
                        }
                        if let Some(v) = map.get_t(TagId::ImageStabilizer) as Option<&bool> {
                            additional_data.as_object_mut().map(|o| {
                                o.insert("image_stabilizer".to_owned(), serde_json::Value::Bool(*v))
                            });
                        }
                        if let Some(v) = map.get_t(TagId::Metadata) as Option<&serde_json::Value> {
                            crate::util::merge_json(&mut additional_data, v);
                        }
                    }
                    if let Some(map) = tag_map.get(&GroupId::Custom("FovAdaptationScore".into())) {
                        if let Some(v) = map.get_t(TagId::Data) as Option<&Vec<f32>> {
                            for v in v {
                                crop_score.push(*v as f64);
                            }
                        }
                    }
                    if let Some(map) = tag_map.get(&GroupId::Default) {
                        if let Some(v) =
                            map.get_t(TagId::Unknown(0x445a5354 /*DZST*/)) as Option<&u32>
                        {
                            if *v != 0 {
                                let max = *(map.get_t(TagId::Unknown(0x445a4d58 /*DZMX*/))
                                    as Option<&f32>)
                                    .unwrap_or(&1.4)
                                    as f64;
                                digital_zoom = Some(1.0 + (*v as f64 / 100.0) * (max - 1.0));
                            }
                        }
                    }
                    if let Some(map) = tag_map.get(&GroupId::GravityVector) {
                        let scale =
                            *(map.get_t(TagId::Scale) as Option<&i16>).unwrap_or(&32767) as f64;
                        if scale > 0.0 {
                            if let Some(arr) = map.get_t(TagId::Data)
                                as Option<&Vec<telemetry_parser::tags_impl::Vector3<i16>>>
                            {
                                for v in arr {
                                    if v.x != 0 || v.y != 0 || v.z != 0 {
                                        grav_is_usable = true;
                                    }
                                    grav.push(Vector3::new(
                                        v.x as f64 / scale,
                                        v.y as f64 / scale,
                                        v.z as f64 / scale,
                                    ));
                                }
                            }
                        }
                    }
                    if let Some(map) = tag_map.get(&GroupId::Gyroscope) {
                        let mut io = match map.get_t(TagId::Orientation) as Option<&String> {
                            Some(v) if v.len() == 3 => v.clone(),
                            _ => "XYZ".into(),
                        };
                        io = input.normalize_imu_orientation(io);
                        imu_orientation = Some(io);
                    }
                    if let Some(map) = tag_map.get(&GroupId::ImageOrientation) {
                        let scale =
                            *(map.get_t(TagId::Scale) as Option<&i16>).unwrap_or(&32767) as f64;
                        if let Some(arr) = map.get_t(TagId::Data)
                            as Option<&Vec<telemetry_parser::tags_impl::Quaternion<i16>>>
                        {
                            for v in arr.iter() {
                                iori.push(Quat64::from_quaternion(
                                    nalgebra::Quaternion::<f64>::from_vector(Vector4::new(
                                        v.x as f64 / scale,
                                        v.y as f64 / scale,
                                        v.z as f64 / scale,
                                        v.w as f64 / scale,
                                    )),
                                ));
                            }
                        }
                    }
                    let additional_data = additional_data.as_object_mut().unwrap();
                    if !additional_data.contains_key("recording_settings") {
                        let mut settings = serde_json::Map::new();
                        if let Some(map) = tag_map.get(&GroupId::Exposure) {
                            if let Some(v) = map.get(&TagId::ShutterAngle) {
                                settings.insert(
                                    String::from("Shutter angle"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::ShutterSpeed) {
                                settings.insert(
                                    String::from("Shutter speed"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::AutoExposureMode) {
                                settings
                                    .insert(String::from("Exposure"), v.value.to_string().into());
                            }
                            if let Some(v) = map.get(&TagId::Custom("ISOValue3".into())) {
                                settings.insert(String::from("ISO"), v.value.to_string().into());
                            } else if let Some(v) = map.get(&TagId::ISOValue) {
                                settings.insert(String::from("ISO"), v.value.to_string().into());
                            }
                        }
                        if let Some(map) = tag_map.get(&GroupId::Colors) {
                            if let Some(v) = map.get(&TagId::ColorPrimaries) {
                                settings.insert(
                                    String::from("Color primaries"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::CaptureGammaEquation) {
                                settings.insert(
                                    String::from("Gamma equation"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::AutoWBMode) {
                                settings.insert(
                                    String::from("White balance mode"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::WhiteBalance) {
                                settings.insert(
                                    String::from("White balance"),
                                    v.value.to_string().into(),
                                );
                            }
                        }
                        if let Some(map) = tag_map.get(&GroupId::Lens) {
                            if let Some(v) = map.get(&TagId::IrisTStop) {
                                settings.insert(String::from("Iris"), v.value.to_string().into());
                            } else if let Some(v) = map.get(&TagId::IrisFStop) {
                                settings.insert(String::from("Iris"), v.value.to_string().into());
                            }
                            if let Some(v) = map.get(&TagId::FocalLength) {
                                settings.insert(
                                    String::from("Focal length"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::LensZoom35mm) {
                                settings.insert(
                                    String::from("Focal length (35mm equivalent)"),
                                    v.value.to_string().into(),
                                );
                            }
                            if let Some(v) = map.get(&TagId::FocusDistance) {
                                settings.insert(
                                    String::from("Focus distance"),
                                    v.value.to_string().into(),
                                );
                            }
                        }
                        if let Some(map) = tag_map.get(&GroupId::Autofocus) {
                            if let Some(v) = map.get(&TagId::AutoFocusMode) {
                                settings
                                    .insert(String::from("Focus mode"), v.value.to_string().into());
                            }
                        }
                        if !settings.is_empty() {
                            additional_data.insert(
                                "recording_settings".to_owned(),
                                serde_json::Value::Object(settings),
                            );
                        }
                    }
                }
            }

            if !grav_is_usable {
                grav.clear();
            }

            for ((ts, _quat), iori) in zip(&quats, &iori) {
                iori_map.insert(*ts, *iori);
            }
            if !iori_map.is_empty() {
                image_orientations = Some(iori_map);
            }

            if !quats.is_empty() {
                if !grav.is_empty() && grav.len() == quats.len() {
                    if grav.len() == iori.len() {
                        for (g, q) in grav.iter_mut().zip(iori.iter()) {
                            *g = (*q) * (*g);
                        }
                    }

                    gravity_vectors = Some(quats.keys().copied().zip(grav.into_iter()).collect());
                }

                if lens_positions.is_empty()
                    && !crop_score.is_empty()
                    && crop_score.len() == quats.len()
                {
                    lens_positions = quats
                        .iter()
                        .zip(crop_score.iter())
                        .map(|((ts, _), crop)| (*ts, *crop))
                        .collect();
                }

                quaternions = quats;
            }
        }

        let mut raw_imu =
            util::normalized_imu_interpolated(&input, Some("XYZ".into())).unwrap_or_default();

        if input.camera_type() == "Sony" && !is_gyroflow_proto {
            if let Some(samples) = input.samples.as_ref() {
                let calibrated = sony::calibrate_gyro_from_packets(&mut raw_imu, samples);
                if calibrated > 0 {
                    log::debug!(target: "gyro", "Sony factory zero-rate offset applied to {calibrated} gyro samples");
                }
            }
        }

        // Sony: the metadata packets carry the gyro timing (offset and rate per frame), use it instead of a uniform spacing
        let sony_packet_timed = input.camera_type() == "Sony"
            && !is_gyroflow_proto
            && input
                .samples
                .as_ref()
                .map(|s| sony::retime_imu_from_packets(&mut raw_imu, s))
                .unwrap_or(false);
        if sony_packet_timed {
            log::debug!("Sony gyro samples re-timed from the metadata packets");
        }

        if (input.camera_type() == "RED" || input.camera_type() == "RED RAW")
            && !is_gyroflow_proto
            && options.project_version > 0
            && options.project_version < 4
        {
            // Legacy gyro offset
            let mut first_timestamp = None;
            log::debug!("Legacy project, removing new RED gyro offset");
            for x in raw_imu.iter_mut() {
                if first_timestamp.is_none() {
                    first_timestamp = Some(x.timestamp_ms);
                }
                x.timestamp_ms -= first_timestamp.unwrap();
            }
        }
        let mut has_accurate_timestamps = input.has_accurate_timestamps();
        if let serde_json::Value::Object(o) = &mut additional_data {
            match o.get("has_accurate_timestamps") {
                Some(serde_json::Value::String(x)) => {
                    if x == "true" || x == "1" {
                        has_accurate_timestamps = true;
                    }
                }
                Some(serde_json::Value::Bool(x)) => {
                    if *x {
                        has_accurate_timestamps = true;
                    }
                }
                _ => {}
            }
            o.remove("has_accurate_timestamps");
        }

        let fr = input.frame_readout_time().unwrap_or_default();
        let frame_readout_time = if fr != 0.0 {
            Some(if fr.abs() > 10000.0 {
                fr.abs() - 10000.0
            } else {
                fr.abs()
            })
        } else {
            None
        };

        // Extract creation date/timezone from telemetry
        let mut creation_date = None;
        let mut timezone_offset = None;
        let mut creation_date_utc = None;
        // SMPTE timecode ("HH:MM:SS:FF"), currently only from CinemaDNG's 0xC763.
        // A time of day with NO DATE and NO TIMEZONE - keep it separate from the
        // creation-date fields rather than letting it masquerade as one.
        let mut timecode = None;
        if let Some(ref mut samples) = input.samples {
            if let Some(info) = samples.first() {
                if let Some(ref tag_map) = info.tag_map {
                    if let Some(map) = tag_map.get(&GroupId::Default) {
                        if let Some(v) = map.get_t(TagId::CreationDate) as Option<&String> {
                            creation_date = Some(v.clone());
                        }
                        if let Some(v) = map.get_t(TagId::TimeZoneOffset) as Option<&String> {
                            timezone_offset = Some(v.clone());
                        }
                        if let Some(v) = map.get_t(TagId::CreationDateUtc) as Option<&String> {
                            creation_date_utc = Some(v.clone());
                        }
                        if let Some(v) = map.get_t(TagId::Custom("timecode".into())) as Option<&String> {
                            timecode = Some(v.clone());
                        }
                    }
                }
            }
        }

        let frame_readout_direction = match frame_readout_direction_tag {
            Some(v) => ReadoutDirection::from(v),
            None => if fr < 0.0 {
                if fr.abs() > 10000.0 {
                    ReadoutDirection::RightToLeft
                } else {
                    ReadoutDirection::BottomToTop
                }
            } else {
                if fr.abs() > 10000.0 {
                    ReadoutDirection::LeftToRight
                } else {
                    ReadoutDirection::TopToBottom
                }
            },
        };
        // The Gyroflow protobuf's readout time is its frame's rows': a video showing more or fewer of them (the file's
        // other picture) takes their time.
        let frame_readout_time = match video_mapping {
            Some(m) if is_gyroflow_proto => {
                frame_readout_time.map(|x| x * m.readout_extent(frame_readout_direction))
            }
            _ => frame_readout_time,
        };

        let mut md = FileMetadata {
            imu_orientation,
            detected_source: Some(detected_source),
            is_komodo,
            is_gyroflow_proto,
            // Placeholder; the real value is computed after parsing is final
            // (after the Sony stab block, before the metadata cache write).
            keep_video_gyro: false,
            quaternions,
            image_orientations,
            gravity_vectors,
            lens_positions,
            lens_params,
            raw_imu,
            frame_readout_time: frame_readout_time.map(|v| v * crm_proxy_scale.map_or(1.0, |s| s.1)),
            frame_readout_direction,
            frame_rate,
            record_frame_rate,
            lens_profile,
            // Filled later by canon::init_lens_profile for Canon bodies; activated
            // only in the batch senseflow apply (see FileMetadata::canon_auto_lens_profile).
            canon_auto_lens_profile: None,
            camera_identifier,
            has_accurate_timestamps,
            creation_date,
            timezone_offset,
            creation_date_utc,
            timecode,
            additional_data,
            per_frame_time_offsets: Vec::new(),
            canon_deferred_frame_time_offsets: Vec::new(),
            unit_pixel_focal_length,
            digital_zoom,
            camera_stab_data: Vec::new(),
            mesh_correction: Default::default(),
            legacy_mesh_correction: Vec::new(),
            lens_breathing: Vec::new(),
            focal_length_varies_cache: Default::default(),
            duration_ms: input
                .samples
                .as_ref()
                .and_then(|s| s.first())
                .map(|s| s.duration_ms)
                .unwrap_or(0.0),
        };

        log::info!(
            "Telemetry parsed: lens_params={}, lens_positions={}, unit_px_fl={:?}, frame_readout_time={:?}, detected={}, camera_id={:?}",
            md.lens_params.len(),
            md.lens_positions.len(),
            md.unit_pixel_focal_length,
            md.frame_readout_time,
            md.detected_source.as_deref().unwrap_or("?"),
            md.camera_identifier
                .as_ref()
                .map(|c| format!("{} {}", c.brand, c.model))
        );
        // Shape of the lens parameter series, not just its size. Canon bodies without a
        // built-in IMU produce a single CNDM sample and therefore exactly one entry at
        // timestamp 0, while per-frame bodies emit one per frame. Consumers that look
        // parameters up by timestamp behave very differently between the two, so the
        // span is a required diagnostic rather than a nicety.
        {
            let first_ts = md.lens_params.keys().next().copied();
            let last_ts = md.lens_params.keys().next_back().copied();
            log::info!(
                target: "lens",
                "lens_params shape: count={} first_ts_us={:?} last_ts_us={:?} span_us={:?}",
                md.lens_params.len(),
                first_ts,
                last_ts,
                match (first_ts, last_ts) {
                    (Some(a), Some(b)) => Some(b - a),
                    _ => None,
                }
            );
        }
        if let Some((_ts, lp)) = md.lens_params.iter().next() {
            log::info!(
                "First lens_param: pixel_focal_length={:?}, focal_length={:?}, pixel_pitch={:?}",
                lp.pixel_focal_length,
                lp.focal_length,
                lp.pixel_pitch
            );
        }

        if md
            .detected_source
            .as_deref()
            .map(|source| source.starts_with("SenseFlow"))
            .unwrap_or(false)
        {
            let auto_rotation =
                compute_auto_rotation(Some(&md.additional_data), &md.raw_imu, md.duration_ms, true);

            if let Some(rotation) = auto_rotation {
                if let serde_json::Value::Object(o) = &mut md.additional_data {
                    o.insert("auto_rotation_deg".into(), rotation.into());
                }
            }
        }

        let sample_rate = Self::get_sample_rate(&md);
        let mut original_sample_rate = sample_rate;
        // Canon frame timing is intrinsic to the built-in CNDM gyro timeline.
        // Keep it inactive on plain load and activate it only after a batch
        // assignment confirms the external-gyro workflow. Canon clips without
        // built-in motion keep the normal active-series behavior.
        let canon_defer_intrinsic_time_offsets = input.camera_type() == "Canon"
            && !is_gyroflow_proto
            && (!md.raw_imu.is_empty() || !md.quaternions.is_empty());
        let mut is_temp = sony::ISTemp::default();
        // Sticky across all samples: one sentinel anywhere in the clip means the
        // mounted lens never reports its OSS compensation.
        let mut ois_sentinel = false;
        let mut mesh_cache = BTreeMap::new();
        let is_red = !is_gyroflow_proto && (input.camera_type() == "RED" || input.camera_type() == "RED RAW");
        let legacy_red_offset = options.project_version > 0 && options.project_version < 4;
        let (mut red_has_frames, mut red_clip_exposure) = (false, None);
        if let Some(ref samples) = input.samples {
            let mut sample_frames: Vec<Option<usize>> = samples.iter().map(|info| {
                // RED's clip header carries exposure too, but does not describe a video frame.
                if is_red && !info.tag_map.as_ref().and_then(|x| x.get(&GroupId::Default))
                    .is_some_and(|x| x.contains_key(&TagId::TimestampUs)) {
                    return None;
                }
                usize::try_from(info.sample_index).ok()
            }).collect();
            per_frame::limit_frames(options.video_frames, &mut sample_frames);
            let mut time_offsets = per_frame::PerFrame::new("Per-frame time offsets");
            let mut deferred_offsets = per_frame::PerFrame::new("Canon deferred frame time offsets");
            let mut mesh_frames = per_frame::PerFrame::new("Mesh correction");
            for (info, &frame) in samples.iter().zip(&sample_frames) {
                if let Some(ref tag_map) = info.tag_map {
                    // --------------------------------- Sony / Protobuf ---------------------------------
                    if is_gyroflow_proto {
                        if let Some(offset) = gyroflow_proto_time_offset(
                            tag_map,
                            &FrameMapping::of(tag_map, size),
                            frame_readout_direction,
                        ) {
                            if let Some(frame) = frame { time_offsets.set(frame, offset); }
                        }
                    } else if let Some((org_sample_rate, offset)) =
                        sony::get_time_offset(&md, &input, tag_map, sample_rate, sony_packet_timed)
                    {
                        original_sample_rate = org_sample_rate;
                        if let Some(frame) = frame { time_offsets.set(frame, offset); }
                    }
                    sony::init_lens_profile(&mut md, &input, tag_map, size, info);
                    if let Some(frame) = frame {
                        sony::stab_collect(&mut is_temp, tag_map, frame, fps);
                        if let Some(mesh_frame) = sony::get_mesh_correction(tag_map, size, &mut md.mesh_correction, &mut mesh_cache) {
                            mesh_frames.set(frame, mesh_frame);
                        }
                    }

                    if let Some(ois) = tag_map
                        .get(&GroupId::LensOSS)
                        .and_then(|x| x.get_t(TagId::Data) as Option<&Vec<TimeVector3<i32>>>)
                    {
                        if sony::is_unsupported_lens_sentinel(ois) {
                            ois_sentinel = true;
                            if let serde_json::Value::Object(o) = &mut md.additional_data {
                                o.insert("unsupported_lens".into(), true.into());
                            }
                        }
                    }

                    // --------------------------------- Sony / Protobuf ---------------------------------

                    // --------------------------------- Sony ---------------------------------

                    // --------------------------------- RED ---------------------------------
                    if is_red {
                        red_has_frames |= frame.is_some();
                        telemetry_parser::try_block!({
                            if !legacy_red_offset {
                                let exposure_time =
                                    (tag_map.get(&GroupId::Default)?.get_t(TagId::ExposureTime)
                                        as Option<&f32>)?;
                                let offset = -(*exposure_time as f64 / 1000.0) / 2.0;
                                if let Some(frame) = frame {
                                    time_offsets.set(frame, offset);
                                } else {
                                    red_clip_exposure = Some(offset);
                                }
                            }
                        });
                    }
                    // --------------------------------- RED ---------------------------------

                    // --------------------------------- Canon ---------------------------------
                    if input.camera_type() == "Canon" && !is_gyroflow_proto {
                        if let Some(offset) =
                            canon::get_time_offset(&md, &input, tag_map, sample_rate, fps)
                        {
                            if canon_defer_intrinsic_time_offsets {
                                if let Some(frame) = frame { deferred_offsets.set(frame, offset); }
                            } else {
                                if let Some(frame) = frame { time_offsets.set(frame, offset); }
                            }
                        }
                        canon::init_lens_profile(&mut md, &input, tag_map, size, info);
                    }
                    // --------------------------------- Canon ---------------------------------

                    // --------------------------------- Insta360 ---------------------------------
                    // Timing
                    if input.camera_type() == "Insta360" && !is_gyroflow_proto {
                        telemetry_parser::try_block!({
                            use telemetry_parser::tags_impl::TimeScalar;
                            let exp = (tag_map.get(&GroupId::Exposure)?.get_t(TagId::Data)
                                as Option<&Vec<TimeScalar<f64>>>)?;
                            let tm = (tag_map
                                .get(&GroupId::Default)?
                                .get_t(TagId::Custom("TimeMap".into()))
                                as Option<&Vec<TimeScalar<f64>>>)
                                .cloned()
                                .unwrap_or_default();

                            let mut video_ts = 0.0;
                            let mut zero_ref = None;
                            let mut prev_t = 0.0;
                            let mut i = 0;
                            for x in exp {
                                if x.t > prev_t || x.t == 0.0 {
                                    if zero_ref.is_none() {
                                        zero_ref = Some(x.t * 1000.0);
                                        log::debug!(
                                            "Insta360 first frame reference time: {:.4}",
                                            x.t * 1000.0
                                        );
                                    }
                                    let tm_diff =
                                        tm.get(i).map(|tm| tm.t - tm.v).unwrap_or_default();

                                    // The additional 0.9 ms is a mystery
                                    let diff = (video_ts - x.t) * 1000.0;

                                    time_offsets.set(i,
                                        -(x.v * 1000.0 / 2.0)
                                            - 0.9
                                            - diff
                                            - tm_diff
                                            - zero_ref.unwrap(),
                                    );

                                    video_ts += 1.0 / fps;
                                    prev_t = x.t;
                                    i += 1;
                                }
                            }
                        });
                    }
                    // --------------------------------- Insta360 ---------------------------------
                }
            }
            if let Some(offset) = red_clip_exposure.filter(|_| red_has_frames && !legacy_red_offset && !time_offsets.has(0)) {
                time_offsets.set(0, offset);
            }
            time_offsets.report();
            deferred_offsets.report();
            md.per_frame_time_offsets = time_offsets.interpolate();
            md.canon_deferred_frame_time_offsets = deferred_offsets.interpolate();
            if input.camera_type() == "Sony" && !is_gyroflow_proto {
                md.lens_breathing = sony::breathing::compute(samples, &sample_frames);
            }
            if mesh_frames.values().any(|m| !m.is_empty()) {
                mesh_frames.report();
                md.mesh_correction.frames = mesh_frames.hold();
            }
            if md.mesh_correction.is_empty() {
                md.mesh_correction.clear();
            } else {
                let tables = &md.mesh_correction.tables;
                log::debug!(
                    "Mesh correction: {} tables over {} frames, {} refined against the camera's mesh",
                    tables.len(),
                    md.mesh_correction.frames.len(),
                    tables.iter().filter(|t| !t.refinement.is_empty()).count()
                );
            }
            if input.camera_type() == "Sony" || !is_temp.ibis.t.is_empty() || !is_temp.ois.t.is_empty() {
                md.camera_stab_data =
                    sony::stab_calc_splines(&md, &is_temp, sample_rate, fps, size)
                        .unwrap_or_default();
                if input.camera_type() == "Sony" && !is_gyroflow_proto && !sony_packet_timed {
                    md.frame_readout_time = scale_sony_frame_readout_time(
                        md.frame_readout_time,
                        original_sample_rate,
                        sample_rate,
                    );
                }
            }
        }

        // In-camera stabilization verdict. Computed here, at the end of parsing,
        // and stored as a scalar in additional_data rather than being derived
        // downstream: FileMetadata::thin() clears camera_stab_data, and the
        // render queue's per-job metadata snapshot goes through thin(), so a
        // consumer reading the splines later would see an empty clip.
        //
        // Canon's raw signal is retained but ignored because it produces false
        // positives. Native compensation streams exist for Sony and Gyroflow
        // Protobuf; remaining brands pass zeroed counts and never read camera_stab_data.
        {
            let camera_type = input.camera_type();
            let stabilizer_on = md
                .additional_data
                .get("image_stabilizer")
                .and_then(|v| v.as_bool());
            let verdict = file_metadata::classify_in_camera_stabilization(
                stabilizer_on,
                &camera_type,
                is_temp.ibis.x.len(),
                is_temp.ois.x.len(),
                ois_sentinel,
                is_gyroflow_proto,
            );
            if verdict.blocks_processing() {
                log::info!(
                    target: "gyro",
                    "[stabilization_gate] blocked: verdict={} camera_type={} stabilizer_on={:?} ibis_points={} ois_points={} ois_sentinel={} proto={}",
                    verdict.as_str(),
                    camera_type,
                    stabilizer_on,
                    is_temp.ibis.x.len(),
                    is_temp.ois.x.len(),
                    ois_sentinel,
                    is_gyroflow_proto
                );
            }
            if let serde_json::Value::Object(o) = &mut md.additional_data {
                o.insert(
                    "stabilization_verdict".into(),
                    verdict.as_str().into()
                );
                o.insert(
                    "stabilization_blocks_processing".into(),
                    verdict.blocks_processing().into(),
                );
            }
        }

        // Compute the trusted-built-in-gyro flag now that parsing is final but
        // before the metadata is cached. Stored on FileMetadata (not derived
        // lazily) because thin() strips raw_imu/quaternions downstream, which
        // would make a later has_motion() check read false. Covers RED Komodo
        // (is_komodo), Gyroflow Protobuf, any Sony / Canon body that embedded
        // gyro/quaternion samples, and a Blackmagic body recording .braw.
        //
        // The container check stays here rather than inside the predicate so the
        // predicate remains a pure function: it reads the already-known parse
        // path, adds no filesystem access.
        let is_braw_container = path
            .as_ref()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("braw"));
        md.keep_video_gyro = file_metadata::compute_keep_video_gyro(
            is_komodo,
            &input.camera_type(),
            !md.raw_imu.is_empty() || !md.quaternions.is_empty(),
            is_braw_container,
            is_gyroflow_proto,
        );

        // [lens_diag] Part A2 diagnostic — print everything that feeds
        // should_use_manual_config / lens_params status on every parse_telemetry_file
        // call. The same parse path runs for both main video and external IMU/gyro
        // files, so this surfaces niyien gyro vs video metadata distinctions.
        {
            let path_str = path.as_ref().display().to_string();
            let camera_type = input.camera_type();
            let camera_model = input.camera_model().map(|s| s.to_string());
            let detected_source_str = md.detected_source.clone().unwrap_or_default();
            let lens_params_count = md.lens_params.len();
            let first_lens = md.lens_params.values().next();
            let first_focal = first_lens.and_then(|lp| lp.focal_length);
            let first_pixel_focal = first_lens.and_then(|lp| lp.pixel_focal_length);
            let upfl = md.unit_pixel_focal_length;
            let cam_id_brand = md
                .camera_identifier
                .as_ref()
                .map(|c| c.brand.clone())
                .unwrap_or_default();
            let cam_id_model = md
                .camera_identifier
                .as_ref()
                .map(|c| c.model.clone())
                .unwrap_or_default();
            let cam_id_focal = md.camera_identifier.as_ref().and_then(|c| c.focal_length);
            let additional_focus = md
                .additional_data
                .get("focus_length")
                .and_then(|v| v.as_f64());
            let additional_lens_index = md
                .additional_data
                .get("lens_index")
                .and_then(|v| v.as_u64());
            log::info!(
                "[lens_diag] path={path_str} camera_type={camera_type:?} camera_model={camera_model:?} detected_source={detected_source_str:?} cam_id=(brand={cam_id_brand:?} model={cam_id_model:?} focal={cam_id_focal:?}) lens_params_count={lens_params_count} first_focal={first_focal:?} first_pixel_focal={first_pixel_focal:?} unit_pixel_focal_length={upfl:?} additional_data.focus_length={additional_focus:?} additional_data.lens_index={additional_lens_index:?}"
            );
        }

        // C2: drop internal IMU on non-Komodo RED bodies so downstream external
        // IMU loading (telemetry sidecar / .bin) is the sole motion source.
        // Lens metadata (lens_params, lens_positions, camera_identifier,
        // unit_pixel_focal_length, frame_readout_time, etc.) is preserved.
        // RED-specific: keep this gated on `is_komodo`, NOT `keep_video_gyro` — a
        // Sony body with built-in gyro must never enter this IMU-clearing path.
        if input.camera_type() == "RED" && !is_komodo && !is_gyroflow_proto {
            let dropped_imu = md.raw_imu.len();
            let dropped_quat = md.quaternions.len();
            let dropped_grav = md.gravity_vectors.as_ref().map(|v| v.len()).unwrap_or(0);
            let dropped_iori = md.image_orientations.as_ref().map(|v| v.len()).unwrap_or(0);
            md.raw_imu.clear();
            md.quaternions.clear();
            md.gravity_vectors = None;
            md.image_orientations = None;
            md.imu_orientation = None;
            log::info!(
                "[red_filter] non-komodo RED ({:?}), dropped imu={} quat={} grav={} iori={}; lens metadata kept",
                input.camera_model(),
                dropped_imu,
                dropped_quat,
                dropped_grav,
                dropped_iori
            );
        }

        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Telemetry loading cancelled").into());
        }
        #[cfg(feature = "cache-gyro-metadata")]
        {
            log::info!("[parse_telemetry] cache miss \u{2192} parsed and cached: {} (mtime={})", native_path, mtime);
            let mut cache = CACHE.write();
            cache.insert(key, md.clone());
        }

        log::info!(
            "[parse_telemetry] end path='{}' elapsed_ms={:.1} raw_imu={} quats={} lens_params={} lens_positions={} per_frame_offsets={} canon_deferred_offsets={} duration_ms={:.3} creation_date_utc={:?} accurate_ts={} detected={:?} is_komodo={}",
            native_path,
            t_total.elapsed().as_secs_f64() * 1000.0,
            md.raw_imu.len(),
            md.quaternions.len(),
            md.lens_params.len(),
            md.lens_positions.len(),
            md.per_frame_time_offsets.len(),
            md.canon_deferred_frame_time_offsets.len(),
            md.duration_ms,
            md.creation_date_utc,
            md.has_accurate_timestamps,
            md.detected_source,
            md.is_komodo
        );
        Ok(md)
    }

    pub fn clear(&mut self) {
        self.all_metadata = false;
        self.quaternions.clear();
        self.smoothed_quaternions.clear();
        self.raw_imu.clear();
        self.imu_transforms.imu_rotation = None;
        self.imu_transforms.acc_rotation = None;
        self.imu_transforms.imu_lpf = 0.0;
        self.imu_transforms.imu_mf = 0;
        self.file_metadata = Default::default();
        self.optical_correction = None;
        self.ignored_motion = None;
        self.clear_offsets();
        self.optical_translation = None;
        self.optical_stab = None;
    }

    pub fn load_from_telemetry(&mut self, mut telemetry: FileMetadata) {
        if self.duration_ms <= 0.0 {
            ::log::error!("Invalid duration_ms {}", self.duration_ms);
            return;
        }

        // The mounting rotation is a user setting, not a property of the gyro
        // file: preserve it across (re)loads so batch-queue gyro assignment,
        // deep-match probes and sync-repair reloads don't silently drop it.
        // A direct clear() keeps its full-reset semantics.
        let preserved_imu_rotation = self.imu_transforms.imu_rotation_angles;
        let preserved_acc_rotation = self.imu_transforms.acc_rotation_angles;
        self.clear();
        if let Some(v) = preserved_imu_rotation {
            self.imu_transforms.set_imu_rotation(v[0], v[1], v[2]);
        }
        if let Some(v) = preserved_acc_rotation {
            self.imu_transforms.set_acc_rotation(v[0], v[1], v[2]);
        }
        sony::upgrade_legacy_metadata(&mut telemetry);

        self.imu_transforms.imu_orientation = telemetry.imu_orientation.clone();

        let has_quats = !telemetry.quaternions.is_empty();
        let has_raw_imu = !telemetry.raw_imu.is_empty();

        self.file_metadata = telemetry.into();

        if has_quats {
            let file_metadata = self.file_metadata.read();
            self.quaternions = file_metadata.quaternions.clone();
            self.integration_method = 0;
            let len = file_metadata.quaternions.len() as f64;
            let first_ts = file_metadata
                .quaternions
                .iter()
                .next()
                .map(|x| *x.0 as f64 / 1000.0)
                .unwrap_or_default();
            let last_ts = file_metadata
                .quaternions
                .iter()
                .next_back()
                .map(|x| *x.0 as f64 / 1000.0)
                .unwrap_or_default();
            let imu_duration = (last_ts - first_ts) * ((len + 1.0) / len);
            if (imu_duration - self.duration_ms).abs() > 0.01 {
                if imu_duration > 0.0 {
                    self.duration_ms = imu_duration;
                }
            }
        }

        if has_raw_imu {
            {
                let file_metadata = self.file_metadata.read();
                let len = file_metadata.raw_imu.len() as f64;
                let first_ts = file_metadata
                    .raw_imu
                    .first()
                    .map(|x| x.timestamp_ms)
                    .unwrap_or_default();
                let last_ts = file_metadata
                    .raw_imu
                    .last()
                    .map(|x| x.timestamp_ms)
                    .unwrap_or_default();
                let imu_duration = (last_ts - first_ts) * ((len + 1.0) / len);
                if (imu_duration - self.duration_ms).abs() > 0.01 {
                    if imu_duration > 0.0 {
                        self.duration_ms = imu_duration;
                    }
                }
            }
            self.apply_transforms();
        } else if self.quaternions.is_empty() {
            self.integrate();
        }
    }

    pub fn effective_imu_rotation(&self, metadata: &FileMetadata) -> Option<Rotation3<f64>> {
        // Trusted built-in gyro is already in the camera frame.
        self.imu_transforms
            .imu_rotation
            .filter(|_| !metadata.keep_video_gyro)
    }

    fn effective_imu_transforms(&self, metadata: &FileMetadata) -> IMUTransforms {
        let mut transforms = self.imu_transforms.clone();
        transforms.imu_rotation = self.effective_imu_rotation(metadata);
        transforms
    }

    pub fn integrate(&mut self) {
        // Entry guard: degenerate state from a concurrent project load (e.g.
        // duration_ms reset to 0 by init_from_params) MUST NOT trigger
        // integrator math (vqf.rs asserts gyr_ts > 0). Preserve existing
        // quaternions so downstream `recompute_smoothness` / rendering keep
        // operating on the last good state.
        if self.duration_ms <= 0.0 || !self.duration_ms.is_finite() {
            // No-video-loaded is a *normal* state during app startup and
            // between video loads, so the entry-guard hit is only worth a
            // Warn when we previously had quaternions (race-with-load case).
            // Empty-quaternions + degenerate duration is the expected
            // pre-load state — log at Debug to keep the noise out.
            if self.quaternions.is_empty() {
                log::debug!(
                    target: "lifecycle",
                    "GyroSource::integrate skipped: no video loaded yet (duration_ms={})",
                    self.duration_ms
                );
            } else {
                log::warn!(
                    target: "lifecycle",
                    "GyroSource::integrate skipped (degenerate state, preserving {} quaternions): duration_ms={}",
                    self.quaternions.len(),
                    self.duration_ms
                );
            }
            return;
        }
        let file_metadata = self.file_metadata.read();
        match self.integration_method {
            0 => {
                // Arm 0 (GoPro path) does NOT use the intermediate+conditional
                // pattern: the outer `if` already requires
                // `!file_metadata.quaternions.is_empty()` before invoking
                // QuaternionConverter::convert, and convert iterates over
                // org_quaternions producing one entry per input (falling back
                // to UnitQuaternion::identity() when integrated_quats is empty).
                // So the result is always non-empty for valid input — direct
                // assignment is safe here.
                self.quaternions = if file_metadata
                    .detected_source
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("GoPro")
                    && !file_metadata.quaternions.is_empty()
                    && (file_metadata.gravity_vectors.is_none() || !self.use_gravity_vectors)
                {
                    log::info!("No gravity vectors - using accelerometer");
                    QuaternionConverter::convert(
                        self.horizon_lock_integration_method,
                        &file_metadata.quaternions,
                        file_metadata
                            .image_orientations
                            .as_ref()
                            .unwrap_or(&TimeQuat::default()),
                        self.raw_imu(&file_metadata),
                        self.duration_ms,
                    )
                } else {
                    file_metadata.quaternions.clone()
                };
                if self.imu_transforms.imu_lpf > 0.0
                    && !self.quaternions.is_empty()
                    && self.duration_ms > 0.0
                {
                    let sample_rate = self.quaternions.len() as f64 / (self.duration_ms / 1000.0);
                    if let Err(e) = super::filtering::Lowpass::filter_quats_forward_backward(
                        self.imu_transforms.imu_lpf,
                        sample_rate,
                        &mut self.quaternions,
                    ) {
                        log::error!("Filter error {:?}", e);
                    }
                }
                if let Some(rot) = self.effective_imu_rotation(&file_metadata) {
                    for (_ts, q) in &mut self.quaternions {
                        *q = rot * *q;
                    }
                }
            }
            1 => {
                let q = ComplementaryIntegrator::integrate(
                    self.raw_imu(&file_metadata),
                    self.duration_ms,
                );
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "ComplementaryIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "ComplementaryIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            2 => {
                let q = VQFIntegrator::integrate(self.raw_imu(&file_metadata), self.duration_ms);
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "VQFIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "VQFIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            3 => {
                let q = SimpleGyroIntegrator::integrate(
                    self.raw_imu(&file_metadata),
                    self.duration_ms
                );
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "SimpleGyroIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "SimpleGyroIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            4 => {
                let q = SimpleGyroAccelIntegrator::integrate(
                    self.raw_imu(&file_metadata),
                    self.duration_ms,
                );
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "SimpleGyroAccelIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "SimpleGyroAccelIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            5 => {
                let q = MahonyIntegrator::integrate(self.raw_imu(&file_metadata), self.duration_ms);
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "MahonyIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "MahonyIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            6 => {
                let q =
                    MadgwickIntegrator::integrate(self.raw_imu(&file_metadata), self.duration_ms);
                if !q.is_empty() {
                    self.quaternions = q;
                } else if self.quaternions.is_empty() {
                    log::info!(
                        target: "lifecycle",
                        "MadgwickIntegrator returned empty (cold start, no quaternions to preserve)"
                    );
                } else {
                    log::warn!(
                        target: "lifecycle",
                        "MadgwickIntegrator returned empty, preserving existing {} quaternions",
                        self.quaternions.len()
                    );
                }
            }
            _ => log::error!("Unknown integrator"),
        }
        drop(file_metadata);
        self.apply_optical_correction();
    }

    /// Composes the correction measured from the video onto freshly integrated quaternions - when it was measured
    /// against these very ones, in this context, see `OpticalCorrection`
    fn apply_optical_correction(&mut self) {
        self.optical_correction_applied = false;
        let from_video = self.optical_correction.as_ref().is_some_and(|c| !c.video_base.is_empty()) && !self.has_motion();
        if from_video {
            // A file without motion data: what the analysis measured between the frames is all there is.
            self.quaternions = self.optical_correction.as_ref().unwrap().base_quats();
        }
        if self.has_optical_results() {
            self.optical_uncorrected_checksum = optical_correction::checksum(&self.quaternions);
        }
        if let Some(s) = &mut self.optical_stab {
            s.rebuild(&self.quaternions, &StabReconConfig::resolved());
        }
        let stab_applies = self.optical_stab_applies();
        if let Some(s) = &mut self.optical_stab {
            s.applies = stab_applies;
        }
        let translation_applies = self.optical_translation_applies();
        if let Some(t) = &mut self.optical_translation {
            t.applies = translation_applies;
            if t.enabled && !t.applies {
                log::warn!("The optical translation was measured on other motion data, sync, lens, frame timing or reconstruction, or file motion is unavailable, not applying it");
            }
        }
        if let Some(c) = &self.optical_correction {
            if self.optical_correction_applies() {
                c.apply(&mut self.quaternions);
                self.optical_correction_applied = true;
            } else if c.enabled {
                log::warn!("The optical correction was measured on other motion data (another integration method or filter), sync, lens or frame timing, not applying it");
            }
            if from_video {
                let end_ms = if c.settings.per_frame && self.video_duration_ms > 0.0 {
                    self.video_duration_ms
                } else { self.duration_ms };
                optical_correction::hold_over_clip(&mut self.quaternions, end_ms);
            }
        }
        // After the reconstruction table, which is built on the uncorrected quaternions
        let residual_applies = self.optical_residual_applies();
        if let Some(r) = &mut self.optical_residual {
            r.applies = residual_applies;
            if residual_applies {
                r.apply(&mut self.quaternions);
            } else if r.enabled {
                log::warn!("The residual rotation was measured on other motion data, sync, lens, frame timing, reconstruction or translation, not applying it");
            }
        }
    }
    /// Whether the residual rotation is enabled and matches the uncorrected motion, the context, the reconstruction that
    /// applies and the translation measurement
    pub fn optical_residual_applies(&self) -> bool {
        self.optical_residual.as_ref().is_some_and(|r| r.enabled)
            && self.optical_residual_measured_for(self.optical_context, self.optical_stab.as_ref().is_some_and(|s| s.enabled))
    }
    /// Whether the residual rotation was measured on the file's motion data as it is now (uncorrected), in `context`,
    /// with the reconstruction that applies when it's `reconstruction_enabled`, and on the translation measurement there
    pub fn optical_residual_measured_for(&self, context: u64, reconstruction_enabled: bool) -> bool {
        self.has_motion() && !self.ignores_file_motion() && self.optical_residual.as_ref().is_some_and(|r| r.measured_on(
            self.optical_uncorrected_checksum, context, self.translation_reconstruction_checksum(context, reconstruction_enabled),
            optical_residual::translation_fingerprint(self.optical_translation.as_ref())))
    }
    /// Whether any result of an optical analysis is there, switched on or not
    pub fn has_optical_results(&self) -> bool {
        self.optical_correction.is_some() || self.optical_translation.is_some() || self.optical_stab.is_some() || self.optical_residual.is_some()
    }
    /// Takes off the rotation corrections measured from the video (the band-fitted correction and the residual
    /// rotation), integrating again when there was one: the motion the analyses measure against
    pub fn strip_rotation_corrections(&mut self) {
        let had_correction = self.optical_correction.take().is_some();
        if self.optical_residual.take().is_some() || had_correction { self.integrate(); }
    }
    /// Whether the reconstruction matches the available file motion and current context.
    pub fn optical_stab_applies(&self) -> bool {
        self.optical_stab.as_ref().is_some_and(|s| s.measured_on(self.optical_uncorrected_checksum, self.optical_context)
            && !self.ignores_file_motion() && self.has_motion())
    }
    /// Whether the translation matches the uncorrected motion and current context.
    pub fn optical_translation_applies(&self) -> bool {
        self.optical_translation.as_ref().is_some_and(|t| t.has_valid_geometry() && t.quats_checksum == self.optical_uncorrected_checksum
            && t.context_checksum == self.optical_context && !self.ignores_file_motion() && self.has_motion()
            && t.reconstruction_checksum == self.translation_reconstruction_checksum(self.optical_context,
                self.optical_stab.as_ref().is_some_and(|s| s.enabled)))
    }

    /// Which sensor response a translation would be measured against for the requested reconstruction state.
    pub fn translation_reconstruction_checksum(&self, context: u64, enabled: bool) -> u64 {
        self.optical_stab.as_ref().filter(|s| enabled && s.has_table()
            && s.measured_on(self.optical_uncorrected_checksum, context) && self.has_motion() && !self.ignores_file_motion())
            .map_or(0, |s| s.measurement_checksum())
    }
    /// Whether `integrate` composes the correction onto the quaternions, as things stand
    pub fn optical_correction_applies(&self) -> bool {
        self.optical_correction.as_ref().is_some_and(|c| c.enabled && c.measured_on(self.optical_uncorrected_checksum, self.optical_context))
    }

    pub fn recompute_smoothness(
        &self,
        alg: &dyn SmoothingAlgorithm,
        horizon_lock: super::smoothing::horizon::HorizonLock,
        compute_params: &crate::ComputeParams,
    ) -> (TimeQuat, (f64, f64, f64)) {
        let file_metadata = self.file_metadata.read();
        let optical_view = self.optical_correction_applied && !file_metadata.has_motion() &&
            self.optical_correction.as_ref().is_some_and(|c| c.settings.per_frame && !c.video_base.is_empty());
        // The per-frame optical trajectory already covers the video clock (including row times)
        // and was estimated using the recorded sensor shifts. Smooth this measured trajectory.
        let source_quaternions = if optical_view { self.quaternions.clone() } else {
            self.video_query_range_quaternions_with_metadata(&self.quaternions, &file_metadata, compute_params)
        };
        let source_gravity_vectors = self.video_query_range_vectors_with_metadata(
            &file_metadata.gravity_vectors,
            &file_metadata,
            compute_params,
        );
        let source_duration_ms = compute_params.scaled_duration_ms;
        drop(file_metadata);
        let mut smoothed_quaternions = if optical_view { source_quaternions.clone() } else {
            camera_view::smoothing_quaternions(self, &source_quaternions, compute_params)
        };

        for (ts, q) in smoothed_quaternions.iter_mut() {
            use crate::KeyframeType;
            let timestamp_ms = *ts as f64 / 1000.0;
            let additional_rotation_x = compute_params
                .keyframes
                .value_at_gyro_timestamp(&KeyframeType::AdditionalRotationX, timestamp_ms)
                .unwrap_or(compute_params.additional_rotation.0)
                * DEG2RAD;
            let additional_rotation_y = compute_params
                .keyframes
                .value_at_gyro_timestamp(&KeyframeType::AdditionalRotationY, timestamp_ms)
                .unwrap_or(compute_params.additional_rotation.1)
                * DEG2RAD;
            let additional_rotation_z = compute_params
                .keyframes
                .value_at_gyro_timestamp(&KeyframeType::AdditionalRotationZ, timestamp_ms)
                .unwrap_or(compute_params.additional_rotation.2)
                * DEG2RAD;
            let additional_rotation = Quat64::from_euler_angles(
                additional_rotation_y,
                additional_rotation_x,
                additional_rotation_z,
            );

            *q *= additional_rotation;
        }

        if true {
            // Lock horizon, then smooth
            horizon_lock.lock(
                &mut smoothed_quaternions,
                &source_quaternions,
                &source_gravity_vectors,
                self.use_gravity_vectors,
                self.integration_method,
                compute_params,
            );
            smoothed_quaternions =
                alg.smooth_with_original(&smoothed_quaternions, &source_quaternions, source_duration_ms, compute_params);
        } else {
            // Smooth, then lock horizon
            smoothed_quaternions =
                alg.smooth_with_original(&smoothed_quaternions, &source_quaternions, source_duration_ms, compute_params);
            horizon_lock.lock(
                &mut smoothed_quaternions,
                &source_quaternions,
                &source_gravity_vectors,
                self.use_gravity_vectors,
                self.integration_method,
                compute_params,
            );
        }

        let max_angles = crate::Smoothing::get_max_angles(
            &source_quaternions,
            &smoothed_quaternions,
            compute_params,
        );

        for (ts, sq) in smoothed_quaternions.iter_mut() {
            let org_quat =
                Self::clamped_quat_at_gyro_timestamp(&source_quaternions, *ts as f64 / 1000.0);
            // rotation quaternion from smooth motion -> raw motion to counteract it
            *sq = sq.inverse() * org_quat;
        }
        (smoothed_quaternions, max_angles)
    }

    pub fn raw_imu<'a>(&'a self, file_metadata: &'a FileMetadata) -> &'a Vec<TimeIMU> {
        if !self.raw_imu.is_empty() {
            return &self.raw_imu;
        }
        return &file_metadata.raw_imu;
    }

    pub fn set_offset(&mut self, timestamp_us: i64, offset_ms: f64) {
        if offset_ms.is_finite() && !offset_ms.is_nan() {
            match self.offsets.entry(timestamp_us) {
                Entry::Occupied(o) => {
                    *o.into_mut() = offset_ms;
                }
                Entry::Vacant(v) => {
                    v.insert(offset_ms);
                }
            }
            self.adjust_offsets();
        }
    }
    pub fn remove_offset(&mut self, timestamp_us: i64) {
        self.offsets.remove(&timestamp_us);
        self.adjust_offsets();
    }
    pub fn clear_offsets(&mut self) {
        self.offsets.clear();
        self.offsets_adjusted.clear();
    }
    pub fn get_offsets(&self) -> &BTreeMap<i64, f64> {
        &self.offsets
    }
    pub fn get_offsets_plus_linear(&self) -> BTreeMap<i64, (f64, f64)> {
        self.offsets
            .iter()
            .map(|(k, v)| (*k, (*v, self.offsets_linear.get(k).copied().unwrap_or(*v))))
            .collect()
    }
    pub fn set_offsets(&mut self, offsets: BTreeMap<i64, f64>) {
        self.offsets = offsets;
        self.adjust_offsets();
    }
    pub fn remove_offsets_near(&mut self, ts: i64, range_ms: f64) {
        let range_us = (range_ms * 1000.0).round() as i64;
        self.offsets
            .retain(|k, _| !(ts - range_us..ts + range_us).contains(k));
        self.adjust_offsets();
    }

    fn line_fit(offsets: &BTreeMap<i64, f64>) -> Option<[f64; 3]> {
        let a = OMatrix::<f64, nalgebra::Dyn, U2>::from_row_iterator(
            offsets.len(),
            offsets.iter().flat_map(|(k, _)| [*k as f64, 1.0]),
        );
        let b = OVector::<f64, nalgebra::Dyn>::from_iterator(
            offsets.len(),
            offsets.iter().map(|(_, v)| *v),
        );

        let svd = nalgebra::linalg::SVD::new(a.clone(), true, true);
        let solution = svd.solve(&b, 1e-14).ok()?;
        if solution.len() >= 2 {
            let model: OVector<f64, nalgebra::Dyn> = a * &solution;
            let l1: OVector<f64, nalgebra::Dyn> = model - b;
            let residuals: f64 = l1.dot(&l1);

            Some([solution[0], solution[1], residuals])
        } else {
            None
        }
    }

    pub fn adjust_offsets(&mut self) {
        if self.prevent_recompute {
            return;
        }
        // Calculate line fit
        if self.offsets.len() > 1 {
            let len = self.offsets.len();
            let keys: Vec<i64> = self.offsets.keys().copied().collect();

            #[derive(Default)]
            struct Params {
                offsets: BTreeMap<i64, f64>,
                rsquared: f64,
                coeffs: [f64; 3],
            }
            let mut best = Params {
                rsquared: 1000.0,
                ..Default::default()
            };

            let max_fitting_error = 5.0; // max 5 ms

            for i in 0..len {
                for j in 0..len {
                    if i != j {
                        let i_offset = self.offsets.get(&keys[i]).unwrap();
                        let j_offset = self.offsets.get(&keys[j]).unwrap();
                        let slope = (j_offset - i_offset) / (keys[j] - keys[i]) as f64;
                        let intersect = i_offset - keys[i] as f64 * slope;

                        let within_error: BTreeMap<i64, f64> = self
                            .offsets
                            .iter()
                            .filter_map(|(k, v)| {
                                if ((*k as f64 * slope + intersect) - *v).abs() < max_fitting_error
                                {
                                    Some((*k, *v))
                                } else {
                                    None
                                }
                            })
                            .collect();

                        if within_error.len() >= best.offsets.len() && within_error != best.offsets
                        {
                            if let Some(solution) = Self::line_fit(&within_error) {
                                let close_constant = solution[0].abs() < 0.1;
                                if within_error.len() > 2 && close_constant {
                                    if solution[2] < best.rsquared {
                                        best = Params {
                                            rsquared: solution[2],
                                            offsets: within_error.clone(),
                                            coeffs: solution.clone(),
                                        };
                                    }
                                } else if close_constant {
                                    best = Params {
                                        rsquared: best.rsquared,
                                        offsets: within_error.clone(),
                                        coeffs: solution.clone(),
                                    };
                                }
                            }
                        }
                    }
                }
            }

            self.offsets_linear.clear();
            if !best.offsets.is_empty() {
                for (k, _) in &self.offsets {
                    let fitted = *k as f64 * best.coeffs[0] + best.coeffs[1];
                    self.offsets_linear.insert(*k, fitted);
                }
            } else {
                if let Some(solution) = Self::line_fit(&self.offsets) {
                    for (k, _) in &self.offsets {
                        let fitted = *k as f64 * solution[0] + solution[1];
                        self.offsets_linear.insert(*k, fitted);
                    }
                }
            }
        } else {
            self.offsets_linear = self.offsets.clone();
        }

        self.offsets_adjusted = self
            .offsets
            .iter()
            .map(|(k, v)| (*k + (*v * 1000.0).round() as i64, *v))
            .collect::<BTreeMap<i64, f64>>();
    }

    pub fn apply_transforms(&mut self) {
        let file_metadata = self.file_metadata.read();
        let effective_transforms = self.effective_imu_transforms(&file_metadata);

        if effective_transforms.has_any() {
            self.raw_imu = file_metadata.raw_imu.clone();
            for x in self.raw_imu.iter_mut() {
                if let Some(g) = x.gyro.as_mut() {
                    effective_transforms.transform_gyro(g);
                }
                if let Some(a) = x.accl.as_mut() {
                    effective_transforms.transform(a, true);
                }
                if let Some(m) = x.magn.as_mut() {
                    effective_transforms.transform(m, false);
                }
            }
            if effective_transforms.imu_lpf > 0.0
                && !file_metadata.raw_imu.is_empty()
                && self.duration_ms > 0.0
            {
                let sample_rate = file_metadata.raw_imu.len() as f64 / (self.duration_ms / 1000.0);
                if let Err(e) = super::filtering::Lowpass::filter_gyro_forward_backward(
                    effective_transforms.imu_lpf,
                    sample_rate,
                    &mut self.raw_imu,
                ) {
                    log::error!("Filter error {:?}", e);
                }
            }
            if effective_transforms.imu_mf > 0
                && !file_metadata.raw_imu.is_empty()
                && self.duration_ms > 0.0
            {
                let sample_rate = file_metadata.raw_imu.len() as f64 / (self.duration_ms / 1000.0);
                super::filtering::Median::filter_gyro_forward_backward(
                    effective_transforms.imu_mf,
                    sample_rate,
                    &mut self.raw_imu,
                );
            }
        } else {
            self.raw_imu.clear();
        }

        drop(file_metadata);

        self.integrate();
    }

    fn video_query_range_us(
        &self,
        file_metadata: &FileMetadata,
        compute_params: &crate::ComputeParams,
    ) -> Option<(i64, i64)> {
        if compute_params.frame_count == 0 || compute_params.scaled_fps <= 0.0 {
            return None;
        }

        let frame_readout_half = compute_params.frame_readout_time.abs() / 2.0;
        let mut video_times = Vec::with_capacity(compute_params.frame_count * 2);

        for frame in 0..compute_params.frame_count {
            let timestamp_ms =
                frame as f64 / compute_params.scaled_fps * 1000.0
                    + file_metadata.frame_time_offset(frame);

            video_times.push(timestamp_ms - frame_readout_half);
            video_times.push(timestamp_ms + frame_readout_half);
        }

        let (min_video_ms, max_video_ms) =
            video_times
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |acc, timestamp_ms| {
                    (acc.0.min(*timestamp_ms), acc.1.max(*timestamp_ms))
                });

        for ts in self.offsets_adjusted.keys() {
            let timestamp_ms = *ts as f64 / 1000.0;
            if timestamp_ms >= min_video_ms && timestamp_ms <= max_video_ms {
                video_times.push(timestamp_ms);
            }
        }

        let (min_gyro_us, max_gyro_us) =
            video_times
                .iter()
                .fold((i64::MAX, i64::MIN), |acc, timestamp_ms| {
                    let gyro_timestamp_ms =
                        timestamp_ms - self.offset_at_video_timestamp(*timestamp_ms);
                    let gyro_timestamp_us = (gyro_timestamp_ms * 1000.0).round() as i64;
                    (acc.0.min(gyro_timestamp_us), acc.1.max(gyro_timestamp_us))
                });

        Some((min_gyro_us, max_gyro_us))
    }

    fn trim_quats_to_gyro_range(quats: &TimeQuat, start_us: i64, end_us: i64) -> TimeQuat {
        if quats.is_empty() {
            return TimeQuat::new();
        }

        let first_ts = *quats.keys().next().unwrap();
        let last_ts = *quats.keys().next_back().unwrap();
        let start_us = start_us.max(first_ts).min(last_ts);
        let end_us = end_us.max(first_ts).min(last_ts);
        let (start_us, end_us) = if start_us <= end_us {
            (start_us, end_us)
        } else {
            (end_us, start_us)
        };

        let mut ret = TimeQuat::new();
        ret.insert(
            start_us,
            Self::clamped_quat_at_gyro_timestamp(quats, start_us as f64 / 1000.0),
        );
        ret.extend(quats.range(start_us..=end_us).map(|(&ts, &quat)| (ts, quat)),);
        ret.insert(
            end_us,
            Self::clamped_quat_at_gyro_timestamp(quats, end_us as f64 / 1000.0),
        );
        ret
    }

    fn trim_vectors_to_gyro_range(vectors: &TimeVec, start_us: i64, end_us: i64) -> TimeVec {
        if vectors.is_empty() {
            return TimeVec::new();
        }

        let first_ts = *vectors.keys().next().unwrap();
        let last_ts = *vectors.keys().next_back().unwrap();
        let start_us = start_us.max(first_ts).min(last_ts);
        let end_us = end_us.max(first_ts).min(last_ts);
        let (start_us, end_us) = if start_us <= end_us {
            (start_us, end_us)
        } else {
            (end_us, start_us)
        };

        let mut ret = TimeVec::new();
        if let Some(vec) =
            super::smoothing::horizon::HorizonLock::interpolate_gravity_vector(vectors, start_us)
        {
            ret.insert(start_us, vec);
        }
        ret.extend(vectors.range(start_us..=end_us).map(|(&ts, &vec)| (ts, vec)),);
        if let Some(vec) =
            super::smoothing::horizon::HorizonLock::interpolate_gravity_vector(vectors, end_us)
        {
            ret.insert(end_us, vec);
        }
        ret
    }

    fn video_query_range_quaternions_with_metadata(
        &self,
        quats: &TimeQuat,
        file_metadata: &FileMetadata,
        compute_params: &crate::ComputeParams,
    ) -> TimeQuat {
        if let Some((start_us, end_us)) =
            self.video_query_range_us(file_metadata, compute_params)
        {
            Self::trim_quats_to_gyro_range(quats, start_us, end_us)
        } else {
            quats.clone()
        }
    }

    #[cfg(test)]
    fn video_query_range_quaternions(
        &self,
        quats: &TimeQuat,
        compute_params: &crate::ComputeParams,
    ) -> TimeQuat {
        let file_metadata = self.file_metadata.read();
        self.video_query_range_quaternions_with_metadata(quats, &file_metadata, compute_params)
    }

    fn video_query_range_vectors_with_metadata(
        &self,
        vectors: &Option<TimeVec>,
        file_metadata: &FileMetadata,
        compute_params: &crate::ComputeParams,
    ) -> Option<TimeVec> {
        vectors.as_ref().map(|vectors| {
            if let Some((start_us, end_us)) =
                self.video_query_range_us(file_metadata, compute_params)
            {
                Self::trim_vectors_to_gyro_range(vectors, start_us, end_us)
            } else {
                vectors.clone()
            }
        })
    }

    pub fn clamped_quat_at_gyro_timestamp(quats: &TimeQuat, timestamp_ms: f64) -> Quat64 {
        match quats.len() {
            0 => return Quat64::identity(),
            1 => return *quats.values().next().unwrap(),
            _ => {}
        }

        if let Some(&first_ts) = quats.keys().next() {
            if let Some(&last_ts) = quats.keys().next_back() {
                let lookup_ts = ((timestamp_ms * 1000.0).round() as i64)
                    .min(last_ts)
                    .max(first_ts);

                if let Some(quat1) = quats.range(..=lookup_ts).next_back() {
                    if *quat1.0 == lookup_ts {
                        return *quat1.1;
                    }
                    if let Some(quat2) = quats.range(lookup_ts..).next() {
                        let time_delta = (quat2.0 - quat1.0) as f64;
                        let fract = (lookup_ts - quat1.0) as f64 / time_delta;
                        return quat1.1.slerp(quat2.1, fract);
                    }
                }
            }
        }
        Quat64::identity()
    }

    fn quat_at_timestamp(&self, quats: &TimeQuat, mut timestamp_ms: f64) -> Quat64 {
        if self.duration_ms <= 0.0 {
            return Quat64::identity();
        }

        timestamp_ms -= self.offset_at_video_timestamp(timestamp_ms);
        Self::clamped_quat_at_gyro_timestamp(quats, timestamp_ms)
    }

    pub fn org_quat_at_timestamp(&self, timestamp_ms: f64) -> Quat64 {
        self.quat_at_timestamp(&self.quaternions, timestamp_ms)
    }
    pub fn smoothed_quat_at_timestamp(&self, timestamp_ms: f64) -> Quat64 {
        self.quat_at_timestamp(&self.smoothed_quaternions, timestamp_ms)
    }

    pub fn offset_at_timestamp(offsets: &BTreeMap<i64, f64>, timestamp_ms: f64) -> f64 {
        match offsets.len() {
            0 => 0.0,
            1 => *offsets.values().next().unwrap(),
            _ => {
                if let Some(&first_ts) = offsets.keys().next() {
                    if let Some(&last_ts) = offsets.keys().next_back() {
                        let timestamp_us = (timestamp_ms * 1000.0) as i64;
                        let lookup_ts = (timestamp_us).min(last_ts - 1).max(first_ts + 1);
                        if let Some(offs1) = offsets.range(..=lookup_ts).next_back() {
                            if *offs1.0 == lookup_ts {
                                return *offs1.1;
                            }
                            if let Some(offs2) = offsets.range(lookup_ts..).next() {
                                let time_delta = (offs2.0 - offs1.0) as f64;
                                let fract = (timestamp_us - offs1.0) as f64 / time_delta;
                                return offs1.1 + (offs2.1 - offs1.1) * fract;
                            }
                        }
                    }
                }

                0.0
            }
        }
    }
    pub fn offset_at_video_timestamp(&self, timestamp_ms: f64) -> f64 {
        Self::offset_at_timestamp(&self.offsets_adjusted, timestamp_ms)
    }
    pub fn offset_at_gyro_timestamp(&self, timestamp_ms: f64) -> f64 {
        Self::offset_at_timestamp(&self.offsets, timestamp_ms)
    }

    pub fn get_checksum(&self) -> u64 {
        use std::hash::Hasher;
        let file_metadata = self.file_metadata.read();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(v) = &file_metadata.detected_source {
            hasher.write(v.as_bytes());
        }
        if let Some(v) = &self.imu_transforms.imu_orientation {
            hasher.write(v.as_bytes());
        }
        if let Some(v) = &self.imu_transforms.imu_rotation_angles {
            hasher.write_u64(v[0].to_bits());
            hasher.write_u64(v[1].to_bits());
            hasher.write_u64(v[2].to_bits());
        }
        if let Some(v) = &self.imu_transforms.acc_rotation_angles {
            hasher.write_u64(v[0].to_bits());
            hasher.write_u64(v[1].to_bits());
            hasher.write_u64(v[2].to_bits());
        }
        if let Some(v) = &self.imu_transforms.gyro_bias {
            hasher.write_u64(v[0].to_bits());
            hasher.write_u64(v[1].to_bits());
            hasher.write_u64(v[2].to_bits());
        }
        hasher.write(self.file_url.as_bytes());
        hasher.write_u64(self.duration_ms.to_bits());
        hasher.write_u64(self.imu_transforms.imu_lpf.to_bits());
        hasher.write_i32(self.imu_transforms.imu_mf);
        hasher.write_usize(self.raw_imu.len());
        hasher.write_usize(file_metadata.raw_imu.len());
        hasher.write_usize(self.quaternions.len());
        hasher.write_usize(file_metadata.quaternions.len());
        hasher.write_usize(
            file_metadata
                .image_orientations
                .as_ref()
                .map(|v| v.len())
                .unwrap_or_default(),
        );
        hasher.write_usize(file_metadata.lens_positions.len());
        hasher.write_usize(file_metadata.lens_params.len());
        hasher.write_u32(if self.use_gravity_vectors { 1 } else { 0 });
        hasher.write_usize(self.integration_method);
        if let Some(c) = &self.optical_correction {
            c.hash_into(&mut hasher);
            // Switched on or off by the context alone (`refresh_optical_correction`), the correction is the same one, and
            // where it isn't measured (the ends of the clip, which the rest of this looks at) the quaternions are too
            hasher.write_u8(self.optical_correction_applied as u8);
        }
        if let Some(s) = &self.optical_stab {
            s.hash_into(&mut hasher);
            hasher.write_u8(s.applies as u8);
        }
        if let Some(r) = &self.optical_residual {
            r.hash_into(&mut hasher);
            hasher.write_u8(r.applies as u8);
        }
        for (ts, v) in &self.offsets {
            hasher.write_i64(*ts);
            hasher.write_u64(v.to_bits());
        }
        if let Some((ts, q)) = self.quaternions.first_key_value() {
            let v = q.as_vector();
            hasher.write_i64(*ts);
            hasher.write_u64(v[0].to_bits());
            hasher.write_u64(v[1].to_bits());
            hasher.write_u64(v[2].to_bits());
            hasher.write_u64(v[3].to_bits());
        }
        if let Some((ts, q)) = self.quaternions.last_key_value() {
            let v = q.as_vector();
            hasher.write_i64(*ts);
            hasher.write_u64(v[0].to_bits());
            hasher.write_u64(v[1].to_bits());
            hasher.write_u64(v[2].to_bits());
            hasher.write_u64(v[3].to_bits());
        }

        hasher.finish()
    }

    pub fn get_sample_rate(file_metadata: &FileMetadata) -> f64 {
        if file_metadata.raw_imu.len() > 2 {
            Self::readings_per_second(file_metadata.raw_imu.iter().map(|x| x.timestamp_ms))
        } else if file_metadata.quaternions.len() > 2 {
            Self::readings_per_second(file_metadata.quaternions.keys().map(|ts| *ts as f64 / 1000.0))
        } else {
            0.0
        }
    }

    /// A gap in an otherwise uniform sensor clock is missing readings, not a slower sensor.
    fn readings_per_second(times: impl Iterator<Item = f64> + Clone) -> f64 {
        let steps = || times.clone().zip(times.clone().skip(1)).map(|(a, b)| b - a);
        let len = times.clone().count() as f64;
        let mut duration_ms = times.clone().last().unwrap_or_default() - times.clone().next().unwrap_or_default();
        let (shortest, longest) = steps().fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), step| (min.min(step), max.max(step)));
        if longest > shortest * 1.5 {
            let mut sorted: Vec<f64> = steps().collect();
            let middle = sorted.len() / 2;
            let interval = *sorted.select_nth_unstable_by(middle, f64::total_cmp).1;
            let gap = |step: f64| step > interval * 1.5;
            let even = |step: f64| ((step - interval) * 1000.0).abs().round() <= 1.0;
            if interval > 0.0 && steps().all(|step| gap(step) || even(step)) {
                let (gaps, gap_ms) = steps().filter(|step| gap(*step)).fold((0.0, 0.0), |(count, ms), step| (count + 1.0, ms + step));
                if gaps > 0.0 {
                    duration_ms = (duration_ms - gap_ms) * (len - 1.0) / (len - 1.0 - gaps);
                }
            }
        }
        let duration_ms = duration_ms * ((len + 1.0) / len.max(1.0));
        len / (duration_ms / 1000.0)
    }

    pub fn find_bias(&self, timestamp_start: f64, timestamp_stop: f64) -> (f64, f64, f64) {
        let ts_start = timestamp_start - self.offset_at_video_timestamp(timestamp_start);
        let ts_stop = timestamp_stop - self.offset_at_video_timestamp(timestamp_stop);
        let mut bias_vals = [0.0, 0.0, 0.0];
        let mut n = 0;

        let file_metadata = self.file_metadata.read();

        for x in &file_metadata.raw_imu {
            if let Some(g) = x.gyro {
                if x.timestamp_ms > ts_start && x.timestamp_ms < ts_stop {
                    bias_vals[0] -= g[0];
                    bias_vals[1] -= g[1];
                    bias_vals[2] -= g[2];
                    n += 1;
                }
            }
        }
        for b in bias_vals.iter_mut() {
            *b /= n.max(1) as f64;
        }

        (bias_vals[0], bias_vals[1], bias_vals[2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_drops_the_optical_translation() {
        let mut gyro = GyroSource::new();
        gyro.optical_translation = Some(OpticalTranslation::new(Vec::new(), Default::default()));
        assert!(gyro.clone().optical_translation.is_some(), "clones carry it");
        gyro.clear();
        assert!(gyro.optical_translation.is_none());
    }

    #[test]
    fn clear_drops_the_reconstruction() {
        let mut gyro = GyroSource::new();
        gyro.optical_stab = Some(OpticalStabReconstruction::from_samples(vec![(0, [0.001; 3])]));
        assert!(gyro.clone().optical_stab.is_some());
        gyro.clear();
        assert!(gyro.optical_stab.is_none());
    }

    #[test]
    fn checksum_follows_the_reconstruction() {
        let mut gyro = GyroSource::new();
        let base = gyro.get_checksum();
        gyro.optical_stab = Some(OpticalStabReconstruction::from_samples(vec![(0, [0.001; 3])]));
        let active = gyro.get_checksum();
        assert_ne!(active, base);
        gyro.optical_stab.as_mut().unwrap().applies = false;
        assert_ne!(gyro.get_checksum(), active);
        gyro.optical_stab = None;
        assert_eq!(gyro.get_checksum(), base);
    }

    #[test]
    fn integration_rebuilds_reconstruction_before_optical_correction() {
        let mut gyro = GyroSource::new();
        gyro.duration_ms = 1000.0;
        gyro.integration_method = 0;
        gyro.file_metadata.write().quaternions = (0..=10).map(|i| (i * 100_000, Quat64::identity())).collect();
        gyro.integrate();
        let fingerprint = optical_correction::checksum(&gyro.quaternions);
        let mut reconstruction = OpticalStabReconstruction::default();
        reconstruction.enabled = true;
        reconstruction.start_us = -100_000.0;
        reconstruction.spacing_us = 100_000.0;
        reconstruction.coeffs = vec![[0.001, 0.0, 0.0]; 13];
        reconstruction.cutoff_hz = 0.3;
        reconstruction.quats_checksum = fingerprint;
        reconstruction.context_checksum = 42;
        gyro.optical_context = 42;
        gyro.optical_stab = Some(reconstruction);
        gyro.optical_correction = Some(OpticalCorrection {
            enabled: true, start_us: -100_000.0, spacing_us: 100_000.0,
            coeffs: (0..13).map(|i| [0.0, if i % 2 == 0 { 0.016 } else { 0.004 }, 0.0]).collect(),
            quats_checksum: fingerprint, context_checksum: 42, ..Default::default()
        });
        gyro.integrate();
        let result = gyro.optical_stab.as_ref().unwrap();
        assert!(result.is_active());
        assert!((result.at(500_000.0).x - 0.001).abs() < 1e-7);
        assert!(gyro.optical_correction_applied);
        assert!(gyro.quaternions[&500_000].angle() > 0.005);
        gyro.optical_context = 43;
        gyro.integrate();
        assert!(!gyro.optical_stab.as_ref().unwrap().is_active());
        gyro.optical_context = 42;
        gyro.integrate();
        assert!(gyro.optical_stab.as_ref().unwrap().is_active());
    }

    fn init_quat_json(quat: UnitQuaternion<f64>) -> serde_json::Value {
        let q = quat.quaternion();
        serde_json::json!({
            "init quart": {
                "t": 0,
                "v": {
                    "w": q.w,
                    "x": q.i,
                    "y": q.j,
                    "z": q.k
                }
            }
        })
    }

    fn imu_sample(timestamp_ms: f64, accl: [f64; 3]) -> TimeIMU {
        TimeIMU {
            timestamp_ms,
            gyro: Some([0.0, 0.0, 0.0]),
            accl: Some(accl),
            magn: None,
        }
    }

    fn motion_sample(
        timestamp_ms: f64,
        gyro: [f64; 3],
        accl: Option<[f64; 3]>,
        magn: Option<[f64; 3]>,
    ) -> TimeIMU {
        TimeIMU {
            timestamp_ms,
            gyro: Some(gyro),
            accl,
            magn,
        }
    }

    fn metadata_with_motion(keep_video_gyro: bool, samples: Vec<TimeIMU>) -> FileMetadata {
        FileMetadata {
            duration_ms: 1000.0,
            raw_imu: samples,
            keep_video_gyro,
            ..Default::default()
        }
    }

    fn source_with_motion(metadata: FileMetadata) -> GyroSource {
        let mut source = GyroSource::new();
        source.duration_ms = 1000.0;
        source.integration_method = 1;
        source.file_metadata = metadata.into();
        source
    }

    #[test]
    fn integration_and_checksum_golden() {
        // Pins integration and checksum without an optical correction on this toolchain.
        // To obtain the baseline, set GOLDEN to 0, run this test and copy the reported value.
        const GOLDEN: u64 = 10629399600516531805;
        let samples = (0..2000).map(|i| {
            let t = i as f64 / 1000.0;
            motion_sample(i as f64, [
                20.0 * (t * 3.0).sin(),
                15.0 * (t * 5.0).sin(),
                10.0 * (t * 7.0).sin(),
            ], Some([0.0, 0.0, 9.80665]), None)
        }).collect::<Vec<_>>();
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut eat = |v: u64| h = (h ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        for method in [1, 2] {
            let mut gyro = source_with_motion(metadata_with_motion(false, samples.clone()));
            gyro.duration_ms = 2000.0;
            gyro.integration_method = method;
            gyro.integrate();
            assert!(!gyro.quaternions.is_empty());
            for (k, q) in &gyro.quaternions {
                eat(*k as u64);
                for c in [q.w, q.i, q.j, q.k] {
                    eat(c.to_bits());
                }
            }
            eat(gyro.get_checksum());
        }
        assert_eq!(h, GOLDEN);
    }

    fn assert_vector_close(actual: [f64; 3], expected: [f64; 3]) {
        for axis in 0..3 {
            assert!(
                (actual[axis] - expected[axis]).abs() < 1e-9,
                "axis {axis}: actual={actual:?} expected={expected:?}"
            );
        }
    }

    fn integrated_optical_fixture() -> GyroSource {
        let samples = (0..1000).map(|i| {
            let t = i as f64 / 1000.0;
            motion_sample(i as f64, [20.0 * (t * 3.0).sin(), 15.0 * (t * 5.0).sin(),
                10.0 * (t * 7.0).sin()], Some([0.0, 0.0, 9.80665]), None)
        }).collect();
        let mut gyro = source_with_motion(metadata_with_motion(false, samples));
        gyro.integrate();
        assert!(!gyro.quaternions.is_empty());
        gyro
    }

    fn correction_for_quats(quats: &TimeQuat) -> OpticalCorrection {
        OpticalCorrection {
            enabled: true,
            start_us: 200_000.0,
            spacing_us: 50_000.0,
            coeffs: vec![[0.002, -0.001, 0.003]; 8],
            quats_checksum: optical_correction::checksum(quats),
            context_checksum: 7,
            ..Default::default()
        }
    }

    fn video_only_optical_fixture() -> GyroSource {
        let mut gyro = source_with_motion(FileMetadata::default());
        let mut correction = correction_for_quats(&TimeQuat::new());
        correction.video_base = vec![(200_000, [1.0, 0.0, 0.0, 0.0]),
            (700_000, [0.995, 0.0, 0.1, 0.0])];
        correction.quats_checksum = optical_correction::checksum(&correction.base_quats());
        gyro.optical_context = 7;
        gyro.set_optical_correction(Some(correction));
        gyro
    }

    #[test]
    fn per_frame_optical_ends_at_video_duration_with_a_longer_ignored_log() {
        let mut gyro = GyroSource::new();
        let params = StabilizationParams { duration_ms: 1000.0, fps: 30.0, frame_count: 30, ..Default::default() };
        gyro.init_from_params(&params);
        let samples = (0..3000).map(|i| motion_sample(i as f64, [0.0; 3], None, None)).collect();
        gyro.load_from_telemetry(metadata_with_motion(false, samples));
        assert!(gyro.duration_ms > 2900.0);
        gyro.set_ignore_file_motion(true);
        gyro.optical_context = 7;
        gyro.set_optical_correction(video_only_optical_fixture().optical_correction);
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        assert_eq!(gyro.quaternions.last_key_value().unwrap().0, &1_000_000);
    }

    #[test]
    fn correction_applies_only_in_its_context() {
        let mut gyro = integrated_optical_fixture();
        let uncorrected = gyro.quaternions.clone();
        gyro.set_optical_correction(Some(correction_for_quats(&uncorrected)));
        gyro.optical_context = 7;
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        assert!(gyro.optical_correction_applies());
        assert_ne!(gyro.quaternions, uncorrected);
        let mut expected = uncorrected.clone();
        gyro.optical_correction.as_ref().unwrap().apply(&mut expected);
        assert_eq!(gyro.quaternions, expected);
        gyro.optical_context = 8;
        gyro.integrate();
        assert!(!gyro.optical_correction_applied);
        assert!(!gyro.optical_correction_applies());
        assert_eq!(gyro.quaternions, uncorrected);
        gyro.optical_context = 7;
        gyro.optical_correction.as_mut().unwrap().enabled = false;
        gyro.integrate();
        assert!(!gyro.optical_correction_applied);
        assert_eq!(gyro.quaternions, uncorrected);
    }

    #[test]
    fn correction_switches_off_with_the_integration_method_and_back() {
        let mut gyro = integrated_optical_fixture();
        let uncorrected = gyro.quaternions.clone();
        gyro.optical_context = 7;
        gyro.set_optical_correction(Some(correction_for_quats(&uncorrected)));
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        let corrected = gyro.quaternions.clone();
        let mut vqf = gyro.clone();
        vqf.set_optical_correction(None);
        vqf.integration_method = 2;
        vqf.integrate();
        assert_ne!(optical_correction::checksum(&vqf.quaternions),
            optical_correction::checksum(&uncorrected));
        gyro.integration_method = 2;
        gyro.integrate();
        assert!(!gyro.optical_correction_applied);
        assert_eq!(gyro.quaternions, vqf.quaternions);
        gyro.integration_method = 1;
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        assert_eq!(gyro.quaternions, corrected);
    }

    #[test]
    fn video_only_correction_survives_reintegration() {
        let mut gyro = video_only_optical_fixture();
        assert!(!gyro.has_motion());
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        let corrected = gyro.quaternions.clone();
        assert_eq!(corrected.first_key_value().unwrap().0, &0);
        assert_eq!(corrected.last_key_value().unwrap().0, &1_000_000);
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        assert_eq!(gyro.quaternions, corrected);
    }

    #[test]
    fn ignoring_file_motion_leaves_no_quaternions() {
        let mut gyro = integrated_optical_fixture();
        let uncorrected = gyro.quaternions.clone();
        gyro.smoothed_quaternions = uncorrected.clone();
        assert!(gyro.set_ignore_file_motion(true));
        assert!(gyro.quaternions.is_empty());
        assert!(gyro.smoothed_quaternions.is_empty());
        assert!(gyro.set_ignore_file_motion(false));
        assert_eq!(gyro.quaternions, uncorrected);
    }

    #[test]
    fn clearing_a_video_only_correction_leaves_no_quaternions() {
        let mut gyro = video_only_optical_fixture();
        gyro.integrate();
        assert!(!gyro.quaternions.is_empty());
        gyro.smoothed_quaternions = gyro.quaternions.clone();
        gyro.set_optical_correction(None);
        assert!(gyro.quaternions.is_empty());
        assert!(gyro.smoothed_quaternions.is_empty());
        gyro.integrate();
        assert!(gyro.quaternions.is_empty());
        assert!(!gyro.optical_correction_applied);
    }

    #[test]
    fn replacing_a_video_only_correction_clears_without_integrating() {
        let mut gyro = video_only_optical_fixture();
        gyro.integrate();
        gyro.smoothed_quaternions = gyro.quaternions.clone();
        let mut replacement = gyro.optical_correction.clone().unwrap();
        replacement.coeffs[0] = [0.004, 0.0, 0.0];
        gyro.set_optical_correction(Some(replacement));
        assert!(gyro.quaternions.is_empty());
        assert!(gyro.smoothed_quaternions.is_empty());
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        assert!(!gyro.quaternions.is_empty());
        let mut with_motion = integrated_optical_fixture();
        let before = with_motion.quaternions.clone();
        with_motion.set_optical_correction(Some(correction_for_quats(&before)));
        assert_eq!(with_motion.quaternions, before);
    }

    #[test]
    fn checksum_follows_the_applied_flag_of_a_correction() {
        let mut gyro = integrated_optical_fixture();
        // A one-point spline does not touch the first or last quaternion hashed by get_checksum.
        let mut correction = correction_for_quats(&gyro.quaternions);
        correction.coeffs = vec![[0.002, 0.0, 0.0]];
        gyro.set_optical_correction(Some(correction));
        gyro.optical_context = 7;
        gyro.integrate();
        assert!(gyro.optical_correction_applied);
        let applied = gyro.get_checksum();
        gyro.optical_correction_applied = false;
        assert_ne!(applied, gyro.get_checksum());
        gyro.optical_context = 8;
        gyro.integrate();
        assert!(!gyro.optical_correction_applied);
        assert_ne!(applied, gyro.get_checksum());
        gyro.set_optical_correction(None);
        let without_correction = gyro.get_checksum();
        gyro.optical_correction_applied = true;
        assert_eq!(without_correction, gyro.get_checksum());
    }

    #[test]
    fn ignore_file_motion_round_trip() {
        let mut gyro = integrated_optical_fixture();
        {
            let mut md = gyro.file_metadata.write();
            md.quaternions = sentinel_quaternions();
            md.gravity_vectors = Some(BTreeMap::from([(0, Vector3::new(0.0, 0.0, 1.0))]));
            md.image_orientations = Some(sentinel_quaternions());
        }
        gyro.set_offsets(BTreeMap::from([(10_000, 2.5), (700_000, -3.25)]));
        let offsets = gyro.get_offsets().clone();
        let original = gyro.file_metadata.read().clone();
        let clone = gyro.clone();
        assert!(gyro.file_metadata_with_ignored_motion().is_none());
        assert!(gyro.set_ignore_file_motion(true));
        assert!(gyro.ignores_file_motion());
        assert!(!gyro.has_motion());
        {
            let ignored = gyro.file_metadata.read();
            assert!(ignored.raw_imu.is_empty());
            assert!(ignored.quaternions.is_empty());
            assert!(ignored.gravity_vectors.is_none());
            assert!(ignored.image_orientations.is_none());
        }
        assert!(gyro.get_offsets().is_empty());
        assert_eq!(gyro.file_offsets(), &offsets);
        let restored = gyro.file_metadata_with_ignored_motion().unwrap();
        assert_eq!(serde_json::to_value(&restored.raw_imu).unwrap(), serde_json::to_value(&original.raw_imu).unwrap());
        assert_eq!(restored.quaternions, original.quaternions);
        assert_eq!(restored.gravity_vectors, original.gravity_vectors);
        assert_eq!(restored.image_orientations, original.image_orientations);
        assert!(clone.has_motion());
        assert_eq!(clone.get_offsets(), &offsets);
        assert!(!gyro.set_ignore_file_motion(true));
        assert!(gyro.set_ignore_file_motion(false));
        assert!(!gyro.ignores_file_motion());
        let restored = gyro.file_metadata.read();
        assert_eq!(serde_json::to_value(&restored.raw_imu).unwrap(), serde_json::to_value(&original.raw_imu).unwrap());
        assert_eq!(restored.quaternions, original.quaternions);
        assert_eq!(restored.gravity_vectors, original.gravity_vectors);
        assert_eq!(restored.image_orientations, original.image_orientations);
        drop(restored);
        assert_eq!(gyro.get_offsets(), &offsets);
        assert_eq!(gyro.file_offsets(), &offsets);
        assert!(!gyro.set_ignore_file_motion(false));
    }

    #[test]
    fn invalid_duration_does_not_apply_optical_correction() {
        let mut gyro = video_only_optical_fixture();
        gyro.duration_ms = 0.0;
        gyro.quaternions = sentinel_quaternions();
        gyro.optical_uncorrected_checksum = 123;
        let before = gyro.quaternions.clone();
        gyro.integrate();
        assert_eq!(gyro.quaternions, before);
        assert_eq!(gyro.optical_uncorrected_checksum, 123);
        assert!(!gyro.optical_correction_applied);
    }

    #[test]
    fn clearing_gyro_source_discards_correction_and_ignored_motion() {
        let mut gyro = integrated_optical_fixture();
        gyro.set_optical_correction(Some(correction_for_quats(&gyro.quaternions)));
        gyro.set_ignore_file_motion(true);
        gyro.clear();
        assert!(gyro.optical_correction.is_none());
        assert!(!gyro.ignores_file_motion());
        assert!(gyro.file_metadata_with_ignored_motion().is_none());
        assert!(gyro.file_offsets().is_empty());
    }

    fn first_processed_sample(source: &GyroSource) -> TimeIMU {
        let metadata = source.file_metadata.read();
        source.raw_imu(&metadata)[0].clone()
    }

    #[test]
    fn mounting_source_arbitration_rotates_external_but_not_builtin_raw_motion() {
        let samples = vec![
            motion_sample(0.0, [1.0, 0.0, 0.0], None, Some([1.0, 0.0, 0.0])),
            motion_sample(10.0, [1.0, 0.0, 0.0], None, Some([1.0, 0.0, 0.0])),
        ];

        let mut external = source_with_motion(metadata_with_motion(false, samples.clone()));
        external.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
        external.apply_transforms();
        let external_sample = first_processed_sample(&external);
        assert_vector_close(external_sample.gyro.unwrap(), [0.0, -1.0, 0.0]);
        assert_vector_close(external_sample.magn.unwrap(), [0.0, -1.0, 0.0]);

        let mut builtin = source_with_motion(metadata_with_motion(true, samples));
        builtin.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
        builtin.apply_transforms();
        let builtin_sample = first_processed_sample(&builtin);
        assert_vector_close(builtin_sample.gyro.unwrap(), [1.0, 0.0, 0.0]);
        assert_vector_close(builtin_sample.magn.unwrap(), [1.0, 0.0, 0.0]);
        assert_eq!(
            builtin.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
    }

    #[test]
    fn mounting_source_arbitration_tracks_builtin_external_builtin_transition() {
        let sample = || {
            vec![
                motion_sample(0.0, [1.0, 0.0, 0.0], None, None),
                motion_sample(10.0, [1.0, 0.0, 0.0], None, None),
            ]
        };
        let builtin_metadata = metadata_with_motion(true, sample());
        let external_metadata = metadata_with_motion(false, sample());
        let mut source = source_with_motion(builtin_metadata.clone());
        source.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);

        source.apply_transforms();
        assert_vector_close(first_processed_sample(&source).gyro.unwrap(), [1.0, 0.0, 0.0],);

        source.file_metadata = external_metadata.into();
        source.apply_transforms();
        assert_vector_close(first_processed_sample(&source).gyro.unwrap(), [0.0, -1.0, 0.0],);

        source.file_metadata = builtin_metadata.into();
        source.apply_transforms();
        assert_vector_close(first_processed_sample(&source).gyro.unwrap(), [1.0, 0.0, 0.0],);
        assert_eq!(
            source.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
    }

    #[test]
    fn mounting_source_arbitration_ignores_builtin_quaternion_rotation() {
        let mut source = GyroSource::new();
        source.duration_ms = 1000.0;
        source.integration_method = 0;
        source.file_metadata = FileMetadata {
            duration_ms: 1000.0,
            quaternions: BTreeMap::from([
                (0, UnitQuaternion::identity()),
                (1_000_000, UnitQuaternion::identity()),
            ]),
            keep_video_gyro: true,
            ..Default::default()
        }
        .into();
        source.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);

        source.integrate();

        for quat in source.quaternions.values() {
            assert!(quat.angle() < 1e-12, "built-in quaternion was rotated: {quat:?}");
        }
        assert_eq!(
            source.imu_transforms.imu_rotation_angles,
            Some([0.0, -90.0, 0.0])
        );
    }

    #[test]
    fn mounting_source_arbitration_preserves_orientation_and_acc_rotation() {
        let samples = vec![
            motion_sample(0.0, [1.0, 2.0, 3.0], Some([1.0, 0.0, 0.0]), None),
            motion_sample(10.0, [1.0, 2.0, 3.0], Some([1.0, 0.0, 0.0]), None),
        ];
        let mut source = source_with_motion(metadata_with_motion(true, samples));
        source.imu_transforms.imu_orientation = Some("YZX".to_owned());
        source.imu_transforms.set_imu_rotation(0.0, -90.0, 0.0);
        source.imu_transforms.set_acc_rotation(0.0, 0.0, 180.0);

        source.apply_transforms();

        assert_vector_close(source.raw_imu[0].gyro.unwrap(), [2.0, 3.0, 1.0]);
        assert_vector_close(source.raw_imu[0].accl.unwrap(), [0.0, 0.0, -1.0]);
    }

    #[test]
    fn compute_auto_rotation_uses_init_quaternion() {
        let cases = [
            (UnitQuaternion::identity(), 0),
            (
                UnitQuaternion::from_euler_angles(-std::f64::consts::FRAC_PI_2, 0.0, 0.0),
                90,
            ),
            (
                UnitQuaternion::from_euler_angles(0.0, std::f64::consts::FRAC_PI_2, 0.0),
                180,
            ),
            (
                UnitQuaternion::from_euler_angles(std::f64::consts::FRAC_PI_2, 0.0, 0.0),
                270,
            ),
        ];

        for (quat, expected) in cases {
            let additional_data = init_quat_json(quat);
            assert_eq!(
                compute_auto_rotation(Some(&additional_data), &[], 0.0, true),
                Some(expected)
            );
        }
    }

    #[test]
    fn compute_auto_rotation_without_init_quaternion_returns_none() {
        let raw_imu = vec![imu_sample(0.0, [0.0, 0.0, 9.80665])];
        assert_eq!(compute_auto_rotation(None, &raw_imu, 1.0, false), None);
    }

    #[test]
    fn senseflow_segment_auto_rotation_follows_header_gyro_range() {
        for range in [500u32, 1000, 2000] {
            for axis in 0..3 {
                for sign in [-1i16, 1] {
                    let mut data = vec![0u8; 512];
                    data[..9].copy_from_slice(b"SenseFlow");
                    data[12..16].copy_from_slice(b"0001");
                    data[60..64].copy_from_slice(b"XYZ ");
                    data[64..67].copy_from_slice(&[26, 1, 1]);
                    data[76..80].copy_from_slice(&1.0f32.to_le_bytes());
                    data[92..96].copy_from_slice(&1000u32.to_le_bytes());
                    data[152..156].copy_from_slice(&16u32.to_le_bytes());
                    data[164..168].copy_from_slice(&range.to_le_bytes());

                    // All three ranges represent exactly 62.5 deg/s with integer counts.
                    let counts = (2_048_000 / range) as i16 * sign;
                    let mut frame = [0u8; 16];
                    frame[..3].copy_from_slice(&[0xaa, 0x55, 0b11]);
                    let offset = 9 + axis * 2;
                    frame[offset..offset + 2].copy_from_slice(&counts.to_le_bytes());
                    frame[15] = frame[3..15].iter().fold(0u8, |sum, x| sum.wrapping_add(*x));
                    // Zero acceleration isolates gyro integration from gravity correction.
                    for _ in 0..1000 {
                        data.extend_from_slice(&frame);
                    }
                    let size = data.len();
                    let input = Input::from_stream_with_options(
                        &mut std::io::Cursor::new(data),
                        size,
                        "range.bin",
                        |_| {},
                        Arc::new(AtomicBool::new(false)),
                        InputOptions::default(),
                    ).unwrap();
                    let raw_imu = util::normalized_imu_interpolated(&input, Some("XYZ".into())).unwrap();
                    let map = input.samples.as_ref().unwrap()[0].tag_map.as_ref().unwrap();
                    let metadata: &serde_json::Value = map.get(&GroupId::Default).unwrap()
                        .get_t(TagId::Metadata).unwrap();
                    assert_eq!(metadata["gyro_range"].as_f64(), Some(range as f64));
                    assert_eq!(raw_imu.len(), 1000);
                    assert!((raw_imu[0].gyro.unwrap()[axis] - 62.5 * sign as f64).abs() < 1e-9);

                    let mut state = SenseFlowAutoRotationState::default();
                    let rotation = compute_auto_rotation_for_segment_with_state(
                        &mut state, &raw_imu, Some(metadata), None, "header-range",
                    );
                    let mut angle = Vector3::zeros();
                    angle[axis] = (62.5 * sign as f64).to_radians();
                    let expected = UnitQuaternion::from_scaled_axis(angle);
                    let [w, x, y, z] = state.quaternion();
                    let actual = UnitQuaternion::new_normalize(nalgebra::Quaternion::new(
                        w as f64, x as f64, y as f64, z as f64,
                    ));
                    assert!(actual.angle_to(&expected) < 1e-5,
                        "range={range} axis={axis} sign={sign} actual={actual:?}");
                    let expected_rotation = senseflow_auto_rotation_info_from_quat(
                        [expected.w as f32, expected.i as f32, expected.j as f32, expected.k as f32],
                        (0, 0, 0),
                    ).unwrap().output_rotation;
                    assert_eq!(rotation, Some(expected_rotation), "range={range} axis={axis} sign={sign}");
                }
            }
        }
    }

    #[test]
    fn senseflow_segment_auto_rotation_handles_missing_or_invalid_gyro_range() {
        let raw_imu = (0..1000).map(|timestamp_ms| motion_sample(
            timestamp_ms as f64, [62.5, 0.0, 0.0], Some([0.0; 3]), None,
        )).collect::<Vec<_>>();
        let expected = UnitQuaternion::from_scaled_axis(Vector3::new(62.5f64.to_radians(), 0.0, 0.0));
        for metadata in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({ "gyro_range": 0 })),
            Some(serde_json::json!({ "gyro_range": -500 })),
            Some(serde_json::json!({ "gyro_range": "500" })),
            Some(serde_json::json!({ "gyro_range": 1e308 })),
        ] {
            let mut state = SenseFlowAutoRotationState::default();
            let rotation = compute_auto_rotation_for_segment_with_state(
                &mut state, &raw_imu, metadata.as_ref(), None, "invalid-range",
            );
            let [w, x, y, z] = state.quaternion();
            let actual = UnitQuaternion::new_normalize(nalgebra::Quaternion::new(
                w as f64, x as f64, y as f64, z as f64,
            ));
            assert!(actual.angle_to(&expected) < 1e-5, "metadata={metadata:?} actual={actual:?}");
            assert_eq!(rotation, Some(270), "metadata={metadata:?}");
        }
    }

    #[test]
    fn senseflow_mounting_resolution_prefers_telemetry_then_job_snapshot() {
        let telemetry = serde_json::json!({ "install_angle": [0, 90, 0] });
        let resolved = resolve_senseflow_install_angles(
            Some(&telemetry),
            Some([0.0, -90.0, 0.0])
        );
        assert_eq!(resolved.angles, (0, 90, 0));
        assert_eq!(resolved.source, SenseFlowInstallAngleSource::Telemetry);

        let resolved = resolve_senseflow_install_angles(
            Some(&serde_json::json!({})),
            Some([0.0, -90.0, 0.0])
        );
        assert_eq!(resolved.angles, (0, -90, 0));
        assert_eq!(resolved.source, SenseFlowInstallAngleSource::JobMounting);

        let resolved = resolve_senseflow_install_angles(None, None);
        assert_eq!(resolved.angles, (0, 0, 0));
        assert_eq!(resolved.source, SenseFlowInstallAngleSource::Default);

        let resolved = resolve_senseflow_install_angles(
            None,
            Some([0.0, f64::NAN, 0.0])
        );
        assert_eq!(resolved.angles, (0, 0, 0));
        assert_eq!(resolved.source, SenseFlowInstallAngleSource::Default);
    }

    #[test]
    fn senseflow_mounting_presets_map_level_sensor_to_cardinal_rotation() {
        // `None` is the shape top mounting actually takes in production, because
        // an all-zero mounting clears `imu_rotation_angles`. `Some([0,0,0])` is
        // kept as a defensive case only; it is unreachable from the UI.
        let cases = [
            (None, 0, SenseFlowInstallAngleSource::Default),
            (
                Some([0.0, 0.0, 0.0]),
                0,
                SenseFlowInstallAngleSource::JobMounting,
            ),
            (
                Some([0.0, -90.0, 0.0]),
                90,
                SenseFlowInstallAngleSource::JobMounting,
            ),
            (
                Some([0.0, 90.0, 0.0]),
                270,
                SenseFlowInstallAngleSource::JobMounting,
            ),
            (
                Some([0.0, 180.0, 0.0]),
                180,
                SenseFlowInstallAngleSource::JobMounting,
            ),
        ];

        for (job_mounting, expected, expected_source) in cases {
            let resolved = resolve_senseflow_install_angles(None, job_mounting);
            assert_eq!(
                resolved.source, expected_source,
                "mounting={job_mounting:?}"
            );
            let info = senseflow_auto_rotation_info_from_quat(
                [1.0, 0.0, 0.0, 0.0],
                resolved.angles
            )
            .unwrap();
            assert_eq!(info.output_rotation, expected, "mounting={job_mounting:?}");
        }
    }

    /// End-to-end cover for every mounting preset through the real segment
    /// entry point (IMU integration included), then on to the render-target
    /// dimension rule. Only the right-side case has reference material, so the
    /// other three presets are validated with synthetic level-sensor data.
    ///
    /// The sensor frame is the reported 1.6x anamorphic one (3840x3456), so the
    /// 90/270 rows also assert the portrait target the real clip produced.
    #[test]
    fn senseflow_mounting_presets_drive_segment_rotation_and_output_dimensions() {
        const SENSOR: (usize, usize) = (3840, 3456);
        const PORTRAIT: (usize, usize) = (3456, 3840);

        // Top mounting reaches the resolver as `None`, matching what
        // `set_imu_rotation(0,0,0)` actually stores.
        let cases = [
            ("top", None, 0, SENSOR),
            ("right", Some([0.0, -90.0, 0.0]), 90, PORTRAIT),
            ("left", Some([0.0, 90.0, 0.0]), 270, PORTRAIT),
            ("bottom", Some([0.0, 180.0, 0.0]), 180, SENSOR),
        ];

        for (label, job_mounting, expected_rotation, expected_dim) in cases {
            // Gravity on +Z: the camera is level, so any non-zero result comes
            // from the mounting correction rather than the sensor attitude.
            let raw_imu = (0..=1200)
                .map(|timestamp_ms| imu_sample(timestamp_ms as f64, [0.0, 0.0, 9.80665]))
                .collect::<Vec<_>>();
            // A fresh state per preset: the real pre-pass carries state across
            // segments of one gyro file, not across unrelated mountings.
            let mut state = SenseFlowAutoRotationState::default();

            let rotation = compute_auto_rotation_for_segment_with_state(
                &mut state,
                &raw_imu,
                None,
                job_mounting,
                label,
            );
            assert_eq!(rotation, Some(expected_rotation), "mounting={label}");

            assert_eq!(
                crate::rotated_output_dim(SENSOR, expected_rotation as f64),
                expected_dim,
                "mounting={label}"
            );
        }
    }

    #[test]
    fn senseflow_segment_auto_rotation_consumes_right_job_mounting() {
        let raw_imu = (0..=1200)
            .map(|timestamp_ms| imu_sample(timestamp_ms as f64, [0.0, 0.0, 9.80665]))
            .collect::<Vec<_>>();
        let mut state = SenseFlowAutoRotationState::default();

        let result = compute_auto_rotation_for_segment_with_state(
            &mut state,
            &raw_imu,
            None,
            Some([0.0, -90.0, 0.0]),
            "right-mount",
        );

        assert_eq!(result, Some(90));
    }

    #[test]
    fn load_from_telemetry_duration_mismatch_warning_removed() {
        let source = include_str!("mod.rs");
        let needle = concat!(
            "IMU duration",
            " {imu_duration}",
            " is different",
            " than video duration"
        );

        assert!(!source.contains(needle));
    }

    #[test]
    fn debug_auto_rotation_from_bin_file() {
        // 测试1: 用分段 BIN 文件（每个文件独立处理）
        let test_dir =
            "D:/Gyroflow_NiYien/Test_function/AutoRotate/2026-04-09/Temp/2026-04-09_11-38-31_mix";
        let test_path = std::path::Path::new(test_dir);
        if !test_path.exists() {
            eprintln!("Test dir not found, skipping");
            return;
        }

        let expected = [0, 0, 90, 90, 270, 270, 180, 180, 0, 0, 0];

        fn load_bin(file_path: &std::path::Path) -> (Vec<TimeIMU>, serde_json::Value) {
            let mut stream = std::fs::File::open(file_path).unwrap();
            let filesize = stream.metadata().unwrap().len() as usize;
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let options = telemetry_parser::InputOptions::default();
            let input = telemetry_parser::Input::from_stream_with_options(
                &mut stream,
                filesize,
                file_path,
                |_| {},
                cancel,
                options,
            )
            .unwrap();
            let raw_imu =
                telemetry_parser::util::normalized_imu_interpolated(&input, Some("XYZ".into()))
                    .unwrap();
            let mut additional_data = serde_json::Value::Object(serde_json::Map::new());
            if let Some(ref samples) = input.samples {
                for info in samples {
                    if let Some(ref tag_map) = info.tag_map {
                        if let Some(map) =
                            tag_map.get(&telemetry_parser::tags_impl::GroupId::Default)
                        {
                            if let Some(v) = map
                                .get(&telemetry_parser::tags_impl::TagId::Metadata)
                                .map(|t| &t.value)
                            {
                                if let telemetry_parser::tags_impl::TagValue::Json(v) = v {
                                    crate::util::merge_json(&mut additional_data, v.get());
                                }
                            }
                        }
                    }
                }
            }
            (raw_imu, additional_data)
        }

        // 测试1: 分段文件
        eprintln!("\n=== Test 1: Individual split BIN files ===");
        let mut files: Vec<_> = std::fs::read_dir(test_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map_or(false, |e| e == "bin"))
            .collect();
        files.sort();
        let mut state = SenseFlowAutoRotationState::default();
        for (i, file_path) in files.iter().enumerate() {
            let fname = file_path.file_name().unwrap().to_string_lossy().to_string();
            let (raw_imu, additional_data) = load_bin(file_path);
            let result = compute_auto_rotation_for_segment_with_state(
                &mut state,
                &raw_imu,
                Some(&additional_data),
                None,
                &fname,
            );
            let exp = expected.get(i).copied().unwrap_or(-1);
            let got = result.unwrap_or(-1);
            let status = if got == exp { "OK" } else { "FAIL" };
            eprintln!(
                "[split] {}: expected={} got={} (imu_len={})",
                fname,
                exp,
                got,
                raw_imu.len()
            );
        }

        // 测试2: 原始 MIX 文件，按时间范围切片（模拟 batch auto match）
        eprintln!("\n=== Test 2: Original MIX file with time-range slicing ===");
        let mix_path = std::path::Path::new(
            "D:/Gyroflow_NiYien/Test_function/AutoRotate/2026-04-09/2026-04-09_11-38-31_mix.bin",
        );
        if !mix_path.exists() {
            eprintln!("MIX file not found");
            return;
        }

        // 读取第一个 split 文件的 first sample，然后在 MIX 的 raw_imu 中找到匹配时间
        let (mix_imu, mix_additional) = load_bin(mix_path);
        eprintln!(
            "MIX file: total_imu={} first_ts={:.1} last_ts={:.1}",
            mix_imu.len(),
            mix_imu.first().map(|s| s.timestamp_ms).unwrap_or(0.0),
            mix_imu.last().map(|s| s.timestamp_ms).unwrap_or(0.0),
        );

        // 对每个 split 文件，找到其在 MIX 中的起始时间
        let mut state2 = SenseFlowAutoRotationState::default();
        for (i, file_path) in files.iter().enumerate() {
            let fname = file_path.file_name().unwrap().to_string_lossy().to_string();
            let (seg_imu, _) = load_bin(file_path);
            if seg_imu.is_empty() {
                continue;
            }

            // 用 first sample 的 gyro/accl 值在 MIX 中查找匹配位置
            let first_seg = &seg_imu[0];
            let mut found_idx = None;
            for (j, mix_s) in mix_imu.iter().enumerate() {
                if let (Some(sg), Some(mg)) = (first_seg.gyro, mix_s.gyro) {
                    if (sg[0] - mg[0]).abs() < 1e-6
                        && (sg[1] - mg[1]).abs() < 1e-6
                        && (sg[2] - mg[2]).abs() < 1e-6
                    {
                        found_idx = Some(j);
                        break;
                    }
                }
            }

            let Some(idx) = found_idx else {
                eprintln!("[mix] {}: could not find matching sample in MIX!", fname);
                continue;
            };

            let start_ms = mix_imu[idx].timestamp_ms;
            let end_ms = mix_imu
                .last()
                .map(|s| s.timestamp_ms)
                .unwrap_or(start_ms + 100000.0);

            // 模拟 clone_metadata_for_job 的时间切片
            let sliced: Vec<TimeIMU> = mix_imu
                .iter()
                .filter(|s| s.timestamp_ms >= start_ms && s.timestamp_ms <= end_ms)
                .cloned()
                .collect();

            let result = compute_auto_rotation_for_segment_with_state(
                &mut state2,
                &sliced,
                Some(&mix_additional),
                None,
                &fname,
            );
            let exp = expected.get(i).copied().unwrap_or(-1);
            let got = result.unwrap_or(-1);
            let status = if got == exp { "OK" } else { "FAIL" };
            eprintln!(
                "[mix] {}: expected={} got={} (mix_idx={} start_ms={:.1} sliced_len={})",
                fname,
                exp,
                got,
                idx,
                start_ms,
                sliced.len()
            );
        }
    }

    #[test]
    fn niyien_tool_sample_init_quaternion_maps_to_zero() {
        let additional_data = serde_json::json!({
            "init quart": {
                "t": 0,
                "v": {
                    "w": 0.3280279338359833,
                    "x": -0.6184462308883667,
                    "y": -0.3420819640159607,
                    "z": -0.6268119812011719
                }
            }
        });
        assert_eq!(
            compute_auto_rotation(Some(&additional_data), &[], 0.0, true),
            Some(0)
        );
    }

    #[test]
    fn smoothing_source_quaternions_are_limited_to_video_query_range_with_offset() {
        let mut gyro = GyroSource::new();
        gyro.duration_ms = 12_000.0;
        gyro.quaternions = (0..=12)
            .map(|second| {
                (
                    second * 1_000_000,
                    Quat64::from_euler_angles(0.0, second as f64 * 0.01, 0.0),
                )
            })
            .collect();
        gyro.set_offsets(BTreeMap::from([
            (2_000_000, -2_000.0),
            (11_000_000, -2_000.0),
        ]));

        let compute_params = crate::ComputeParams {
            frame_count: 10,
            scaled_fps: 1.0,
            scaled_duration_ms: 10_000.0,
            ..Default::default()
        };
        let source_quaternions =
            gyro.video_query_range_quaternions(&gyro.quaternions, &compute_params);

        assert_eq!(
            source_quaternions.keys().copied().collect::<Vec<_>>(),
            (2..=11).map(|second| second * 1_000_000).collect::<Vec<_>>()
        );
    }

    #[test]
    fn smoothing_source_quaternions_include_per_frame_offsets_readout_and_offset_breakpoints() {
        let mut gyro = GyroSource::new();
        gyro.duration_ms = 12_000.0;
        gyro.quaternions = (0..=12)
            .map(|second| {
                (
                    second * 1_000_000,
                    Quat64::from_euler_angles(0.0, second as f64 * 0.01, 0.0),
                )
            })
            .collect();
        gyro.file_metadata.write().per_frame_time_offsets = vec![500.0, 500.0];
        gyro.set_offsets(BTreeMap::from([
            (0, 0.0),
            (2_000_000, -1_000.0),
            (3_000_000, -1_000.0),
        ]));

        let compute_params = crate::ComputeParams {
            frame_count: 2,
            scaled_fps: 1.0,
            scaled_duration_ms: 2_000.0,
            frame_readout_time: 200.0,
            ..Default::default()
        };
        let source_quaternions =
            gyro.video_query_range_quaternions(&gyro.quaternions, &compute_params);

        assert_eq!(
            source_quaternions.keys().copied().collect::<Vec<_>>(),
            vec![800_000, 1_000_000, 2_000_000, 2_600_000]
        );
    }

    #[derive(Clone, Default)]
    struct RecordingSmoothingAlgorithm {
        duration_ms: Arc<parking_lot::Mutex<Option<f64>>>,
        timestamps: Arc<parking_lot::Mutex<Vec<i64>>>,
    }

    impl SmoothingAlgorithm for RecordingSmoothingAlgorithm {
        fn get_name(&self) -> String {
            "Recording".to_owned()
        }

        fn get_parameters_json(&self) -> serde_json::Value {
            serde_json::json!([])
        }

        fn get_status_json(&self) -> serde_json::Value {
            serde_json::json!([])
        }

        fn set_parameter(&mut self, _name: &str, _val: f64) {}

        fn get_parameter(&self, _name: &str) -> f64 {
            0.0
        }

        fn get_checksum(&self) -> u64 {
            0
        }

        fn smooth(
            &self,
            quats: &TimeQuat,
            duration: f64,
            _compute_params: &crate::ComputeParams,
        ) -> TimeQuat {
            *self.duration_ms.lock() = Some(duration);
            *self.timestamps.lock() = quats.keys().copied().collect();
            quats.clone()
        }
    }

    #[test]
    fn recompute_smoothness_passes_only_video_query_range_to_smoothing_algorithm() {
        let mut gyro = GyroSource::new();
        gyro.duration_ms = 12_000.0;
        gyro.quaternions = (0..=12)
            .map(|second| {
                (
                    second * 1_000_000,
                    Quat64::from_euler_angles(0.0, second as f64 * 0.01, 0.0),
                )
            })
            .collect();

        let compute_params = crate::ComputeParams {
            frame_count: 10,
            scaled_fps: 1.0,
            scaled_duration_ms: 10_000.0,
            ..Default::default()
        };
        let alg = RecordingSmoothingAlgorithm::default();

        gyro.recompute_smoothness(
            &alg,
            crate::smoothing::horizon::HorizonLock::default(),
            &compute_params,
        );

        assert_eq!(
            alg.timestamps.lock().clone(),
            (0..=9).map(|second| second * 1_000_000).collect::<Vec<_>>()
        );
        assert_eq!(*alg.duration_ms.lock(), Some(10_000.0));
    }

    #[test]
    fn sony_readout_scale_keeps_original_when_sample_rates_are_invalid() {
        assert_eq!(
            scale_sony_frame_readout_time(Some(40.0), 0.0, 0.0),
            Some(40.0)
        );
        assert_eq!(
            scale_sony_frame_readout_time(Some(40.0), f64::NAN, 200.0),
            Some(40.0)
        );
    }

    #[test]
    fn sony_readout_scale_scales_when_sample_rates_are_valid() {
        assert_eq!(
            scale_sony_frame_readout_time(Some(40.0), 1000.0, 500.0),
            Some(20.0)
        );
    }

    // §6 GyroSource::integrate two-layer guard tests.

    fn nonempty_raw_imu_blob() -> Vec<TimeIMU> {
        (0..16)
            .map(|i| TimeIMU {
                timestamp_ms: i as f64 * 10.0,
                gyro: Some([0.1, 0.2, 0.3]),
                accl: Some([0.0, 0.0, 9.81]),
                magn: None,
            })
            .collect()
    }

    fn sentinel_quaternions() -> TimeQuat {
        let mut q = TimeQuat::new();
        q.insert(0, Quat64::from_euler_angles(0.1, 0.2, 0.3));
        q.insert(1_000_000, Quat64::from_euler_angles(0.4, 0.5, 0.6));
        q
    }

    #[test]
    fn integrate_with_zero_duration_preserves_quaternions() {
        let mut gs = GyroSource::new();
        let mut md = FileMetadata::default();
        md.raw_imu = nonempty_raw_imu_blob();
        *gs.file_metadata.write() = md;
        gs.integration_method = 2; // VQF
        gs.duration_ms = 0.0;
        let baseline = sentinel_quaternions();
        gs.quaternions = baseline.clone();

        gs.integrate();

        assert_eq!(gs.quaternions, baseline);
    }

    #[test]
    fn integrate_with_nan_duration_preserves_quaternions() {
        let mut gs = GyroSource::new();
        let mut md = FileMetadata::default();
        md.raw_imu = nonempty_raw_imu_blob();
        *gs.file_metadata.write() = md;
        gs.integration_method = 2;
        gs.duration_ms = f64::NAN;
        let baseline = sentinel_quaternions();
        gs.quaternions = baseline.clone();

        gs.integrate();

        assert_eq!(gs.quaternions, baseline);
    }

    #[test]
    fn integrate_preserves_quaternions_when_integrator_returns_empty() {
        // raw_imu is empty so VQFIntegrator returns empty (existing
        // is_empty guard), but duration_ms is valid so the outer entry
        // guard doesn't fire. The match arm conditional MUST preserve
        // the pre-existing quaternions.
        let mut gs = GyroSource::new();
        *gs.file_metadata.write() = FileMetadata::default();
        gs.integration_method = 2;
        gs.duration_ms = 1000.0;
        let baseline = sentinel_quaternions();
        gs.quaternions = baseline.clone();

        gs.integrate();

        assert_eq!(gs.quaternions, baseline);
    }
}

/// Offset of a frame's capture from its time in the video, by the `gyroflow.proto` contract: the frame's start on the
/// camera clock (`FirstFrameTimestamp`, against the video time) to the middle of its exposure and readout. The middle
/// of the rows the video shows, which is the frame's unless the video is the file's other picture (`FrameMapping`).
fn gyroflow_proto_time_offset(
    tag_map: &GroupedTagMap,
    mapping: &FrameMapping,
    direction: ReadoutDirection,
) -> Option<f64> {
    let imager = tag_map.get(&GroupId::Imager)?;
    let first_frame_ts = *(imager.get_t(TagId::FirstFrameTimestamp) as Option<&f64>)?;
    let exposure_time = *(imager.get_t(TagId::ExposureTime) as Option<&f64>).unwrap_or(&0.0);
    let readout_time = *(imager.get_t(TagId::FrameReadoutTime) as Option<&f64>).unwrap_or(&0.0);

    Some(first_frame_ts - exposure_time / 2.0 + readout_time * (0.5 + mapping.centre_shift(direction)))
}

/// How the video shows the frame a file states its per-frame pixel quantities in (the focal length and the principal
/// point in pixels, and where that frame is on the sensor): frame pixel `p` is video pixel `(p + origin) * scale`, in
/// corner coordinates. The video is the decoder's or the host's and the frame the file's, and they needn't agree: a
/// proxy or a host's own resolution scales the frame, and the frames of some files have two pictures, a decoder showing
/// either (a DNG's default crop, which Resolve applies and FFmpeg leaves out; the file names the other picture,
/// `AlternativeFrameSize`, and where the frame is in it, `FrameOriginInAlternative`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum FrameMapping {
    /// The file doesn't say which frame its quantities are in, the video is that frame, or the video is none of the
    /// file's pictures at their aspect ratio: the quantities are taken as they are, the video's.
    AsIs,
    Mapped {
        scale: f64,
        origin: (f64, f64),
        /// The frame's size, and how much of it the video shows (from `-origin`), in frame pixels.
        frame: (f64, f64),
        shown: (f64, f64),
        /// The file leaves the principal point out where it's the frame's centre (the Gyroflow protobuf).
        centred_by_default: bool,
    },
    /// The video isn't the frame at its aspect ratio, and the quantities don't apply (Canon's recorded frame).
    Unusable,
}

impl FrameMapping {
    /// How far off its aspect ratio a scaled copy of a frame can be, from rounding the scaled size.
    const ASPECT_TOLERANCE: f64 = 0.02;

    fn of(tag_map: &GroupedTagMap, video: (usize, usize)) -> Self {
        let (vw, vh) = (video.0 as f64, video.1 as f64);
        if !(vw > 0.0 && vh > 0.0) {
            return Self::AsIs;
        }
        let imager = tag_map.get(&GroupId::Imager);
        let size_tag = |name: &'static str| {
            imager
                .and_then(|x| x.get_t(TagId::Custom(name.into())) as Option<&(u32, u32)>)
                .filter(|x| x.0 > 0 && x.1 > 0)
                .map(|x| (x.0 as f64, x.1 as f64))
        };
        let aspect_error = |(w, h): (f64, f64)| ((w / h) / (vw / vh) - 1.0).abs();
        let mapped = |frame: (f64, f64), picture: (f64, f64), origin: (f64, f64), centred_by_default: bool| {
            if picture == (vw, vh) && picture == frame {
                return Self::AsIs;
            }
            let scale = vw / picture.0;
            Self::Mapped {
                scale,
                origin,
                frame,
                shown: (vw / scale, vh / scale),
                centred_by_default,
            }
        };
        if let Some(frame) = size_tag("FrameSize") {
            // The pictures the video can be: the frame, and the file's other one, with the frame's place in it.
            let mut pictures = vec![(frame, (0.0, 0.0))];
            let other_origin = imager
                .and_then(|x| x.get_t(TagId::Custom("FrameOriginInAlternative".into())) as Option<&(f32, f32)>);
            if let (Some(other), Some(origin)) = (size_tag("AlternativeFrameSize"), other_origin) {
                pictures.push((other, (origin.0 as f64, origin.1 as f64)));
            }
            // The one the video is, else the one closest to its aspect ratio (the frame on a tie).
            let exact = pictures.iter().find(|(picture, _)| *picture == (vw, vh));
            let closest = pictures
                .iter()
                .min_by(|a, b| aspect_error(a.0).total_cmp(&aspect_error(b.0)))
                .filter(|(picture, _)| aspect_error(*picture) < Self::ASPECT_TOLERANCE);
            match exact.or(closest) {
                Some(&(picture, origin)) => mapped(frame, picture, origin, true),
                None => Self::AsIs,
            }
        } else if let Some(frame) = size_tag("ActiveAreaAspectRatio") {
            // Canon's recorded frame: shown scaled, or not at all.
            if aspect_error(frame) < Self::ASPECT_TOLERANCE {
                mapped(frame, frame, (0.0, 0.0), false)
            } else {
                Self::Unusable
            }
        } else {
            Self::AsIs
        }
    }

    fn scale(&self) -> f64 {
        if let Self::Mapped { scale, .. } = self {
            *scale
        } else {
            1.0
        }
    }

    /// A point of the frame, in the video.
    fn point(&self, p: (f32, f32)) -> (f32, f32) {
        match self {
            Self::Mapped { scale, origin, .. } => (
                ((p.0 as f64 + origin.0) * scale) as f32,
                ((p.1 as f64 + origin.1) * scale) as f32,
            ),
            _ => p,
        }
    }

    /// The principal point where the file leaves it out: the frame's centre.
    fn default_principal_point(&self) -> Option<(f32, f32)> {
        match self {
            Self::Mapped {
                frame,
                centred_by_default: true,
                ..
            } => Some(self.point(((frame.0 / 2.0) as f32, (frame.1 / 2.0) as f32))),
            _ => None,
        }
    }

    /// The sensor area the video shows, from the frame's origin and size: as many sensor pixels per frame pixel, over
    /// the frame pixels the video shows.
    fn capture_area(&self, origin: (f32, f32), size: (f32, f32)) -> ((f32, f32), (f32, f32)) {
        match self {
            Self::Mapped {
                origin: o,
                frame,
                shown,
                ..
            } => {
                let k = (size.0 as f64 / frame.0, size.1 as f64 / frame.1);
                (
                    (
                        origin.0 - (o.0 * k.0) as f32,
                        origin.1 - (o.1 * k.1) as f32,
                    ),
                    ((shown.0 * k.0) as f32, (shown.1 * k.1) as f32),
                )
            }
            _ => (origin, size),
        }
    }

    /// The video's extent along the readout over the frame's: the part of the frame's readout time the rows (or the
    /// columns) the video shows take.
    fn readout_extent(&self, direction: ReadoutDirection) -> f64 {
        match self {
            Self::Mapped { frame, shown, .. } => {
                if direction.is_horizontal() {
                    shown.0 / frame.0
                } else {
                    shown.1 / frame.1
                }
            }
            _ => 1.0,
        }
    }

    /// How far the middle of what the video shows is from the frame's middle along the readout, in frame extents.
    fn centre_shift(&self, direction: ReadoutDirection) -> f64 {
        match self {
            Self::Mapped {
                origin,
                frame,
                shown,
                ..
            } => {
                let shift = if direction.is_horizontal() {
                    (shown.0 / 2.0 - origin.0 - frame.0 / 2.0) / frame.0
                } else {
                    (shown.1 / 2.0 - origin.1 - frame.1 / 2.0) / frame.1
                };
                if direction.is_inverted() {
                    -shift
                } else {
                    shift
                }
            }
            _ => 0.0,
        }
    }
}

#[cfg(test)]
mod frame_mapping_tests {
    use super::*;
    use telemetry_parser::tag;
    use telemetry_parser::tags_impl::*;

    fn tags(frame: (u32, u32), other: Option<((u32, u32), (f32, f32))>) -> GroupedTagMap {
        let mut map = GroupedTagMap::new();
        let options = InputOptions::default();
        util::insert_tag(
            &mut map,
            tag!(parsed GroupId::Imager, TagId::Custom("FrameSize".into()), "", u32x2, |v| format!("{v:?}"), frame, vec![]),
            &options,
        );
        if let Some((size, origin)) = other {
            util::insert_tag(
                &mut map,
                tag!(parsed GroupId::Imager, TagId::Custom("AlternativeFrameSize".into()), "", u32x2, |v| format!("{v:?}"), size, vec![]),
                &options,
            );
            util::insert_tag(
                &mut map,
                tag!(parsed GroupId::Imager, TagId::Custom("FrameOriginInAlternative".into()), "", f32x2, |v| format!("{v:?}"), origin, vec![]),
                &options,
            );
        }
        map
    }

    fn near(a: (f32, f32), b: (f64, f64)) -> bool {
        (a.0 as f64 - b.0).abs() < 1e-3 && (a.1 as f64 - b.1).abs() < 1e-3
    }

    #[test]
    fn a_dng_frame_maps_onto_whichever_picture_the_decoder_shows() {
        // The default crop 3840x2160 at 8, 5 of the active area 3856x2170, on 1.556 sensor pixels a pixel
        let dng = tags((3840, 2160), Some(((3856, 2170), (8.0, 5.0))));
        let k = 6000.0 / 3856.0;
        let (origin, size) = ((8.0 * k, 311.72 + 5.0 * k), (3840.0 * k, 2160.0 * k));

        // Resolve shows the default crop: the frame itself
        assert_eq!(FrameMapping::of(&dng, (3840, 2160)), FrameMapping::AsIs);

        // FFmpeg shows the active area: the same pixels, the frame 8, 5 in, and the active area's sensor rows
        let full = FrameMapping::of(&dng, (3856, 2170));
        assert_eq!(full.scale(), 1.0);
        assert!(near(full.point((1920.0, 1080.0)), (1928.0, 1085.0)));
        assert!(near(full.default_principal_point().unwrap(), (1928.0, 1085.0)));
        let (o, s) = full.capture_area(
            (origin.0 as f32, origin.1 as f32),
            (size.0 as f32, size.1 as f32),
        );
        assert!(
            near(o, (0.0, 311.72)) && near(s, (6000.0, 2170.0 * k)),
            "{o:?} {s:?}"
        );
        assert!((full.readout_extent(ReadoutDirection::TopToBottom) - 2170.0 / 2160.0).abs() < 1e-12);
        assert!(
            full.centre_shift(ReadoutDirection::TopToBottom).abs() < 1e-12,
            "the crop is centred"
        );

        // Proxies of either: by their aspect ratio, the frame's on a tie
        let proxy = FrameMapping::of(&dng, (1920, 1080));
        assert_eq!(
            (proxy.scale(), proxy.point((1920.0, 1080.0))),
            (0.5, (960.0, 540.0))
        );
        assert_eq!(proxy.readout_extent(ReadoutDirection::TopToBottom), 1.0);
        let half_full = FrameMapping::of(&dng, (1928, 1085));
        assert!(near(half_full.point((1920.0, 1080.0)), (964.0, 542.5)));

        // None of the pictures: as it is
        assert_eq!(FrameMapping::of(&dng, (1080, 1920)), FrameMapping::AsIs);
        assert_eq!(
            FrameMapping::of(&GroupedTagMap::new(), (1920, 1080)),
            FrameMapping::AsIs
        );
    }

    #[test]
    fn an_uneven_other_picture_moves_the_middle_of_the_readout() {
        // An 80 row frame at the top of a 100 row picture: the video's middle row is 10 rows below the frame's
        let mapping = FrameMapping::of(
            &tags((100, 80), Some(((100, 100), (0.0, 0.0)))),
            (100, 100),
        );
        assert!((mapping.readout_extent(ReadoutDirection::TopToBottom) - 1.25).abs() < 1e-12);
        assert!((mapping.centre_shift(ReadoutDirection::TopToBottom) - 0.125).abs() < 1e-12);
        assert!((mapping.centre_shift(ReadoutDirection::BottomToTop) + 0.125).abs() < 1e-12);
        assert_eq!(mapping.centre_shift(ReadoutDirection::LeftToRight), 0.0);
        assert_eq!(mapping.readout_extent(ReadoutDirection::LeftToRight), 1.0);
    }

    #[test]
    fn canons_recorded_frame_scales_or_doesnt_apply() {
        let mut canon = GroupedTagMap::new();
        util::insert_tag(
            &mut canon,
            tag!(parsed GroupId::Imager, TagId::Custom("ActiveAreaAspectRatio".into()), "", u32x2, |v| format!("{v:?}"), (4096, 2160), vec![]),
            &InputOptions::default(),
        );
        let half = FrameMapping::of(&canon, (2048, 1080));
        assert_eq!((half.scale(), half.default_principal_point()), (0.5, None));
        assert_eq!(FrameMapping::of(&canon, (4096, 2160)), FrameMapping::AsIs);
        assert_eq!(
            FrameMapping::of(&canon, (1920, 1080)),
            FrameMapping::Unusable
        );
    }
}
