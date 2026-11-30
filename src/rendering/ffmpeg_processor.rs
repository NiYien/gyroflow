// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

use std::collections::HashMap;
use std::error;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use ffmpeg_next::{
    Dictionary, Rational, Stream, codec, encoder, ffi, format, frame, media, rescale,
    rescale::Rescale,
};

#[cfg(target_os = "android")]
use super::ffmpeg_android::*;
use super::ffmpeg_audio::*;
use super::ffmpeg_video::*;
use super::*;
use gyroflow_core::filesystem::{self, FfmpegPathWrapper, FilesystemError};

/// Maps the input timestamps of the current trim range to the output timeline. All streams share the same mapping
/// (`ts - first + range_offset`), so they stay in sync across trim ranges
#[derive(Debug, Default)]
pub struct FrameTimestamps {
    /// Input timestamp (µs) of the start of the current trim range, set by its first video frame
    pub first: Option<i64>,
    /// Output timestamp (µs) of the start of the current trim range: where the video of the previous one ended
    pub range_offset: i64,
    /// Output timestamp (µs) where the video of the current trim range ended, once it has. Its audio ends there too
    pub range_end: Option<i64>,
    pub last_video: Option<i64>,
    pub last_duration_video: i64,
    /// Audio streams and copied data streams, by input stream index
    streams: HashMap<usize, StreamTimeline>,
}

/// The part of a unit (packet or decoded frame) of an audio or data stream that goes in the output
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Output timestamp (µs) of the part
    pub ts_us: i64,
    /// Where the part starts in the unit, and its duration (µs). Only units of raw samples are cut, the others are written whole
    pub skip_us: i64,
    pub duration_us: i64,
}

/// Where an audio or data stream is in the output
#[derive(Debug, Default)]
struct StreamTimeline {
    /// Output timestamp (µs) of the last unit written
    last: Option<i64>,
    /// Output timestamp (µs) where the last unit written ends
    end: i64,
    /// A unit was written in the current trim range
    in_range: bool,
    /// The stream went past the end of the current trim range
    finished: bool,
}

impl FrameTimestamps {
    /// The video of the current trim range ended
    pub fn end_range(&mut self) {
        self.range_end = Some(self.last_video.unwrap_or_default() + self.last_duration_video);
    }

    /// The next trim range starts in the output where the video of the previous one ended
    pub fn start_next_range(&mut self) {
        self.range_offset = self.last_video.unwrap_or_default() + self.last_duration_video;
        self.range_end = None;
        self.first = None;
        for stream in self.streams.values_mut() {
            stream.in_range = false;
            stream.finished = false;
        }
    }

    pub fn is_finished(&self, stream_index: usize) -> bool {
        self.streams.get(&stream_index).is_some_and(|x| x.finished)
    }

    /// Places a unit (packet or decoded frame) of an audio or data stream in the output, from its input timestamp and duration (µs).
    /// A stream is written from where it left off (in the previous range, the audio runs a bit past the video), or from the start of the
    /// range, up to where the video of the range ends. `divisible` units (raw samples) are cut exactly there, the others are written whole
    /// if they're mostly inside. `None` if nothing of the unit is written, also when it has no timestamp and doesn't follow a written unit
    pub fn place(&mut self, stream_index: usize, timestamp_us: Option<i64>, duration_us: i64, divisible: bool, start_ms: Option<f64>) -> Option<Placement> {
        let stream = self.streams.entry(stream_index).or_default();
        if stream.finished {
            return None;
        }
        let duration_us = duration_us.max(0);
        let (out_ts, range_start) = match timestamp_us {
            Some(ts) => {
                let first = *self.first.get_or_insert(ts);
                // From the start of the trim range to its first video frame, the input maps to just before `range_offset`
                let range_start = start_ms.map_or(i64::MIN, |start| (start * 1000.0).round() as i64 - first + self.range_offset);
                (ts - first + self.range_offset, range_start)
            }
            // Continues the unit before it
            None if stream.in_range => (stream.end, i64::MIN),
            None => return None
        };
        // `end` starts at 0, the start of the output
        let from = stream.end.max(range_start);
        let to = self.range_end.unwrap_or(i64::MAX);

        let (skip, duration) = if divisible && duration_us > 0 {
            let skip = (from - out_ts).clamp(0, duration_us);
            let end = to.saturating_sub(out_ts).clamp(0, duration_us);
            stream.finished = out_ts + duration_us >= to;
            if end <= skip {
                return None;
            }
            (skip, end - skip)
        } else {
            // Half a unit of tolerance: rounded timestamps (to µs here, often to ms by the container) don't line up exactly,
            // and at a range boundary it keeps the unit closest to where the stream left off
            let middle = out_ts + duration_us / 2;
            if middle > to {
                stream.finished = true;
                return None;
            }
            if out_ts < 0 || middle < from || stream.last.is_some_and(|last| out_ts <= last) {
                return None;
            }
            (0, duration_us)
        };
        stream.last = Some(out_ts + skip);
        stream.end = out_ts + skip + duration;
        stream.in_range = true;
        Some(Placement { ts_us: out_ts + skip, skip_us: skip, duration_us: duration })
    }
}

pub struct FfmpegProcessor<'a> {
    pub gpu_decoding: bool,
    pub gpu_device: Option<String>,
    pub video_codec: Option<String>,

    pub audio_codec: codec::Id,

    input_context: format::context::Input,

    pub video: VideoTranscoder<'a>,

    pub ranges_ms: Vec<(Option<f64>, Option<f64>)>,

    pub decoder_fps: f64,

    pub preserve_other_tracks: bool,

    #[cfg(target_os = "android")]
    pub android_handles: Option<AndroidHWHandles>,

    ost_time_bases: Vec<Rational>,

    frame_ts: FrameTimestamps,

    _file: FfmpegPathWrapper,
}

#[derive(PartialEq)]
pub enum Status {
    Continue,
    Finish,
}

#[derive(Debug)]
pub enum FFmpegError {
    EncoderNotFound,
    DecoderNotFound,
    NoSupportedFormats,
    NoOutputContext,
    EncoderConverterEmpty,
    ConverterEmpty,
    FrameEmpty,
    NoGPUDecodingDevice,
    NoHWTransferFormats,
    FromHWTransferError(i32),
    ToHWTransferError(i32),
    CannotCreateGPUDecoding,
    NoFramesContext,
    GPUDecodingFailed,
    AsyncDecodingFailed,
    ToHWBufferError(i32),
    PixelFormatNotSupported((format::Pixel, Vec<format::Pixel>, Option<format::Pixel>)),
    /// The device rejected the encoder itself, not merely a pixel format: the
    /// selected hardware H.264 encoder cannot encode the source's bit depth (no
    /// GPU family can encode H.264 above 8-bit). Carries the encoder name and
    /// the rejected pixel format for diagnostics. Distinct from
    /// `PixelFormatNotSupported` because the fix is switching the output codec,
    /// not the pixel format — the render layer heals it silently instead of
    /// raising the format-choice dialog.
    EncoderCodecUnsupported((String, format::Pixel)),
    UnknownPixelFormat(format::Pixel),
    InternalError(ffmpeg_next::Error),
    CannotOpenInputFile((String, FilesystemError)),
    CannotOpenOutputFile((String, FilesystemError)),
    OutputIsInput(String, String),
    Output(String),
}

impl std::fmt::Display for FFmpegError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            FFmpegError::AsyncDecodingFailed => write!(f, "Asynchronous hardware decoding failed"),
            FFmpegError::EncoderNotFound => write!(f, "Encoder not found"),
            FFmpegError::DecoderNotFound => write!(f, "Decoder not found"),
            FFmpegError::NoSupportedFormats => write!(f, "No supported formats"),
            FFmpegError::NoOutputContext => write!(f, "No output context"),
            FFmpegError::EncoderConverterEmpty => write!(f, "Encoder converter is null"),
            FFmpegError::ConverterEmpty => write!(f, "Converter is null"),
            FFmpegError::FrameEmpty => write!(f, "Frame is null"),
            FFmpegError::NoHWTransferFormats => write!(f, "No hardware transfer formats"),
            FFmpegError::FromHWTransferError(i) => write!(
                f,
                "Error transferring frame from the GPU: {:?}",
                ffmpeg_next::Error::Other { errno: *i }
            ),
            FFmpegError::ToHWTransferError(i) => write!(
                f,
                "Error transferring frame to the GPU: {:?}",
                ffmpeg_next::Error::Other { errno: *i }
            ),
            FFmpegError::ToHWBufferError(i) => write!(
                f,
                "Error getting HW transfer buffer to the GPU: {:?}",
                ffmpeg_next::Error::Other { errno: *i }
            ),
            FFmpegError::NoFramesContext => write!(f, "Empty hw frames context"),
            FFmpegError::GPUDecodingFailed => write!(f, "GPU decoding failed, please try again."),
            FFmpegError::CannotCreateGPUDecoding => {
                write!(f, "Unable to create HW devices context")
            }
            FFmpegError::NoGPUDecodingDevice => {
                write!(f, "Unable to create any HW decoding context")
            }
            FFmpegError::UnknownPixelFormat(v) => write!(f, "Unknown pixel format: {:?}", v),
            FFmpegError::PixelFormatNotSupported(v) => write!(
                f,
                "Pixel format {:?} is not supported. Supported ones: {:?}. Optimal choice: {:?}",
                v.0, v.1, v.2
            ),
            FFmpegError::EncoderCodecUnsupported((name, fmt)) => write!(
                f,
                "Encoder {name} cannot encode pixel format {fmt:?} on this device"
            ),
            FFmpegError::InternalError(e) => write!(f, "ffmpeg error: {:?}", e),
            FFmpegError::CannotOpenInputFile((url, e)) => {
                write!(f, "Cannot open input file {url}: {e:?}")
            }
            FFmpegError::CannotOpenOutputFile((url, e)) => {
                write!(f, "Cannot open output file {url}: {e:?}")
            }
            FFmpegError::OutputIsInput(output, input) => write!(f, "Rendering to {output} would write over {input}, which it's rendered from. Choose another name or folder for the output."),
            FFmpegError::Output(why) => write!(f, "{why}"),
        }
    }
}
impl error::Error for FFmpegError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match *self {
            FFmpegError::InternalError(ref e) => Some(e),
            _ => None,
        }
    }
}
impl From<ffmpeg_next::Error> for FFmpegError {
    fn from(err: ffmpeg_next::Error) -> FFmpegError {
        FFmpegError::InternalError(err)
    }
}

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub duration_ms: f64,
    pub frame_count: usize,
    pub fps: f64,
    pub base_fps: f64,
    pub width: u32,
    pub height: u32,
    pub bitrate: f64, // in Mbps
    pub rotation: i32,
    pub created_at: Option<i64>,
    pub codec_id: codec::Id,
    pub pix_fmt: ffmpeg_next::format::Pixel,
    pub profile: i32,
}

impl Default for VideoInfo {
    fn default() -> Self {
        Self {
            duration_ms: 0.0,
            frame_count: 0,
            fps: 0.0,
            base_fps: 0.0,
            width: 0,
            height: 0,
            bitrate: 0.0,
            rotation: 0,
            created_at: None,
            codec_id: codec::Id::None,
            pix_fmt: ffmpeg_next::format::Pixel::None,
            profile: -99, // FF_PROFILE_UNKNOWN
        }
    }
}

pub(super) fn decoder_error(gpu_decoding: bool, stage: &str, error: ffmpeg_next::Error) -> FFmpegError {
    ::log::warn!(target: "video.codec", "decoder failed stage={stage} hardware={gpu_decoding} error={error:?}");
    if gpu_decoding && error != Error::Eof
        && error != (Error::Other { errno: ffmpeg_next::util::error::EAGAIN })
    {
        FFmpegError::GPUDecodingFailed
    } else {
        error.into()
    }
}

fn frame_processing_error(gpu_decoding: bool, error: FFmpegError) -> FFmpegError {
    // A download failure belongs to decoding. Upload and encoder failures do not.
    // Never use the shared FFmpeg log to classify errors from parallel jobs.
    if gpu_decoding && matches!(error, FFmpegError::FromHWTransferError(_)) {
        ::log::warn!(target: "video.codec", "hardware frame download failed: {error:?}");
        FFmpegError::GPUDecodingFailed
    } else {
        error
    }
}

pub(super) fn next_decoder_attempt(index: i32, rendered_frames: usize, error: &FFmpegError) -> Option<i32> {
    if matches!(error, FFmpegError::OutputIsInput(..) | FFmpegError::Output(_)) {
        return None;
    }
    if index < 0 {
        return None;
    }
    if matches!(error, FFmpegError::GPUDecodingFailed) {
        return Some(-1);
    }
    if rendered_frames == 0 {
        match index {
            0..=3 => return Some(index + 1),
            4 => return Some(-1),
            _ => {}
        }
    }
    None
}

fn use_single_nvdec_decode_thread(
    is_windows: bool,
    video_export: bool,
    hw_backend: &str,
    codec_id: codec::Id,
    pix_fmt: ffi::AVPixelFormat,
    width: i32,
    height: i32,
) -> bool {
    is_windows
        && video_export
        && hw_backend == "cuda"
        && codec_id == codec::Id::HEVC
        && pix_fmt == ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE
        && width > 0
        && height > 0
        && i64::from(width) * i64::from(height) > 4096 * 2160
}

fn resolve_nvdec_selected_format(selected: ffi::AVPixelFormat) -> ffi::AVPixelFormat {
    if selected == ffi::AVPixelFormat::AV_PIX_FMT_CUDA {
        selected
    } else {
        // Reject silent single-thread software fallback so FFmpeg reports a decode error
        // and the export retry loop reopens a five-thread software decoder.
        ::log::warn!(
            target: "video.codec",
            "NVDEC format unavailable (selected={selected:?}); rejecting single-thread software fallback to trigger software decode retry"
        );
        ffi::AVPixelFormat::AV_PIX_FMT_NONE
    }
}

unsafe extern "C" fn nvdec_format_or_retry(
    ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let selected = unsafe { ffi::avcodec_default_get_format(ctx, formats) };
    resolve_nvdec_selected_format(selected)
}

impl<'a> FfmpegProcessor<'a> {
    pub fn from_file(
        url: &str,
        gpu_decoding: bool,
        gpu_decoder_index: usize,
        decoder_options: Option<Dictionary>,
    ) -> Result<Self, FFmpegError> {
        Self::open(url, gpu_decoding, gpu_decoder_index, decoder_options, false)
    }

    /// Opens an input stream for export rendering. Callers must handle
    /// `FFmpegError::GPUDecodingFailed` by retrying with software decoding
    /// (`gpu_decoding = false`), because large Windows HEVC Main 10 NVDEC exports
    /// use one decode thread and reject silent software fallback in `get_format`.
    pub(super) fn from_file_for_render(
        url: &str,
        gpu_decoding: bool,
        gpu_decoder_index: usize,
        decoder_options: Dictionary,
    ) -> Result<Self, FFmpegError> {
        Self::open(url, gpu_decoding, gpu_decoder_index, Some(decoder_options), true)
    }

    fn open(
        url: &str,
        mut gpu_decoding: bool,
        gpu_decoder_index: usize,
        mut decoder_options: Option<Dictionary>,
        video_export: bool,
    ) -> Result<Self, FFmpegError> {
        let mut file = FfmpegPathWrapper::new(url, false)
            .map_err(|e| FFmpegError::CannotOpenInputFile((url.to_string(), e)))?;

        ffmpeg_next::init()?;
        crate::rendering::init_log();

        let hwaccel_device = decoder_options
            .as_ref()
            .and_then(|x| x.get("hwaccel_device").map(|x| x.to_string()));
        if file.path.starts_with("fd:") {
            match &mut decoder_options {
                Some(dict) => {
                    dict.set("fd", &file.path[3..]);
                    file.path = "fd:".into();
                }
                None => {
                    let mut dict = Dictionary::new();
                    dict.set("fd", &file.path[3..]);
                    file.path = "fd:".into();
                    decoder_options = Some(dict);
                }
            }
        }

        let mut input_context = decoder_options.map_or_else(
            || format::input(&file.path),
            |dict| format::input_with_dictionary(&file.path, dict),
        )?;

        // format::context::input::dump(&input_context, 0, Some(file.path));

        let best_video_stream = unsafe {
            let mut decoder: *const ffi::AVCodec = std::ptr::null();
            let index = ffi::av_find_best_stream(
                input_context.as_mut_ptr(),
                media::Type::Video.into(),
                -1i32,
                -1i32,
                &mut decoder,
                0,
            );
            if index >= 0 && !decoder.is_null() {
                if gpu_decoding && cfg!(target_os = "android") {
                    let decoder_name = match (*decoder).id {
                        ffi::AVCodecID::AV_CODEC_ID_H264 => Some("h264_mediacodec"),
                        ffi::AVCodecID::AV_CODEC_ID_HEVC => Some("hevc_mediacodec"),
                        ffi::AVCodecID::AV_CODEC_ID_VP8 => Some("vp8_mediacodec"),
                        ffi::AVCodecID::AV_CODEC_ID_VP9 => Some("vp9_mediacodec"),
                        ffi::AVCodecID::AV_CODEC_ID_AV1 => Some("av1_mediacodec"),
                        _ => None,
                    };
                    if let Some(name) = decoder_name {
                        let name = std::ffi::CString::new(name).unwrap();
                        let mc_ptr = ffi::avcodec_find_decoder_by_name(name.as_ptr());
                        if !mc_ptr.is_null() {
                            decoder = mc_ptr;
                        }
                    }
                }
                Ok((Stream::wrap(&input_context, index as usize), decoder))
            } else {
                Err(Error::StreamNotFound)
            }
        };

        let strm = best_video_stream?;
        let stream = strm.0;
        let decoder = strm.1;

        let decoder_fps = stream.rate().into();

        let mut decoder_ctx =
            unsafe { codec::context::Context::wrap(ffi::avcodec_alloc_context3(decoder), None) };
        unsafe {
            if ffi::avcodec_parameters_to_context(
                decoder_ctx.as_mut_ptr(),
                stream.parameters().as_ptr(),
            ) < 0
            {
                ::log::error!("avcodec_parameters_to_context failed");
                return Err(FFmpegError::DecoderNotFound);
            }
        }
        let codec = decoder_ctx.codec().ok_or(FFmpegError::DecoderNotFound)?;

        // ProRes has no real hardware video decoder outside Apple Silicon, which
        // has a dedicated ProRes decode block reachable via VideoToolbox. On every
        // other platform the only "HW" path is software decode plus a Vulkan
        // upload/scale/transfer that is fragile and can lose the device
        // (VK_ERROR_DEVICE_LOST) on some GPUs, yielding zero decoded frames. Force
        // software decode for ProRes everywhere except macOS on aarch64.
        if gpu_decoding
            && matches!(unsafe { (*decoder).id }, ffi::AVCodecID::AV_CODEC_ID_PRORES)
            && !cfg!(all(target_os = "macos", target_arch = "aarch64"))
        {
            ::log::info!(
                "ProRes: forcing software decode (hardware decode only supported on Apple Silicon)"
            );
            gpu_decoding = false;
        }

        let mut hw_backend = String::new();
        if gpu_decoding {
            let hw = ffmpeg_hw::init_device_for_decoding(
                gpu_decoder_index,
                unsafe { codec.as_ptr() },
                &mut decoder_ctx,
                hwaccel_device.as_deref(),
            )?;
            log::debug!(
                "Selected HW backend {:?} ({}) with format {:?}",
                hw.1,
                hw.2,
                hw.3
            );
            hw_backend = hw.2;
        }
        gpu_decoding = !hw_backend.is_empty();

        let ctx = unsafe { &mut *decoder_ctx.as_mut_ptr() };
        let threads = if use_single_nvdec_decode_thread(
            cfg!(target_os = "windows"),
            video_export,
            &hw_backend,
            codec.id(),
            ctx.pix_fmt,
            ctx.width,
            ctx.height,
        ) {
            // FFmpeg reserves an extra full-size NVDEC surface for each frame thread.
            ctx.get_format = Some(nvdec_format_or_retry);
            ::log::debug!(
                target: "video.codec",
                "Using one decode thread for large HEVC Main 10 NVDEC export ({}x{})",
                ctx.width,
                ctx.height
            );
            1
        } else {
            5
        };
        decoder_ctx.set_threading(ffmpeg_next::threading::Config {
            kind: ffmpeg_next::threading::Type::Frame,
            count: threads,
        });

        Ok(Self {
            _file: file,
            gpu_decoding,
            gpu_device: if !gpu_decoding {
                None
            } else {
                Some(hw_backend)
            },
            video_codec: None,

            audio_codec: codec::Id::AAC,

            ost_time_bases: Vec::new(),

            frame_ts: Default::default(),

            ranges_ms: Vec::new(),

            preserve_other_tracks: false,

            decoder_fps,

            #[cfg(target_os = "android")]
            android_handles: None, //if gpu_decoding { AndroidHWHandles::init_with_context(&mut decoder_ctx).ok() } else { None },

            video: VideoTranscoder {
                gpu_encoding: true,
                gpu_decoding,
                input_index: stream.index(),
                encoder_params: EncoderParams {
                    options: Dictionary::new(),
                    ..EncoderParams::default()
                },
                decoder: Some(decoder_ctx.decoder().open_as(codec)
                    .map_err(|e| decoder_error(gpu_decoding, "open", e))?.video()?),
                ..VideoTranscoder::default()
            },

            input_context,
        })
    }

    pub fn render(
        &mut self,
        output_folder: &str,
        output_filename: &str,
        output_size: (u32, u32),
        bitrate: Option<f64>,
        cancel_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
    ) -> Result<(), FFmpegError> {
        // Logging context for the encode pipeline.
        use super::export_timing::{Stage, WallTimer, measure};
        let timing = self.video.timing.clone();
        let _log_ctx = gyroflow_core::log_context::LogContext::enter(
            gyroflow_core::log_context::LogContextUpdate::default().op("encode"),
        );
        let output_url = filesystem::get_file_url(output_folder, output_filename, true);
        let mut file = FfmpegPathWrapper::new(&output_url, true)
            .map_err(|e| FFmpegError::CannotOpenOutputFile((output_url.to_string(), e)))?;

        let mut stream_mapping: Vec<isize> = vec![0; self.input_context.nb_streams() as _];
        let mut ist_time_bases = vec![Rational(0, 0); self.input_context.nb_streams() as _];
        self.ost_time_bases
            .resize(self.input_context.nb_streams() as _, Rational(0, 0));
        let mut atranscoders = HashMap::new();
        let mut audio_streams = Vec::new();
        let mut raw_pcm_streams = vec![None; self.input_context.nb_streams() as usize];
        let mut output_index = 0usize;

        let mut start_ms = None;
        let mut end_ms = None;

        if let Some(first_range) = self.ranges_ms.first() {
            if let Some(start) = first_range.0 {
                start_ms = Some(start);
                let position = (start as i64).rescale((1, 1000), rescale::TIME_BASE);
                self.input_context.seek(position, ..position)?;
            }
            if let Some(end) = first_range.1 {
                end_ms = Some(end);
            }
            self.ranges_ms.remove(0);
        }

        let output_filename = output_filename
            .strip_suffix(".tmp")
            .unwrap_or(output_filename);

        let mut output_options = Dictionary::new();
        let mut output_format = if let Some(pos) = output_filename.rfind('.') {
            &output_filename[pos + 1..]
        } else {
            "mp4"
        }
        .to_ascii_lowercase();
        if file.path.starts_with("fd:") {
            output_options.set("fd", &file.path[3..]);
            file.path = "fd:".into();
        }
        if output_format == "mkv" {
            output_format = String::from("matroska");
        }

        let mut octx = if output_format == "exr" || output_format == "png" {
            format::output_with(&file.path, output_options)
        } else {
            format::output_as_with(&file.path, &output_format, output_options)
        }?;

        // Copy metadata
        let mut metadata = self.input_context.metadata().to_owned();
        for (k, v) in self.video.encoder_params.metadata.iter() {
            metadata.set(k, v);
        }

        for (i, stream) in self.input_context.streams().enumerate() {
            // Copy timecode from stream if global metadata doesn't have it
            if let Some(timecode) = stream.metadata().get("timecode") {
                if metadata.get("timecode").is_none() {
                    metadata.set("timecode", timecode);
                }
            }

            let medium = stream.parameters().medium();
            if medium != media::Type::Audio
                && medium != media::Type::Video
                && (!self.preserve_other_tracks || medium != media::Type::Data)
            {
                stream_mapping[i] = -1;
                continue;
            }
            // Limit to first video stream
            if medium == media::Type::Video && self.video.output_index.is_some() {
                stream_mapping[i] = -1;
                continue;
            }
            stream_mapping[i] = output_index as isize;
            ist_time_bases[i] = stream.time_base();

            if medium == media::Type::Video {
                self.video.input_index = i;
                self.video.output_index = Some(output_index);

                let codec =
                    encoder::find_by_name(self.video_codec.as_ref().ok_or(Error::EncoderNotFound)?)
                        .ok_or(Error::EncoderNotFound)?;
                unsafe {
                    if !codec.as_ptr().is_null() {
                        self.video.codec_supported_formats =
                            super::ffmpeg_hw::codec_pix_formats(std::ptr::null(), codec.as_ptr());
                        log::debug!("Codec formats: {:?}", self.video.codec_supported_formats);
                    }
                }
                let mut out_stream = octx.add_stream(codec)?;
                self.video.encoder_params.codec = Some(codec);

                self.video.encoder_params.frame_rate = Some(stream.avg_frame_rate());
                self.video.encoder_params.time_base = Some(stream.rate().invert());

                out_stream.set_rate(stream.rate());
                out_stream.set_time_base(stream.time_base());
                out_stream.set_avg_frame_rate(stream.avg_frame_rate());

                output_index += 1;
            } else if medium == media::Type::Audio && self.audio_codec != codec::Id::None {
                if self.preserve_other_tracks
                /*stream.codec().id() == self.audio_codec*/
                {
                    raw_pcm_streams[i] = raw_pcm_layout(&stream.parameters());
                    // Direct stream copy
                    let mut ost = octx.add_stream(encoder::find(codec::Id::None))?;
                    ost.set_parameters(stream.parameters());
                    // We need to set codec_tag to 0 lest we run into incompatible codec tag issues when muxing into a different container format.
                    unsafe {
                        (*ost.parameters().as_mut_ptr()).codec_tag = 0;
                    }
                } else {
                    // Transcode audio
                    atranscoders.insert(
                        i,
                        AudioTranscoder::new(
                            self.audio_codec,
                            &stream,
                            &mut octx,
                            output_index as _,
                        ).map(|mut audio| { audio.timing = timing.clone(); audio })?,
                    );
                }
                audio_streams.push(i);
                output_index += 1;
            } else if self.preserve_other_tracks && medium == media::Type::Data {
                let tag = unsafe { (*stream.parameters().as_ptr()).codec_tag }.to_le_bytes();
                if &tag == b"tmcd" && Self::timecode_rate_too_high(&output_format, stream.avg_frame_rate()) {
                    stream_mapping[i] = -1;
                    continue;
                }
                // Direct stream copy
                let mut ost = octx.add_stream(encoder::find(codec::Id::None))?;
                ost.set_parameters(stream.parameters());
                ost.set_avg_frame_rate(stream.avg_frame_rate());
                output_index += 1;
            } else {
                stream_mapping[i] = -1;
            }
        }
        if self.preserve_other_tracks && start_ms.is_none() {
            // Preserve offsets between tracks when exporting the complete file.
            let start_time = unsafe { (*self.input_context.as_ptr()).start_time };
            if start_time != ffi::AV_NOPTS_VALUE {
                self.frame_ts.first = Some(start_time);
            }
        }
        let mut updated_creation_time = None;
        if let Some(start_ms) = start_ms {
            if start_ms > 0.0 {
                for (k, v) in metadata.iter() {
                    if k == "creation_time" {
                        if let Ok(v) = chrono::DateTime::parse_from_rfc3339(v) {
                            if let Some(v) = v.checked_add_signed(
                                chrono::TimeDelta::try_milliseconds(start_ms.round() as i64)
                                    .unwrap(),
                            ) {
                                updated_creation_time = Some(v.to_rfc3339());
                            }
                        }
                        break;
                    }
                }
            }
        }
        if let Some(updated_creation_time) = updated_creation_time {
            metadata.set("creation_time", &updated_creation_time);
        }
        log::debug!("Output metadata: {:?}", &metadata);
        if self.video.output_index.and_then(|i| octx.stream(i))
            .is_some_and(|stream| Self::timecode_rate_too_high(&output_format, stream.avg_frame_rate()))
        {
            log::warn!("Not writing a MOV/MP4 timecode above 255 fps");
            metadata = metadata.iter().filter(|(key, _)| *key != "timecode").collect();
        }
        octx.set_metadata(metadata);
        // Header will be written after video encoder is initalized, in ffmpeg_video.rs:init_encoder

        let process_stream = |atranscoders: &mut HashMap<usize, AudioTranscoder>, octx: &mut format::context::Output, mut packet: ffmpeg_next::Packet, start_ms: Option<f64>, ist_index: usize, ost_index: isize, ost_time_base: Rational, frame_ts: &mut FrameTimestamps| -> Result<(), Error> {
            let ist_time_base = ist_time_bases[ist_index];
            match atranscoders.get_mut(&ist_index) {
                Some(atranscoder) => {
                    packet.rescale_ts(ist_time_base, atranscoder.decoder.time_base());
                    measure(&timing, Stage::Decode, || atranscoder.decoder.send_packet(&packet))?;
                    atranscoder.receive_and_process_decoded_frames(octx, ost_time_base, start_ms, frame_ts)?;
                }
                None => {
                    // Direct stream copy, on the same output timeline as the video
                    let timestamp_us = packet.pts().or(packet.dts()).map(|x| x.rescale(ist_time_base, (1, 1000000)));
                    let raw_samples = raw_pcm_streams[ist_index];
                    let duration_us = match raw_samples {
                        Some((sample_size, rate)) => ((packet.size() / sample_size) as i64).rescale((1, rate), (1, 1000000)),
                        None => packet.duration().rescale(ist_time_base, (1, 1000000))
                    };
                    let Some(placement) = frame_ts.place(ist_index, timestamp_us, duration_us, raw_samples.is_some(), start_ms) else {
                        return Ok(());
                    };
                    let mut sample_count = None;
                    if let Some((sample_size, rate)) = raw_samples {
                        // Raw samples, cut to the samples that are written
                        let samples = packet.size() / sample_size;
                        let skip = (placement.skip_us.rescale((1, 1000000), (1, rate)).max(0) as usize).min(samples);
                        let count = (placement.duration_us.rescale((1, 1000000), (1, rate)).max(0) as usize).min(samples - skip);
                        if count == 0 {
                            return Ok(());
                        }
                        unsafe {
                            use ffmpeg_next::packet::Mut;
                            let packet = packet.as_mut_ptr();
                            (*packet).data = (*packet).data.add(skip * sample_size);
                            (*packet).size = (count * sample_size) as i32;
                        }
                        sample_count = Some((count as i64, rate));
                    }

                    packet.rescale_ts(ist_time_base, ost_time_base);
                    if let Some(timestamp_us) = timestamp_us {
                        // The shift is the same for the whole range, so the packets keep their exact spacing (and pts-dts delay)
                        let shift = (placement.ts_us - timestamp_us).rescale((1, 1000000), ost_time_base);
                        packet.set_pts(packet.pts().map(|x| x + shift));
                        packet.set_dts(packet.dts().map(|x| x + shift));
                    } else {
                        let ts = placement.ts_us.rescale((1, 1000000), ost_time_base);
                        packet.set_pts(Some(ts));
                        packet.set_dts(Some(ts));
                    }
                    if let Some((count, rate)) = sample_count {
                        packet.set_duration(count.rescale((1, rate), ost_time_base));
                    }
                    packet.set_position(-1);
                    packet.set_stream(ost_index as _);
                    measure(&timing, Stage::Mux, || packet.write_interleaved(octx))?;
                }
            }
            Ok(())
        };

        // Wait until the video covers the packet, so a long audio packet cannot pass the trim boundary.
        let must_wait = |frame_ts: &FrameTimestamps, header_written: bool, packet: &ffmpeg_next::Packet, ist_index: usize, end_ms: Option<f64>| -> bool {
            !header_written || frame_ts.first.is_none() || (frame_ts.range_end.is_none() && end_ms.is_some() &&
                packet.pts().or(packet.dts()).is_some_and(|ts| {
                    let packet_end = ts.saturating_add(packet.duration().max(0))
                        .rescale(ist_time_bases[ist_index], (1, 1000000));
                    let video_end = frame_ts.first.unwrap_or_default() + frame_ts.last_video.unwrap_or_default()
                        - frame_ts.range_offset + frame_ts.last_duration_video;
                    packet_end > video_end
                }))
        };

        let _wall_timer = WallTimer::new(&timing);
        let mut pending_packets: Vec<(ffmpeg_next::Packet, usize, isize)> = Vec::new();
        loop {
            let mut encoding_video = true;
            let mut packets = self.input_context.packets();
            for (stream, mut packet) in std::iter::from_fn(|| measure(&timing, Stage::Demux, || packets.next())) {
                let ist_index = stream.index();
                let ost_index = stream_mapping[ist_index];
                if ost_index < 0 {
                    continue;
                }
                if ist_index == self.video.input_index {
                    if encoding_video {
                        let decoder = self.video.decoder.as_mut().ok_or(Error::DecoderNotFound)?;
                        packet.rescale_ts(stream.time_base(), (1, 1000000));
                        measure(&timing, Stage::Decode, || decoder.send_packet(&packet))
                            .map_err(|e| decoder_error(self.gpu_decoding, "send_packet", e))?;
                        let status = self.video.receive_and_process_video_frames(
                            output_size, bitrate, Some(&mut octx), &mut self.ost_time_bases,
                            start_ms, end_ms, &mut self.frame_ts,
                        ).map_err(|e| frame_processing_error(self.gpu_decoding, e))?;
                        if status == Status::Finish {
                            encoding_video = false;
                            self.frame_ts.end_range();
                        }
                        if self.video.encoder.is_some() {
                            for (packet, input, output) in std::mem::take(&mut pending_packets) {
                                if must_wait(&self.frame_ts, true, &packet, input, end_ms) {
                                    pending_packets.push((packet, input, output));
                                } else if !self.frame_ts.is_finished(input) {
                                    process_stream(&mut atranscoders, &mut octx, packet, start_ms, input, output,
                                        self.ost_time_bases[output as usize], &mut self.frame_ts)?;
                                }
                            }
                        }
                        while pause_flag.load(Relaxed) && !cancel_flag.load(Relaxed) {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                    }
                } else if !self.frame_ts.is_finished(ist_index) {
                    if must_wait(&self.frame_ts, self.video.encoder.is_some(), &packet, ist_index, end_ms) {
                        pending_packets.push((packet, ist_index, ost_index));
                    } else {
                        process_stream(&mut atranscoders, &mut octx, packet, start_ms, ist_index, ost_index,
                            self.ost_time_bases[ost_index as usize], &mut self.frame_ts)?;
                    }
                }
                if (!encoding_video && audio_streams.iter().all(|i| self.frame_ts.is_finished(*i))) || cancel_flag.load(Relaxed) {
                    break;
                }
            }

            // Drain delayed video frames at EOF before deciding where this range ends.
            // Once the trim range ended, cached frames are past it and must not move the audio boundary.
            if encoding_video && !cancel_flag.load(Relaxed) {
                let decoder = self.video.decoder.as_mut().ok_or(Error::DecoderNotFound)?;
                measure(&timing, Stage::Decode, || decoder.send_eof())
                    .map_err(|e| decoder_error(self.gpu_decoding, "send_eof", e))?;
                self.video.receive_and_process_video_frames(
                    output_size, bitrate, Some(&mut octx), &mut self.ost_time_bases,
                    start_ms, end_ms, &mut self.frame_ts,
                ).map_err(|e| frame_processing_error(self.gpu_decoding, e))?;
            }
            if end_ms.is_some() || !self.ranges_ms.is_empty() {
                self.frame_ts.end_range();
            }
            if self.video.encoder.is_some() {
                for (packet, input, output) in std::mem::take(&mut pending_packets) {
                    if !self.frame_ts.is_finished(input) && self.frame_ts.first.is_some() {
                        process_stream(&mut atranscoders, &mut octx, packet, start_ms, input, output,
                            self.ost_time_bases[output as usize], &mut self.frame_ts)?;
                    }
                }
            }
            if self.ranges_ms.is_empty() || cancel_flag.load(Relaxed) {
                break;
            }

            // Seeking must discard the previous range's delayed decoder frames.
            for transcoder in atranscoders.values_mut() {
                measure(&timing, Stage::Decode, || transcoder.decoder.send_eof())?;
                transcoder.receive_and_process_decoded_frames(
                    &mut octx, self.ost_time_bases[transcoder.ost_index], start_ms, &mut self.frame_ts)?;
                transcoder.decoder.flush();
            }
            self.video.decoder.as_mut().ok_or(Error::DecoderNotFound)?.flush();
            let next_range = self.ranges_ms.remove(0);
            start_ms = next_range.0;
            end_ms = next_range.1;
            let position = ((start_ms.unwrap_or_default() * 1000.0).round() as i64)
                .rescale((1, 1000000), rescale::TIME_BASE);
            self.input_context.seek(position, ..position)?;
            self.frame_ts.start_next_range();
            pending_packets.clear();
        }

        let encoder = self.video.encoder.as_mut().ok_or(Error::EncoderNotFound)?;
        measure(&timing, Stage::Encode, || encoder.send_eof())?;
        self.video.receive_and_process_encoded_packets(
            &mut octx, self.ost_time_bases[self.video.output_index.unwrap_or_default()])?;
        for transcoder in atranscoders.values_mut() {
            transcoder.flush(&mut octx, self.ost_time_bases[transcoder.ost_index], start_ms, &mut self.frame_ts)?;
        }

        measure(&timing, Stage::Mux, || octx.write_trailer())?;

        Ok(())
    }

    pub fn start_decoder_only(
        &mut self,
        mut ranges: Vec<(f64, f64)>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<(), FFmpegError> {
        let mut start_ms = None;
        let mut end_ms = None;

        if let Some(first_range) = ranges.first() {
            start_ms = Some(first_range.0);
            end_ms = Some(first_range.1);
            let position = (first_range.0 as i64).rescale((1, 1000), rescale::TIME_BASE);
            self.input_context.seek(position, ..position)?;
            ranges.remove(0);
        }

        self.video.decode_only = true;

        for (i, stream) in self.input_context.streams().enumerate() {
            if stream.parameters().medium() == media::Type::Video {
                self.video.input_index = i;

                // TODO this doesn't work for some reason
                // let c_name = CString::new("resize").unwrap();
                // let c_val = CString::new("1280x720").unwrap();
                // unsafe { ffi::av_opt_set((*codec.as_mut_ptr()).priv_data, c_name.as_ptr(), c_val.as_ptr(), 1); }

                self.video.encoder_params.frame_rate =
                    self.video.decoder.as_ref().unwrap().frame_rate();
                self.video.encoder_params.time_base = Some(stream.rate().invert());
                break;
            }
        }

        let mut any_encoded = false;
        loop {
            for (stream, mut packet) in self.input_context.packets() {
                let ist_index = stream.index();

                if ist_index == self.video.input_index {
                    let decoder = self.video.decoder.as_mut().ok_or(Error::DecoderNotFound)?;
                    packet.rescale_ts(stream.time_base(), (1, 1000000)); // rescale to microseconds

                    if let Err(err) = decoder.send_packet(&packet) {
                        ::log::error!("Decoder error {:?}", err);
                        if self.gpu_decoding || !any_encoded || self.video.strict_decode_errors {
                            return Err(decoder_error(self.gpu_decoding, "send_packet", err));
                        }
                    }
                    match self.video.receive_and_process_video_frames(
                        (0, 0),
                        None,
                        None,
                        &mut self.ost_time_bases,
                        start_ms,
                        end_ms,
                        &mut self.frame_ts,
                    ) {
                        Ok(encoding_status) => {
                            any_encoded = true;
                            if encoding_status == Status::Finish || cancel_flag.load(Relaxed) {
                                break;
                            }
                        }
                        Err(e) => {
                            ::log::error!("Encoder error {:?}", e);
                            let e = frame_processing_error(self.gpu_decoding, e);
                            if matches!(e, FFmpegError::GPUDecodingFailed) || !any_encoded || self.video.strict_decode_errors {
                                return Err(e);
                            }
                        }
                    }
                }
            }
            if !ranges.is_empty() && !cancel_flag.load(Relaxed) {
                let next_range = ranges.remove(0);
                let position = (next_range.0 as i64).rescale((1, 1000), rescale::TIME_BASE);
                self.input_context.seek(position, ..position)?;
                // Both bounds must follow the range: a stale start_ms from the
                // first range drops every frame of a range that starts earlier.
                start_ms = Some(next_range.0);
                end_ms = Some(next_range.1);
                continue;
            } else {
                break;
            }
        }

        // Flush decoder.
        self.video
            .decoder
            .as_mut()
            .ok_or(Error::DecoderNotFound)?
            .send_eof()
            .map_err(|e| decoder_error(self.gpu_decoding, "send_eof", e))?;
        self.video.receive_and_process_video_frames(
            (0, 0),
            None,
            None,
            &mut self.ost_time_bases,
            start_ms,
            end_ms,
            &mut self.frame_ts,
        ).map_err(|e| frame_processing_error(self.gpu_decoding, e))?;

        if let Some(step) = &self.video.decode_frame_step {
            ::log::debug!(target: "sync", "[optical] decode sampling: decoded={} retained={} skipped_before_transfer={}",
                step.decoded, step.retained, step.decoded - step.retained);
        }
        Ok(())
    }

    pub fn on_frame<F>(&mut self, cb: F)
    where
        F: FnMut(
                i64,
                &mut frame::Video,
                Option<&mut frame::Video>,
                &mut ffmpeg_video_converter::Converter,
                &mut ffmpeg_video::RateControl,
            ) -> Result<(), FFmpegError>
            + 'a,
    {
        self.video.on_frame_callback = Some(Box::new(cb));
    }
    pub fn on_encoder_initialized<F>(&mut self, cb: F)
    where
        F: FnMut(&encoder::video::Video) -> Result<(), FFmpegError> + 'a,
    {
        self.video.on_encoder_initialized = Some(Box::new(cb));
    }

    pub fn get_video_info(url: &str) -> Result<VideoInfo, ffmpeg_next::Error> {
        let mut file =
            FfmpegPathWrapper::new(url, false).map_err(|_| ffmpeg_next::Error::ProtocolNotFound)?;
        let mut dict = Dictionary::new();
        if file.path.starts_with("fd:") {
            dict.set("fd", &file.path[3..]);
            file.path = "fd:".into();
        }

        let context = format::input_with_dictionary(&file.path, dict)?;
        let created_at = context
            .metadata()
            .get("creation_time")
            .and_then(|x| chrono::DateTime::parse_from_rfc3339(x).ok())
            .map(|x| x.timestamp_millis());
        if let Some(stream) = context.streams().best(media::Type::Video) {
            let codec = codec::context::Context::from_parameters(stream.parameters())?;
            if let Ok(video) = codec.decoder().video() {
                let mut bitrate = video.bit_rate();
                if bitrate == 0 {
                    bitrate = context.bit_rate() as usize;
                }

                let mut frames = stream.frames() as usize;
                let fps = Self::average_frame_rate(&stream);
                let base_fps = Self::base_frame_rate(&stream).unwrap_or(fps);
                let duration_s = Self::video_duration_s(&context, &stream).unwrap_or_default();
                if frames == 0 {
                    frames = (duration_s * fps) as usize;
                }

                let rotation = {
                    let mut theta = 0.0;
                    if let Some(rotate_tag) = stream.metadata().get("rotate") {
                        if let Ok(num) = rotate_tag.parse::<f64>() {
                            theta = num;
                        }
                    }
                    if theta == 0.0 {
                        for side_data in stream.side_data() {
                            if side_data.kind() == codec::packet::side_data::Type::DisplayMatrix {
                                let display_matrix = side_data.data();
                                if display_matrix.len() == 9 * 4 {
                                    theta = -unsafe {
                                        ffi::av_display_rotation_get(
                                            display_matrix.as_ptr() as *const i32
                                        )
                                    };
                                }
                            }
                        }
                    }

                    theta -= 360.0 * (theta / 360.0 + 0.9 / 360.0).floor();
                    theta as i32
                };

                // Read codec signature directly from stream parameters via FFI
                // so the values reflect the source stream rather than any decoder
                // post-init state. AVCodecParameters fields: codec_id (AVCodecID),
                // format (AVPixelFormat as c_int), profile (c_int).
                let (codec_id, pix_fmt, profile) = unsafe {
                    let params_ptr = stream.parameters().as_ptr();
                    let codec_id = codec::Id::from((*params_ptr).codec_id);
                    let format_raw: i32 = (*params_ptr).format;
                    let pix_fmt = ffmpeg_next::format::Pixel::from(
                        std::mem::transmute::<i32, ffi::AVPixelFormat>(format_raw),
                    );
                    let profile: i32 = (*params_ptr).profile;
                    (codec_id, pix_fmt, profile)
                };

                return Ok(VideoInfo {
                    duration_ms: duration_s * 1000.0,
                    frame_count: frames,
                    fps,
                    base_fps,
                    width: video.width(),
                    height: video.height(),
                    bitrate: bitrate as f64 / 1024.0 / 1024.0,
                    rotation,
                    created_at,
                    codec_id,
                    pix_fmt,
                    profile,
                });
            }
        }
        Err(ffmpeg_next::Error::StreamNotFound)
    }

    /// The frame rate of a video stream as the player (MDK) and gyroflow-core read it: the average one, ffmpeg's
    /// `avg_frame_rate` (the stream's frames over their duration), so a clip added to the queue maps its frames to the
    /// same times as in the app. `r_frame_rate`, the base rate its timestamps are at, is the same for a constant frame
    /// rate, but slower or faster than the frames of a variable one (an iPhone clip: 30 against 30.0021), and can be
    /// the stream's time base (raw H.264/HEVC); it stands in only when ffmpeg can't tell the average (0/0). 0 when
    /// neither is known
    fn timecode_rate_too_high(container: &str, rate: Rational) -> bool {
        matches!(container, "mov" | "mp4") && rate.denominator() > 0 && f64::from(rate).round() > 255.0
    }

    fn average_frame_rate(stream: &Stream) -> f64 {
        [stream.avg_frame_rate(), stream.rate()].into_iter().find(|rate| rate.numerator() > 0 && rate.denominator() > 0).map_or(0.0, f64::from)
    }

    /// The base frame rate of a video stream, ffmpeg's `r_frame_rate`: the rate its timestamps are at. For a recording
    /// it's the rate the camera records at, the same for every part of it. The MP4 demuxer takes it from the frame
    /// duration when all frames but the last have the same one, else ffmpeg from the first frames' durations (their
    /// common divisor, or the standard rate nearest them), else from the codec, so frames dropped from a part (longer
    /// durations) leave it as it is, where they lower the average. `None` when ffmpeg can't tell it
    fn base_frame_rate(stream: &Stream) -> Option<f64> {
        let rate = stream.rate();
        (rate.numerator() > 0 && rate.denominator() > 0).then(|| f64::from(rate))
    }

    /// The duration of a video stream in seconds, as the file declares it: the stream's own (MP4, MOV, MXF, MPEG-TS),
    /// else the duration its track's statistics give (the `DURATION` tag the Matroska and WebM muxers write per track,
    /// ffmpeg's and mkvmerge's, which is the player's, MDK's, value there), else the container's (FLV's `onMetaData`, a
    /// Matroska file without the tags), which spans all its streams. `None` when nothing declares one: a raw H.264/HEVC
    /// stream, or a recording that never got its duration written. ffmpeg doesn't know such a duration either, and the
    /// player has 0; a raw stream's frames have no time at all to be rendered by
    fn video_duration_s(context: &format::context::Input, stream: &Stream) -> Option<f64> {
        if stream.duration() > 0 {
            return Some(stream.duration() as f64 * f64::from(stream.time_base()));
        }
        let tag = stream.metadata().iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("DURATION") || key.get(..9).is_some_and(|key| key.eq_ignore_ascii_case("DURATION-")))
            .and_then(|(_, value)| Self::duration_tag_s(value));
        tag.filter(|s| *s > 0.0).or_else(|| (context.duration() > 0).then(|| context.duration() as f64 / f64::from(ffi::AV_TIME_BASE)))
    }

    /// A Matroska `DURATION` tag, `HH:MM:SS.nnnnnnnnn`, in seconds
    fn duration_tag_s(value: &str) -> Option<f64> {
        let mut parts = value.trim().splitn(3, ':');
        let (hours, minutes, seconds) = (parts.next()?.parse::<u64>().ok()?, parts.next()?.parse::<u64>().ok()?, parts.next()?.parse::<f64>().ok()?);
        (minutes < 60 && (0.0..60.0).contains(&seconds)).then(|| (hours as f64 * 3600.0 + minutes as f64 * 60.0) + seconds)
    }
}

#[cfg(test)]
mod decode_fallback_tests {
    use super::*;

    #[test]
    fn decode_fallback_low_buffer_nvdec_requests_software_retry() {
        ffmpeg_next::init().unwrap();
        let codec = codec::decoder::find(codec::Id::HEVC).unwrap();
        let mut ctx = codec::context::Context::new_with_codec(codec);
        let sw = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE;
        let offered = [sw, ffi::AVPixelFormat::AV_PIX_FMT_NONE];
        unsafe {
            assert_eq!(ffi::avcodec_default_get_format(ctx.as_mut_ptr(), offered.as_ptr()), sw);
            assert_eq!(nvdec_format_or_retry(ctx.as_mut_ptr(), offered.as_ptr()), ffi::AVPixelFormat::AV_PIX_FMT_NONE);
        }
    }

    #[test]
    fn decode_fallback_resolve_nvdec_selected_format_keeps_cuda_and_rejects_sw() {
        assert_eq!(
            resolve_nvdec_selected_format(ffi::AVPixelFormat::AV_PIX_FMT_CUDA),
            ffi::AVPixelFormat::AV_PIX_FMT_CUDA
        );
        assert_eq!(
            resolve_nvdec_selected_format(ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE),
            ffi::AVPixelFormat::AV_PIX_FMT_NONE
        );
        assert_eq!(
            resolve_nvdec_selected_format(ffi::AVPixelFormat::AV_PIX_FMT_NONE),
            ffi::AVPixelFormat::AV_PIX_FMT_NONE
        );
    }

    #[test]
    fn decode_fallback_single_nvdec_thread_policy_boundaries() {
        let hevc = codec::Id::HEVC;
        let p10 = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE;

        assert!(use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 6240, 4160));
        assert!(use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 4097, 2160));

        // Exact DCI 4K threshold and smaller frames keep default multi-thread decoding.
        assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 4096, 2160));
        assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 3840, 2160));
        assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 0, 4160));
        assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, 6240, 0));
        assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, p10, -6240, -4160));

        // Platform, export mode, hw backend, codec, and pixel format gates.
        assert!(!use_single_nvdec_decode_thread(false, true, "cuda", hevc, p10, 6240, 4160));
        assert!(!use_single_nvdec_decode_thread(true, false, "cuda", hevc, p10, 6240, 4160));
        for backend in ["d3d11va", "d3d12va", ""] {
            assert!(!use_single_nvdec_decode_thread(true, true, backend, hevc, p10, 6240, 4160), "{backend}");
        }
        for other_codec in [codec::Id::H264, codec::Id::AV1] {
            assert!(!use_single_nvdec_decode_thread(true, true, "cuda", other_codec, p10, 6240, 4160), "{other_codec:?}");
        }
        for other_fmt in [
            ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
            ffi::AVPixelFormat::AV_PIX_FMT_NONE,
        ] {
            assert!(!use_single_nvdec_decode_thread(true, true, "cuda", hevc, other_fmt, 6240, 4160), "{other_fmt:?}");
        }
    }

    #[test]
    fn output_errors_do_not_retry_decoders() {
        for error in [FFmpegError::Output("rename failed".into()), FFmpegError::OutputIsInput("out".into(), "in".into())] {
            for index in -1..=4 {
                assert_eq!(next_decoder_attempt(index, 0, &error), None);
            }
        }
    }

    #[test]
    fn duration_tags_and_high_rate_timecodes_are_checked() {
        assert_eq!(FfmpegProcessor::duration_tag_s("01:02:03.125"), Some(3723.125));
        for text in ["00:60:00", "00:00:60", "00:00:NaN", "00:00:inf", "00:00:-1", "broken"] {
            assert_eq!(FfmpegProcessor::duration_tag_s(text), None, "{text}");
        }
        assert!(FfmpegProcessor::timecode_rate_too_high("mov", Rational(400, 1)));
        assert!(!FfmpegProcessor::timecode_rate_too_high("mp4", Rational(240000, 1001)));
        assert!(!FfmpegProcessor::timecode_rate_too_high("mkv", Rational(400, 1)));
        assert!(!FfmpegProcessor::timecode_rate_too_high("mp4", Rational(400, 0)));
    }

    #[test]
    fn decode_fallback_stops_after_software_and_keeps_encoder_errors() {
        assert_eq!(next_decoder_attempt(0, 12, &FFmpegError::GPUDecodingFailed), Some(-1));
        assert_eq!(next_decoder_attempt(-1, 0, &FFmpegError::GPUDecodingFailed), None);
        for stage in ["open", "send_packet", "receive_frame", "send_eof"] {
            assert!(matches!(decoder_error(true, stage, Error::Unknown), FFmpegError::GPUDecodingFailed));
            assert!(matches!(decoder_error(false, stage, Error::Unknown), FFmpegError::InternalError(Error::Unknown)));
        }
        for error in [Error::Eof, Error::Other { errno: ffmpeg_next::util::error::EAGAIN }] {
            assert!(matches!(decoder_error(true, "send_packet", error), FFmpegError::InternalError(_)));
        }
        let encoder_error = FFmpegError::ToHWTransferError(-1);
        assert!(matches!(frame_processing_error(true, encoder_error), FFmpegError::ToHWTransferError(-1)));
        assert!(matches!(frame_processing_error(true, FFmpegError::FromHWTransferError(-1)), FFmpegError::GPUDecodingFailed));
        assert!(matches!(frame_processing_error(false, FFmpegError::InternalError(Error::InvalidData)), FFmpegError::InternalError(Error::InvalidData)));
        let mut index = 0;
        let mut attempts = vec![index];
        while let Some(next) = next_decoder_attempt(index, 0, &FFmpegError::DecoderNotFound) {
            index = next;
            attempts.push(index);
            assert!(attempts.len() <= 6);
        }
        assert_eq!(attempts, [0, 1, 2, 3, 4, -1]);
    }

    fn fixture(dir: &std::path::Path) -> String {
        let path = dir.join("source.y4m");
        let mut data = b"YUV4MPEG2 W32 H24 F25:1 Ip A1:1 C420\n".to_vec();
        for index in 0..8u8 {
            data.extend_from_slice(b"FRAME\n");
            data.extend(vec![16 + index; 32 * 24]);
            data.extend(vec![128; 32 * 24 / 2]);
        }
        std::fs::write(&path, data).unwrap();
        filesystem::path_to_url(path.to_str().unwrap())
    }

    #[test]
    fn trim_ranges_exclude_end_frames_before_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let input = fixture(dir.path());
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());
        let mut frames = Vec::new();
        {
            let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
            proc.video_codec = Some("ffv1".into());
            proc.video.gpu_encoding = false;
            proc.video.processing_order = ProcessingOrder::PostConversion;
            // Adjacent ranges must not duplicate their shared boundary; the last range reaches EOF.
            proc.ranges_ms = vec![(Some(40.0), Some(120.00000000001)),
                (Some(120.0), Some(200.0)), (Some(280.0), Some(320.0))];
            proc.on_frame(|timestamp, input, output, _, _| {
                frames.push(timestamp);
                *output.unwrap() = input.clone();
                Ok(())
            });
            proc.render(&folder, "trimmed.mkv", (32, 24), None,
                Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))).unwrap();
        }
        assert_eq!(frames, [40_000, 80_000, 120_000, 160_000, 280_000]);
        let mut output = format::input(&dir.path().join("trimmed.mkv")).unwrap();
        assert_eq!(output.packets().filter(|(stream, _)| stream.parameters().medium() == media::Type::Video).count(), 5);
    }

    #[test]
    fn audio_ranges_share_video_offsets_and_keep_tracks_independent() {
        let mut times = FrameTimestamps::default();
        for range in 0..20 {
            let source_start = range * 2_000_000;
            let output_start = range * 400_000;
            times.first = Some(source_start);
            times.last_video = Some(output_start + 360_000);
            times.last_duration_video = 40_000;
            times.end_range();
            let pcm = times.place(1, Some(source_start - 10_000), 430_000, true, Some(source_start as f64 / 1000.0)).unwrap();
            assert_eq!((pcm.ts_us, pcm.skip_us, pcm.duration_us), (output_start, 10_000, 400_000));
            let second_track = times.place(2, Some(source_start + 100_000), 300_000, true, None).unwrap();
            assert_eq!(second_track.ts_us, output_start + 100_000);
            assert!(times.place(1, Some(source_start + 430_000), 20_000, true, None).is_none());
            times.start_next_range();
            assert_eq!(times.range_offset, output_start + 400_000);
        }
    }

    #[test]
    #[ignore = "Requires GYROFLOW_FFMPEG_TEST_BIN pointing to the verified SDK CLI"]
    fn audio_trim_ranges_preserve_pcm_samples_and_track_timing() {
        let ffmpeg = std::env::var_os("GYROFLOW_FFMPEG_TEST_BIN").expect("SDK ffmpeg executable");
        let dir = tempfile::tempdir().unwrap();
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());
        let mut video = b"YUV4MPEG2 W32 H24 F25:1 Ip A1:1 C420\n".to_vec();
        for index in 0..100u8 {
            video.extend_from_slice(b"FRAME\n");
            video.extend(vec![16 + index; 32 * 24]);
            video.extend(vec![128; 32 * 24 / 2]);
        }
        std::fs::write(dir.path().join("video.y4m"), video).unwrap();
        let pcm: Vec<u8> = (0..192_000i32).flat_map(|i| ((i % 30_000) as i16).to_le_bytes()).collect();
        std::fs::write(dir.path().join("audio.raw"), pcm).unwrap();
        let result = std::process::Command::new(ffmpeg).current_dir(dir.path()).args([
            "-hide_banner", "-loglevel", "error", "-i", "video.y4m",
            "-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "audio.raw",
            "-itsoffset", "0.1", "-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "audio.raw",
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "libx264", "-bf", "2",
            "-c:a", "copy", "source.mov",
        ]).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let input = filesystem::path_to_url(dir.path().join("source.mov").to_str().unwrap());
        let mut source_context = format::input(&dir.path().join("source.mov")).unwrap();
        let mut source_audio_starts = [None, None];
        for (stream, packet) in source_context.packets() {
            if stream.parameters().medium() == media::Type::Audio {
                source_audio_starts[stream.index() - 1].get_or_insert(packet.pts().unwrap().rescale(stream.time_base(), (1, 48000)));
            }
        }
        assert_eq!(source_audio_starts, [Some(0), Some(4800)]);
        for (preserve, trimmed) in [(false, true), (true, true), (true, false)] {
            let name = if !trimmed { "full.mov" } else if preserve { "copy.mov" } else { "transcoded.mov" };
            let mut source_frames = Vec::new();
            {
                let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
                proc.video_codec = Some("libx264".into());
                proc.video.gpu_encoding = false;
                proc.video.processing_order = ProcessingOrder::PostConversion;
                proc.video.encoder_params.options.set("preset", "ultrafast");
                proc.audio_codec = codec::Id::PCM_S16LE;
                proc.preserve_other_tracks = preserve;
                if trimmed {
                    proc.ranges_ms = vec![(Some(0.0), Some(360.0)), (Some(1600.0), Some(1960.0)), (Some(2800.0), Some(3160.0))];
                }
                proc.on_frame(|timestamp, input, output, _, _| {
                    source_frames.push(timestamp);
                    *output.unwrap() = input.clone();
                    Ok(())
                });
                proc.render(&folder, name, (32, 24), None, Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))).unwrap();
            }
            assert_eq!(source_frames.len(), if trimmed { 27 } else { 100 });
            let mut segments = Vec::new();
            for (index, &timestamp) in source_frames.iter().enumerate() {
                if index == 0 || timestamp - source_frames[index - 1] != 40_000 {
                    segments.push((index as i64 * 1920, timestamp * 48 / 1000));
                }
            }
            assert_eq!(segments.len(), if trimmed { 3 } else { 1 });
            let mut output = format::input(&dir.path().join(name)).unwrap();
            let mut ends = [None, None];
            let mut counts = [0usize, 0];
            for (stream, packet) in output.packets() {
                if stream.parameters().medium() != media::Type::Audio { continue; }
                let track = stream.index() - 1;
                let start = packet.pts().unwrap().rescale(stream.time_base(), (1, 48000));
                if let Some(end) = ends[track] { assert_eq!(start, end, "track {track}, preserve {preserve}"); }
                else { assert_eq!(start, if track == 0 { 0 } else { 4800 }, "track {track}, preserve {preserve}, stream start {}", stream.start_time()); }
                let samples = packet.data().unwrap();
                for (i, bytes) in samples.chunks_exact(2).enumerate() {
                    let output_sample = start + i as i64;
                    let &(segment_start, source_start) = segments.iter().rev().find(|&&(offset, _)| offset <= output_sample).unwrap();
                    let source_sample = source_start + output_sample - segment_start - (track as i64 * 4800);
                    assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), (source_sample % 30_000) as i16,
                        "sample {output_sample}, track {track}, preserve {preserve}");
                }
                counts[track] += samples.len() / 2;
                ends[track] = Some(start + (samples.len() / 2) as i64);
            }
            let expected_end = source_frames.len() as i64 * 1920;
            assert_eq!(ends, [Some(expected_end), Some(expected_end + if trimmed { 0 } else { 4800 })]);
            assert_eq!(counts[0] as i64, expected_end);
            assert_eq!(counts[1] as i64, expected_end - if trimmed { 4800 } else { 0 });
        }
    }

    #[test]
    fn decode_fallback_recreates_pipeline_and_replaces_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = fixture(dir.path());
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());
        let captured = Arc::new(());
        let mut index = 0;
        let mut attempts = 0;
        loop {
            attempts += 1;
            assert!(attempts <= 2);
            // No callback or native codec from the previous attempt may survive here.
            assert_eq!(Arc::strong_count(&captured), 1);
            let (result, frames) = {
                let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
                proc.video_codec = Some("ffv1".into());
                proc.video.gpu_encoding = false;
                proc.video.processing_order = ProcessingOrder::PostConversion;
                proc.audio_codec = codec::Id::None;
                let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let observed = frames.clone();
                let captured = captured.clone();
                proc.on_frame(move |_, input, output, _, _| {
                    let _keep_until_pipeline_drop = &captured;
                    let frame = observed.fetch_add(1, Relaxed);
                    // Exercise the real export cleanup after several frames were encoded.
                    if index == 0 && frame == 3 {
                        return Err(FFmpegError::GPUDecodingFailed);
                    }
                    *output.unwrap() = input.clone();
                    Ok(())
                });
                let result = proc.render(&folder, "result.nut.tmp", (32, 24), None,
                    Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
                (result, frames.load(Relaxed))
            };
            match result {
                Err(ref error) => index = next_decoder_attempt(index, frames, error).unwrap(),
                Ok(()) => break,
            }
        }
        assert_eq!(attempts, 2);
        assert_eq!(Arc::strong_count(&captured), 1);
        let output = filesystem::get_file_url(&folder, "result.nut.tmp", false);
        let mut decoded = Vec::new();
        {
            let mut proc = FfmpegProcessor::from_file(&output, false, 0, None).unwrap();
            proc.video.strict_decode_errors = true;
            proc.on_frame(|ts, frame, _, _, _| {
                decoded.push((ts, frame.data(0)[0]));
                Ok(())
            });
            proc.start_decoder_only(Vec::new(), Arc::new(AtomicBool::new(false))).unwrap();
        }
        assert_eq!(decoded, (0..8).map(|i| (i * 40_000, 16 + i as u8)).collect::<Vec<_>>());
    }

    #[test]
    fn decode_fallback_software_failure_after_frames_is_not_success() {
        let dir = tempfile::tempdir().unwrap();
        let input = fixture(dir.path());
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());
        let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
        proc.video_codec = Some("ffv1".into());
        proc.video.gpu_encoding = false;
        proc.video.processing_order = ProcessingOrder::PostConversion;
        proc.audio_codec = codec::Id::None;
        let mut frames = 0;
        proc.on_frame(move |_, input, output, _, _| {
            frames += 1;
            if frames == 4 { return Err(Error::InvalidData.into()); }
            *output.unwrap() = input.clone();
            Ok(())
        });
        let error = proc.render(&folder, "failed.nut", (32, 24), None,
            Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))).unwrap_err();
        assert!(matches!(error, FFmpegError::InternalError(Error::InvalidData)));
        assert_eq!(next_decoder_attempt(-1, 3, &error), None);
    }

    #[test]
    fn gpu_processing_failure_stops_export_after_encoded_frames() {
        let dir = tempfile::tempdir().unwrap();
        let input = fixture(dir.path());
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());
        for order in [ProcessingOrder::PreConversion, ProcessingOrder::PostConversion] {
            let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
            proc.video_codec = Some("ffv1".into());
            proc.video.gpu_encoding = false;
            proc.video.processing_order = order;
            proc.audio_codec = codec::Id::None;
            let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = frames.clone();
            proc.on_frame(move |_, input, output, _, _| {
                if observed.fetch_add(1, Relaxed) == 3 {
                    return Err(FFmpegError::InternalError(Error::External));
                }
                *output.unwrap() = input.clone();
                Ok(())
            });
            let error = proc.render(&folder, "gpu-failed.nut.tmp", (32, 24), None,
                Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))).unwrap_err();
            assert!(matches!(error, FFmpegError::InternalError(Error::External)));
            assert_eq!(frames.load(Relaxed), 4, "processing must stop at the failed frame");
            assert_eq!(next_decoder_attempt(-1, 3, &error), None);
        }
    }

    #[test]
    fn rendered_sample_aspect_ratio_override_preserves_pixels_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let input = fixture(dir.path());
        let path = dir.path().join("source.y4m");
        let data = std::fs::read(&path).unwrap();
        let header_end = data.iter().position(|&x| x == b'\n').unwrap();
        let mut anamorphic = b"YUV4MPEG2 W32 H24 F25:1 Ip A133:100 C420\n".to_vec();
        anamorphic.extend_from_slice(&data[header_end + 1..]);
        std::fs::write(path, anamorphic).unwrap();
        let folder = filesystem::path_to_url(dir.path().to_str().unwrap());

        for order in [ProcessingOrder::PreConversion, ProcessingOrder::PostConversion] {
            for aspect in [None, Some(Rational(1, 1))] {
                let expected = aspect.unwrap_or(Rational(133, 100));
                {
                    let mut proc = FfmpegProcessor::from_file(&input, false, 0, None).unwrap();
                    proc.video_codec = Some("libx264".into());
                    proc.video.gpu_encoding = false;
                    proc.video.processing_order = if order == ProcessingOrder::PreConversion {
                        ProcessingOrder::PreConversion
                    } else { ProcessingOrder::PostConversion };
                    proc.video.encoder_params.sample_aspect_ratio = aspect;
                    proc.video.encoder_params.options.set("crf", "0");
                    proc.video.encoder_params.options.set("preset", "ultrafast");
                    proc.audio_codec = codec::Id::None;
                    proc.on_frame(|_, input, output, _, _| {
                        // The raw Y4M decoder omits frame SAR; model the tagged camera frame.
                        unsafe { (*input.as_mut_ptr()).sample_aspect_ratio = Rational(133, 100).into(); }
                        *output.unwrap() = input.clone();
                        Ok(())
                    });
                    proc.render(&folder, "aspect.mov", (32, 24), None,
                        Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))).unwrap();
                }
                let output = filesystem::get_file_url(&folder, "aspect.mov", false);
                let mut frames = Vec::new();
                {
                    let mut proc = FfmpegProcessor::from_file(&output, false, 0, None).unwrap();
                    let stream = proc.input_context.streams().best(media::Type::Video).unwrap();
                    let stored_aspect = unsafe { Rational::from((*stream.parameters().as_ptr()).sample_aspect_ratio) };
                    assert_eq!(stored_aspect, expected);
                    proc.on_frame(|ts, frame, _, _, _| {
                        assert_eq!((frame.width(), frame.height()), (32, 24));
                        frames.push((ts, frame.data(0)[0]));
                        Ok(())
                    });
                    proc.start_decoder_only(Vec::new(), Arc::new(AtomicBool::new(false))).unwrap();
                }
                assert_eq!(frames, (0..8).map(|i| (i * 40_000, 16 + i as u8)).collect::<Vec<_>>());
            }
        }
    }
}

/// Size of one sample (all channels) and sample rate of raw PCM, which can be cut at any sample
fn raw_pcm_layout(params: &codec::Parameters) -> Option<(usize, i32)> {
    use codec::Id;
    let bytes = match params.id() {
        Id::PCM_S8 | Id::PCM_U8 => 1,
        Id::PCM_S16LE | Id::PCM_S16BE | Id::PCM_U16LE | Id::PCM_U16BE => 2,
        Id::PCM_S24LE | Id::PCM_S24BE | Id::PCM_U24LE | Id::PCM_U24BE => 3,
        Id::PCM_S32LE | Id::PCM_S32BE | Id::PCM_U32LE | Id::PCM_U32BE | Id::PCM_F32LE | Id::PCM_F32BE => 4,
        Id::PCM_S64LE | Id::PCM_S64BE | Id::PCM_F64LE | Id::PCM_F64BE => 8,
        _ => return None
    };
    let (channels, rate) = unsafe { ((*params.as_ptr()).ch_layout.nb_channels, (*params.as_ptr()).sample_rate) };
    (channels > 0 && rate > 0).then_some((bytes * channels as usize, rate))
}

/* unsafe extern "C" fn get_hw_format(ctx: *mut ffi::AVCodecContext, pix_fmts: *const ffi::AVPixelFormat) -> ffi::AVPixelFormat {
    let mut i = 0;
    loop {
        let p = *pix_fmts.offset(i);
        if p == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            break;
        }
        if p == hw_format {
            return p;
        }
        i += 1;
    }

    ::log::error!("Failed to get HW surface format.");
    ffi::AVPixelFormat::AV_PIX_FMT_NONE
} */
