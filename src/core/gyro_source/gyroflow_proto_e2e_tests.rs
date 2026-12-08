// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::StabilizationManager;
use crate::stabilization::{ComputeParams, FrameTransform};
use std::io::Cursor;

fn jsonl_sample_stream() -> Vec<u8> {
    let mut lines = Vec::new();
    for frame_idx in 0..4usize {
        let start_us = 1_000.0 + frame_idx as f64 * 40_000.0;
        let ibis_shift_x_nm = (frame_idx as f64 + 1.0) * 150_000.0;
        let ibis_roll_deg = (frame_idx as f64 + 1.0) * 0.35;
        let mut msg = serde_json::json!({
            "magicString": "GyroflowProtobuf",
            "protocolVersion": 1,
            "frame": {
                "startTimestampUs": start_us,
                "endTimestampUs": start_us + 12_000.0,
                "frameNumber": frame_idx + 1,
                "exposureTimeUs": 10_000.0,
                "cropX": 80.0,
                "cropY": 420.0,
                "cropWidth": 3840.0,
                "cropHeight": 2160.0,
                "lens": [{
                    "cameraIntrinsicMatrix": [2000.0, 0.0, 1900.0, 0.0, 2010.0, 1100.0, 0.0, 0.0, 1.0],
                    "focalLengthMm": 24.0,
                    "genericPolynomial": {
                        "coefficients": [1.0, 0.02, -0.01, 0.002]
                    }
                }],
                "imu": [
                    {
                        "sampleTimestampUs": start_us + 1_000.0,
                        "gyroscope": [12.0 + frame_idx as f64 * 3.0, -5.0, 4.0],
                        "accelerometer": [0.0, 0.0, 9.81]
                    },
                    {
                        "sampleTimestampUs": start_us + 6_000.0,
                        "gyroscope": [14.0 + frame_idx as f64 * 3.0, -4.0, 3.0],
                        "accelerometer": [0.0, 0.0, 9.81]
                    }
                ],
                "ibis": [{
                    "sampleTimestampUs": start_us + 3_000.0,
                    "shiftXNm": ibis_shift_x_nm,
                    "shiftYNm": -90_000.0,
                    "rollAngleDegrees": ibis_roll_deg
                }],
                "ois": [{
                    "sampleTimestampUs": start_us + 3_000.0,
                    "shiftXNm": 60_000.0,
                    "shiftYNm": -45_000.0
                }],
                "eis": [{
                    "sampleTimestampUs": start_us + 3_000.0,
                    "meshWarp": {
                        "gridWidth": 3,
                        "gridHeight": 3,
                        "regionWidth": 3840.0,
                        "regionHeight": 2160.0,
                        "warpedXy": [
                            0.0, 0.0, 1920.0, 0.0, 3840.0, 0.0,
                            0.0, 1080.0, 1940.0, 1095.0, 3840.0, 1080.0,
                            0.0, 2160.0, 1920.0, 2160.0, 3840.0, 2160.0
                        ]
                    }
                }]
            }
        });
        if frame_idx == 0 {
            msg["header"] = serde_json::json!({
                "camera": {
                    "cameraBrand": "Lumix",
                    "cameraModel": "S5II",
                    "lensModel": "24mm f/1.8",
                    "pixelPitchXNm": 3000,
                    "pixelPitchYNm": 3000,
                    "sensorPixelWidth": 4000,
                    "sensorPixelHeight": 3000,
                    "imuOrientation": "XYZ"
                },
                "clip": {
                    "frameWidth": 3840,
                    "frameHeight": 2160,
                    "durationUs": 160_000.0,
                    "recordFrameRate": 25.0,
                    "fileFrameRate": 25.0,
                    "imuSampleRate": 200,
                    "frameReadoutTimeUs": 12_000.0,
                    "frameReadoutDirection": "BottomToTop"
                }
            });
        }
        lines.push(msg.to_string());
    }
    lines.join("\n").into_bytes()
}

#[test]
fn non_sony_jsonl_with_ibis_ois_eis_and_generic_polynomial_drives_camera_view_and_frame_transform() {
    let bytes = jsonl_sample_stream();
    let len = bytes.len();
    let mut cursor = Cursor::new(bytes);

    let md = GyroSource::parse_telemetry_file(
        &mut cursor,
        len,
        "lumix_proto_test.jsonl",
        &FileLoadOptions::default(),
        (3840, 2160),
        25.0,
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    assert!(md.is_gyroflow_proto);
    assert!(md.has_camera_view_compensation());
    assert!(md.keep_video_gyro);
    assert!(!md.camera_stab_data.is_empty());
    assert!(md.mesh_correction.has_mesh(0));
    assert_eq!(md.frame_readout_direction, ReadoutDirection::BottomToTop);

    let lp0 = md.lens_params.get(&0).expect("lens params for frame 0");
    assert_eq!(lp0.principal_point, Some((1900.0, 1100.0)));
    for (got, expected) in lp0.distortion_coefficients[..4]
        .iter()
        .zip([1.0_f64, 0.02, -0.01, 0.002])
    {
        assert!((got - expected).abs() < 1e-6, "got={got} expected={expected}");
    }
    assert_eq!(lp0.readout_span_rows, Some(2160.0));
    assert_eq!(lp0.pixel_focal_length, Some((2000.0, 2010.0)));

    let mgr = StabilizationManager::default();
    mgr.init_from_video_data(160.0, 25.0, 4, (3840, 2160));
    mgr.set_size(3840, 2160);
    mgr.set_output_size(3840, 2160);
    assert!(mgr.lens.write().load_from_json_value(&serde_json::json!({
        "calib_dimension": { "w": 3840, "h": 2160 },
        "distortion_model": "generic_polynomial",
        "fisheye_params": {
            "camera_matrix": [[2000.0, 0.0, 1900.0], [0.0, 2010.0, 1100.0], [0.0, 0.0, 1.0]],
            "distortion_coeffs": [1.0, 0.02, -0.01, 0.002]
        }
    })).is_some());

    {
        let mut gyro = mgr.gyro.write();
        gyro.duration_ms = 160.0;
        gyro.load_from_telemetry(md);
    }

    let mut compute = ComputeParams::from_manager(&mgr);
    compute.calculate_camera_fovs();
    assert!(compute.smoothing_uses_camera_view);
    assert_eq!(compute.distortion_model.id(), "generic_polynomial");
    assert!(compute.distortion_model.uses_camera_mesh());

    {
        let gyro = mgr.gyro.read();
        assert!(!gyro.quaternions.is_empty());
        let cam_view = camera_view::smoothing_quaternions(&gyro, &gyro.quaternions, &compute);
        assert_eq!(cam_view.len(), gyro.quaternions.len());
        let max_angle_diff = gyro
            .quaternions
            .iter()
            .zip(cam_view.iter())
            .map(|((ts_a, qa), (ts_b, qb))| {
                assert_eq!(ts_a, ts_b);
                qa.angle_to(qb)
            })
            .fold(0.0_f64, f64::max);
        assert!(
            max_angle_diff > 1e-4,
            "expected non-Sony IBIS+OIS compensation to alter camera_view quaternions, got {max_angle_diff}"
        );
    }

    let tf = FrameTransform::at_timestamp(&compute, 45.0, 1);
    assert!((tf.kernel_params.k[0] - 1.0).abs() < 1e-6);
    assert!((tf.kernel_params.k[1] - 0.02).abs() < 1e-6);
    assert!(tf.mesh_data.first().copied().unwrap_or(0.0) > 10.0);
}

#[test]
fn sony_protobuf_with_readout_span_rows_does_not_double_crop_scale() {
    let mgr = StabilizationManager::default();
    mgr.init_from_video_data(200.0, 25.0, 5, (1920, 1080));
    mgr.set_size(1920, 1080);
    mgr.set_output_size(1920, 1080);
    mgr.set_frame_readout_time(20.0);

    {
        let gyro = mgr.gyro.read();
        let mut fm = gyro.file_metadata.write();
        fm.detected_source = Some("Sony ILCE-7M4".into());
        fm.is_gyroflow_proto = true;
        fm.lens_params.insert(
            0,
            LensParams {
                sensor_size_px: Some((3840, 2160)),
                capture_area_size: Some((1920.0, 1080.0)),
                readout_span_rows: Some(1080.0),
                ..Default::default()
            },
        );
    }

    let mut compute = ComputeParams::from_manager(&mgr);
    compute.frame_readout_time = 20.0;
    let readout_ms = {
        let gyro = mgr.gyro.read();
        let fm = gyro.file_metadata.read();
        FrameTransform::get_frame_readout_time(&compute, false, 0.0, &fm)
    };
    assert!(
        (readout_ms - 20.0).abs() < 1e-6,
        "expected readout_span_rows to preserve protobuf readout 20.0 ms without sensor double-crop, got {readout_ms}"
    );

    // Without readout_span_rows (legacy native Sony path), sensor crop scaling halves 20.0 -> 10.0 ms.
    let legacy_readout_ms = {
        let gyro = mgr.gyro.read();
        gyro.file_metadata.write().lens_params.get_mut(&0).unwrap().readout_span_rows = None;
        let fm = gyro.file_metadata.read();
        FrameTransform::get_frame_readout_time(&compute, false, 0.0, &fm)
    };
    assert!(
        (legacy_readout_ms - 10.0).abs() < 1e-6,
        "expected legacy path without readout_span_rows to scale 20.0 -> 10.0 ms, got {legacy_readout_ms}"
    );
}

#[test]
fn mesh_corrections_kernel_buffer_respects_with_mesh_false() {
    let bytes = jsonl_sample_stream();
    let len = bytes.len();
    let mut cursor = Cursor::new(bytes);

    let md = GyroSource::parse_telemetry_file(
        &mut cursor,
        len,
        "lumix_mesh_toggle.jsonl",
        &FileLoadOptions::default(),
        (3840, 2160),
        25.0,
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    let with_mesh = md.mesh_correction.kernel_buffer(0, true);
    let without_mesh = md.mesh_correction.kernel_buffer(0, false);
    assert!(with_mesh.first().copied().unwrap_or(0.0) > 10.0);
    assert!(
        without_mesh.is_empty() || without_mesh[0] <= 10.0,
        "expected with_mesh=false to omit 9x9 EIS mesh coefficients, got header {:?}",
        without_mesh.first()
    );
}

fn canon_r5_mark_ii_jsonl_bytes() -> Vec<u8> {
    let mut lines = Vec::new();
    let frame_period_us = 1_000_000.0 / (60_000.0 / 1001.0);
    for frame_idx in 0..3usize {
        let start_us = frame_idx as f64 * frame_period_us;
        let mut msg = serde_json::json!({
            "magic_string": "GyroflowProtobuf",
            "protocol_version": 1,
            "frame": {
                "start_timestamp_us": start_us,
                "end_timestamp_us": start_us + frame_period_us,
                "frame_number": frame_idx + 1,
                "imu": [
                    {
                        "sample_timestamp_us": start_us + 1042.708,
                        "gyroscope_x": 1.48 + frame_idx as f64 * 0.2,
                        "gyroscope_y": -1.32,
                        "gyroscope_z": 0.32,
                        "accelerometer_x": -0.001,
                        "accelerometer_y": -1.01,
                        "accelerometer_z": 0.06
                    },
                    {
                        "sample_timestamp_us": start_us + 8341.0,
                        "gyroscope_x": 1.77 + frame_idx as f64 * 0.2,
                        "gyroscope_y": -1.36,
                        "gyroscope_z": 1.22,
                        "accelerometer_x": 0.001,
                        "accelerometer_y": -1.00,
                        "accelerometer_z": 0.06
                    }
                ],
                "ibis": [
                    {
                        "sample_timestamp_us": start_us + 1042.708,
                        "shift_x_nm": 150_081.6 + frame_idx as f64 * 10_000.0,
                        "shift_y_nm": 560_189.2,
                        "roll_angle_degrees": -0.259
                    },
                    {
                        "sample_timestamp_us": start_us + 8341.0,
                        "shift_x_nm": 119_897.0 + frame_idx as f64 * 10_000.0,
                        "shift_y_nm": 512_997.7,
                        "roll_angle_degrees": -0.277
                    }
                ]
            }
        });
        if frame_idx == 0 {
            msg["header"] = serde_json::json!({
                "camera": {
                    "camera_brand": "Canon",
                    "camera_model": "EOS R5 Mark II",
                    "lens_brand": "unknown",
                    "lens_model": "EFR 85mm F1.4 STM MIX II",
                    "pixel_pitch_x_nm": 8800,
                    "pixel_pitch_y_nm": 8800,
                    "sensor_pixel_width": 3840,
                    "sensor_pixel_height": 2160,
                    "imu_orientation": "yxZ"
                },
                "clip": {
                    "frame_width": 3840,
                    "frame_height": 2160,
                    "duration_us": frame_period_us * 3.0,
                    "record_frame_rate": 59.94005994005993,
                    "sensor_frame_rate": 59.94005994005993,
                    "file_frame_rate": 59.94005994005993,
                    "imu_sample_rate": 480,
                    "frame_readout_time_us": 9700.0
                }
            });
        }
        lines.push(msg.to_string());
    }
    lines.join("\n").into_bytes()
}

#[test]
fn canon_r5_mark_ii_jsonl_loads_ibis_readout_and_skips_canon_cndm_deferral() {
    let bytes = canon_r5_mark_ii_jsonl_bytes();
    let len = bytes.len();
    let mut cursor = Cursor::new(bytes);

    let mgr = StabilizationManager::default();
    let fps = 60_000.0 / 1001.0;
    mgr.init_from_video_data(1000.0 / fps * 3.0, fps, 3, (3840, 2160));
    mgr.load_gyro_data(
        &mut cursor,
        len,
        "file:///A_0012C985A261130_011410EJ_CANON.jsonl",
        true,
        &FileLoadOptions::default(),
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    let gyro = mgr.gyro.read();
    let fm = gyro.file_metadata.read();
    assert!(fm.is_gyroflow_proto);
    assert!(fm.keep_video_gyro);
    assert!(fm.has_accurate_timestamps);
    assert!((fm.frame_readout_time.unwrap_or_default() - 9.7).abs() < 1e-6);
    assert!((mgr.params.read().frame_readout_time - 9.7).abs() < 1e-6);
    assert!(!fm.camera_stab_data.is_empty());
    assert!(!fm.camera_stab_data[0].ibis_spline.points().is_empty());
    assert!(fm.canon_deferred_frame_time_offsets.is_empty());
    assert!(!fm.per_frame_time_offsets.is_empty());
    assert!(fm.has_camera_view_compensation());
}

#[test]
fn external_jsonl_overrides_keep_video_gyro_and_preserves_proto_timing() {
    let mgr = StabilizationManager::default();
    let fps = 60_000.0 / 1001.0;
    mgr.init_from_video_data(1000.0 / fps * 3.0, fps, 3, (3840, 2160));
    {
        let gyro = mgr.gyro.read();
        let mut fm = gyro.file_metadata.write();
        fm.detected_source = Some("Canon EOS R5 Mark II".into());
        fm.keep_video_gyro = true;
        fm.raw_imu.push(TimeIMU {
            timestamp_ms: 0.0,
            gyro: Some([0.0; 3]),
            accl: None,
            magn: None,
        });
    }

    // Unrelated non-protobuf JSONL must still be skipped by keep_video_gyro arbitration.
    let non_proto = br#"{"hello":1}"#.to_vec();
    let non_proto_len = non_proto.len();
    mgr.load_gyro_data(
        &mut Cursor::new(non_proto),
        non_proto_len,
        "file:///unrelated.jsonl",
        false,
        &FileLoadOptions::default(),
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(!mgr.gyro.read().file_metadata.read().is_gyroflow_proto);
    assert_eq!(mgr.gyro.read().file_metadata.read().raw_imu.len(), 1);

    // Valid GyroflowProtobuf JSONL must override keep_video_gyro and keep timing/readout.
    let bytes = canon_r5_mark_ii_jsonl_bytes();
    let len = bytes.len();
    mgr.load_gyro_data(
        &mut Cursor::new(bytes),
        len,
        "file:///A_0012C985A261130_011410EJ_CANON.jsonl",
        false,
        &FileLoadOptions::default(),
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    let gyro = mgr.gyro.read();
    let fm = gyro.file_metadata.read();
    assert!(fm.is_gyroflow_proto);
    assert!(gyro.all_metadata);
    assert!(fm.raw_imu.len() >= 6);
    assert!(!fm.camera_stab_data.is_empty());
    assert!(fm.canon_deferred_frame_time_offsets.is_empty());
    assert!(!fm.per_frame_time_offsets.is_empty());
    assert!((mgr.params.read().frame_readout_time - 9.7).abs() < 1e-6);
}

#[test]
fn red_non_komodo_proto_keeps_imu_past_red_filter() {
    let line = serde_json::json!({
        "magic_string": "GyroflowProtobuf",
        "protocol_version": 1,
        "header": {
            "camera": {
                "camera_brand": "RED",
                "camera_model": "V-RAPTOR 8K VV",
                "imu_orientation": "XYZ"
            },
            "clip": {
                "frame_width": 3840,
                "frame_height": 2160,
                "duration_us": 40_000.0,
                "record_frame_rate": 25.0,
                "file_frame_rate": 25.0,
                "imu_sample_rate": 200
            }
        },
        "frame": {
            "start_timestamp_us": 0.0,
            "end_timestamp_us": 10_000.0,
            "frame_number": 1,
            "imu": [{
                "sample_timestamp_us": 1_000.0,
                "gyroscope_x": 3.0,
                "accelerometer_z": 9.81
            }]
        }
    })
    .to_string()
    .into_bytes();
    let len = line.len();
    let md = GyroSource::parse_telemetry_file(
        &mut Cursor::new(line),
        len,
        "v_raptor_proto.jsonl",
        &FileLoadOptions::default(),
        (3840, 2160),
        25.0,
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    assert!(md.is_gyroflow_proto);
    assert!(!md.is_komodo);
    assert!(!md.raw_imu.is_empty());
    assert!(md.keep_video_gyro);
}

#[test]
fn parse_telemetry_file_cache_invalidates_when_sibling_jsonl_appears() {
    let dir = tempfile::tempdir().unwrap();
    let mp4_path = dir.path().join("clip.MP4");
    let jsonl_path = dir.path().join("clip.jsonl");
    let mut mp4_bytes = b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom".to_vec();
    mp4_bytes.extend_from_slice(b"\0\0\0\x20free" );
    mp4_bytes.resize(128, 0);
    std::fs::write(&mp4_path, &mp4_bytes).unwrap();

    // First parse has no sidecar and fails with Unsupported file format (never cached).
    let mp4_url = crate::filesystem::path_to_url(&mp4_path.to_string_lossy());
    {
        let mut f = std::fs::File::open(&mp4_path).unwrap();
        let res = GyroSource::parse_telemetry_file(
            &mut f,
            mp4_bytes.len(),
            &mp4_url,
            &FileLoadOptions::default(),
            (3840, 2160),
            60_000.0 / 1001.0,
            |_| {},
            Arc::new(AtomicBool::new(false)),
        );
        assert!(res.is_err());
    }

    // Even if an unrelated non-protobuf JSONL appears first and then turns into a valid
    // Canon R5 Mark II JSONL sidecar (same video mtime/size), the cache key must invalidate.
    std::fs::write(&jsonl_path, canon_r5_mark_ii_jsonl_bytes()).unwrap();
    let mut f = std::fs::File::open(&mp4_path).unwrap();
    let md = GyroSource::parse_telemetry_file(
        &mut f,
        mp4_bytes.len(),
        &mp4_url,
        &FileLoadOptions::default(),
        (3840, 2160),
        60_000.0 / 1001.0,
        |_| {},
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(md.is_gyroflow_proto);
    assert_eq!(md.detected_source.as_deref(), Some("Canon EOS R5 Mark II"));
    assert!(!md.camera_stab_data.is_empty());
}

#[test]
fn niyien_telemetry_parser_name_enables_proto_contract() {
    assert!(is_gyroflow_proto_parser_name("GyroflowProtobuf"));
    assert!(is_gyroflow_proto_parser_name("NiYienTelemetry"));
    assert!(!is_gyroflow_proto_parser_name("Panasonic"));
    assert!(!is_gyroflow_proto_parser_name("Sony"));
    assert!(!is_gyroflow_proto_parser_name("Canon"));
}

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn pb_key(out: &mut Vec<u8>, field: u32, wire_type: u32) {
    pb_varint(out, ((field as u64) << 3) | wire_type as u64);
}

fn pb_u32(out: &mut Vec<u8>, field: u32, v: u32) {
    pb_key(out, field, 0);
    pb_varint(out, v as u64);
}

fn pb_f32(out: &mut Vec<u8>, field: u32, v: f32) {
    pb_key(out, field, 5);
    out.extend_from_slice(&v.to_le_bytes());
}

fn pb_f64(out: &mut Vec<u8>, field: u32, v: f64) {
    pb_key(out, field, 1);
    out.extend_from_slice(&v.to_le_bytes());
}

fn pb_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    pb_key(out, field, 2);
    pb_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn pb_packed_f32(out: &mut Vec<u8>, field: u32, vals: &[f32]) {
    let mut raw = Vec::with_capacity(vals.len() * 4);
    for v in vals {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    pb_bytes(out, field, &raw);
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..4]);
    body.extend_from_slice(payload);
    mp4_box(kind, &body)
}

fn build_synthetic_nyg1_mp4(with_ois: bool) -> Vec<u8> {
    let nonce: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
    let frame_period_us = 1_000_000.0 / (30_000.0 / 1001.0);
    let mut samples = Vec::new();

    for fidx in 0..4u32 {
        let mut msg = Vec::new();
        pb_bytes(&mut msg, 7, b"NiYienGyr1");
        pb_u32(&mut msg, 8, 1);

        if fidx == 0 {
            let mut cam = Vec::new();
            pb_bytes(&mut cam, 11, b"Panasonic");
            pb_bytes(&mut cam, 12, b"DC-S5");
            pb_bytes(&mut cam, 13, b"2.90");
            pb_bytes(&mut cam, 14, b"Panasonic");
            pb_bytes(&mut cam, 15, b"LUMIX S 20-60/F3.5-5.6");
            pb_u32(&mut cam, 16, 5933);
            pb_u32(&mut cam, 17, 5933);
            pb_u32(&mut cam, 18, 6000);
            pb_u32(&mut cam, 19, 4000);
            pb_bytes(&mut cam, 21, b"XYZ");
            pb_bytes(&mut cam, 22, br#"{"source":"CamCore nyg1 v1.0 VCL"}"#);

            let mut clip = Vec::new();
            pb_u32(&mut clip, 21, 3328);
            pb_u32(&mut clip, 22, 2496);
            pb_f64(&mut clip, 23, frame_period_us * 4.0);
            pb_f32(&mut clip, 24, 30_000.0 / 1001.0);
            pb_f32(&mut clip, 25, 30_000.0 / 1001.0);
            pb_f32(&mut clip, 26, 30_000.0 / 1001.0);
            pb_u32(&mut clip, 28, 500);
            pb_f32(&mut clip, 30, 4.0 / 3.0);
            pb_f64(&mut clip, 31, 44_000.0);

            let mut hdr = Vec::new();
            pb_bytes(&mut hdr, 3, &cam);
            pb_bytes(&mut hdr, 4, &clip);
            pb_bytes(&mut msg, 9, &hdr);
        }

        let start_us = fidx as f64 * frame_period_us;
        let mut fr = Vec::new();
        pb_f64(&mut fr, 31, start_us);
        pb_f64(&mut fr, 32, start_us + 44_000.0);
        pb_u32(&mut fr, 33, fidx + 1);
        pb_u32(&mut fr, 34, 640);
        pb_f64(&mut fr, 35, 10_000.0);
        pb_f32(&mut fr, 40, 0.0);
        pb_f32(&mut fr, 41, 0.0);
        pb_f32(&mut fr, 42, 6000.0);
        pb_f32(&mut fr, 43, 4000.0);

        let mut lens = Vec::new();
        pb_packed_f32(&mut lens, 5, &[2241.0, 0.0, 1664.0, 0.0, 1680.75, 1248.0, 0.0, 0.0, 1.0]);
        pb_f32(&mut lens, 6, 24.0);
        pb_f32(&mut lens, 7, 4.0);
        pb_bytes(&mut fr, 44, &lens);

        for s in 0..4u32 {
            let ts = start_us + (s as f64 + 1.0) * 2_000.0;
            let mut imu = Vec::new();
            pb_f64(&mut imu, 3, ts);
            pb_f32(&mut imu, 4, 8.0 + fidx as f32 + s as f32);
            pb_f32(&mut imu, 5, -3.0);
            pb_f32(&mut imu, 6, 2.0);
            pb_f32(&mut imu, 7, 0.0);
            pb_f32(&mut imu, 8, 0.0);
            pb_f32(&mut imu, 9, 9.81);
            pb_bytes(&mut fr, 45, &imu);

            if with_ois {
                let mut ois = Vec::new();
                pb_f64(&mut ois, 3, ts);
                pb_f32(&mut ois, 4, 12_000.0);
                pb_f32(&mut ois, 5, -8_500.0);
                pb_bytes(&mut fr, 46, &ois);
            }

            let mut ibis = Vec::new();
            pb_f64(&mut ibis, 3, ts);
            pb_f32(&mut ibis, 4, 150_000.0 + fidx as f32 * 5_000.0);
            pb_f32(&mut ibis, 5, -90_000.0);
            pb_f32(&mut ibis, 6, 0.35);
            pb_bytes(&mut fr, 47, &ibis);
        }

        pb_bytes(&mut msg, 10, &fr);

        telemetry_parser::niyien::nyg1_xor_keystream(&mut msg, &nonce, fidx);
        let mut pkt = Vec::with_capacity(16 + msg.len());
        pkt.extend_from_slice(b"NYG1");
        pkt.extend_from_slice(&fidx.to_le_bytes());
        pkt.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        pkt.extend_from_slice(&msg);
        let crc = crc32fast::hash(&pkt);
        pkt.extend_from_slice(&crc.to_le_bytes());
        samples.push(pkt);
    }

    let mut id_mat = [0u8; 36];
    id_mat[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    id_mat[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    id_mat[32..36].copy_from_slice(&0x4000_0000u32.to_be_bytes());

    let ftyp = mp4_box(b"ftyp", b"pana\0\0\x02\0panamp41");
    let build_moov = |chunk_offset: u64| -> Vec<u8> {
        let mut mvhd = Vec::new();
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&90_000u32.to_be_bytes());
        mvhd.extend_from_slice(&(samples.len() as u32 * 3003).to_be_bytes());
        mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
        mvhd.extend_from_slice(&[0u8; 10]);
        mvhd.extend_from_slice(&id_mat);
        mvhd.extend_from_slice(&[0u8; 24]);
        mvhd.extend_from_slice(&2u32.to_be_bytes());

        let mut tkhd = Vec::new();
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&1u32.to_be_bytes());
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&(samples.len() as u32 * 3003).to_be_bytes());
        tkhd.extend_from_slice(&[0u8; 16]);
        tkhd.extend_from_slice(&id_mat);
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&0u32.to_be_bytes());

        let mut mdhd = Vec::new();
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&90_000u32.to_be_bytes());
        mdhd.extend_from_slice(&(samples.len() as u32 * 3003).to_be_bytes());
        mdhd.extend_from_slice(&0x55c4u16.to_be_bytes());
        mdhd.extend_from_slice(&0u16.to_be_bytes());

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&0u32.to_be_bytes());
        hdlr.extend_from_slice(b"meta");
        hdlr.extend_from_slice(&[0u8; 12]);
        hdlr.extend_from_slice(b"NiYienTelemetry\0");

        let url_box = mp4_full_box(b"url ", 0, 1, &[]);
        let mut dref = Vec::new();
        dref.extend_from_slice(&1u32.to_be_bytes());
        dref.extend_from_slice(&url_box);
        let dinf = mp4_box(b"dinf", &mp4_full_box(b"dref", 0, 0, &dref));

        let mut nykh_body = Vec::with_capacity(16);
        let nykh_flags: u16 = if with_ois { 0x000F } else { 0x000B };
        nykh_body.extend_from_slice(&1u16.to_be_bytes());
        nykh_body.extend_from_slice(&nykh_flags.to_be_bytes());
        nykh_body.extend_from_slice(&500u16.to_be_bytes());
        nykh_body.extend_from_slice(&0u16.to_be_bytes());
        nykh_body.extend_from_slice(&nonce);

        let mut nyg1_body = vec![0u8; 8];
        nyg1_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        nyg1_body.extend_from_slice(&mp4_box(b"nykh", &nykh_body));

        let mut stsd = Vec::new();
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&mp4_box(b"nyg1", &nyg1_body));

        let mut stts = Vec::new();
        stts.extend_from_slice(&1u32.to_be_bytes());
        stts.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        stts.extend_from_slice(&3003u32.to_be_bytes());

        let mut stsc = Vec::new();
        stsc.extend_from_slice(&1u32.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes());
        stsc.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes());

        let mut stsz = Vec::new();
        stsz.extend_from_slice(&0u32.to_be_bytes());
        stsz.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for s in &samples {
            stsz.extend_from_slice(&(s.len() as u32).to_be_bytes());
        }

        let mut co64 = Vec::new();
        co64.extend_from_slice(&1u32.to_be_bytes());
        co64.extend_from_slice(&chunk_offset.to_be_bytes());

        let mut stbl = Vec::new();
        stbl.extend_from_slice(&mp4_full_box(b"stsd", 0, 0, &stsd));
        stbl.extend_from_slice(&mp4_full_box(b"stts", 0, 0, &stts));
        stbl.extend_from_slice(&mp4_full_box(b"stsc", 0, 0, &stsc));
        stbl.extend_from_slice(&mp4_full_box(b"stsz", 0, 0, &stsz));
        stbl.extend_from_slice(&mp4_full_box(b"co64", 0, 0, &co64));

        let mut minf = mp4_full_box(b"nmhd", 0, 0, &[]);
        minf.extend_from_slice(&dinf);
        minf.extend_from_slice(&mp4_box(b"stbl", &stbl));

        let mut mdia = mp4_full_box(b"mdhd", 0, 0, &mdhd);
        mdia.extend_from_slice(&mp4_full_box(b"hdlr", 0, 0, &hdlr));
        mdia.extend_from_slice(&mp4_box(b"minf", &minf));

        let mut trak = mp4_full_box(b"tkhd", 0, 3, &tkhd);
        trak.extend_from_slice(&mp4_box(b"mdia", &mdia));

        let mut moov = mp4_full_box(b"mvhd", 0, 0, &mvhd);
        moov.extend_from_slice(&mp4_box(b"trak", &trak));
        mp4_box(b"moov", &moov)
    };

    let moov_len = build_moov(0).len();
    let mdat_data_start = (ftyp.len() + moov_len + 8) as u64;
    let mut mdat_body = Vec::new();
    for s in &samples {
        mdat_body.extend_from_slice(s);
    }

    let mut mp4 = Vec::new();
    mp4.extend_from_slice(&ftyp);
    mp4.extend_from_slice(&build_moov(mdat_data_start));
    mp4.extend_from_slice(&mp4_box(b"mdat", &mdat_body));
    mp4
}

#[test]
fn niyien_nyg1_camera_mp4_e2e_loads_imu_ibis_ois_and_readout() {
    let fps = 30_000.0 / 1001.0;

    // 1. Self-contained synthetic nyg1/nykh MP4 round-trip (always runs, including CI).
    for (label, with_ois) in [("synthetic_nyg1_ibis.mp4", false), ("synthetic_nyg1_ibis_ois.mp4", true)] {
        let bytes = build_synthetic_nyg1_mp4(with_ois);
        let len = bytes.len();
        let md = GyroSource::parse_telemetry_file(
            &mut Cursor::new(bytes),
            len,
            label,
            &FileLoadOptions::default(),
            (3328, 2496),
            fps,
            |_| {},
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_or_else(|e| panic!("failed to parse {label}: {e:?}"));

        assert!(md.is_gyroflow_proto, "{label}: expected is_gyroflow_proto=true");
        assert!(md.keep_video_gyro, "{label}: expected keep_video_gyro=true");
        assert!(md.has_accurate_timestamps, "{label}: expected accurate timestamps");
        assert_eq!(md.detected_source.as_deref(), Some("Panasonic DC-S5"));
        assert!((md.frame_readout_time.unwrap_or_default() - 44.0).abs() < 1e-6);
        assert_eq!(md.raw_imu.len(), 16, "{label}: expected 16 IMU samples");
        assert!(!md.lens_params.is_empty(), "{label}: expected lens_params");
        assert!(!md.per_frame_time_offsets.is_empty(), "{label}: expected per_frame_time_offsets");
        assert!(!md.camera_stab_data.is_empty(), "{label}: expected IBIS camera_stab_data");
        assert!(md.has_camera_view_compensation(), "{label}: expected camera_view compensation");
        let has_ois = md.camera_stab_data.iter().any(|s| !s.ois_spline.points().is_empty());
        assert_eq!(has_ois, with_ois, "{label}: OIS spline presence mismatch");
        let cam_id = md.camera_identifier.as_ref().expect("camera_identifier");
        assert_eq!(cam_id.brand, "Panasonic");
        assert_eq!(cam_id.model, "DC-S5");
    }

    // 2. When the sibling telemetry-parser golden fixtures exist locally, also verify them verbatim.
    let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../telemetry-parser/tests/fixtures");
    for (filename, expect_ois) in [
        ("nyg1_dcs5_ibis.mp4", false),
        ("nyg1_dcs5_ibis_ois.mp4", true),
    ] {
        let path = fixtures_dir.join(filename);
        if !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
        let len = bytes.len();

        let md = GyroSource::parse_telemetry_file(
            &mut Cursor::new(bytes),
            len,
            &path,
            &FileLoadOptions::default(),
            (3328, 2496),
            fps,
            |_| {},
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_or_else(|e| panic!("failed to parse {}: {e:?}", path.display()));

        assert!(md.is_gyroflow_proto, "{filename}: expected is_gyroflow_proto=true");
        assert!(md.keep_video_gyro, "{filename}: expected keep_video_gyro=true");
        assert!(md.has_accurate_timestamps, "{filename}: expected accurate timestamps");
        assert_eq!(md.detected_source.as_deref(), Some("Panasonic DC-S5"));
        assert!((md.frame_readout_time.unwrap_or_default() - 44.0).abs() < 1e-6);
        assert!(md.raw_imu.len() >= 600, "{filename}: expected >=600 IMU samples, got {}", md.raw_imu.len());
        assert!(!md.lens_params.is_empty(), "{filename}: expected lens_params");
        assert!(!md.per_frame_time_offsets.is_empty(), "{filename}: expected per_frame_time_offsets");
        assert!(!md.camera_stab_data.is_empty(), "{filename}: expected IBIS camera_stab_data");
        assert!(md.has_camera_view_compensation(), "{filename}: expected camera_view compensation");
        let has_ois = md.camera_stab_data.iter().any(|s| !s.ois_spline.points().is_empty());
        assert_eq!(has_ois, expect_ois, "{filename}: OIS spline presence mismatch");

        let cam_id = md.camera_identifier.as_ref().expect("camera_identifier");
        assert_eq!(cam_id.brand, "Panasonic");
        assert_eq!(cam_id.model, "DC-S5");
    }
}

#[test]
#[ignore = "requires NIYIEN_REAL_MP4_DIR and telemetry-parser with niyien nyg1 decoder"]
fn real_hardware_nyg1_mp4_gyroflow_core_e2e() {
    let dir = std::env::var("NIYIEN_REAL_MP4_DIR")
        .expect("set NIYIEN_REAL_MP4_DIR to directory containing real camera nyg1 MP4 files");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed to read dir {dir}: {e}"))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov"))
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no MP4/MOV files found in {dir}");

    for path in &files {
        let size = std::fs::metadata(path).unwrap().len() as usize;
        let mut f = std::fs::File::open(path).unwrap();
        let vmd = telemetry_parser::util::get_video_metadata(&mut f, size).unwrap();
        assert!(vmd.width > 0 && vmd.height > 0 && vmd.fps > 0.0);

        let url = crate::filesystem::path_to_url(&path.to_string_lossy());
        let md = GyroSource::parse_telemetry_file(
            &mut f,
            size,
            &url,
            &FileLoadOptions::default(),
            (vmd.width, vmd.height),
            vmd.fps,
            |_| {},
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_or_else(|e| panic!("gyroflow-core parse_telemetry_file failed on {}: {e:?}", path.display()));

        assert!(md.is_gyroflow_proto, "expected is_gyroflow_proto=true");
        assert!(md.keep_video_gyro, "expected keep_video_gyro=true");
        assert!(md.has_accurate_timestamps, "expected accurate timestamps");
        assert!(!md.raw_imu.is_empty(), "expected non-empty raw_imu");
        assert!(!md.per_frame_time_offsets.is_empty(), "expected per_frame_time_offsets");
        assert!(!md.lens_params.is_empty(), "expected lens_params");

        let ibis_splines = md.camera_stab_data.iter().filter(|s| !s.ibis_spline.points().is_empty()).count();
        let ois_splines = md.camera_stab_data.iter().filter(|s| !s.ois_spline.points().is_empty()).count();

        let mgr = StabilizationManager::default();
        let frame_count = (vmd.duration_s * vmd.fps).round().max(1.0) as usize;
        mgr.init_from_video_data(vmd.duration_s * 1000.0, vmd.fps, frame_count, (vmd.width, vmd.height));
        {
            let mut f2 = std::fs::File::open(path).unwrap();
            mgr.load_gyro_data(
                &mut f2,
                size,
                &url,
                true,
                &FileLoadOptions::default(),
                |_| {},
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_or_else(|e| panic!("StabilizationManager::load_gyro_data failed: {e:?}"));
        }
        let integrated_quats = {
            let gyro = mgr.gyro.read();
            gyro.quaternions.len()
        };
        assert!(integrated_quats > 0, "expected integrated quaternions from real hardware IMU");

        println!(
            "[REAL_HARDWARE_GYROFLOW_CORE] {} video={}x{}@{:.3}fps dur={:.3}s detected={:?} cam_id={:?} readout_ms={:?} raw_imu={} quats={} lens_params={} time_offsets={} stab_frames={} (ibis={}, ois={}) camera_view={} verdict={:?}",
            path.display(),
            vmd.width,
            vmd.height,
            vmd.fps,
            vmd.duration_s,
            md.detected_source,
            md.camera_identifier.as_ref().map(|c| format!("{} {} ({})", c.brand, c.model, c.lens_info)),
            md.frame_readout_time,
            md.raw_imu.len(),
            integrated_quats,
            md.lens_params.len(),
            md.per_frame_time_offsets.len(),
            md.camera_stab_data.len(),
            ibis_splines,
            ois_splines,
            md.has_camera_view_compensation(),
            md.additional_data.get("stabilization_verdict"),
        );
    }
}
