// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2022 Adrian <adrian.eddy at gmail>

use super::FFmpegError;
use super::ffmpeg_video::RateControl;
use super::ffmpeg_video_converter::Converter;
use ffmpeg_next::Dictionary;
use ffmpeg_next::ffi;
use ffmpeg_next::frame;
use itertools::Itertools;
use qmetaobject::QString;
use qmetaobject::QUrl;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;

// Blackmagic RAW (driven here through MDK) is not safe to decode from several
// threads at once: decoding a batch of .braw files concurrently (e.g. fetching
// queue thumbnails) corrupts the process heap and crashes with an access
// violation in the native decoder (observed as MSVCP140 0xc0000005, with the
// crash site drifting between runs and even defeating the crash handler —
// classic heap corruption). A single .braw decodes fine. Serialize every BRAW
// decode session behind this global lock so the native SDK is only ever
// touched by one thread at a time. Non-BRAW formats never take this lock.
static BRAW_DECODE_LOCK: Mutex<()> = Mutex::new(());

// RED RAW / Nikon NEV (driven here through MDK -> R3D SDK) is likewise unsafe
// to initialize or decode concurrently across worker threads: overlapping
// get_video_info / thumbnail / batch sessions spin up multiple GPU R3DDecoder
// instances (each allocating host/GPU pools and worker threads) and can corrupt
// the process heap without a minidump. Serialize every R3D/NEV MDKProcessor
// session behind this process-wide lock.
static R3D_DECODE_LOCK: Mutex<()> = Mutex::new(());

pub fn is_r3d_url(url: &str) -> bool {
    let lower = gyroflow_core::filesystem::get_filename(url).to_ascii_lowercase();
    lower.ends_with(".r3d") || lower.ends_with(".nev")
}

/// Reduced-resolution decoder options for lightweight R3D/NEV probe and
/// thumbnail reads. Avoids full-resolution 8K frame buffer allocation (~906 MB
/// per reader) while preserving full source dimensions via MDKPlayer's
/// `SourceVideoInfo` snapshot (native RED) and `correct_raw_source_size`
/// (Nikon R3D/NEV).
pub fn r3d_probe_decoder_options(url: &str) -> Option<Dictionary<'static>> {
    if is_r3d_url(url) {
        let mut opts = Dictionary::new();
        opts.set("scale", "1/8");
        Some(opts)
    } else {
        None
    }
}

pub struct MDKProcessor {
    pub mdk: qml_video_rs::video_item::MDKVideoItem,
    format: ffmpeg_next::format::Pixel,
    pub custom_decoder: String,
    url: String,
    pub on_frame_callback: Option<
        Box<
            dyn FnMut(
                    i64,
                    &mut frame::Video,
                    Option<&mut frame::Video>,
                    &mut Converter,
                    &mut RateControl,
                ) -> Result<(), FFmpegError>
                + 'static,
        >,
    >,
    // Held for the whole decode session when the source is a .braw or .r3d/.nev
    // file so the native RAW SDK is accessed by only one thread at a time; None
    // for every other format. Declared last so `mdk` is dropped (and its native
    // decoder torn down) before releasing the lock.
    _decode_guard: Option<std::sync::MutexGuard<'static, ()>>,
}
impl Drop for MDKProcessor {
    fn drop(&mut self) {
        gyroflow_core::filesystem::stop_accessing_url(&self.url, false);
    }
}

impl MDKProcessor {
    pub fn from_file(url: &str, decoder_options: Option<Dictionary>, gpu_edcoding: bool) -> Self {
        gyroflow_core::filesystem::start_accessing_url(url, false);

        let mut custom_decoder = String::new(); // eg. BRAW:format=rgba64le
        let mut format = ffmpeg_next::format::Pixel::RGBA;
        let filename = gyroflow_core::filesystem::get_filename(url);
        let lower = filename.to_ascii_lowercase();
        let is_braw = lower.ends_with("braw");
        let is_r3d = lower.ends_with("r3d") || lower.ends_with("nev");

        let mut options: String = decoder_options
            .map(|x| x.into_iter().map(|x| format!("{}={}", x.0, x.1)).join(":"))
            .unwrap_or_default();
        if !options.is_empty() {
            options.insert(0, ':');
        }

        if is_braw {
            let gpu = if gpu_edcoding { "auto" } else { "no" }; // Disable GPU decoding for BRAW
            custom_decoder = format!("BRAW:gpu={}{}", gpu, options);
        }
        if is_r3d {
            format = ffmpeg_next::format::Pixel::BGRA;
            custom_decoder = format!("R3D:gpu=auto{}", options);
        }

        // Take the global RAW SDK lock BEFORE constructing MDKVideoItem and
        // calling setUrl, and hold it until this processor is dropped, so the
        // whole create -> decode -> stop -> teardown session is serialized
        // against any other session for the same SDK on another thread.
        let decode_guard = if is_braw {
            Some(BRAW_DECODE_LOCK.lock().unwrap_or_else(|p| p.into_inner()))
        } else if is_r3d {
            Some(R3D_DECODE_LOCK.lock().unwrap_or_else(|p| p.into_inner()))
        } else {
            None
        };

        let mut mdk = qml_video_rs::video_item::MDKVideoItem::default();
        if let Some(decoder) = crate::crm::decoder_for_url(url) {
            custom_decoder = decoder;
            crate::crm::configure_player(&mut mdk, url);
        }
        if let Some(decoder) = crate::xocn::decoder_for_url(url) {
            custom_decoder = decoder;
        }
        ::log::info!("Custom decoder: {custom_decoder}");

        mdk.setUrl(
            QUrl::from(QString::from(url)),
            QString::from(custom_decoder.clone()),
        );
        Self {
            mdk,
            url: url.to_owned(),
            format,
            custom_decoder,
            on_frame_callback: None,
            _decode_guard: decode_guard,
        }
    }
    pub fn on_frame<F>(&mut self, cb: F)
    where
        F: FnMut(
                i64,
                &mut frame::Video,
                Option<&mut frame::Video>,
                &mut Converter,
                &mut RateControl,
            ) -> Result<(), FFmpegError>
            + 'static,
    {
        self.on_frame_callback = Some(Box::new(cb));
    }

    pub fn start_decoder_only(
        &mut self,
        ranges: Vec<(f64, f64)>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<(), FFmpegError> {
        if self.custom_decoder == "XOCN" {
            let mut callback = self.on_frame_callback.take();
            let mut converter = Converter::default();
            return crate::xocn::process(&self.url, ranges, cancel_flag, move |timestamp, frame| {
                if let Some(callback) = callback.as_mut() {
                    callback(timestamp, frame, None, &mut converter, &mut RateControl::default())?;
                }
                Ok(())
            });
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if self.custom_decoder.starts_with("CRM:") {
            let mut callback = self.on_frame_callback.take();
            let mut converter = Converter::default();
            return crate::crm::process(&self.url, ranges, cancel_flag, move |timestamp, frame| {
                if let Some(cb) = callback.as_mut() {
                    cb(timestamp, frame, None, &mut converter, &mut RateControl::default())?;
                }
                Ok(())
            });
        }
        let ranges_ms = ranges
            .into_iter()
            .map(|(from, to)| (from as usize, to as usize))
            .collect();
        let mut cb = self.on_frame_callback.take();

        let (tx, rx) = futures_intrusive::channel::shared::oneshot_channel();

        let mut converter = Converter::default();
        let mut ffmpeg_frame = None;
        let format = self.format;
        self.mdk.startProcessing(
            0,
            0,
            0,
            false,
            &self.custom_decoder,
            ranges_ms,
            move |frame_num,
                  timestamp_ms,
                  width,
                  height,
                  _org_width,
                  _org_height,
                  _fps,
                  _duration_ms,
                  _frame_count,
                  data| {
                if frame_num < 0 || data.is_empty() {
                    let _ = tx.send(frame_num != -2);
                    return true;
                }

                if let Some(ref mut cb) = cb {
                    let timestamp_us = (timestamp_ms * 1000.0).round() as i64;
                    if ffmpeg_frame.is_none() {
                        let mut frame = ffmpeg_next::frame::Video::empty();
                        frame.set_format(format);
                        frame.set_width(width);
                        frame.set_height(height);
                        ffmpeg_frame = Some(frame);
                    }
                    let ffmpeg_frame = ffmpeg_frame.as_mut().unwrap();

                    unsafe {
                        (*ffmpeg_frame.as_mut_ptr()).buf[0] = ffi::av_buffer_create(
                            data.as_mut_ptr(),
                            data.len(),
                            Some(noop),
                            std::ptr::null_mut(),
                            0,
                        );
                        (*ffmpeg_frame.as_mut_ptr()).data[0] = data.as_mut_ptr();
                        (*ffmpeg_frame.as_mut_ptr()).linesize[0] =
                            data.len() as i32 / height as i32;
                    }
                    if let Err(e) = cb(
                        timestamp_us,
                        ffmpeg_frame,
                        None,
                        &mut converter,
                        &mut RateControl::default(),
                    ) {
                        ::log::error!("mdk_processor error: {:?}", e);
                        return false;
                    }
                }
                !cancel_flag.load(Relaxed)
            },
        );

        let succeeded = pollster::block_on(rx.receive()).unwrap_or(false);

        std::thread::sleep(std::time::Duration::from_millis(100));
        self.mdk.stopProcessing(0);

        if !succeeded {
            log::error!(target: "video.codec", "MDK processing prepare failed: {}", self.url);
            return Err(FFmpegError::InternalError(ffmpeg_next::Error::InvalidData));
        }
        Ok(())
    }
}

unsafe extern "C" fn noop(_opaque: *mut std::os::raw::c_void, _data: *mut u8) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3d_probe_decoder_options_sets_eighth_scale_for_r3d_and_nev_only() {
        for url in [
            "file:///G:/8K%20HK/A006_C042_01010B_001.R3D",
            "file:///D:/clips/test.r3d",
            "file:///D:/clips/ZR1_0260.NEV",
            "file:///D:/clips/clip.nev",
        ] {
            assert!(is_r3d_url(url), "expected R3D/NEV url: {url}");
            let opts = r3d_probe_decoder_options(url).expect("R3D/NEV probe options");
            assert_eq!(opts.get("scale"), Some("1/8"));
        }

        for url in [
            "file:///D:/clips/A001.braw",
            "file:///D:/clips/C0001.MP4",
            "file:///D:/clips/M001.CRM",
        ] {
            assert!(!is_r3d_url(url), "unexpected R3D/NEV url: {url}");
            assert!(r3d_probe_decoder_options(url).is_none());
        }
    }

    #[test]
    fn r3d_decode_lock_serializes_concurrent_threads() {
        use std::sync::atomic::AtomicUsize;

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let active = active.clone();
            let max_active = max_active.clone();
            handles.push(std::thread::spawn(move || {
                let _guard = R3D_DECODE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                let cur = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                max_active.fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(10));
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_active.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    #[ignore = "requires native BRAW runtime, GYROFLOW_BRAW_TEST_FILE and GYROFLOW_BRAW_TEST_SIZE=width,height"]
    fn braw_source_dimensions_reach_sync_geometry() {
        let source = std::env::var("GYROFLOW_BRAW_TEST_FILE").unwrap();
        let expected: Vec<usize> = std::env::var("GYROFLOW_BRAW_TEST_SIZE").unwrap()
            .split(',').map(|v| v.parse().unwrap()).collect();
        assert_eq!(expected.len(), 2);
        let expected = (expected[0], expected[1]);
        qml_video_rs::video_item::MDKVideoItem::setGlobalOption("plugins", "mdk-braw:mdk-r3d");
        let url = gyroflow_core::filesystem::path_to_url(&source);
        let info = crate::rendering::VideoProcessor::get_video_info(&url).unwrap();
        assert_eq!((info.width as usize, info.height as usize), expected);

        let manager = gyroflow_core::StabilizationManager::default();
        manager.init_from_video_data(info.duration_ms, info.fps, info.frame_count,
            (info.width as usize, info.height as usize));
        manager.params.write().output_size = expected;
        let mut file = std::fs::File::open(&source).unwrap();
        let length = file.metadata().unwrap().len() as usize;
        manager.load_gyro_data(&mut file, length, &url, true, &Default::default(), |_| {},
            Arc::new(AtomicBool::new(false))).unwrap();
        let lens = manager.lens.read();
        assert_eq!((lens.calib_dimension.w, lens.calib_dimension.h), expected);
        drop(lens);
        let focal = manager.gyro.read().file_metadata.read().lens_params.values()
            .next().unwrap().pixel_focal_length.unwrap();
        let params = gyroflow_core::stabilization::ComputeParams::from_manager(&manager);
        assert_eq!((params.width, params.height), expected);
        // The same sensor point must give the same bearing at every tracking resolution.
        // Near the optical axis, the independent paraxial reference uses source pixels.
        let reference = (expected.0 as f32 * 0.001 / focal.0, expected.1 as f32 * 0.001 / focal.1);
        for divisor in [1, 2, 8] {
            let dims = ((expected.0 / divisor) as u32, (expected.1 / divisor) as u32);
            let points = [(dims.0 as f32 * 0.501, dims.1 as f32 * 0.501)];
            let rays = gyroflow_core::stabilization::undistort_points_for_optical_flow(&points, 0, &params, dims);
            assert!((rays[0].0 - reference.0).abs() < 1e-6, "{divisor}: {rays:?}");
            assert!((rays[0].1 - reference.1).abs() < 1e-6, "{divisor}: {rays:?}");
        }
    }

    #[test]
    #[ignore = "requires the native MDK/BRAW runtime and GYROFLOW_BRAW_TEST_FILE"]
    fn braw_failed_open_returns_error_and_allows_next_file() {
        let source = std::env::var("GYROFLOW_BRAW_TEST_FILE").unwrap();
        assert!(std::path::Path::new(&source).is_file());
        qml_video_rs::video_item::MDKVideoItem::setGlobalOption("plugins", "mdk-braw:mdk-r3d");
        let missing = tempfile::tempdir().unwrap().path().join("missing.braw");
        let missing_url = gyroflow_core::filesystem::path_to_url(missing.to_str().unwrap());
        let source_url = gyroflow_core::filesystem::path_to_url(&source);

        assert!(matches!(
            crate::rendering::VideoProcessor::get_video_info(&missing_url),
            Err(ffmpeg_next::Error::InvalidData)
        ));
        {
            let mut processor = MDKProcessor::from_file(&missing_url, None, false);
            assert!(matches!(
                processor.start_decoder_only(vec![], Arc::new(AtomicBool::new(false))),
                Err(FFmpegError::InternalError(ffmpeg_next::Error::InvalidData))
            ));
        }

        // Both failed operations must release the BRAW lock before another file opens.
        let info = crate::rendering::VideoProcessor::get_video_info(&source_url).unwrap();
        assert!(info.width > 0 && info.height > 0 && info.fps > 0.0);
        let mut processor = MDKProcessor::from_file(&source_url, None, false);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_frame = cancel.clone();
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frames_on_frame = frames.clone();
        processor.on_frame(move |_, frame, _, _, _| {
            assert!(frame.width() > 0 && frame.height() > 0);
            frames_on_frame.fetch_add(1, Relaxed);
            cancel_on_frame.store(true, Relaxed);
            Ok(())
        });
        processor.start_decoder_only(vec![], cancel).unwrap();
        assert_eq!(frames.load(Relaxed), 1);
    }
}
