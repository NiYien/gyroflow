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
