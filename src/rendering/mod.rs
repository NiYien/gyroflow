// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>
// Ported from upstream gyroflow 322cb312 + eabdc789

mod audio_resampler;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_analysis_decoder;
mod encoder_error;
mod export_timing;
mod ffmpeg_audio;
pub mod ffmpeg_hw;
pub mod ffmpeg_processor;
mod ffmpeg_video;
mod ffmpeg_video_converter;
pub mod gpu_codec_blocklist;
pub mod mdk_processor;
pub mod mobile_export;
pub mod optical_correction_smoke;
pub mod queue_optical;
pub mod render_queue;
pub mod sync_regress;
pub mod video_processor;
pub mod zero_copy;
use gyroflow_core::settings;
use zero_copy::*;
#[cfg(target_os = "android")]
pub mod ffmpeg_android;

pub use self::ffmpeg_processor::{FFmpegError, FfmpegProcessor};
pub(crate) use self::encoder_error::take_message_marker as take_encoder_error_marker;
pub use self::video_processor::VideoProcessor;
use crate::core::{StabilizationManager, stabilization::*};
use ffmpeg_next::{Error, codec, ffi, format::Pixel, frame::Video};
use gyroflow_core::gpu::Buffers;
use parking_lot::RwLock;
use render_queue::RenderOptions;
use std::cell::RefCell;
use std::ffi::c_void;
use std::os::raw::c_char;
use std::os::raw::c_int;
use std::rc::Rc;
use std::sync::{Arc, atomic::AtomicBool};

#[derive(Debug, PartialEq, Clone, Copy)]
enum GpuType {
    Nvidia,
    Amd,
    Intel,
    AppleSilicon,
    Android,
    WindowsArm,
    Unknown,
}
lazy_static::lazy_static! {
    static ref GPU_TYPE: RwLock<GpuType> = RwLock::new(GpuType::Unknown);
    static ref GPU_DEVICE_TYPE: RwLock<gyroflow_core::gpu::ProcessingDeviceType> =
        RwLock::new(gyroflow_core::gpu::ProcessingDeviceType::Unknown);
    static ref GPU_DEVICE_TYPES_BY_NAME: RwLock<Vec<(String, String, gyroflow_core::gpu::ProcessingDeviceType)>> =
        RwLock::new(Vec::new());
}

fn is_amd_gpu_name(lower: &str) -> bool {
    lower.contains("amd")
        || lower.contains("advanced micro devices")
        || lower.contains("radeon")
        || lower.starts_with("gfx9")
        || lower.starts_with("gfx10")
        || lower.starts_with("gfx11")
        || lower.starts_with("gfx12")
}

fn infer_amd_integrated_from_name(lower: &str) -> bool {
    if !is_amd_gpu_name(lower) {
        return false;
    }
    let looks_discrete = lower.contains(" rx ")
        || lower.contains("radeon rx")
        || lower.contains("radeon pro")
        || lower.contains("firepro")
        || lower.contains("instinct")
        || lower.contains("vega 56")
        || lower.contains("vega 64");
    if looks_discrete {
        return false;
    }
    lower.contains("radeon(tm) graphics")
        || lower.contains("radeon graphics")
        || lower.contains("vega 3")
        || lower.contains("vega 6")
        || lower.contains("vega 7")
        || lower.contains("vega 8")
        || lower.contains("vega 10")
        || lower.contains("vega 11")
        || lower.contains("610m")
        || lower.contains("660m")
        || lower.contains("680m")
        || lower.contains("740m")
        || lower.contains("760m")
        || lower.contains("780m")
        || lower.contains("860m")
        || lower.contains("880m")
        || lower.contains("890m")
}

pub fn cache_gpu_device_types(devices: &[gyroflow_core::gpu::ProcessingDeviceInfo]) {
    let mut cache = GPU_DEVICE_TYPES_BY_NAME.write();
    *cache = devices
        .iter()
        .map(|d| {
            (
                d.list_name.to_ascii_lowercase(),
                d.display_name.to_ascii_lowercase(),
                d.device_type,
            )
        })
        .collect();
}

pub fn set_gpu_device_info(name: &str, device_type: gyroflow_core::gpu::ProcessingDeviceType) {
    set_gpu_type_from_name_with_device_type(name, Some(device_type));
}

pub fn set_gpu_type_from_name(name: &str) {
    set_gpu_type_from_name_with_device_type(name, None);
}

fn set_gpu_type_from_name_with_device_type(
    name: &str,
    explicit_device_type: Option<gyroflow_core::gpu::ProcessingDeviceType>,
) {
    if name.is_empty() {
        return;
    }
    ffmpeg_hw::clear_devices();
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("quadro") || lower.contains("grid") {
        *GPU_TYPE.write() = GpuType::Nvidia;
    } else if is_amd_gpu_name(&lower) {
        *GPU_TYPE.write() = GpuType::Amd;
    } else if lower.contains("intel") && !lower.contains("intel(r) core(tm)") {
        *GPU_TYPE.write() = GpuType::Intel;
    } else if lower.contains("apple m")
        || (cfg!(target_os = "ios") && lower.contains("apple "))
    {
        *GPU_TYPE.write() = GpuType::AppleSilicon;
    } else if lower.contains("adreno") {
        *GPU_TYPE.write() = if cfg!(target_os = "android") {
            GpuType::Android
        } else {
            GpuType::WindowsArm
        };
    } else {
        log::warn!("Unknown GPU {}", lower);
    }

    let resolved_device_type = explicit_device_type
        .filter(|t| *t != gyroflow_core::gpu::ProcessingDeviceType::Unknown)
        .or_else(|| {
            let cache = GPU_DEVICE_TYPES_BY_NAME.read();
            cache
                .iter()
                .find(|(list_name, display_name, dt)| {
                    *dt != gyroflow_core::gpu::ProcessingDeviceType::Unknown
                        && (lower == *list_name
                            || lower == *display_name
                            || lower.contains(display_name.as_str()))
                })
                .map(|(_, _, dt)| *dt)
        })
        .unwrap_or_else(|| {
            if infer_amd_integrated_from_name(&lower) {
                gyroflow_core::gpu::ProcessingDeviceType::Integrated
            } else {
                gyroflow_core::gpu::ProcessingDeviceType::Unknown
            }
        });
    *GPU_DEVICE_TYPE.write() = resolved_device_type;

    let gpu_type = *GPU_TYPE.read();
    if gpu_type == GpuType::Nvidia {
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA);
    }

    if settings::get_bool("useVulkanEncoder", false) {
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN);
    }
    if settings::get_bool("useD3D12Encoder", false) {
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA);
    }
    #[cfg(target_os = "windows")]
    if gpu_type == GpuType::Amd {
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
    }
    #[cfg(target_os = "android")]
    {
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_MEDIACODEC);
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        #[cfg(target_os = "macos")]
        if !lower.contains("apple m") {
            // Disable GPU decoding on Intel macOS by default
            gyroflow_core::settings::set("gpudecode", false.into());
        }
        ffmpeg_hw::initialize_ctx(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX);
    }

    ::log::debug!(
        "GPU type: {:?}, device_type: {:?}, from name: {}",
        gpu_type,
        resolved_device_type,
        lower
    );
}

pub fn is_amd_integrated_gpu() -> bool {
    *GPU_TYPE.read() == GpuType::Amd
        && *GPU_DEVICE_TYPE.read() == gyroflow_core::gpu::ProcessingDeviceType::Integrated
}

pub fn codec_uses_amd_amf(codec: &str, use_gpu: bool) -> bool {
    use_gpu
        && get_possible_encoders(codec, true)
            .iter()
            .any(|(name, hw)| *hw && name.ends_with("_amf"))
}

pub const AMD_IGPU_AMF_MAX_PARALLEL_RENDERS: usize = 2;

pub fn effective_parallel_renders_for_amd_amf(
    requested: usize,
    export_video: bool,
    is_windows: bool,
    is_amd_igpu: bool,
    has_amf_job: bool,
) -> usize {
    let base = requested.max(1);
    if is_windows && export_video && is_amd_igpu && has_amf_job {
        base.min(AMD_IGPU_AMF_MAX_PARALLEL_RENDERS)
    } else {
        base
    }
}

/// Resolve the decoder `scale` string for a gyro-sync / batch-sync decode pass.
///
/// Normally the sync decoder is asked for `(proc_height*16)/9 × proc_height`
/// (default 1080p → 1920×1080). On macOS, Apple's REDMetal decoder maps a
/// 1920-wide request for a 6K `.r3d`/`.nev` source onto its quarter-resolution
/// tier (~1512 wide), which is corrupted by a red-channel stripe artifact that
/// poisons optical flow. To avoid that tier we request a REDMetal-clean scale
/// (`3840×2160` → REDMetal half-res 3024) ONLY on macOS and ONLY for
/// `.r3d`/`.nev`. This is decoupled from `proc_height`: the post-decode
/// `converter.scale` still downscales to `proc_height` before NeuFlow, so the
/// optical-flow input size and inference time are unchanged — decode clean,
/// process small.
///
/// Returns `None` for native/Full processing (`proc_height <= 0`, no scale).
/// On non-macOS, non-R3D inputs, or when `GYROFLOW_R3D_SYNC_RAW_SCALE` is set
/// to a truthy value, the returned string is byte-identical to the raw request.
pub fn sync_decoder_scale_string(proc_height: i32, url: &str) -> Option<String> {
    if proc_height <= 0 {
        // Full/native processing resolution: no decoder scale (current behavior).
        return None;
    }
    let raw = format!("{}x{}", (proc_height * 16) / 9, proc_height);

    let is_r3d = {
        let lower = url.to_ascii_lowercase();
        lower.ends_with(".r3d") || lower.ends_with(".nev")
    };
    let raw_hatch = std::env::var("GYROFLOW_R3D_SYNC_RAW_SCALE")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "on" || v == "yes"
        })
        .unwrap_or(false);

    if cfg!(target_os = "macos") && is_r3d && !raw_hatch {
        // REDMetal-clean tier; converter.scale still downscales to proc_height.
        let resolved = "3840x2160".to_string();
        ::log::info!(target: "video.load", "r3d_sync_scale resolved={} raw={} reason=macos_redmetal_clean", resolved, raw);
        return Some(resolved);
    }
    Some(raw)
}

/// Returns true when the pixel format stores more than 8 bits per color
/// component (10-bit, 12-bit, etc.). Derived from ffmpeg's pixel-format
/// descriptor so any high-bit-depth format is covered generically, instead of
/// matching a hardcoded list. Returns false for `Pixel::None` or any format
/// without a resolvable descriptor (bit depth undetermined) — a safe default
/// that leaves the caller's codec choice untouched.
///
/// Shared by the enqueue-time codec guard (`render_queue`) and the encoder-open
/// failure classifier (`ffmpeg_video`) so both judge bit depth identically.
pub fn pix_fmt_is_high_bit_depth(fmt: ffmpeg_next::format::Pixel) -> bool {
    if fmt == ffmpeg_next::format::Pixel::None {
        return false;
    }
    unsafe {
        let desc = ffmpeg_next::ffi::av_pix_fmt_desc_get(fmt.into());
        if desc.is_null() {
            return false;
        }
        let nb = (*desc).nb_components as usize;
        if nb == 0 {
            return false;
        }
        // comp[0] is the primary (luma) component; its `depth` is the
        // bits-per-component that gates encoder bit-depth capability.
        (*desc).comp[0].depth > 8
    }
}

/// True for the 16-bit CFA formats ffmpeg's DNG decoder produces.
///
/// Only the little-endian variants are listed: the samples are read and written
/// as native-endian below, and every platform we ship on is little-endian. A
/// big-endian frame therefore falls through untouched rather than being
/// byte-swapped by accident.
pub fn pix_fmt_is_bayer16(fmt: ffmpeg_next::format::Pixel) -> bool {
    use ffmpeg_next::format::Pixel as P;
    matches!(
        fmt,
        P::BAYER_BGGR16LE | P::BAYER_GBRG16LE | P::BAYER_GRBG16LE | P::BAYER_RGGB16LE
    )
}

/// Maps a scene-linear CinemaDNG frame back onto a perceptually uniform range,
/// in place, before anything downstream quantises it to 8 bits.
///
/// See `gyroflow_core::dng_tone_curve` for why this is needed. Returns whether
/// the frame was touched, so callers can log/assert the gate rather than
/// silently doing nothing.
///
/// Mutating the decoded frame is safe here because DNG is intra-only - the
/// decoder keeps no reference frames that could be corrupted by the edit.
pub fn apply_dng_tone_curve(
    frame: &mut ffmpeg_next::frame::Video,
    curve: &gyroflow_core::dng_tone_curve::DngToneCurve,
) -> bool {
    if !pix_fmt_is_bayer16(frame.format()) {
        return false;
    }
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let stride = frame.stride(0);
    let row_bytes = width * 2;
    if stride < row_bytes {
        return false;
    }
    let data = frame.data_mut(0);
    for y in 0..height {
        let start = y * stride;
        let Some(row) = data.get_mut(start..start + row_bytes) else {
            break;
        };
        for px in row.chunks_exact_mut(2) {
            let v = u16::from_ne_bytes([px[0], px[1]]);
            px.copy_from_slice(&curve.map(v).to_ne_bytes());
        }
    }
    true
}

pub fn get_possible_encoders(codec: &str, use_gpu: bool) -> Vec<(&'static str, bool)> {
    // -> (name, is_gpu)
    if codec.contains("PNG") || codec.contains("png") {
        return vec![("png", false)];
    }
    if codec.contains("EXR") || codec.contains("exr") {
        return vec![("exr", false)];
    }

    let mut encoders = if use_gpu {
        match codec {
            "H.264/AVC" => vec![
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                ("h264_videotoolbox", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("h264_nvenc", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("h264_amf", true),
                #[cfg(any(target_os = "linux"))]
                ("h264_vaapi", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("h264_qsv", true),
                #[cfg(target_os = "windows")]
                ("h264_mf", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("h264_vulkan", true),
                #[cfg(target_os = "linux")]
                ("h264_v4l2m2m", true),
                #[cfg(target_os = "android")]
                ("h264_mediacodec", true),
                ("libx264", false),
            ],
            "H.265/HEVC" => vec![
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                ("hevc_videotoolbox", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("hevc_nvenc", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("hevc_amf", true),
                #[cfg(any(target_os = "linux"))]
                ("hevc_vaapi", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("hevc_qsv", true),
                #[cfg(target_os = "windows")]
                ("hevc_mf", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("hevc_vulkan", true),
                #[cfg(target_os = "windows")]
                ("hevc_d3d12va", true),
                #[cfg(target_os = "linux")]
                ("hevc_v4l2m2m", true),
                #[cfg(target_os = "android")]
                ("hevc_mediacodec", true),
                ("libx265", false),
            ],
            "AV1" => vec![
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("av1_nvenc", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("av1_amf", true),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                ("av1_qsv", true),
                #[cfg(any(target_os = "linux"))]
                ("av1_vaapi", true),
                #[cfg(target_os = "android")]
                ("av1_mediacodec", true),
                ("librav1e", false),
                ("libaom-av1", false),
                ("libsvtav1", false),
            ],
            "ProRes" => vec![
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                ("prores_videotoolbox", true),
                //#[cfg(any(target_os = "windows", target_os = "linux", target_os = "android"))]
                //("prores_ks_vulkan", true),
                ("prores_ks", false),
            ],
            "DNxHD" => vec![("dnxhd", false)],
            "CineForm" => vec![("cfhd", false)],
            _ => vec![],
        }
    } else {
        match codec {
            "H.264/AVC" => vec![("libx264", false)],
            "H.265/HEVC" => vec![("libx265", false)],
            "ProRes" => vec![("prores_ks", false)],
            "DNxHD" => vec![("dnxhd", false)],
            "CineForm" => vec![("cfhd", false)],
            "AV1" => vec![
                ("librav1e", false),
                ("libaom-av1", false),
                ("libsvtav1", false),
            ],
            _ => vec![],
        }
    };

    let gpu_type = *GPU_TYPE.read();
    if gpu_type != GpuType::Nvidia {
        encoders.retain(|x| !x.0.contains("nvenc"));
    }

    if !settings::get_bool("useVulkanEncoder", false) {
        encoders.retain(|x| !x.0.contains("_vulkan"));
    }
    if !settings::get_bool("useD3D12Encoder", false) {
        encoders.retain(|x| !x.0.contains("_d3d12"));
    }

    if gpu_type != GpuType::Amd {
        encoders.retain(|x| !x.0.contains("_amf"));
    }
    if gpu_type != GpuType::Intel {
        encoders.retain(|x| !x.0.contains("qsv"));
    }
    log::debug!("Possible encoders with {:?}: {:?}", gpu_type, encoders);
    encoders
}

struct RenderThreadGpuCacheGuard<F: FnOnce() = fn()> {
    on_drop: Option<F>,
}

impl RenderThreadGpuCacheGuard<fn()> {
    fn new() -> Self {
        Self {
            on_drop: Some(clear_render_thread_gpu_caches),
        }
    }
}

impl<F: FnOnce()> RenderThreadGpuCacheGuard<F> {
    #[cfg(test)]
    fn with_cleanup(on_drop: F) -> Self {
        Self {
            on_drop: Some(on_drop),
        }
    }
}

impl<F: FnOnce()> Drop for RenderThreadGpuCacheGuard<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.on_drop.take() {
            cleanup();
        }
    }
}

fn clear_render_thread_gpu_caches() {
    let (opencl_cleared, wgpu_cleared) =
        gyroflow_core::stabilization::clear_caller_thread_gpu_caches_counted();
    if opencl_cleared > 0 || wgpu_cleared > 0 {
        ::log::debug!(
            target: "gpu",
            "Cleared render-thread GPU cache entries (opencl={opencl_cleared}, wgpu={wgpu_cleared})"
        );
    }
}

pub fn render<F, F2>(
    stab: Arc<StabilizationManager>,
    progress: F,
    input_file: &gyroflow_core::InputFile,
    render_options: &RenderOptions,
    gpu_decoder_index: i32,
    trim_range_ind: Option<usize>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    encoder_initialized: F2,
) -> Result<(), FFmpegError>
where
    F: Fn((f64, usize, usize, bool, bool)) + Send + Sync + Clone,
    F2: Fn(String) + Send + Sync + Clone,
{
    encoder_error::clear();
    // Offline exports run on persistent global rayon worker threads with
    // `plane.share_wgpu_instances = true`. Clear this thread's OpenCL/wgpu TLS caches
    // after `proc` drops so GPU buffers are not retained across idle workers.
    let gpu_cache_guard = RenderThreadGpuCacheGuard::new();
    let mut timing_attempt = export_timing::Attempt::new(cancel_flag.clone());
    log::debug!(
        "ffmpeg_hw::supported_gpu_backends: {:?}",
        ffmpeg_hw::supported_gpu_backends()
    );

    let params = stab.params.read();
    {
        let mut timing = timing_attempt.timing.0.borrow_mut();
        timing.in_size = params.size;
        timing.out_size = (render_options.output_width, render_options.output_height);
    }
    let org_trim_ranges = params.trim_ranges.clone();
    let trim_ranges = trim_range_ind
        .map(|x| vec![params.trim_ranges[x]])
        .unwrap_or_else(|| params.trim_ranges.clone());
    let trim_ratio = if !render_options.pad_with_black && !render_options.preserve_other_tracks {
        params.get_trim_ratio()
    } else {
        1.0
    };
    let total_frame_count = params.frame_count;
    let fps_scale = params.fps_scale;
    let has_alpha = params.background[3] < 1.0;

    let mut pixel_format = render_options.pixel_format.clone();

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let _prevent_system_sleep = keep_awake::inhibit_system("Gyroflow", "Rendering video");
    #[cfg(any(target_os = "ios", target_os = "android"))]
    let _prevent_system_sleep = keep_awake::inhibit_display("Gyroflow", "Rendering video");

    let output_width = render_options.output_width;
    let output_height = render_options.output_height;

    let duration_ms = params.duration_ms;
    let fps = params.fps;
    let video_speed = params.video_speed;

    let render_duration = params.duration_ms * trim_ratio;
    let render_frame_count = (total_frame_count as f64 * trim_ratio).round() as usize;

    // Only use post-conversion processing when background is not opaque
    let order = if params.background[3] < 1.0 {
        ffmpeg_video::ProcessingOrder::PostConversion
    } else {
        ffmpeg_video::ProcessingOrder::PreConversion
    };

    drop(params);

    let lens_checksum = stab.lens.read().checksum.clone();

    let mut decoder_options = ffmpeg_next::Dictionary::new();
    if input_file.image_sequence_fps > 0.0 {
        let fps = fps_to_rational(input_file.image_sequence_fps);
        decoder_options.set(
            "framerate",
            &format!("{}/{}", fps.numerator(), fps.denominator()),
        );
    }
    if input_file.image_sequence_start > 0 {
        decoder_options.set(
            "start_number",
            &format!("{}", input_file.image_sequence_start),
        );
    }
    if cfg!(target_os = "android") {
        decoder_options.set("ndk_codec", "1");
    }
    let gpu_decoding = stab.gpu_decoding.load(std::sync::atomic::Ordering::SeqCst);
    let mut proc = FfmpegProcessor::from_file_for_render(
        &input_file.url,
        gpu_decoding && gpu_decoder_index >= 0,
        gpu_decoder_index as usize,
        decoder_options,
    )?;
    proc.video.timing = Some(timing_attempt.timing.clone());
    proc.video.converter.timing = proc.video.timing.clone();
    timing_attempt.timing.0.borrow_mut().decoder = proc.gpu_device.clone().unwrap_or_else(|| "sw".into());

    let render_options_dict = render_options.get_encoder_options_dict();
    let hwaccel_device = render_options_dict.get("hwaccel_device");

    match render_options.audio_codec.as_ref() {
        "AAC" => proc.audio_codec = ffmpeg_next::codec::Id::AAC,
        "PCM (s16le)" => proc.audio_codec = ffmpeg_next::codec::Id::PCM_S16LE,
        "PCM (s16be)" => proc.audio_codec = ffmpeg_next::codec::Id::PCM_S16BE,
        "PCM (s24le)" => proc.audio_codec = ffmpeg_next::codec::Id::PCM_S24LE,
        "PCM (s24be)" => proc.audio_codec = ffmpeg_next::codec::Id::PCM_S24BE,
        _ => {}
    }

    let interpolation: Interpolation = render_options.interpolation.as_str().into();
    let ffmpeg_interpolation = match interpolation {
        Interpolation::Bilinear => ffmpeg_next::software::scaling::flag::Flags::BILINEAR,
        Interpolation::Bicubic => ffmpeg_next::software::scaling::flag::Flags::BICUBIC,
        _ => ffmpeg_next::software::scaling::flag::Flags::LANCZOS,
    };

    log::debug!("interpolation: {:?}", &interpolation);
    log::debug!("proc.gpu_device: {:?}", &proc.gpu_device);
    let encoder = ffmpeg_hw::find_working_encoder(
        &get_possible_encoders(&render_options.codec, render_options.use_gpu),
        hwaccel_device,
    );
    proc.video_codec = Some(encoder.0.to_owned());
    timing_attempt.timing.0.borrow_mut().encoder = encoder.0.to_owned();
    proc.video.gpu_encoding = encoder.1;
    proc.video.ffmpeg_interpolation = ffmpeg_interpolation.bits();
    proc.video.encoder_params.hw_device_type = encoder.2;
    proc.video.encoder_params.options.set("threads", "auto");
    proc.video.encoder_params.metadata = render_options.get_metadata_dict();
    let kinefinity_source = stab.camera_id.read().as_ref().map_or_else(
        // Older projects retain the camera identity only in their lens profile.
        || stab.lens.read().camera_brand == "Kinefinity",
        |camera| camera.brand == "Kinefinity",
    );
    if kinefinity_source {
        // The lens profile already determines desqueeze and output geometry.
        // Keeping the source display SAR would stretch the rendered pixels again.
        proc.video.encoder_params.sample_aspect_ratio = Some(ffmpeg_next::Rational(1, 1));
    }
    proc.video.processing_order = order;
    log::debug!(
        "video_codec: {:?}, processing_order: {:?}",
        &proc.video_codec,
        proc.video.processing_order
    );

    if !render_options.pad_with_black
        && !render_options.preserve_other_tracks
        && !trim_ranges.is_empty()
    {
        proc.ranges_ms = trim_ranges
            .iter()
            .map(|x| {
                (
                    if x.0 > 0.0 {
                        Some(x.0 * duration_ms)
                    } else {
                        None
                    },
                    if x.1 < 1.0 {
                        Some(x.1 * duration_ms)
                    } else {
                        None
                    },
                )
            })
            .collect();
    }

    match proc.video_codec.as_deref() {
        Some("prores_ks") | Some("prores_videotoolbox") => {
            let profiles = ["Proxy", "LT", "Standard", "HQ", "4444", "4444XQ"];
            let pix_fmts = [
                Pixel::YUV422P10LE,
                Pixel::YUV422P10LE,
                Pixel::YUV422P10LE,
                Pixel::YUV422P10LE,
                Pixel::YUVA444P10LE,
                Pixel::YUVA444P10LE,
            ];
            if let Some(profile) = profiles
                .iter()
                .position(|&x| x == render_options.codec_options)
            {
                proc.video
                    .encoder_params
                    .options
                    .set("profile", &format!("{}", profile));
                if proc.video_codec.as_deref() == Some("prores_ks") {
                    proc.video.encoder_params.pixel_format = Some(pix_fmts[profile]);
                }
            }
            proc.video.clone_frames = proc.video_codec.as_deref() == Some("prores_ks");
        }
        Some("dnxhd") => {
            let profiles = [
                "DNxHD",
                "DNxHR LB",
                "DNxHR SQ",
                "DNxHR HQ",
                "DNxHR HQX",
                "DNxHR 444",
            ];
            let pix_fmts = [
                Pixel::YUV422P,
                Pixel::YUV422P,
                Pixel::YUV422P,
                Pixel::YUV422P,
                Pixel::YUV422P10LE,
                Pixel::YUV444P10LE,
            ];
            if let Some(profile) = profiles
                .iter()
                .position(|&x| x == render_options.codec_options)
            {
                proc.video
                    .encoder_params
                    .options
                    .set("profile", &format!("{}", profile));
                proc.video.encoder_params.pixel_format = Some(pix_fmts[profile]);
            }
            proc.video.clone_frames = true;
        }
        Some("cfhd") => {
            proc.video.encoder_params.pixel_format = Some(Pixel::YUV422P10LE);
            proc.video.clone_frames = true;
        }
        Some("png") => {
            if render_options.codec_options.contains("16-bit") {
                proc.video.encoder_params.pixel_format = Some(if has_alpha {
                    Pixel::RGBA64BE
                } else {
                    Pixel::RGB48BE
                });
            } else {
                proc.video.encoder_params.pixel_format =
                    Some(if has_alpha { Pixel::RGBA } else { Pixel::RGB24 });
            }
            proc.video.clone_frames = true;
        }
        Some("exr") => {
            proc.video.clone_frames = true;
            proc.video.encoder_params.options.set("compression", "1"); // RLE compression
            proc.video.encoder_params.options.set("gamma", "1.0");
            proc.video.encoder_params.pixel_format = Some(if has_alpha {
                Pixel::GBRAPF32LE
            } else {
                Pixel::GBRPF32LE
            });
            /*Decoder options:
                -layer             <string>     .D.V....... Set the decoding layer (default "")
                -part              <int>        .D.V....... Set the decoding part (from 0 to INT_MAX) (default 0)
                -gamma             <float>      .D.V....... Set the float gamma value when decoding (from 0.001 to FLT_MAX) (default 1)
                -apply_trc         <int>        .D.V....... color transfer characteristics to apply to EXR linear input (from 1 to 18) (default gamma)
                    bt709           1            .D.V....... BT.709
                    gamma           2            .D.V....... gamma
                    gamma22         4            .D.V....... BT.470 M
                    gamma28         5            .D.V....... BT.470 BG
                    smpte170m       6            .D.V....... SMPTE 170 M
                    smpte240m       7            .D.V....... SMPTE 240 M
                    linear          8            .D.V....... Linear
                    log             9            .D.V....... Log
                    log_sqrt        10           .D.V....... Log square root
                    iec61966_2_4    11           .D.V....... IEC 61966-2-4
                    bt1361          12           .D.V....... BT.1361
                    iec61966_2_1    13           .D.V....... IEC 61966-2-1
                    bt2020_10bit    14           .D.V....... BT.2020 - 10 bit
                    bt2020_12bit    15           .D.V....... BT.2020 - 12 bit
                    smpte2084       16           .D.V....... SMPTE ST 2084
                    smpte428_1      17           .D.V....... SMPTE ST 428-1
            */
        }
        _ => {}
    }

    let is_sequence = matches!(proc.video_codec.as_deref(), Some("png") | Some("exr"));

    if cfg!(any(target_os = "macos", target_os = "ios")) {
        proc.video.encoder_params.options.set("allow_sw", "1");
        proc.video.encoder_params.options.set("realtime", "0");

        // Test if `constant_bit_rate` is supported
        let vt_cbr = VT_SUPPORTS_CONSTANT_BIT_RATE.read().clone();
        if vt_cbr.is_none() {
            let log = FFMPEG_LOG.read().clone();
            if let Some(enc) = ffmpeg_next::encoder::find_by_name("h264_videotoolbox") {
                let ctx_ptr = unsafe { ffi::avcodec_alloc_context3(enc.as_ptr()) };
                let context = unsafe { codec::context::Context::wrap(ctx_ptr, None) };
                let mut encoder = context.encoder().video()?;
                encoder.set_width(1920);
                encoder.set_height(1080);
                encoder.set_format(ffmpeg_next::format::Pixel::NV12);
                encoder.set_time_base(ffmpeg_next::Rational::new(30, 1));
                let mut options = ffmpeg_next::Dictionary::new();
                options.set("allow_sw", "1");
                options.set("constant_bit_rate", "1");
                if encoder.open_with(options).is_ok() {
                    VT_SUPPORTS_CONSTANT_BIT_RATE.write().replace(true);
                } else {
                    VT_SUPPORTS_CONSTANT_BIT_RATE.write().replace(false);
                }
            }
            *FFMPEG_LOG.write() = log;
        }
        if VT_SUPPORTS_CONSTANT_BIT_RATE.read().is_some_and(|x| x) {
            proc.video
                .encoder_params
                .options
                .set("constant_bit_rate", "1");
        }
    }
    if encoder.0.contains("nvenc") {
        proc.video
            .encoder_params
            .options
            .set("b_ref_mode", "disabled");
    }

    if cfg!(target_os = "android") {
        proc.video.encoder_params.options.set("ndk_codec", "1");
    }

    proc.video.encoder_params.keyframe_distance_s = render_options.keyframe_distance.max(0.0001);

    proc.preserve_other_tracks =
        render_options.preserve_other_tracks && !crate::util::is_insta360(&input_file.url);

    for (key, value) in render_options_dict.iter() {
        log::info!("Setting encoder option {}: {}", key, value);
        if key == "pix_fmt" {
            pixel_format = value.to_string();
            continue;
        }
        proc.video.encoder_params.options.set(key, value);
    }

    if encoder.0.contains("nvenc") {
        if proc.video.encoder_params.options.get("rc").is_none() {
            proc.video.encoder_params.options.set("rc", "cbr");
        }
    }

    if !pixel_format.is_empty() {
        use std::str::FromStr;
        match Pixel::from_str(&pixel_format.to_ascii_lowercase()) {
            Ok(px) => {
                proc.video.encoder_params.pixel_format = Some(px);
            }
            Err(e) => {
                ::log::debug!("Unknown requested pixel format: {}, {:?}", pixel_format, e);
            }
        }
    }

    let start_us = (proc.ranges_ms.first().and_then(|x| x.0).unwrap_or_default() * 1000.0) as i64;

    if !render_options.audio {
        proc.audio_codec = codec::Id::None;
    }

    log::debug!(
        "start_us: {}, render_duration: {}, render_frame_count: {}",
        start_us,
        render_duration,
        render_frame_count
    );

    let mut planes = Vec::<Box<dyn FnMut(i64, &mut Video, &mut Video, usize, bool) -> Result<(), FFmpegError>>>::new();

    let is_prores_videotoolbox = proc.video_codec.as_deref() == Some("prores_videotoolbox");

    let progress2 = progress.clone();
    let mut process_frame = 0;
    if let Some(i) = trim_range_ind {
        for x in 0..i {
            let x = org_trim_ranges[x];
            process_frame += ((x.1 - x.0) * total_frame_count as f64).round() as usize;
        }
    }

    proc.on_encoder_initialized(|enc: &ffmpeg_next::encoder::video::Video| {
        encoder_initialized(
            enc.codec()
                .map(|x| x.name().to_string())
                .unwrap_or_default(),
        );
        Ok(())
    });

    let mut prev_real_ts = 0;
    let mut ramped_ts = 0.0;
    let mut final_ts = 0;
    let interval = (1_000_000.0 / fps).round() as i64;
    let is_speed_changed = video_speed != 1.0
        || stab
            .keyframes
            .read()
            .is_keyframed(&gyroflow_core::keyframes::KeyframeType::VideoSpeed);
    if is_speed_changed {
        proc.audio_codec = codec::Id::None; // Audio not supported when changing speed
    }

    let render_globals = Rc::new(RefCell::new(zero_copy::RenderGlobals::default()));

    let timing = timing_attempt.timing.clone();
    proc.on_frame(move |mut timestamp_us, input_frame, output_frame, converter, rate_control| {
        let _frame_timer = export_timing::FrameTimer::new(&timing);
        let fill_with_background = render_options.pad_with_black && !trim_ranges.is_empty() &&
            !trim_ranges.iter().any(|x| timestamp_us >= (x.0 * duration_ms * 1000.0).round() as i64 &&
                                        timestamp_us <= (x.1 * duration_ms * 1000.0).round() as i64);

        if let Some(scale) = fps_scale {
            timestamp_us = (timestamp_us as f64 / scale).round() as i64;
        }

        if is_speed_changed {
            let vid_speed = stab.keyframes.read().value_at_video_timestamp(&gyroflow_core::keyframes::KeyframeType::VideoSpeed, timestamp_us as f64 / 1000.0).unwrap_or(video_speed);
            let current_interval = ((rate_control.out_timestamp_us - prev_real_ts) as f64) / vid_speed;
            ramped_ts += current_interval;
            prev_real_ts = rate_control.out_timestamp_us;
            if ramped_ts < (final_ts as f64 + interval as f64 / 2.0) { // interval/2 because we want frame in the middle of the range, not in the end
                rate_control.repeat_times = 0; // skip this frame
                process_frame += 1;
                return Ok(());
            } else {
                let repeat_times = current_interval / interval as f64;
                if repeat_times >= 1.5 {
                    // Need to duplicate the frames
                    rate_control.repeat_times = repeat_times.round() as i64;
                    rate_control.repeat_interval = interval;
                }
            }
            rate_control.out_timestamp_us = final_ts;
            final_ts += interval * rate_control.repeat_times;
        }

        let output_frame = output_frame.unwrap();

        macro_rules! create_planes_proc {
            ($planes:ident, $(($t:tt, $in_frame:expr, $out_frame:expr, $ind:expr, $yuvi:expr, $max_val:expr), )*) => {
                $({
                    let in_size = zero_copy::get_plane_size($in_frame, $ind);
                    let out_size = zero_copy::get_plane_size($out_frame, $ind);

                    let org_sizes = {
                        let params = stab.params.read();
                        (params.size, params.output_size)
                    };

                    let mut plane = Stabilization::default();
                    plane.interpolation = interpolation;
                    plane.share_wgpu_instances = true;
                    plane.set_device(stab.params.read().current_device as isize);

                    // Workaround for a bug in prores videotoolbox encoder
                    if $in_frame.format() == ffmpeg_next::format::Pixel::NV12 && is_prores_videotoolbox {
                        plane.kernel_flags.set(KernelParamsFlags::FIX_COLOR_RANGE, true);
                    }

                    let mut compute_params = ComputeParams::from_manager(&stab);

                    let is_limited_range = $out_frame.color_range() == ffmpeg_next::util::color::Range::MPEG;
                    compute_params.background = <$t as PixelType>::from_rgb_color(compute_params.background, &$yuvi, is_limited_range);

                    let offset_us = {
                        let params = stab.params.read();
                        (params.frame_offset as f64 / params.fps * 1000000.0).round() as i64
                    };

                    plane.init_size(org_sizes.0, org_sizes.1);
                    plane.set_compute_params(compute_params);
                    let render_globals = render_globals.clone();
                    let timing = timing.clone();
                    $planes.push(Box::new(move |timestamp_us: i64, in_frame_data: &mut Video, out_frame_data: &mut Video, plane_index: usize, fill_with_background: bool| {
                        if timing.0.borrow().in_fmt.is_empty() {
                            timing.0.borrow_mut().in_fmt = format!("{:?}", in_frame_data.format()).to_ascii_lowercase();
                        }
                        let mut g = render_globals.borrow_mut();
                        let wgpu_format = $t::wgpu_format().map(|x| x.0);
                        let timestamp_us = timestamp_us + offset_us;

                        let mut buffers = Buffers {
                            input:  get_plane_buffer(in_frame_data, in_size, plane_index, &mut g, wgpu_format),
                            output: get_plane_buffer(out_frame_data, out_size, plane_index, &mut g, wgpu_format)
                        };

                        if plane.initialized_backend.is_none() || plane.pending_device_change.is_some() {
                            plane.ensure_ready_for_processing::<$t>(timestamp_us, None, &mut buffers);
                            plane.stab_data.clear();
                        }
                        let transform_start = std::time::Instant::now();
                        let mut transform = plane.get_frame_transform_at::<$t>(timestamp_us, None, &mut buffers);
                        timing.add_stab_data(transform_start.elapsed());
                        transform.kernel_params.pixel_value_limit = $max_val;
                        transform.kernel_params.max_pixel_value = $max_val;
                        if plane.initialized_backend.is_wgpu() && $t::wgpu_format().map(|x| x.2).unwrap_or_default() {
                            transform.kernel_params.pixel_value_limit = 1.0;
                            transform.kernel_params.max_pixel_value = 1.0;
                        }
                        transform.kernel_params.plane_index = plane_index as i32;
                        if fill_with_background {
                            transform.kernel_params.flags |= KernelParamsFlags::FILL_WITH_BACKGROUND.bits();
                        }
                        match plane.process_pixels::<$t>(timestamp_us, None, &mut buffers, Some(&transform)) {
                            Ok(info) => {
                                timing.set_backend(info.backend);
                                Ok(())
                            },
                            Err(e) => {
                                ::log::error!(target: "video.render", "Failed to process pixels: {e:?}");
                                Err(FFmpegError::InternalError(Error::External))
                            },
                        }
                    }));
                })*
            };
        }

        if planes.is_empty() {
            // Good reference about video formats: https://source.chromium.org/chromium/chromium/src/+/master:media/base/video_frame.cc
            // https://gist.github.com/Jim-Bar/3cbba684a71d1a9d468a6711a6eddbeb

            let mut format = input_frame.format();
            if input_frame.width() == 0 || input_frame.height() == 0 || output_frame.width() == 0 || output_frame.height() == 0 {
                return Err(FFmpegError::FrameEmpty);
            }

            if let Some(underlying_format) = zero_copy::map_hardware_format(format, input_frame) {
                log::debug!("HW frame ({:?}) underlying format: {:?}", format, underlying_format);
                format = underlying_format;
            }
            match format {
                Pixel::NV12 => {
                    create_planes_proc!(planes,
                        (Luma8, input_frame, output_frame, 0, [0], 255.0),
                        (UV8,   input_frame, output_frame, 1, [1,2], 255.0),
                    );
                },
                Pixel::NV21 => {
                    create_planes_proc!(planes,
                        (Luma8, input_frame, output_frame, 0, [0], 255.0),
                        (UV8,   input_frame, output_frame, 1, [2,1], 255.0),
                    );
                },
                Pixel::P010LE | Pixel::P016LE |
                Pixel::P210LE | Pixel::P216LE |
                Pixel::P410LE | Pixel::P416LE => {
                    let max_val = match input_frame.format() {
                        // I'm not sure if this is correct but it appears that P010LE uses 16-bit values, even though it's 10-bit
                        //Pixel::P010LE | Pixel::P210LE | Pixel::P410LE => 1023.0,
                        _ => 65535.0
                    };
                    create_planes_proc!(planes,
                        (Luma16, input_frame, output_frame, 0, [0], max_val),
                        (UV16,   input_frame, output_frame, 1, [1,2], max_val),
                    );
                },
                Pixel::YUV420P | Pixel::YUVJ420P => {
                    create_planes_proc!(planes,
                        (Luma8, input_frame, output_frame, 0, [0], 255.0),
                        (Luma8, input_frame, output_frame, 1, [1], 255.0),
                        (Luma8, input_frame, output_frame, 2, [2], 255.0),
                    );
                },
                Pixel::YUV420P10LE | Pixel::YUV420P12LE | Pixel::YUV420P14LE | Pixel::YUV420P16LE |
                Pixel::YUV422P10LE | Pixel::YUV422P12LE | Pixel::YUV422P14LE | Pixel::YUV422P16LE |
                Pixel::YUV444P10LE | Pixel::YUV444P12LE | Pixel::YUV444P14LE | Pixel::YUV444P16LE => {
                    let max_val = match input_frame.format() {
                        Pixel::YUV420P10LE | Pixel::YUV422P10LE | Pixel::YUV444P10LE => 1023.0,
                        Pixel::YUV420P12LE | Pixel::YUV422P12LE | Pixel::YUV444P12LE => 4095.0,
                        Pixel::YUV420P14LE | Pixel::YUV422P14LE | Pixel::YUV444P14LE => 16383.0,
                        _ => 65535.0
                    };
                    create_planes_proc!(planes,
                        (Luma16, input_frame, output_frame, 0, [0], max_val),
                        (Luma16, input_frame, output_frame, 1, [1], max_val),
                        (Luma16, input_frame, output_frame, 2, [2], max_val),
                    );
                },
                Pixel::YUVA444P10LE | Pixel::YUVA444P12LE | Pixel::YUVA444P16LE => {
                    let max_val = match input_frame.format() {
                        Pixel::YUVA444P10LE => 1023.0,
                        Pixel::YUVA444P12LE => 4095.0,
                        _ => 65535.0
                    };
                    create_planes_proc!(planes,
                        (Luma16, input_frame, output_frame, 0, [0], max_val),
                        (Luma16, input_frame, output_frame, 1, [1], max_val),
                        (Luma16, input_frame, output_frame, 2, [2], max_val),
                        (Luma16, input_frame, output_frame, 3, [3], max_val),
                    );
                },
                Pixel::GBRAPF32LE => { create_planes_proc!(planes,
                    (R32f,  input_frame, output_frame, 0, [2], 255.0),
                    (R32f,  input_frame, output_frame, 0, [0], 255.0),
                    (R32f,  input_frame, output_frame, 0, [1], 255.0),
                    (R32f,  input_frame, output_frame, 0, [3], 255.0),
                ); },
                Pixel::GBRPF32LE => { create_planes_proc!(planes,
                    (R32f,  input_frame, output_frame, 0, [2], 255.0),
                    (R32f,  input_frame, output_frame, 0, [0], 255.0),
                    (R32f,  input_frame, output_frame, 0, [1], 255.0),
                ); },
                Pixel::AYUV64LE => { create_planes_proc!(planes, (AYUV16, input_frame, output_frame, 0, [3,0,1,2], 65535.0), ); },
                Pixel::RGB24    => { create_planes_proc!(planes, (RGB8,   input_frame, output_frame, 0, [], 255.0), ); },
                Pixel::RGBA     => { create_planes_proc!(planes, (RGBA8,  input_frame, output_frame, 0, [], 255.0), ); },
                Pixel::RGB48BE  => { create_planes_proc!(planes, (RGB16,  input_frame, output_frame, 0, [], 65535.0), ); },
                Pixel::RGBA64BE => { create_planes_proc!(planes, (RGBA16, input_frame, output_frame, 0, [], 65535.0), ); },
                format => { // All other convert to YUV444P16LE
                    ::log::info!("Unknown format {:?}, converting to YUV444P16LE", format);
                    // Go through 4:4:4 because of even plane dimensions
                    converter.convert_pixel_format(input_frame, output_frame, Pixel::YUV444P16LE, ffmpeg_interpolation, |converted_frame, converted_output| {
                        create_planes_proc!(planes,
                            (Luma16, converted_frame, converted_output, 0, [0], 65535.0),
                            (Luma16, converted_frame, converted_output, 1, [1], 65535.0),
                            (Luma16, converted_frame, converted_output, 2, [2], 65535.0),
                        );
                    })?;
                }
            }
        }
        if planes.is_empty() {
            return Err(FFmpegError::UnknownPixelFormat(input_frame.format()));
        }

        let mut undistort_frame = |frame: &mut Video, out_frame: &mut Video| {
            for (i, cb) in planes.iter_mut().enumerate() {
                (*cb)(timestamp_us, frame, out_frame, i, fill_with_background)?;
            }
            progress2((process_frame as f64 / render_frame_count as f64, process_frame, render_frame_count, false, false));
            Ok::<(), FFmpegError>(())
        };

        match input_frame.format() {
            Pixel::VIDEOTOOLBOX | // Pixel::D3D11 |
            Pixel::NV12 | Pixel::NV21 | Pixel::YUV420P | Pixel::YUVJ420P |
            Pixel::P010LE | Pixel::P016LE | Pixel::P210LE | Pixel::P216LE | Pixel::P410LE | Pixel::P416LE |
            Pixel::YUV420P10LE | Pixel::YUV420P12LE | Pixel::YUV420P14LE | Pixel::YUV420P16LE |
            Pixel::YUV422P10LE | Pixel::YUV422P12LE | Pixel::YUV422P14LE | Pixel::YUV422P16LE |
            Pixel::YUV444P10LE | Pixel::YUV444P12LE | Pixel::YUV444P14LE | Pixel::YUV444P16LE |
            Pixel::YUVA444P10LE | Pixel::YUVA444P12LE | Pixel::YUVA444P16LE |
            Pixel::AYUV64LE | Pixel::GBRAPF32LE | Pixel::GBRPF32LE |
            Pixel::RGB24 | Pixel::RGBA | Pixel::RGB48BE | Pixel::RGBA64BE => {
                undistort_frame(input_frame, output_frame)?;
            },
            _ => {
                let mut result = Ok(());
                converter.convert_pixel_format(input_frame, output_frame, Pixel::YUV444P16LE, ffmpeg_interpolation, |converted_frame, converted_output| {
                    result = undistort_frame(converted_frame, converted_output);
                })?;
                result?;
            }
        }

        process_frame += 1;
        // log::debug!("process_frame: {}, timestamp_us: {}", process_frame, timestamp_us);

        Ok(())
    });

    let mut filename = render_options.output_filename.clone();
    let folder = &render_options.output_folder;
    if cfg!(not(any(target_os = "android", target_os = "ios")))
        && !gyroflow_core::filesystem::exists(folder)
    {
        let path = gyroflow_core::filesystem::url_to_path(folder);
        if !path.is_empty() {
            let _ = std::fs::create_dir_all(path);
        }
    }
    if org_trim_ranges.len() > 1 {
        if let Some(ind) = trim_range_ind {
            if let Some(pos) = filename.rfind('.') {
                filename.insert_str(pos, &format!("-{:0>3}", ind + 1));
            }
        }
    }

    let start_ms = proc.ranges_ms.first().and_then(|x| x.0);
    let output_url = gyroflow_core::filesystem::get_file_url(folder, &filename, false);
    if let Some(input) = output_overwrites_input(input_file, total_frame_count, folder, &filename, is_sequence.then_some(render_frame_count), &cancel_flag) {
        return Err(FFmpegError::OutputIsInput(gyroflow_core::filesystem::display_url(&output_url), input));
    }
    let mut temp = None;
    let (render_folder, render_filename) = if is_sequence {
        if cfg!(not(target_os = "android")) {
            check_sequence(folder, &filename, render_frame_count, &cancel_flag)?;
        }
        (folder.clone(), filename.clone())
    } else if cfg!(any(target_os = "android", target_os = "ios")) {
        if cfg!(target_os = "ios") {
            gyroflow_core::filesystem::output_target(&output_url, gyroflow_core::filesystem::Overwrite::InPlace)
                .map_err(|e| FFmpegError::Output(e.to_string()))?;
        }
        (folder.clone(), filename.clone())
    } else {
        let target = gyroflow_core::filesystem::output_target(&output_url, gyroflow_core::filesystem::Overwrite::Rename)
            .map_err(|e| FFmpegError::Output(e.to_string()))?;
        let file = gyroflow_core::filesystem::TempOutput::create(&output_url, target, temp_name(&filename))
            .map_err(|e| FFmpegError::Output(e.to_string()))?;
        let dir = file.path().parent().map(|x| x.display().to_string()).unwrap_or_default();
        let location = (gyroflow_core::filesystem::path_to_url(&format!("{dir}{}", std::path::MAIN_SEPARATOR)), file.path().file_name().unwrap_or_default().to_string_lossy().into_owned());
        temp = Some(file);
        location
    };
    proc.render(
        &render_folder,
        &render_filename,
        (output_width as u32, output_height as u32),
        if render_options.bitrate > 0.0 {
            Some(render_options.bitrate)
        } else {
            None
        },
        cancel_flag.clone(),
        pause_flag,
    )?;

    drop(proc);
    drop(gpu_cache_guard);

    let rendered_url = gyroflow_core::filesystem::get_file_url(&render_folder, &render_filename, false);
    if render_options.preserve_other_tracks {
        if let Err(e) = crate::util::copy_insta360_metadata(&rendered_url, &input_file.url) {
            ::log::error!("Failed to copy Insta360 metadata: {e:?}");
        }
    }
    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }
    if let Some(temp) = temp {
        temp.publish().map_err(|e| FFmpegError::Output(e.to_string()))?;
    }

    let re = regex::Regex::new(r#"%[0-9]+d"#).unwrap();
    if re.is_match(&filename) {
        ::log::debug!("Removing {output_url}");
        let _ = gyroflow_core::filesystem::remove_file(&output_url);
    }
    if trim_range_ind.is_none() || trim_range_ind == Some(org_trim_ranges.len() - 1) {
        progress((1.0, render_frame_count, render_frame_count, true, false));
    }

    crate::util::update_file_times(&output_url, &input_file.url, start_ms);

    crate::util::report_lens_profile_usage(lens_checksum);

    timing_attempt.completed = true;
    Ok(())
}

/// Threads the optical analysis scales each decoded frame down with: on the decoder's thread, it's the slowest step
pub const ANALYSIS_SCALE_THREADS: i32 = 4;

/// The names of the file a render writes on desktop (`filesystem::TempOutput`), for the output `filename`: `<output name>.tmp`,
/// the name the render always wrote, or `<stem>.<n>.<extension>.tmp` where that's in use. FFmpeg tells the container by the
/// output's extension, before `.tmp` (`FfmpegProcessor::render`)
fn temp_name(filename: &str) -> impl Fn(&std::ffi::OsStr, u32) -> std::ffi::OsString {
    let suffix = format!(".{}", filename.rfind('.').map(|x| &filename[x + 1..]).unwrap_or("mp4"));
    move |file, n| {
        let file = file.to_string_lossy();
        let stem = match file.len().checked_sub(suffix.len()) {
            Some(at) if file.is_char_boundary(at) && file[at..].eq_ignore_ascii_case(&suffix) => &file[..at],
            _ => &file[..]
        };
        std::ffi::OsString::from(if n == 0 { format!("{stem}{suffix}.tmp") } else { format!("{stem}.{n}{suffix}.tmp") })
    }
}

/// Whether the render queue's `codec` renders an image sequence, which FFmpeg's image2 muxer writes
pub fn is_sequence_codec(codec: &str) -> bool {
    matches!(codec, "PNG Sequence" | "EXR Sequence")
}

/// The input file that rendering `input_file` (`frame_count` frames) to `filename` in `folder` would destroy, writing over it,
/// as it's shown. The output is an image sequence where `output_frames` is `Some`, its frames 1 to that. See
/// `filesystem::output_overwrites_input`; the frames of an input image sequence are the ones FFmpeg's image2 demuxer can read:
/// from the first there of the 5 numbers from `image_sequence_start`, `frame_count` of them
pub fn output_overwrites_input(input_file: &gyroflow_core::InputFile, frame_count: usize, folder: &str, filename: &str, output_frames: Option<usize>, cancel_flag: &AtomicBool) -> Option<String> {
    let start = input_file.image_sequence_start.max(0) as usize;
    gyroflow_core::filesystem::output_overwrites_input(folder, filename, output_frames, &input_file.url, start..=start.saturating_add(4).saturating_add(frame_count), cancel_flag)
}

/// That the image sequence `filename` can be rendered in `folder`, `frames` frames: FFmpeg writes each frame in place, so every
/// one that's there already must be a file that can be written to, or a symbolic link to where one can be
/// (`filesystem::path_target`). The frames are named as FFmpeg names them (`filesystem::FramePath`), from 1 (the render sets no
/// `start_number`). The first is checked as a single output is, and the others only where they're there, as the listing of
/// their folder tells (`FramePath::find`). Stops when `cancel_flag` is up; the render then stops at once, as when it's cancelled
fn check_sequence(folder: &str, filename: &str, frames: usize, cancel_flag: &AtomicBool) -> Result<(), FFmpegError> {
    use gyroflow_core::filesystem::{ self, FramePath, Overwrite };
    use std::sync::atomic::Ordering::Relaxed;
    let frames = frames.max(1);
    // The path FFmpeg gets on desktop and iOS (`FfmpegProcessor::render`, `FfmpegPathWrapper::new`)
    let path = filesystem::url_to_path(&filesystem::get_file_url(folder, filename, true));
    let check = |path: &str| filesystem::path_target(std::path::Path::new(path), Overwrite::InPlace, &|| path.to_owned()).map(drop).map_err(|e| FFmpegError::Output(e.to_string()));
    let Some(pattern) = FramePath::parse(&path) else {
        // FFmpeg writes the first frame to the path as it is, and refuses the second
        if frames > 1 {
            return Err(FFmpegError::Output(format!("The frames of the image sequence {path} can't be numbered: FFmpeg takes each % in the path for the start of the frame number (%d, or %05d for five digits) or of %% (a %), and a sequence needs that number. Choose another name or folder for the output.")));
        }
        return check(&path);
    };
    // Nothing is written
    if pattern.too_long() {
        return Ok(());
    }
    // The first frame: a file name, in a folder that's there
    check(&pattern.frame(1))?;
    // A file there by a frame's name needs only to be written to; anything else is checked as the first frame was, and a name
    // the frame's can only be taken for is first asked for by the frame's
    let check_frame = |(n, exact, file): (usize, bool, bool)| {
        let path = pattern.frame(n);
        if n == 1 {
            Ok(())
        } else if file {
            filesystem::file_target(std::path::Path::new(&path), Overwrite::InPlace, &|| path.clone()).map(drop).map_err(|e| FFmpegError::Output(e.to_string()))
        } else if exact || !std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            check(&path)
        } else {
            Ok(())
        }
    };
    if let Some(found) = pattern.find(&(1..=frames), folder, cancel_flag) {
        for x in found {
            if cancel_flag.load(Relaxed) { break; }
            check_frame(x)?;
        }
    } else {
        // A number in a folder's name, or a folder that can't be listed: each name is asked for
        for n in 2..=frames {
            if cancel_flag.load(Relaxed) { break; }
            check_frame((n, false, false))?;
        }
    }
    Ok(())
}


/// "Analyze image optically" (Motion data -> Optical correction): decodes the trim ranges (the whole clip without any)
/// at about 1000 px wide, tracks them and fits the correction to what they measured, see
/// `synchronization::optical_analysis`. Blocking. `progress` gets the fraction done, and the frames done and in all.
/// Waits while `pause_flag` is up. Cancelled - by `cancel_flag`, or by another file, a project or Clear replacing what
/// it measures - it stops decoding and returns "Cancelled"; the first error stops it too
pub fn analyze_optically(stab: &StabilizationManager, cancel_flag: Arc<AtomicBool>, pause_flag: Option<Arc<AtomicBool>>, progress: impl Fn(f64, usize, usize) + 'static) -> Result<(), String> {
    use gyroflow_core::synchronization::optical_analysis::{OpticalMotionAnalysis, OpticalMeasurements, pipeline::AnalysisPipeline};
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};

    // Every decoder attempt belongs to the same operation, even if Clear runs between retries.
    let operation_generation = stab.optical_generation.load(SeqCst);
    let operation_cancelled = || cancel_flag.load(Relaxed) || stab.optical_generation.load(SeqCst) != operation_generation;
    let size = stab.params.read().size;
    if size.0 == 0 || size.1 == 0 { return Err("Video is not loaded".into()); }
    let input_file = stab.input_file.read().clone();
    let gpu_decoding = stab.gpu_decoding.load(SeqCst);
    // About 1000 px wide is enough: the tracks are averaged over thousands of points per frame
    let tw = size.0.min(960) as u32;
    let th = (((size.1 as f64 * tw as f64 / size.0 as f64) / 2.0).round() * 2.0) as u32;
    let progress = Rc::new(progress);
    let curve_url = crate::util::resolve_image_sequence_first_frame(&input_file.url, input_file.image_sequence_start)
        .unwrap_or_else(|| input_file.url.clone());
    let dng_curve = gyroflow_core::dng_tone_curve::DngToneCurve::from_url(&curve_url).map(Rc::new);
    if dng_curve.is_some() {
        ::log::info!(target: "sync", "[dng] tone curve active for optical analysis input");
    }

    // Decoding errors alone can trigger a retry; analysis errors stay inside the successful decoder result.
    let try_run = |use_gpu: bool, async_decode: bool| -> Result<Result<OpticalMeasurements, String>, FFmpegError> {
        if operation_cancelled() { return Ok(Err("Cancelled".into())); }
        let analysis = match OpticalMotionAnalysis::from_manager(stab, cancel_flag.clone()) {
            Ok(analysis) => analysis,
            Err(e) => return Ok(Err(e)),
        };
        if operation_cancelled() { return Ok(Err("Cancelled".into())); }
        // Only the trim ranges
        let ranges = analysis.ranges_ms();
        let frame_step = analysis.frame_step();
        let source_fps = analysis.source_fps();
        let mut decoder_options = ffmpeg_next::Dictionary::new();
        if input_file.image_sequence_fps > 0.0 {
            let fps = fps_to_rational(input_file.image_sequence_fps);
            decoder_options.set("framerate", &format!("{}/{}", fps.numerator(), fps.denominator()));
        }
        if input_file.image_sequence_start > 0 {
            decoder_options.set("start_number", &format!("{}", input_file.image_sequence_start));
        }
        if let Some(scale) = sync_decoder_scale_string(th as i32, &input_file.url) {
            decoder_options.set("scale", &scale);
        }

        // Conversion errors; the analysis' own come from the pipeline
        let error = Rc::new(RefCell::new(None::<String>));
        // What the decoder stops on: the analysis cancelled (it knows of more than `cancel_flag`), or the first error.
        // Every frame after that would be decoded for nothing
        let stop = Arc::new(AtomicBool::new(false));
        let mut proc = if async_decode {
            VideoProcessor::for_optical_analysis(&input_file.url, use_gpu, Some(decoder_options), input_file.image_sequence_fps > 0.0)?
        } else {
            VideoProcessor::from_file(&input_file.url, use_gpu, 0, Some(decoder_options))?
        };
        proc.set_decode_frame_step(frame_step, source_fps);
        // Preparing, tracking and measuring run on their own threads while this one decodes, see `AnalysisPipeline`
        let (pipeline, mut sink) = match AnalysisPipeline::start(analysis) {
            Ok(started) => started,
            Err(e) => return Ok(Err(e)),
        };
        let (error2, stop2) = (error.clone(), stop.clone());
        let (cancel_flag, pause_flag, progress, dng_curve) = (cancel_flag.clone(), pause_flag.clone(), progress.clone(), dng_curve.clone());
        let mut last_progress = std::time::Instant::now();
        proc.on_frame(move |timestamp_us, input_frame, _output_frame, converter, _rate_control| {
            if let Some(pause_flag) = &pause_flag {
                while pause_flag.load(Relaxed) && !cancel_flag.load(Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            if stop2.load(Relaxed) || sink.stopped() {
                stop2.store(true, Relaxed);
                return Ok(());
            }
            if !sink.wants_frame(timestamp_us) { return Ok(()); }
            // Restore the DNG levels before converting them to 8-bit grayscale.
            if let Some(curve) = &dng_curve {
                apply_dng_tone_curve(input_frame, curve);
            }
            match converter.scale_threaded(input_frame, Pixel::GRAY8, tw, th, ANALYSIS_SCALE_THREADS) {
                Ok(small_frame) => {
                    let (width, height, stride, pixels) = (small_frame.plane_width(0), small_frame.plane_height(0), small_frame.stride(0), small_frame.data(0));
                    // Refused once the analysis stopped; the reason comes with its outcome
                    if sink.push(timestamp_us, width, height, stride, pixels).is_err() { stop2.store(true, Relaxed); }
                },
                Err(e) => {
                    error2.borrow_mut().get_or_insert(e.to_string());
                    stop2.store(true, Relaxed);
                }
            }
            if last_progress.elapsed().as_millis() > 100 {
                last_progress = std::time::Instant::now();
                let (ready, total) = sink.progress();
                progress(ready as f64 / total.max(1) as f64 * 0.99, ready, total);
            }
            Ok(())
        });
        let decoded = proc.start_decoder_only(ranges, stop);
        // Also drops the sink: the stages finish what they were handed and stop
        drop(proc);
        let outcome = match pipeline.join() {
            Ok(outcome) => outcome,
            Err(e) => return Ok(Err(e)),
        };
        if outcome.is_cancelled() {
            outcome.log_unfinished("cancelled");
            return Ok(Err("Cancelled".into()));
        }
        // The analysis' error is of an earlier frame than a conversion error that raced with it
        if let Some(e) = outcome.error.clone().or_else(|| error.borrow_mut().take()) {
            outcome.log_unfinished("error");
            return Ok(Err(e));
        }
        if let Err(e) = decoded {
            outcome.log_unfinished("decoding failed");
            return Err(e);
        }
        Ok(outcome.finish())
    };

    let (codec_sig, try_gpu) = if gpu_decoding {
        let sig = match VideoProcessor::get_video_info(&input_file.url) {
            Ok(info) => Some(gpu_codec_blocklist::CodecSignature::from(&info)),
            Err(e) => {
                ::log::debug!("[optical] codec signature probe failed: {e:?} (proceeding without blocklist consultation)");
                None
            }
        };
        let blocked = sig.as_ref().is_some_and(gpu_codec_blocklist::is_blocklisted);
        if blocked {
            ::log::info!("[optical] skipping GPU for blocklisted signature {:?}", sig);
        }
        (sig, !blocked)
    } else {
        (None, false)
    };
    let result = if try_gpu {
        let hardware = match try_run(true, true) {
            Err(FFmpegError::AsyncDecodingFailed) => {
                ::log::info!(target: "video.codec", "Asynchronous optical decode failed, retrying with FFmpeg hardware decoding");
                try_run(true, false)
            }
            result => result,
        };
        match hardware {
            Err(FFmpegError::GPUDecodingFailed) => {
                match codec_sig {
                    Some(sig) => {
                        ::log::info!("[optical] GPU decode failed for signature {:?}, retrying with software", sig);
                        gpu_codec_blocklist::record_failure(sig);
                    }
                    None => ::log::info!("[optical] GPU decode failed (no signature available), retrying with software"),
                }
                try_run(false, false)
            }
            other => other,
        }
    } else {
        try_run(false, false)
    };
    if operation_cancelled() { return Err("Cancelled".into()); }
    let measurements = result.map_err(|e| e.to_string())??;
    if measurements.generation != operation_generation { return Err("Cancelled".into()); }
    // Kept, and fitted with the strength set
    stab.set_optical_measurements_with_cancel(measurements, &cancel_flag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analysis_retry_starts_a_fresh_analysis() {
        // The GPU to software retry must not reuse an analysis that already saw the replayed frames.
        let src = include_str!("mod.rs");
        let body = &src[src.find("pub fn analyze_optically").unwrap()..];
        let body = &body[..body.find("\npub fn ").unwrap_or(body.len())];
        let body = &body[..body.find("#[cfg(test)]").unwrap_or(body.len())];
        assert!(body.contains("GPUDecodingFailed"), "GPU to software fallback");
        let attempt = body.find("|use_gpu").expect("per-attempt closure");
        let created = body.find("OpticalMotionAnalysis::from_manager").expect("analysis created");
        assert!(created > attempt, "the analysis is created inside the per-attempt closure");
        let generation = body.find("let operation_generation = stab.optical_generation.load").expect("operation generation");
        assert!(generation < attempt, "the original generation survives retries");
        let checks: Vec<_> = body.match_indices("if operation_cancelled() { return Ok(Err").map(|(pos, _)| pos).collect();
        assert_eq!(checks.len(), 2, "check cancellation before and after constructing each analysis");
        assert!(attempt < checks[0] && checks[0] < created && created < checks[1]);
        let accepted = body.find("measurements.generation != operation_generation").expect("measurement generation check");
        let installed = body.find("stab.set_optical_measurements_with_cancel(measurements, &cancel_flag)").expect("install measurements");
        assert!(accepted < installed, "a retry cannot install measurements from a newer generation");
    }

    #[test]
    fn analysis_of_an_empty_manager_fails_cleanly() {
        let stab = gyroflow_core::StabilizationManager::default();
        assert!(analyze_optically(&stab, Default::default(), None, |_, _, _| ()).is_err());
    }
}

pub fn init_log() {
    unsafe {
        ffi::av_log_set_level(ffi::AV_LOG_INFO);
        ffi::av_log_set_callback(Some(ffmpeg_log));
    }
}

pub fn fps_to_rational(fps: f64) -> ffmpeg_next::Rational {
    if fps.fract() > 0.1 {
        ffmpeg_next::Rational::new((fps * 1001.0).round() as i32, 1001)
    } else {
        ffmpeg_next::Rational::new(fps.round() as i32, 1)
    }
}

lazy_static::lazy_static! {
    pub static ref FFMPEG_LOG: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
    pub static ref LAST_PREFIX: Arc<RwLock<i32>> = Arc::new(RwLock::new(1));
    pub static ref VT_SUPPORTS_CONSTANT_BIT_RATE: RwLock<Option<bool>> = RwLock::new(None);
}

#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "x86_64")
)))]
type VaList = ffi::va_list;
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "x86_64")
))]
type VaList = *mut ffi::__va_list_tag;

#[allow(improper_ctypes_definitions)]
unsafe extern "C" fn ffmpeg_log(avcl: *mut c_void, level: i32, fmt: *const c_char, vl: VaList) {
    unsafe {
        if level <= ffi::av_log_get_level() {
            let mut line = vec![0u8; 2048];
            let mut prefix: i32 = *LAST_PREFIX.read();

            #[cfg(any(
                target_os = "android",
                all(target_os = "linux", target_arch = "aarch64")
            ))]
            let written = ffi::av_log_format_line2(
                avcl,
                level,
                fmt,
                vl,
                line.as_mut_ptr() as *mut u8,
                line.len() as i32,
                &mut prefix,
            );
            #[cfg(not(any(
                target_os = "android",
                all(target_os = "linux", target_arch = "aarch64")
            )))]
            let written = ffi::av_log_format_line2(
                avcl,
                level,
                fmt,
                vl,
                line.as_mut_ptr() as *mut i8,
                line.len() as i32,
                &mut prefix,
            );
            if written > 0 {
                line.resize(written as usize, 0u8);

                if let Ok(mut line) = String::from_utf8(line) {
                    if line.contains("Unknown profile bitstream")
                        || line.contains("infe version < 2")
                        || line.contains("Update your FFmpeg version to the newest one from Git.")
                        || line.contains("Cannot find an index entry before timestamp")
                        || line.contains("stream set to be discarded by default.")
                        || line.contains("Missing key frame while searching for timestamp")
                    {
                        return;
                    }
                    *LAST_PREFIX.write() = prefix;

                    // ffi::av_log_default_callback(avcl, level, fmt, vl);

                    match level {
                        ffi::AV_LOG_PANIC | ffi::AV_LOG_FATAL | ffi::AV_LOG_ERROR => {
                            encoder_error::record(&line);
                            ::log::error!("{}", line.trim());
                            line = format!("<font color=\"#d82626\">{}</font>", line);
                        }
                        ffi::AV_LOG_WARNING => {
                            ::log::warn!("{}", line.trim());
                            line = format!("<font color=\"#f6a10c\">{}</font>", line);
                        }
                        _ => {
                            ::log::debug!("{}", line.trim());
                        }
                    }
                    FFMPEG_LOG.write().push_str(&line);
                }
            }
        }
    }
}

pub fn append_log(msg: &str) {
    ::log::debug!("{}", msg);
    FFMPEG_LOG.write().push_str(msg);
}
pub fn get_log() -> String {
    FFMPEG_LOG.read().clone()
}
pub fn clear_log() {
    FFMPEG_LOG.write().clear()
}

unsafe fn to_str<'a>(ptr: *const c_char) -> std::borrow::Cow<'a, str> {
    if ptr.is_null() {
        return std::borrow::Cow::Borrowed("");
    }
    unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy()
}
unsafe fn codec_options(c: *const ffi::AVCodec) {
    if c.is_null() {
        log::warn!("Null pointer to encoder.");
        return;
    }

    unsafe {
        use std::fmt::Write;
        let mut ret = String::new();
        let _ = writeln!(
            ret,
            "{} <b>{}</b>:\n",
            ["Decoder", "Encoder"][ffi::av_codec_is_encoder(c) as usize],
            to_str((*c).name)
        );

        let pix_fmts = ffmpeg_hw::codec_pix_formats(std::ptr::null(), c);
        if !pix_fmts.is_empty() {
            ret.push_str("Supported pixel formats (-pix_fmt): ");
            for (i, p) in pix_fmts.iter().enumerate() {
                if i > 0 {
                    ret.push_str(", ");
                }
                ret.push_str(&to_str(ffi::av_get_pix_fmt_name((*p).into())));
            }
        }

        if !(*c).priv_class.is_null() {
            ret.push_str("<pre>");
            FFMPEG_LOG.write().push_str(&ret);
            show_help_children(
                (*c).priv_class,
                ffi::AV_OPT_FLAG_ENCODING_PARAM | ffi::AV_OPT_FLAG_DECODING_PARAM,
            );
            FFMPEG_LOG
                .write()
                .push_str("</pre>Additional supported flags:<pre>-hwaccel_device\n-qscale</pre>");
        }
    }
}

unsafe fn show_help_children(mut class: *const ffi::AVClass, flags: c_int) {
    unsafe {
        if !(*class).option.is_null() {
            let ptr = std::ptr::null_mut();
            ffi::av_opt_show2((&mut class) as *mut *const _ as *mut _, ptr, flags, 0);
        }
    }
    // let mut iter = std::ptr::null_mut();
    // loop {
    //     let child = ffi::av_opt_child_class_iterate(class, &mut iter);
    //     if child.is_null() {
    //         break;
    //     }
    //     show_help_children(child, flags);
    // }
}

pub fn get_default_encoder(codec: &str, gpu: bool) -> String {
    let encoder = ffmpeg_hw::find_working_encoder(&get_possible_encoders(codec, gpu), None);
    encoder.0.to_string()
}
pub fn get_encoder_options(name: &str) -> String {
    init_log();
    clear_log();
    match ffmpeg_next::encoder::find_by_name(name) {
        Some(encoder) => unsafe {
            codec_options(encoder.as_ptr());
        },
        None => log::warn!("Failed to find codec by name: {name}"),
    }
    let ret = get_log().replace("E..V.......", "").replace('\n', "<br>");
    clear_log();
    ret
}

/*
pub fn test() {
    log::debug!("FfmpegProcessor::supported_gpu_backends: {:?}", ffmpeg_hw::supported_gpu_backends());

    let stab = StabilizationManager::<crate::core::stabilization::RGBA8>::default();
    let duration_ms = 15015.0;
    let frame_count = 900;
    let fps = 60000.0/1001.0;
    //let video_size = (3840, 2160);
    let video_size = (5120, 3840);

    let vid = "/Users/eddy/Downloads/colors-GX029349.MP4";

    stab.init_from_video_data(duration_ms, fps, frame_count, video_size).unwrap();
    stab.load_gyro_data(vid, |_|(), Arc::new(AtomicBool::new(false)));
    {
        let mut gyro = stab.gyro.write();

        //gyro.set_offset(0, -26.0);
        gyro.integration_method = 1;
        gyro.integrate();
    }
    // stab.load_lens_profile("E:/clips/GoPro/GoPro_Hero_7_Black_4K_60_wide_16by9_1_120.json").unwrap();
    stab.set_size(video_size.0, video_size.1);
    stab.set_smoothing_method(0);
    //stab.smoothing_id = 1;
    //stab.smoothing_algs[1].as_mut().set_parameter("time_constant", 0.4);
    {
        let mut params = stab.params.write();
        // params.frame_readout_time = 8.9;
        params.fov = 1.0;
        params.background = nalgebra::Vector4::new(0.0, 0.0, 0.0, 255.0);
        params.lens_correction_amount = 0.0;
    }
    stab.recompute_blocking();

    render(
        Arc::new(stab),
        move |_params: (f64, usize, usize, bool)| {
            // ::log::debug!("frame {}/{}", params.1, params.2);
        },
        vid.into(),
        &RenderOptions {
            codec: "ProRes".into(),
            codec_options: "Standard".into(),
            output_width: video_size.0,
            output_height: video_size.1,
            bitrate: 100.0,
            use_gpu: true,
            audio: true,
            pixel_format: "".into(),
        },
        -1,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false))
    ).unwrap();
}
// use opencv::core::{Mat, Size, CV_8UC1};
// use std::os::raw::c_void;

pub fn test_decode() {
    let mut proc = FfmpegProcessor::from_file("/storage/self/primary/Download/gf/h8.MP4", true, 0, None).unwrap();

    let recv = proc.android_handles.as_mut().unwrap().receiver.take().unwrap().0.acquire();
    // TODO: gpu scaling in filters, example here https://github.com/zmwangx/rust-ffmpeg/blob/master/examples/transcode-audio.rs, filter scale_cuvid or scale_npp
    proc.on_frame(move |timestamp_us, input_frame, _output_frame, converter, _rate_control| {

        ffmpeg_android::release_frame(input_frame);
        let hw_buf = recv.recv().unwrap();

        unsafe {
            let desc = unsafe {
                let mut result = std::mem::MaybeUninit::uninit();
                ndk_sys::AHardwareBuffer_describe(hw_buf.as_ptr(), result.as_mut_ptr());
                result.assume_init()
            };
            ::log::debug!("recv: {:x}", desc.format);
        }

        ::log::debug!("recv: {:?}", hw_buf.as_ptr());

        ::log::debug!("ts: {} width: {}, format: {:?}", timestamp_us, input_frame.width(), input_frame.format());

        /*let (w, h) = (small_frame.plane_width(0) as i32, small_frame.plane_height(0) as i32);
        let mut bytes = small_frame.data_mut(0);
        let inp = unsafe { Mat::new_size_with_data(Size::new(w, h), CV_8UC1, bytes.as_mut_ptr() as *mut c_void, w as usize) }.unwrap();
        opencv::imgcodecs::imwrite("D:/test.jpg", &inp, &opencv::types::VectorOfi32::new());*/
        Ok(())
    });
    let _time = std::time::Instant::now();
    let _ = proc.start_decoder_only(vec![(0.0, 1000.0)], Arc::new(AtomicBool::new(false)));
    ::log::debug!("Done in {:.3} ms", _time.elapsed().as_micros() as f64 / 1000.0);
}*/

#[cfg(test)]
mod dng_tone_curve_tests {
    use super::*;
    use gyroflow_core::dng_tone_curve::DngToneCurve;

    /// Minimal little-endian DNG header carrying a log-shaped LinearizationTable
    /// plus BlackLevel/WhiteLevel, so a real curve can be built in-process.
    fn synth_dng_bytes() -> Vec<u8> {
        const N: usize = 4096;
        let table: Vec<u16> = (0..N)
            .map(|i| {
                let t = i as f64 / (N - 1) as f64;
                (65535.0 * ((t * 6.0).exp() - 1.0) / (6.0f64.exp() - 1.0)).min(65535.0) as u16
            })
            .collect();
        let table_offset = 8 + 2 + 3 * 12 + 4;
        let mut d = Vec::new();
        d.extend_from_slice(b"II");
        d.extend_from_slice(&42u16.to_le_bytes());
        d.extend_from_slice(&8u32.to_le_bytes());
        d.extend_from_slice(&3u16.to_le_bytes());
        for (tag, count, payload) in [
            (0xC618u16, N as u32, table_offset as u32),
            (0xC61Au16, 1, 256),
            (0xC61Du16, 1, 60074),
        ] {
            d.extend_from_slice(&tag.to_le_bytes());
            d.extend_from_slice(&3u16.to_le_bytes()); // SHORT
            d.extend_from_slice(&count.to_le_bytes());
            d.extend_from_slice(&payload.to_le_bytes());
        }
        d.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(d.len(), table_offset);
        for v in &table {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d
    }

    /// Fills a frame the way a CinemaDNG decodes: everything crammed into the
    /// bottom few percent of the linear range.
    fn linear_crushed_frame(fmt: ffmpeg_next::format::Pixel) -> ffmpeg_next::frame::Video {
        let (w, h) = (64u32, 32u32);
        let mut f = ffmpeg_next::frame::Video::new(fmt, w, h);
        let stride = f.stride(0);
        let data = f.data_mut(0);
        for y in 0..h as usize {
            for x in 0..w as usize {
                // 0 .. ~4.2% of full scale, the measured range of the real frame
                let v = (((y * w as usize + x) % 2048) as u32 * 2772 / 2048) as u16;
                let o = y * stride + x * 2;
                data[o..o + 2].copy_from_slice(&v.to_ne_bytes());
            }
        }
        f
    }

    fn distinct_high_bytes(f: &ffmpeg_next::frame::Video) -> usize {
        let stride = f.stride(0);
        let data = f.data(0);
        let mut seen = [false; 256];
        for y in 0..f.height() as usize {
            for x in 0..f.width() as usize {
                let o = y * stride + x * 2;
                let v = u16::from_ne_bytes([data[o], data[o + 1]]);
                seen[(v >> 8) as usize] = true;
            }
        }
        seen.iter().filter(|s| **s).count()
    }

    #[test]
    fn curve_recovers_levels_that_8bit_quantisation_would_destroy() {
        let curve = DngToneCurve::from_dng_bytes(&synth_dng_bytes()).expect("curve");
        let mut frame = linear_crushed_frame(ffmpeg_next::format::Pixel::BAYER_GRBG16LE);

        let before = distinct_high_bytes(&frame);
        assert!(apply_dng_tone_curve(&mut frame, &curve), "bayer16 frame must be processed");
        let after = distinct_high_bytes(&frame);

        assert!(before <= 12, "baseline should be crushed, got {before}");
        assert!(after > 120, "curve should restore levels, got {after} (was {before})");
    }

    #[test]
    fn every_bayer16_pattern_is_accepted() {
        use ffmpeg_next::format::Pixel as P;
        for fmt in [P::BAYER_BGGR16LE, P::BAYER_GBRG16LE, P::BAYER_GRBG16LE, P::BAYER_RGGB16LE] {
            assert!(pix_fmt_is_bayer16(fmt), "{fmt:?} should be treated as 16-bit CFA");
        }
    }

    #[test]
    fn non_bayer_frames_are_left_untouched() {
        let curve = DngToneCurve::from_dng_bytes(&synth_dng_bytes()).expect("curve");
        // Formats that already carry display-domain values must not be touched.
        for fmt in [
            ffmpeg_next::format::Pixel::YUV420P,
            ffmpeg_next::format::Pixel::NV12,
            ffmpeg_next::format::Pixel::RGBA,
            ffmpeg_next::format::Pixel::YUV422P10LE,
            ffmpeg_next::format::Pixel::BAYER_GRBG8,
        ] {
            assert!(!pix_fmt_is_bayer16(fmt), "{fmt:?} must not be treated as 16-bit CFA");
            let mut f = ffmpeg_next::frame::Video::new(fmt, 64, 32);
            let before = f.data(0).to_vec();
            assert!(!apply_dng_tone_curve(&mut f, &curve), "{fmt:?} must be skipped");
            assert_eq!(f.data(0), &before[..], "{fmt:?} data must be unchanged");
        }
    }

    #[test]
    fn amd_gpu_name_and_integrated_heuristics() {
        assert!(is_amd_gpu_name("gfx1035"));
        assert!(is_amd_gpu_name("amd radeon(tm) graphics"));
        assert!(is_amd_gpu_name("radeon rx 7900 xtx"));
        assert!(!is_amd_gpu_name("nvidia geforce rtx 4060 ti"));

        assert!(infer_amd_integrated_from_name("amd radeon(tm) graphics"));
        assert!(infer_amd_integrated_from_name("amd radeon 780m graphics"));
        assert!(!infer_amd_integrated_from_name("amd radeon rx 7900 xtx"));
        assert!(!infer_amd_integrated_from_name("amd radeon pro w6800"));
        assert!(!infer_amd_integrated_from_name("nvidia geforce rtx 4060 ti"));
    }

    #[test]
    fn amd_igpu_amf_parallel_render_cap_is_strictly_scoped() {
        // Capped to 2 only on Windows + video export + AMD iGPU + AMF hardware encode.
        assert_eq!(effective_parallel_renders_for_amd_amf(3, true, true, true, true), 2);
        assert_eq!(effective_parallel_renders_for_amd_amf(4, true, true, true, true), 2);
        assert_eq!(effective_parallel_renders_for_amd_amf(2, true, true, true, true), 2);
        assert_eq!(effective_parallel_renders_for_amd_amf(1, true, true, true, true), 1);

        // Uncapped for non-AMD iGPU (NVIDIA / Intel / discrete AMD), CPU/non-AMF codec,
        // project-only export, or non-Windows platforms.
        assert_eq!(effective_parallel_renders_for_amd_amf(3, true, true, false, true), 3);
        assert_eq!(effective_parallel_renders_for_amd_amf(3, true, true, true, false), 3);
        assert_eq!(effective_parallel_renders_for_amd_amf(3, false, true, true, true), 3);
        assert_eq!(effective_parallel_renders_for_amd_amf(3, true, false, true, true), 3);
    }
}

#[cfg(test)]
mod render_gpu_cache_tests {
    use super::*;

    struct DropRecorder<'a> {
        events: &'a RefCell<Vec<&'static str>>,
        label: &'static str,
    }

    impl Drop for DropRecorder<'_> {
        fn drop(&mut self) {
            self.events.borrow_mut().push(self.label);
        }
    }

    #[test]
    fn render_thread_gpu_cache_guard_runs_on_normal_and_error_exit_after_proc_drop() {
        // 1. Normal scope exit drops `proc` before running the guard cleanup.
        let events = RefCell::new(Vec::new());
        {
            let _guard = RenderThreadGpuCacheGuard::with_cleanup(|| {
                events.borrow_mut().push("cache_clear");
            });
            let _proc = DropRecorder {
                events: &events,
                label: "proc_drop",
            };
        }
        assert_eq!(*events.borrow(), vec!["proc_drop", "cache_clear"]);

        // 2. Early `Err` return unwinds `proc` before running the guard cleanup.
        let events = RefCell::new(Vec::new());
        let early_err = || -> Result<(), ()> {
            let _guard = RenderThreadGpuCacheGuard::with_cleanup(|| {
                events.borrow_mut().push("cache_clear");
            });
            let _proc = DropRecorder {
                events: &events,
                label: "proc_drop",
            };
            Err(())
        };
        assert!(early_err().is_err());
        assert_eq!(*events.borrow(), vec!["proc_drop", "cache_clear"]);

        // 3. Explicit drops preserve ordering and never run cleanup twice.
        let events = RefCell::new(Vec::new());
        {
            let guard = RenderThreadGpuCacheGuard::with_cleanup(|| {
                events.borrow_mut().push("cache_clear");
            });
            let proc = DropRecorder {
                events: &events,
                label: "proc_drop",
            };
            drop(proc);
            drop(guard);
        }
        assert_eq!(*events.borrow(), vec!["proc_drop", "cache_clear"]);

        // 4. Panic unwinding drops `proc` before running the guard cleanup.
        let events = RefCell::new(Vec::new());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RenderThreadGpuCacheGuard::with_cleanup(|| {
                events.borrow_mut().push("cache_clear");
            });
            let _proc = DropRecorder {
                events: &events,
                label: "proc_drop",
            };
            panic!("simulated render panic");
        }));
        assert!(panicked.is_err());
        assert_eq!(*events.borrow(), vec!["proc_drop", "cache_clear"]);
    }
}
