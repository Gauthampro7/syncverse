//! Universal video bitstream decoder powered by FFmpeg (`ffmpeg-next`).
//!
//! Provides software decoding (default) and opt-in VA-API hardware decode with CPU readback
//! (see [`crate::hwaccel`]; not GPU zero-copy) for:
//! - H.264 (AVC)
//! - H.265 (HEVC)
//! - VP8
//! - VP9
//! - AV1
//! - MPEG-2
//! - MPEG-4 Part 2
//! - VC-1
//!
//! Decoded frames are mapped into cache-line aligned `VideoFrameYUV420p` buffers
//! (64-byte aligned planar heap buffers, 16-byte aligned row strides, +16B SIMD tail padding),
//! and converted directly to packed `VideoFrameRGBA` via `swscale` (zero intermediate YUV420p copy)
//! or in-tree Q8 fixed-point integer arithmetic.

use crate::color::ColorStandard;
use crate::error::CodecError;
use crate::frame::{
    PlanarFramePool, PlanarPixelFormat, RgbaFramePool, VideoColorPrimaries, VideoColorRange,
    VideoColorSpace, VideoColorimetry, VideoFramePlanar, VideoFrameRGBA, VideoFrameYUV420p,
    VideoTransferFunction,
};
use crate::hwaccel::{
    self, DecoderBackend, HwAccelBackend, HwDeviceContext, HwFallbackReason, HwNegotiation,
    HwTransferStats, HwdecConfig, HwdecPolicy, MAX_CONSECUTIVE_HW_ERRORS,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ffmpeg_next as ffmpeg;
use ffmpeg::software::scaling::{context::Context as ScalerContext, flag::Flags};

/// C ABI layout of FFmpeg's `AVContentLightMetadata` (`libavutil/mastering_display_metadata.h`),
/// carried in `AV_FRAME_DATA_CONTENT_LIGHT_LEVEL` side data.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AvContentLightMetadata {
    max_cll: std::os::raw::c_uint,
    max_fall: std::os::raw::c_uint,
}

/// C ABI layout of FFmpeg's `AVMasteringDisplayMetadata` (`libavutil/mastering_display_metadata.h`),
/// carried in `AV_FRAME_DATA_MASTERING_DISPLAY_METADATA` side data.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AvMasteringDisplayMetadata {
    display_primaries: [[ffmpeg::ffi::AVRational; 2]; 3],
    white_point: [ffmpeg::ffi::AVRational; 2],
    min_luminance: ffmpeg::ffi::AVRational,
    max_luminance: ffmpeg::ffi::AVRational,
    has_primaries: std::os::raw::c_int,
    has_luminance: std::os::raw::c_int,
}

const _: () = assert!(std::mem::size_of::<AvContentLightMetadata>() == 8);
const _: () = assert!(std::mem::size_of::<AvMasteringDisplayMetadata>() == 88);

/// Maximum packets retained for replay while waiting for the first hardware frame.
const MAX_PROBATION_PACKETS: usize = 128;

/// Recipe needed to (re)build the FFmpeg decoder, kept so a software decoder can be rebuilt on
/// hardware fallback.
enum DecoderSource {
    /// Built from a demuxer stream's codec parameters (stream time base / start time preserved).
    Stream(ffmpeg::codec::Parameters),
    /// Built from bare codec parameters (1/1000 time base).
    Parameters(ffmpeg::codec::Parameters),
    /// Built from a codec id plus explicit geometry / extradata.
    CodecId {
        id: ffmpeg::codec::Id,
        width: Option<u32>,
        height: Option<u32>,
        extradata: Option<Vec<u8>>,
    },
}

/// A freshly opened FFmpeg decoder plus the timing metadata of its source.
struct OpenedDecoder {
    decoder: ffmpeg::decoder::Video,
    time_base: ffmpeg::Rational,
    start_time_us: i64,
}

/// Live hardware-decode state (present only while a hardware decode path is active).
struct HwState {
    /// Owned device reference (the codec context holds its own).
    device: HwDeviceContext,
    /// Shared `get_format` negotiation outcome (address stored in `AVCodecContext::opaque`).
    negotiation: Arc<HwNegotiation>,
    /// Remaining untried `/dev/dri/renderD*` nodes for hybrid-GPU multi-node VA-API fallback.
    remaining_nodes: VecDeque<PathBuf>,
    /// Remaining fallback hardware backends to attempt before falling back to software.
    remaining_backends: VecDeque<HwAccelBackend>,
    /// Packets submitted before the first hardware frame, replayed on negotiation failure.
    probation: Vec<ffmpeg::Packet>,
    /// Whether packets are still being retained.
    probation_active: bool,
    /// Consecutive decode errors on the hardware path.
    consecutive_errors: u32,
    /// Frames successfully transferred to system memory.
    frames: u64,
}

/// Cache key for the direct-to-RGBA `swscale` context.
///
/// Keying by geometry, source pixel format, color space, quantization range, and fallback
/// standard guarantees that dynamic mid-stream colorimetry or range changes rebuild the scaler
/// instead of silently reusing stale matrix coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RgbaScalerKey {
    width: u32,
    height: u32,
    pixel_format: ffmpeg::format::Pixel,
    color_space: ffmpeg::color::Space,
    color_range: ffmpeg::color::Range,
    color_standard: ColorStandard,
}

/// Universal video decoder supporting H.264, H.265, VP8, VP9, AV1, MPEG-2, MPEG-4, and VC-1.
pub struct UniversalVideoDecoder {
    /// Underlying opened FFmpeg video decoder context.
    decoder: ffmpeg::decoder::Video,
    /// Lazily initialized swscale context for format normalization (e.g. NV12/10-bit -> YUV420P).
    scaler: Option<ScalerContext>,
    /// Last pixel format configured in the YUV420P swscale scaler context.
    last_scaler_format: Option<ffmpeg::format::Pixel>,
    /// Last destination pixel format configured in the planar swscale scaler context.
    last_scaler_dst_format: Option<ffmpeg::format::Pixel>,
    /// Last width configured in the YUV420P swscale scaler context.
    last_scaler_width: u32,
    /// Last height configured in the YUV420P swscale scaler context.
    last_scaler_height: u32,
    /// Cached direct-to-RGBA swscale context keyed by `(w, h, fmt, color_space, color_range, std)`.
    rgba_scaler: Option<(RgbaScalerKey, ScalerContext)>,
    /// Intermediate frame buffer for YUV420P format conversion.
    intermediate_frame: ffmpeg::util::frame::Video,
    /// Persistent reusable system-memory staging frame for hardware-to-CPU readback fallback,
    /// avoiding per-frame `av_frame_alloc` / `mmap` / `munmap` churn.
    sw_transfer_frame: Option<ffmpeg::util::frame::Video>,
    /// Active color standard (BT.601 / BT.709).
    color_standard: ColorStandard,
    /// Stream time base configured by `from_stream` (defaults to `1/1000` ms).
    stream_time_base: ffmpeg::Rational,
    /// Active packet/frame PTS time base matching the most recent `send_*` call.
    active_pts_time_base: ffmpeg::Rational,
    /// Stream start time offset in microseconds (used when normalizing raw stream packets).
    stream_start_time_us: i64,
    /// Whether the most recent packet was fed via `send_raw_packet` (needs `stream_start_time_us` subtraction).
    raw_packet_mode: bool,
    /// Tracked presentation timestamp of last processed packet or frame in milliseconds.
    last_pts_ms: u64,
    /// Whether at least one decoded video frame has been emitted since initialization or flush.
    has_emitted_frame: bool,
    /// Presentation timestamp of the most recently emitted decoded video frame in milliseconds.
    last_emitted_pts_ms: u64,
    /// Fallback per-frame duration in milliseconds used to synthesize monotonic PTS when frames lack timestamps.
    fallback_frame_duration_ms: u64,
    /// Recipe to rebuild the decoder (software fallback).
    source: DecoderSource,
    /// Active hardware state; `None` for software decode.
    hw: Option<Box<HwState>>,
    /// Backend currently producing frames.
    backend: DecoderBackend,
    /// Why hardware decode is not (or no longer) in use, if it was requested.
    fallback_reason: Option<HwFallbackReason>,
    /// Policy this decoder was constructed with.
    hwdec_config: HwdecConfig,
    /// Packets queued for the freshly rebuilt software decoder (replay after fallback).
    pending_replay: VecDeque<ffmpeg::Packet>,
    /// Zero-allocation rolling telemetry for GPU-to-system hardware surface downloads.
    hw_transfer_stats: HwTransferStats,
}

impl UniversalVideoDecoder {
    /// Constructs a `UniversalVideoDecoder` from an opened `ffmpeg::decoder::Video` and stream metadata.
    fn assemble(
        source: DecoderSource,
        opened: OpenedDecoder,
        hw: Option<Box<HwState>>,
        config: &HwdecConfig,
        fallback_reason: Option<HwFallbackReason>,
    ) -> Self {
        let OpenedDecoder {
            mut decoder,
            time_base: stream_time_base,
            start_time_us: stream_start_time_us,
        } = opened;
        let standard = Self::infer_color_standard(&decoder);
        let fallback_frame_duration_ms = Self::infer_frame_duration_ms(&decoder);
        decoder.set_packet_time_base(stream_time_base);
        let backend = match &hw {
            Some(h) => h.device.to_decoder_backend(),
            None => DecoderBackend::Software,
        };

        Self {
            decoder,
            scaler: None,
            last_scaler_format: None,
            last_scaler_dst_format: None,
            last_scaler_width: 0,
            last_scaler_height: 0,
            rgba_scaler: None,
            intermediate_frame: ffmpeg::util::frame::Video::empty(),
            sw_transfer_frame: Some(ffmpeg::util::frame::Video::empty()),
            color_standard: standard,
            stream_time_base,
            active_pts_time_base: stream_time_base,
            stream_start_time_us,
            raw_packet_mode: false,
            last_pts_ms: 0,
            has_emitted_frame: false,
            last_emitted_pts_ms: 0,
            fallback_frame_duration_ms,
            source,
            hw,
            backend,
            fallback_reason,
            hwdec_config: config.clone(),
            pending_replay: VecDeque::new(),
            hw_transfer_stats: HwTransferStats::new(),
        }
    }

    /// Finds an FFmpeg decoder for `id` that exposes a hardware configuration for `device_type`
    /// (`AV_HWDEVICE_TYPE_VAAPI` or `AV_HWDEVICE_TYPE_D3D11VA`). The default decoder for a codec
    /// id may be a software-only wrapper (e.g. `libdav1d` for AV1), so all registered decoders
    /// are scanned.
    fn find_hw_decoder(
        id: ffmpeg::codec::Id,
        device_type: ffmpeg::ffi::AVHWDeviceType,
    ) -> Option<ffmpeg::Codec> {
        let mut iter: *mut std::os::raw::c_void = std::ptr::null_mut();
        loop {
            // SAFETY: `iter` is an opaque cursor owned by this loop and initialised to NULL, as
            // `av_codec_iterate` requires; the returned pointer is static codec data or NULL.
            let raw = unsafe { ffmpeg::ffi::av_codec_iterate(&mut iter) };
            if raw.is_null() {
                return None;
            }
            // SAFETY: `raw` is non-null static `AVCodec` data.
            let (is_dec, cid, name) = unsafe {
                (
                    ffmpeg::ffi::av_codec_is_decoder(raw) != 0,
                    (*raw).id,
                    std::ffi::CStr::from_ptr((*raw).name)
                        .to_string_lossy()
                        .into_owned(),
                )
            };
            if is_dec && ffmpeg::codec::Id::from(cid) == id {
                if let Some(codec) = ffmpeg::decoder::find_by_name(&name) {
                    if hwaccel::codec_has_hw_config(&codec, device_type) {
                        return Some(codec);
                    }
                }
            }
        }
    }

    /// Creates an unopened codec context for `source` (parameters / extradata applied).
    fn create_context(
        source: &DecoderSource,
    ) -> Result<(ffmpeg::codec::context::Context, ffmpeg::Rational, i64), CodecError> {
        match source {
            DecoderSource::Stream(params) | DecoderSource::Parameters(params) => {
                let ctx = ffmpeg::codec::context::Context::from_parameters(params.clone())
                    .map_err(|e| {
                        CodecError::Decoder(format!("failed to create context from parameters: {e}"))
                    })?;
                Ok((ctx, ffmpeg::Rational(1, 1000), 0))
            }
            DecoderSource::CodecId {
                id,
                width,
                height,
                extradata,
            } => {
                let codec = ffmpeg::decoder::find(*id).ok_or_else(|| {
                    CodecError::UnsupportedCodec(format!("no FFmpeg decoder found for codec ID {id:?}"))
                })?;
                let mut ctx = ffmpeg::codec::context::Context::new_with_codec(codec);
                // SAFETY: Context pointer is non-null and freshly allocated by Context::new_with_codec.
                // We configure initial width/height and extradata before calling avcodec_open2.
                unsafe {
                    let raw = ctx.as_mut_ptr();
                    if let Some(w) = width {
                        (*raw).width = *w as std::os::raw::c_int;
                    }
                    if let Some(h) = height {
                        (*raw).height = *h as std::os::raw::c_int;
                    }

                    // Set extradata if provided, or provide standard VC-1 fallback header if required
                    let extra_slice: Option<&[u8]> = extradata.as_deref().or({
                        if *id == ffmpeg::codec::Id::VC1 {
                            // Standard 16-byte VC-1 Advanced Profile sequence header fallback:
                            // 00 00 01 0F (seq header) + 0xCA (profile 3, level 1, 4:2:0 chroma) + 00 00 01 0E (entry point)
                            static VC1_FALLBACK: [u8; 16] = [
                                0x00, 0x00, 0x01, 0x0f, 0xca, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01,
                                0x0e, 0x00, 0x00, 0x00, 0x00,
                            ];
                            Some(&VC1_FALLBACK[..])
                        } else {
                            None
                        }
                    });

                    if let Some(extra) = extra_slice {
                        if !extra.is_empty() {
                            let extra_size = std::os::raw::c_int::try_from(extra.len())
                                .map_err(|_| {
                                    CodecError::Decoder(format!(
                                        "video extradata size {} exceeds c_int::MAX",
                                        extra.len()
                                    ))
                                })?;
                            let padded_len = extra
                                .len()
                                .checked_add(ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize)
                                .ok_or_else(|| {
                                    CodecError::Decoder(
                                        "video extradata allocation size overflow".into(),
                                    )
                                })?;
                            let buf = ffmpeg::ffi::av_malloc(padded_len) as *mut u8;
                            if buf.is_null() {
                                return Err(CodecError::Decoder(format!(
                                    "av_malloc failed for {padded_len} bytes of video extradata"
                                )));
                            }
                            std::ptr::copy_nonoverlapping(extra.as_ptr(), buf, extra.len());
                            std::ptr::write_bytes(
                                buf.add(extra.len()),
                                0,
                                ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize,
                            );
                            (*raw).extradata = buf;
                            (*raw).extradata_size = extra_size;
                        }
                    }
                }
                Ok((ctx, ffmpeg::Rational(1, 1000), 0))
            }
        }
    }

    /// Opens a software decoder (frame-threaded) for `source`.
    fn open_software(source: &DecoderSource, stream_timing: Option<(ffmpeg::Rational, i64)>) -> Result<OpenedDecoder, CodecError> {
        let (mut ctx, tb, start) = Self::create_context(source)?;
        ctx.set_threading(ffmpeg::threading::Config {
            kind: ffmpeg::threading::Type::Frame,
            count: 0,
        });
        let id_label = match source {
            DecoderSource::CodecId { id, .. } => Some(*id),
            _ => None,
        };
        let decoder = ctx.decoder().video().map_err(|e| match id_label {
            Some(id) => CodecError::Decoder(format!("failed to open video decoder for {id:?}: {e}")),
            None => CodecError::Decoder(format!("failed to open video decoder: {e}")),
        })?;
        let (time_base, start_time_us) = stream_timing.unwrap_or((tb, start));
        Ok(OpenedDecoder { decoder, time_base, start_time_us })
    }

    /// Opens a hardware-accelerated decoder attached to an already-opened [`HwDeviceContext`].
    fn open_hardware_with_device(
        source: &DecoderSource,
        device: HwDeviceContext,
        codec: ffmpeg::Codec,
        stream_timing: Option<(ffmpeg::Rational, i64)>,
        remaining_nodes: VecDeque<PathBuf>,
        remaining_backends: VecDeque<HwAccelBackend>,
    ) -> Result<(OpenedDecoder, Box<HwState>), HwFallbackReason> {
        let (mut ctx, tb, start) = Self::create_context(source)
            .map_err(|_| HwFallbackReason::ContextOpenFailed { code: 0 })?;
        // Hardware decoders manage their own surface pool and ignore frame threading.
        ctx.set_threading(ffmpeg::threading::Config {
            kind: ffmpeg::threading::Type::None,
            count: 1,
        });
        let negotiation = Arc::new(HwNegotiation::new(device.hw_pix_fmt()));
        // SAFETY: `ctx.as_mut_ptr()` is a valid, not-yet-opened AVCodecContext. `hw_device_ctx`
        // receives a fresh reference that FFmpeg unrefs when the context is freed. `opaque`
        // points into the `Arc<HwNegotiation>` which is moved into the returned `HwState` and
        // therefore outlives the codec context (the decoder field drops before `hw`).
        // `hw_get_format` upholds the `get_format` contract.
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).hw_device_ctx = device.new_ref();
            if (*raw).hw_device_ctx.is_null() {
                return Err(HwFallbackReason::ContextOpenFailed { code: -12 });
            }
            (*raw).get_format = Some(hwaccel::hw_get_format);
            (*raw).opaque = Arc::as_ptr(&negotiation) as *mut std::os::raw::c_void;
            (*raw).extra_hw_frames = 4;
        }
        let decoder = ctx
            .decoder()
            .open_as(codec)
            .and_then(|o| o.video())
            .map_err(|e| HwFallbackReason::ContextOpenFailed {
                code: i32::from(e),
            })?;
        let (time_base, start_time_us) = stream_timing.unwrap_or((tb, start));
        Ok((
            OpenedDecoder {
                decoder,
                time_base,
                start_time_us,
            },
            Box::new(HwState {
                device,
                negotiation,
                remaining_nodes,
                remaining_backends,
                probation: Vec::new(),
                probation_active: true,
                consecutive_errors: 0,
                frames: 0,
            }),
        ))
    }

    /// Attempts to open a VA-API decoder on a single DRM render `node`.
    fn open_hardware_on_node(
        source: &DecoderSource,
        node: &Path,
        codec: ffmpeg::Codec,
        stream_timing: Option<(ffmpeg::Rational, i64)>,
        remaining_nodes: VecDeque<PathBuf>,
        remaining_backends: VecDeque<HwAccelBackend>,
    ) -> Result<(OpenedDecoder, Box<HwState>), HwFallbackReason> {
        let device = HwDeviceContext::open_path(node)?;
        Self::open_hardware_with_device(
            source,
            device,
            codec,
            stream_timing,
            remaining_nodes,
            remaining_backends,
        )
    }

    /// Returns the ordered list of hardware decode backends to attempt for `policy` on the
    /// current platform before falling back to CPU software decode.
    #[inline]
    fn candidate_hw_backends(policy: HwdecPolicy) -> &'static [HwAccelBackend] {
        match policy {
            HwdecPolicy::Off => &[],
            HwdecPolicy::Vaapi => &[HwAccelBackend::VaApi],
            HwdecPolicy::D3d11va => &[HwAccelBackend::D3d11va],
            HwdecPolicy::Vulkan => {
                if cfg!(target_os = "windows") {
                    &[HwAccelBackend::Vulkan, HwAccelBackend::D3d11va]
                } else if cfg!(target_os = "linux") {
                    &[HwAccelBackend::Vulkan, HwAccelBackend::VaApi]
                } else {
                    &[HwAccelBackend::Vulkan]
                }
            }
            HwdecPolicy::Cuda => {
                if cfg!(target_os = "windows") {
                    &[HwAccelBackend::Cuda, HwAccelBackend::D3d11va]
                } else if cfg!(target_os = "linux") {
                    &[HwAccelBackend::Cuda, HwAccelBackend::VaApi]
                } else {
                    &[HwAccelBackend::Cuda]
                }
            }
            HwdecPolicy::Auto => {
                if cfg!(target_os = "windows") {
                    &[
                        HwAccelBackend::D3d11va,
                        HwAccelBackend::Vulkan,
                        HwAccelBackend::Cuda,
                    ]
                } else if cfg!(target_os = "linux") {
                    &[
                        HwAccelBackend::VaApi,
                        HwAccelBackend::Vulkan,
                        HwAccelBackend::Cuda,
                    ]
                } else {
                    &[HwAccelBackend::Vulkan]
                }
            }
        }
    }

    /// Attempts to open a single hardware backend (`VaApi`, `D3d11va`, `Vulkan`, or `Cuda`).
    fn open_hardware_backend(
        source: &DecoderSource,
        backend: HwAccelBackend,
        explicit_device: Option<&Path>,
        stream_timing: Option<(ffmpeg::Rational, i64)>,
        remaining_backends: VecDeque<HwAccelBackend>,
    ) -> Result<(OpenedDecoder, Box<HwState>), HwFallbackReason> {
        let dev_type = backend.ffmpeg_device_type().ok_or_else(|| {
            HwFallbackReason::DeviceOpenFailed {
                device: PathBuf::from("auto"),
                code: -38,
            }
        })?;
        let id = match source {
            DecoderSource::Stream(p) | DecoderSource::Parameters(p) => p.id(),
            DecoderSource::CodecId { id, .. } => *id,
        };
        let codec = Self::find_hw_decoder(id, dev_type).ok_or_else(|| {
            HwFallbackReason::CodecUnsupported {
                codec: format!("{id:?}"),
            }
        })?;

        match backend {
            HwAccelBackend::D3d11va => {
                let device = HwDeviceContext::open_d3d11va(explicit_device)?;
                Self::open_hardware_with_device(
                    source,
                    device,
                    codec,
                    stream_timing,
                    VecDeque::new(),
                    remaining_backends,
                )
            }
            HwAccelBackend::Vulkan => {
                let device = HwDeviceContext::open_vulkan(explicit_device)?;
                Self::open_hardware_with_device(
                    source,
                    device,
                    codec,
                    stream_timing,
                    VecDeque::new(),
                    remaining_backends,
                )
            }
            HwAccelBackend::Cuda => {
                let device = HwDeviceContext::open_cuda(explicit_device)?;
                Self::open_hardware_with_device(
                    source,
                    device,
                    codec,
                    stream_timing,
                    VecDeque::new(),
                    remaining_backends,
                )
            }
            HwAccelBackend::VaApi => {
                let mut candidates =
                    VecDeque::from(hwaccel::candidate_drm_render_nodes(explicit_device));
                if candidates.is_empty() {
                    return Err(HwFallbackReason::DeviceOpenFailed {
                        device: PathBuf::from("auto"),
                        code: -19, // -ENODEV: no render node present
                    });
                }

                let mut last_err: Option<HwFallbackReason> = None;
                while let Some(node) = candidates.pop_front() {
                    match Self::open_hardware_on_node(
                        source,
                        &node,
                        codec,
                        stream_timing,
                        candidates.clone(),
                        remaining_backends.clone(),
                    ) {
                        Ok(opened) => return Ok(opened),
                        Err(err) => {
                            let retryable = matches!(
                                err,
                                HwFallbackReason::DeviceOpenFailed { .. }
                                    | HwFallbackReason::ContextOpenFailed { .. }
                                    | HwFallbackReason::ProfileUnsupported
                                    | HwFallbackReason::NoHwPixelFormat
                            );
                            last_err = Some(err);
                            if !retryable {
                                break;
                            }
                        }
                    }
                }

                Err(last_err.unwrap_or_else(|| HwFallbackReason::DeviceOpenFailed {
                    device: PathBuf::from("auto"),
                    code: -19,
                }))
            }
            _ => Err(HwFallbackReason::DeviceOpenFailed {
                device: PathBuf::from("auto"),
                code: -38,
            }),
        }
    }

    /// Attempts to open a platform hardware decoder (VA-API / Vulkan / CUDA on Linux,
    /// D3D11VA / Vulkan / CUDA on Windows) for `source` in preference order, falling back across
    /// candidate backends and hybrid-GPU `/dev/dri/renderD*` nodes cleanly.
    fn open_hardware(
        source: &DecoderSource,
        config: &HwdecConfig,
        stream_timing: Option<(ffmpeg::Rational, i64)>,
    ) -> Result<(OpenedDecoder, Box<HwState>), HwFallbackReason> {
        let mut backends = VecDeque::from(Self::candidate_hw_backends(config.policy).to_vec());
        if backends.is_empty() {
            return Err(HwFallbackReason::DeviceOpenFailed {
                device: PathBuf::from("auto"),
                code: -38,
            });
        }

        let mut first_err: Option<HwFallbackReason> = None;
        while let Some(backend) = backends.pop_front() {
            match Self::open_hardware_backend(
                source,
                backend,
                config.device.as_deref(),
                stream_timing,
                backends.clone(),
            ) {
                Ok(opened) => return Ok(opened),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        Err(first_err.unwrap_or_else(|| HwFallbackReason::DeviceOpenFailed {
            device: PathBuf::from("auto"),
            code: -19,
        }))
    }

    /// Shared construction: tries hardware per `config`, otherwise software with a recorded reason.
    fn construct(
        source: DecoderSource,
        config: &HwdecConfig,
        stream_timing: Option<(ffmpeg::Rational, i64)>,
    ) -> Result<Self, CodecError> {
        let mut reason = None;
        if config.policy.is_enabled() {
            match Self::open_hardware(&source, config, stream_timing) {
                Ok((opened, hw)) => {
                    return Ok(Self::assemble(source, opened, Some(hw), config, None));
                }
                Err(r) => reason = Some(r),
            }
        }
        let opened = Self::open_software(&source, stream_timing)?;
        Ok(Self::assemble(source, opened, None, config, reason))
    }

    /// Computes `(time_base, start_time_us)` for a demuxer stream.
    fn stream_timing(stream: &ffmpeg::Stream) -> (ffmpeg::Rational, i64) {
        let tb = stream.time_base();
        let raw_start = stream.start_time();
        let start_us = if raw_start != ffmpeg::ffi::AV_NOPTS_VALUE
            && tb.numerator() > 0
            && tb.denominator() > 0
        {
            ((raw_start as i128 * tb.numerator() as i128 * 1_000_000) / tb.denominator() as i128)
                .clamp(i64::MIN as i128, i64::MAX as i128) as i64
        } else {
            0
        };
        (tb, start_us)
    }

    /// Initializes a new universal video decoder from an FFmpeg demuxer `Stream`,
    /// preserving the stream's native `time_base` and `start_time`.
    pub fn from_stream(stream: &ffmpeg::Stream) -> Result<Self, CodecError> {
        Self::from_stream_with_hw(stream, &HwdecConfig::default())
    }

    /// Like [`Self::from_stream`] but honours `hw` (opt-in VA-API decode with software fallback).
    /// With [`HwdecPolicy::Off`](crate::hwaccel::HwdecPolicy::Off) behaviour is identical to `from_stream`.
    pub fn from_stream_with_hw(
        stream: &ffmpeg::Stream,
        hw: &HwdecConfig,
    ) -> Result<Self, CodecError> {
        let timing = Self::stream_timing(stream);
        Self::construct(DecoderSource::Stream(stream.parameters()), hw, Some(timing))
    }

    /// Initializes a new universal video decoder from FFmpeg codec parameters.
    pub fn from_parameters(params: &ffmpeg::codec::Parameters) -> Result<Self, CodecError> {
        Self::from_parameters_with_hw(params, &HwdecConfig::default())
    }

    /// Like [`Self::from_parameters`] but honours `hw` (opt-in VA-API decode with software fallback).
    pub fn from_parameters_with_hw(
        params: &ffmpeg::codec::Parameters,
        hw: &HwdecConfig,
    ) -> Result<Self, CodecError> {
        Self::construct(DecoderSource::Parameters(params.clone()), hw, None)
    }

    /// Initializes a universal video decoder for a given codec ID, width, height, and optional extradata.
    pub fn from_codec_id(
        id: ffmpeg::codec::Id,
        width: Option<u32>,
        height: Option<u32>,
        extradata: Option<&[u8]>,
    ) -> Result<Self, CodecError> {
        Self::from_codec_id_with_hw(id, width, height, extradata, &HwdecConfig::default())
    }

    /// Like [`Self::from_codec_id`] but honours `hw` (opt-in VA-API decode with software fallback).
    pub fn from_codec_id_with_hw(
        id: ffmpeg::codec::Id,
        width: Option<u32>,
        height: Option<u32>,
        extradata: Option<&[u8]>,
        hw: &HwdecConfig,
    ) -> Result<Self, CodecError> {
        Self::construct(
            DecoderSource::CodecId {
                id,
                width,
                height,
                extradata: extradata.map(<[u8]>::to_vec),
            },
            hw,
            None,
        )
    }

    /// Maps codec string name or FourCC into `ffmpeg::codec::Id`.
    pub fn map_codec_name(name: &str) -> Option<ffmpeg::codec::Id> {
        let lower = name.trim().to_ascii_lowercase();
        match lower.as_str() {
            "h264" | "avc" | "avc1" | "avc3" | "x264" | "v_mpeg4/iso/avc" => {
                Some(ffmpeg::codec::Id::H264)
            }
            "hevc" | "h265" | "hev1" | "hvc1" | "x265" | "v_mpegh/iso/hevc" => {
                Some(ffmpeg::codec::Id::HEVC)
            }
            "vp8" | "vp80" | "v_vp8" => Some(ffmpeg::codec::Id::VP8),
            "vp9" | "vp90" | "v_vp9" => Some(ffmpeg::codec::Id::VP9),
            "av1" | "av01" | "v_av1" => Some(ffmpeg::codec::Id::AV1),
            "mpeg2" | "mpeg2video" | "mp2v" | "mpg2" | "v_mpeg2" => {
                Some(ffmpeg::codec::Id::MPEG2VIDEO)
            }
            "mpeg4" | "mp4v" | "xvid" | "divx" | "v_mpeg4/iso/asp" => {
                Some(ffmpeg::codec::Id::MPEG4)
            }
            "vc1" | "wvc1" | "wmv3" | "v_ms/vfw/fourcc" => Some(ffmpeg::codec::Id::VC1),
            _ => ffmpeg::decoder::find_by_name(&lower).map(|d| d.id()),
        }
    }

    /// Initializes a universal video decoder by matching a track codec identifier.
    pub fn from_codec_name(
        name: &str,
        width: Option<u32>,
        height: Option<u32>,
        extradata: Option<&[u8]>,
    ) -> Result<Self, CodecError> {
        let codec_id = Self::map_codec_name(name)
            .ok_or_else(|| CodecError::UnsupportedCodec(format!("unrecognized video codec name: '{name}'")))?;
        Self::from_codec_id(codec_id, width, height, extradata)
    }

    /// Like [`Self::from_codec_name`] but honours `hw` (opt-in VA-API decode with software fallback).
    pub fn from_codec_name_with_hw(
        name: &str,
        width: Option<u32>,
        height: Option<u32>,
        extradata: Option<&[u8]>,
        hw: &HwdecConfig,
    ) -> Result<Self, CodecError> {
        let codec_id = Self::map_codec_name(name)
            .ok_or_else(|| CodecError::UnsupportedCodec(format!("unrecognized video codec name: '{name}'")))?;
        Self::from_codec_id_with_hw(codec_id, width, height, extradata, hw)
    }

    /// Backend currently producing frames ([`DecoderBackend::Software`] or VA-API).
    ///
    /// Reflects fallbacks that happened after construction (e.g. the driver rejecting the stream
    /// during the first packets). VA-API is reported optimistically until the first frame.
    pub fn active_backend(&self) -> DecoderBackend {
        self.backend.clone()
    }

    /// Why hardware decode is not in use although it was requested, or `None` (policy `off`, or
    /// hardware decode is active).
    pub fn fallback_reason(&self) -> Option<&HwFallbackReason> {
        self.fallback_reason.as_ref()
    }

    /// Hardware decode configuration this decoder was constructed with.
    pub fn hwdec_config(&self) -> &HwdecConfig {
        &self.hwdec_config
    }

    /// Number of frames decoded by the GPU and transferred to system memory so far.
    pub fn hw_frames_decoded(&self) -> u64 {
        self.hw.as_ref().map_or(0, |h| h.frames)
    }

    /// Rolling telemetry for hardware-to-system surface download transfers.
    pub fn hw_transfer_stats(&self) -> &HwTransferStats {
        &self.hw_transfer_stats
    }

    /// Estimates the byte footprint of a transferred system-memory FFmpeg video frame.
    #[inline]
    fn estimate_frame_transfer_bytes(frame: &ffmpeg::util::frame::Video) -> u64 {
        let mut total = 0u64;
        for plane in 0..frame.planes() {
            total = total.saturating_add(frame.data(plane).len() as u64);
        }
        total
    }

    /// Downloads a hardware surface frame into the persistent reusable staging frame
    /// (`self.sw_transfer_frame`) and records transfer latency/bytes.
    ///
    /// Returns the populated staging frame to the caller, which MUST restore it to
    /// `self.sw_transfer_frame = Some(sw)` after mapping/scaling so its allocations are reused.
    fn transfer_hw_into_staging(
        &mut self,
        hw_frame: &ffmpeg::util::frame::Video,
    ) -> Result<ffmpeg::util::frame::Video, i32> {
        let mut sw = self
            .sw_transfer_frame
            .take()
            .unwrap_or_else(ffmpeg::util::frame::Video::empty);
        let start = std::time::Instant::now();
        let res = hwaccel::transfer_to_system_reusable(hw_frame, &mut sw);
        match res {
            Ok(()) => {
                let elapsed_us = start.elapsed().as_micros().min(u32::MAX as u128) as u32;
                let bytes = Self::estimate_frame_transfer_bytes(&sw);
                self.hw_transfer_stats.record_download(elapsed_us, bytes);
                Ok(sw)
            }
            Err(code) => {
                self.sw_transfer_frame = Some(sw);
                Err(code)
            }
        }
    }

    /// Human-readable decoder description for media info, e.g. `"h264 (VA-API)"` or `"h264 (software)"`.
    pub fn decoder_description(&self) -> String {
        format!("{} ({})", self.decoder.id().name(), self.backend.label())
    }

    /// Attempts to switch hardware decoding to the next remaining DRM render node or fallback
    /// hardware backend before falling back to CPU software decode.
    fn try_next_hw_candidate(
        &mut self,
        mut remaining_nodes: VecDeque<PathBuf>,
        mut remaining_backends: VecDeque<HwAccelBackend>,
        replay: &[ffmpeg::Packet],
    ) -> bool {
        let timing = Some((self.stream_time_base, self.stream_start_time_us));

        // 1. Try remaining VA-API DRM render nodes (hybrid-GPU multi-node fallback).
        if !remaining_nodes.is_empty() {
            let id = match &self.source {
                DecoderSource::Stream(p) | DecoderSource::Parameters(p) => p.id(),
                DecoderSource::CodecId { id, .. } => *id,
            };
            if let Some(codec) =
                Self::find_hw_decoder(id, ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI)
            {
                while let Some(node) = remaining_nodes.pop_front() {
                    if let Ok((mut opened, mut next_hw)) = Self::open_hardware_on_node(
                        &self.source,
                        &node,
                        codec,
                        timing,
                        remaining_nodes.clone(),
                        remaining_backends.clone(),
                    ) {
                        opened
                            .decoder
                            .set_packet_time_base(self.active_pts_time_base);
                        next_hw
                            .probation
                            .extend(replay.iter().take(MAX_PROBATION_PACKETS).cloned());
                        self.decoder = opened.decoder;
                        self.scaler = None;
                        self.last_scaler_format = None;
                        self.last_scaler_dst_format = None;
                        self.last_scaler_width = 0;
                        self.last_scaler_height = 0;
                        self.rgba_scaler = None;
                        self.intermediate_frame = ffmpeg::util::frame::Video::empty();
                        self.sw_transfer_frame = Some(ffmpeg::util::frame::Video::empty());
                        self.backend = next_hw.device.to_decoder_backend();
                        self.hw = Some(next_hw);
                        self.fallback_reason = None;
                        return true;
                    }
                }
            }
        }

        // 2. Try remaining candidate hardware backends (e.g. Vulkan/CUDA -> VA-API/D3D11VA).
        while let Some(backend) = remaining_backends.pop_front() {
            if let Ok((mut opened, mut next_hw)) = Self::open_hardware_backend(
                &self.source,
                backend,
                self.hwdec_config.device.as_deref(),
                timing,
                remaining_backends.clone(),
            ) {
                opened
                    .decoder
                    .set_packet_time_base(self.active_pts_time_base);
                next_hw
                    .probation
                    .extend(replay.iter().take(MAX_PROBATION_PACKETS).cloned());
                self.decoder = opened.decoder;
                self.scaler = None;
                self.last_scaler_format = None;
                self.last_scaler_dst_format = None;
                self.last_scaler_width = 0;
                self.last_scaler_height = 0;
                self.rgba_scaler = None;
                self.intermediate_frame = ffmpeg::util::frame::Video::empty();
                self.sw_transfer_frame = Some(ffmpeg::util::frame::Video::empty());
                self.backend = next_hw.device.to_decoder_backend();
                self.hw = Some(next_hw);
                self.fallback_reason = None;
                return true;
            }
        }

        false
    }

    /// Rebuilds a software decoder after a hardware failure and records `reason`.
    fn fall_back(&mut self, reason: HwFallbackReason) -> Result<(), CodecError> {
        let timing = Some((self.stream_time_base, self.stream_start_time_us));
        let mut opened = Self::open_software(&self.source, timing)?;
        opened.decoder.set_packet_time_base(self.active_pts_time_base);
        self.decoder = opened.decoder;
        self.scaler = None;
        self.last_scaler_format = None;
        self.last_scaler_dst_format = None;
        self.last_scaler_width = 0;
        self.last_scaler_height = 0;
        self.rgba_scaler = None;
        self.intermediate_frame = ffmpeg::util::frame::Video::empty();
        self.sw_transfer_frame = Some(ffmpeg::util::frame::Video::empty());
        self.hw = None;
        self.backend = DecoderBackend::Software;
        self.fallback_reason = Some(reason);
        Ok(())
    }

    /// Error value equivalent to FFmpeg `EAGAIN`.
    #[inline]
    fn eagain() -> ffmpeg::Error {
        ffmpeg::Error::Other {
            errno: ffmpeg::ffi::EAGAIN,
        }
    }

    /// Feeds queued replay packets into the decoder until it reports `EAGAIN`.
    fn pump_replay(&mut self) {
        while let Some(p) = self.pending_replay.front() {
            match self.decoder.send_packet(p) {
                Ok(()) => {
                    self.pending_replay.pop_front();
                }
                Err(ref e) if Self::is_eagain(e) => break,
                Err(_) => {
                    self.pending_replay.pop_front();
                }
            }
        }
    }

    /// Single choke point for packet submission: hardware bookkeeping, negotiation-failure
    /// detection (replaying probation packets into a rebuilt software decoder) and consecutive
    /// error accounting. Returns exactly what `Video::send_packet` would for the active decoder.
    fn submit(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        if self.hw.is_none() && self.pending_replay.is_empty() {
            return self.decoder.send_packet(packet);
        }
        self.pump_replay();
        if !self.pending_replay.is_empty() {
            return Err(Self::eagain());
        }
        let mut in_probation = false;
        if let Some(hw) = self.hw.as_mut() {
            if hw.probation_active {
                if hw.probation.len() < MAX_PROBATION_PACKETS {
                    hw.probation.push(packet.clone());
                    in_probation = true;
                } else {
                    hw.probation_active = false;
                    hw.probation.clear();
                }
            }
        }
        let mut result = self.decoder.send_packet(packet);
        let accepted = result.is_ok();
        if !accepted && in_probation {
            if let Some(hw) = self.hw.as_mut() {
                hw.probation.pop();
            }
        }

        let Some(hw) = self.hw.as_mut() else {
            return result;
        };
        let mut fallback = hw.negotiation.take_failure();
        match &result {
            Ok(()) => {}
            Err(ref e) if Self::is_eagain(e) => {}
            Err(_) => {
                hw.consecutive_errors += 1;
                if fallback.is_none() && hw.consecutive_errors >= MAX_CONSECUTIVE_HW_ERRORS {
                    fallback = Some(HwFallbackReason::ConsecutiveDecodeErrors {
                        count: hw.consecutive_errors,
                    });
                }
            }
        }
        if let Some(reason) = fallback {
            let mut replay: Vec<ffmpeg::Packet> = std::mem::take(&mut hw.probation);
            let remaining_nodes = std::mem::take(&mut hw.remaining_nodes);
            let remaining_backends = std::mem::take(&mut hw.remaining_backends);
            if !accepted || !in_probation {
                replay.push(packet.clone());
            }
            let can_try_other_hw = matches!(
                reason,
                HwFallbackReason::ProfileUnsupported
                    | HwFallbackReason::NoHwPixelFormat
                    | HwFallbackReason::ContextOpenFailed { .. }
            );
            if can_try_other_hw
                && (!remaining_nodes.is_empty() || !remaining_backends.is_empty())
                && self.try_next_hw_candidate(remaining_nodes, remaining_backends, &replay)
            {
                self.pending_replay.extend(replay);
                self.pump_replay();
                return Ok(());
            }
            if self.fall_back(reason).is_err() {
                return result;
            }
            self.pending_replay.extend(replay);
            self.pump_replay();
            result = Ok(());
        }
        result
    }

    /// Receives the next raw decoded frame from FFmpeg (which may be a hardware surface
    /// such as VA-API/D3D11/Vulkan/CUDA or a software surface), updating hardware probation and
    /// consecutive-error accounting without performing CPU readback yet so callers can skip
    /// preroll frames or transfer directly into a pooled [`VideoFramePlanar`].
    fn receive_raw_decoded(
        &mut self,
        decoded: &mut ffmpeg::util::frame::Video,
    ) -> Result<(), ffmpeg::Error> {
        let mut res = self.decoder.receive_frame(decoded);
        if let Err(ref e) = res {
            if Self::is_eagain(e) && !self.pending_replay.is_empty() {
                self.pump_replay();
                res = self.decoder.receive_frame(decoded);
            }
        }
        let Some(hw) = self.hw.as_mut() else {
            return res;
        };
        match res {
            Ok(()) => {
                hw.consecutive_errors = 0;
                let expected_hw_fmt = ffmpeg::format::Pixel::from(hw.device.hw_pix_fmt());
                if decoded.format() != expected_hw_fmt
                    && !hwaccel::is_hw_surface_pixel_format(decoded.format())
                {
                    // Decoder produced a software surface (negotiation chose a sw format).
                    return Ok(());
                }
                hw.probation_active = false;
                hw.probation.clear();
                hw.frames += 1;
                Ok(())
            }
            Err(ref e) if Self::is_eagain(e) || matches!(e, ffmpeg::Error::Eof) => res,
            Err(e) => {
                hw.consecutive_errors += 1;
                if hw.consecutive_errors >= MAX_CONSECUTIVE_HW_ERRORS {
                    let count = hw.consecutive_errors;
                    let _ = self.fall_back(HwFallbackReason::ConsecutiveDecodeErrors { count });
                }
                Err(e)
            }
        }
    }

    /// Sets the stream start offset in microseconds subtracted when decoding raw FFmpeg packets.
    #[inline]
    pub fn set_stream_start_time_us(&mut self, start_us: i64) {
        self.stream_start_time_us = start_us;
    }

    /// Returns the configured stream start offset in microseconds.
    #[inline]
    pub fn stream_start_time_us(&self) -> i64 {
        self.stream_start_time_us
    }

    /// Returns the stream time base configured on this decoder.
    #[inline]
    pub fn time_base(&self) -> ffmpeg::Rational {
        self.stream_time_base
    }

    /// Returns true if an FFmpeg error is `EAGAIN` / `EWOULDBLOCK`.
    #[inline]
    fn is_eagain(err: &ffmpeg::Error) -> bool {
        matches!(
            err,
            ffmpeg::Error::Other { errno }
                if *errno == ffmpeg::ffi::EAGAIN || *errno == ffmpeg::ffi::EWOULDBLOCK
        )
    }

    /// Ensures the active packet/frame PTS time base matches `tb` for normalized vs raw packet input.
    #[inline]
    fn select_pts_time_base(&mut self, tb: ffmpeg::Rational, raw_mode: bool) {
        if self.active_pts_time_base != tb {
            self.active_pts_time_base = tb;
            self.decoder.set_packet_time_base(tb);
        }
        self.raw_packet_mode = raw_mode;
    }

    /// Builds an FFmpeg packet in microsecond (`1/1_000_000`) units for normalized packet submission.
    fn build_us_packet(
        data: &[u8],
        pts_us: i64,
        dts_us: Option<i64>,
        is_keyframe: bool,
    ) -> ffmpeg::Packet {
        let mut packet = ffmpeg::Packet::copy(data);
        if pts_us != ffmpeg::ffi::AV_NOPTS_VALUE {
            packet.set_pts(Some(pts_us));
        }
        if let Some(dts) = dts_us.filter(|&d| d != ffmpeg::ffi::AV_NOPTS_VALUE) {
            packet.set_dts(Some(dts));
        }
        if is_keyframe {
            packet.set_flags(ffmpeg::packet::Flags::KEY);
        }
        packet
    }

    /// Sends a compressed packet payload to the video decoder (PTS/DTS in milliseconds).
    ///
    /// Returns `Err(CodecError::Decoder(...))` if FFmpeg returns `EAGAIN` or a decode error.
    /// Empty (`0`-byte) payloads are safely ignored as a no-op so FFmpeg never enters spurious EOF.
    /// For non-dropping `EAGAIN` backpressure handling, prefer [`Self::try_send_packet`] or
    /// [`Self::send_packet_us`].
    pub fn send_packet(
        &mut self,
        data: &[u8],
        pts_ms: u64,
        dts_ms: Option<u64>,
        is_keyframe: bool,
    ) -> Result<(), CodecError> {
        if data.is_empty() {
            return Ok(());
        }
        let pts_us = (pts_ms as i64).saturating_mul(1000);
        let dts_us = dts_ms.map(|d| (d as i64).saturating_mul(1000));
        let packet = Self::build_us_packet(data, pts_us, dts_us, is_keyframe);
        self.select_pts_time_base(ffmpeg::Rational(1, 1_000_000), false);
        self.last_pts_ms = pts_ms;
        self.submit(&packet)
            .map_err(|e| CodecError::Decoder(format!("send_packet error: {e}")))
    }

    /// Attempts to send a compressed packet (PTS in milliseconds) without dropping on `EAGAIN`.
    ///
    /// Returns:
    /// - `Ok(true)` if FFmpeg accepted the packet (or if `data` is empty).
    /// - `Ok(false)` if FFmpeg returned `EAGAIN` (caller should drain decoded frames and retry the same packet).
    /// - `Err(...)` on fatal codec/stream error.
    pub fn try_send_packet(&mut self, data: &[u8], pts_ms: u64) -> Result<bool, CodecError> {
        self.try_send_packet_with_dts(data, pts_ms, None, false)
    }

    /// Attempts to send a compressed packet with optional DTS and keyframe flag without dropping on `EAGAIN`.
    pub fn try_send_packet_with_dts(
        &mut self,
        data: &[u8],
        pts_ms: u64,
        dts_ms: Option<u64>,
        is_keyframe: bool,
    ) -> Result<bool, CodecError> {
        if data.is_empty() {
            return Ok(true);
        }
        let pts_us = (pts_ms as i64).saturating_mul(1000);
        let dts_us = dts_ms.map(|d| (d as i64).saturating_mul(1000));
        let packet = Self::build_us_packet(data, pts_us, dts_us, is_keyframe);
        self.select_pts_time_base(ffmpeg::Rational(1, 1_000_000), false);

        match self.submit(&packet) {
            Ok(()) => {
                self.last_pts_ms = pts_ms;
                Ok(true)
            }
            Err(ref e) if Self::is_eagain(e) => Ok(false),
            Err(e) => Err(CodecError::Decoder(format!("try_send_packet error: {e}"))),
        }
    }

    /// Attempts to send a compressed packet with microsecond-precision PTS without dropping on `EAGAIN`.
    ///
    /// Returns `Ok(true)` if accepted by FFmpeg (or if `data` is empty), `Ok(false)` if FFmpeg returned `EAGAIN`.
    pub fn send_packet_us(&mut self, data: &[u8], pts_us: i64) -> Result<bool, CodecError> {
        if data.is_empty() {
            return Ok(true);
        }
        let packet = Self::build_us_packet(data, pts_us, None, false);
        self.select_pts_time_base(ffmpeg::Rational(1, 1_000_000), false);

        match self.submit(&packet) {
            Ok(()) => {
                if pts_us != ffmpeg::ffi::AV_NOPTS_VALUE {
                    self.last_pts_ms = (pts_us.max(0) / 1000) as u64;
                }
                Ok(true)
            }
            Err(ref e) if Self::is_eagain(e) => Ok(false),
            Err(e) => Err(CodecError::Decoder(format!("send_packet_us error: {e}"))),
        }
    }

    /// Sends raw FFmpeg packet to the video decoder using the configured `stream_time_base`.
    /// Empty (`0`-byte) packets are skipped as a no-op so FFmpeg never enters spurious EOF.
    pub fn send_raw_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), CodecError> {
        if packet.size() == 0 || packet.data().is_none_or(|d| d.is_empty()) {
            return Ok(());
        }
        let tb = self.stream_time_base;
        self.select_pts_time_base(tb, true);
        if let Some(pts) = packet.pts().filter(|&p| p != ffmpeg::ffi::AV_NOPTS_VALUE) {
            self.last_pts_ms = self.raw_pts_to_ms(pts);
        }
        self.submit(packet)
            .map_err(|e| CodecError::Decoder(format!("send_raw_packet error: {e}")))
    }

    /// Attempts to send a raw FFmpeg packet without dropping on `EAGAIN`.
    /// Empty (`0`-byte) packets are skipped as a no-op returning `Ok(true)`.
    pub fn try_send_raw_packet(&mut self, packet: &ffmpeg::Packet) -> Result<bool, CodecError> {
        if packet.size() == 0 || packet.data().is_none_or(|d| d.is_empty()) {
            return Ok(true);
        }
        let tb = self.stream_time_base;
        self.select_pts_time_base(tb, true);
        match self.submit(packet) {
            Ok(()) => {
                if let Some(pts) = packet.pts().filter(|&p| p != ffmpeg::ffi::AV_NOPTS_VALUE) {
                    self.last_pts_ms = self.raw_pts_to_ms(pts);
                }
                Ok(true)
            }
            Err(ref e) if Self::is_eagain(e) => Ok(false),
            Err(e) => Err(CodecError::Decoder(format!("try_send_raw_packet error: {e}"))),
        }
    }

    /// Signals end-of-stream to the decoder so buffered frames can be drained.
    pub fn send_eof(&mut self) -> Result<(), CodecError> {
        self.pump_replay();
        self.decoder
            .send_eof()
            .map_err(|e| CodecError::Decoder(format!("send_eof error: {e}")))
    }

    /// Converts a raw PTS value in `active_pts_time_base` to normalized milliseconds.
    #[inline]
    fn raw_pts_to_ms(&self, raw_pts: i64) -> u64 {
        if raw_pts == ffmpeg::ffi::AV_NOPTS_VALUE {
            return self.last_emitted_pts_ms;
        }
        let tb = self.active_pts_time_base;
        let num = tb.numerator() as i128;
        let den = tb.denominator() as i128;
        let mut pts_us = if num > 0 && den > 0 {
            (raw_pts as i128 * num * 1_000_000) / den
        } else {
            raw_pts as i128 * 1000
        };
        if self.raw_packet_mode {
            pts_us -= self.stream_start_time_us as i128;
        }
        (pts_us.max(0) / 1000).min(u64::MAX as i128) as u64
    }

    /// Extracts presentation timestamp in milliseconds from a decoded frame using
    /// `best_effort_timestamp` (`decoded.timestamp()`) first to avoid B-frame PTS oscillation.
    ///
    /// When a decoded frame lacks both `best_effort_timestamp` and `pts` (`AV_NOPTS_VALUE`),
    /// synthesizes a monotonic fallback PTS from frame duration / inferred FPS without allocating.
    #[inline]
    fn extract_frame_pts_ms(&mut self, decoded: &ffmpeg::util::frame::Video) -> u64 {
        // SAFETY: `decoded.as_ptr()` points to a valid `AVFrame` owned by `decoded`.
        let raw_dur = unsafe {
            let ptr = decoded.as_ptr();
            if !ptr.is_null() { (*ptr).duration } else { 0 }
        };
        let mut had_explicit_dur = false;
        if raw_dur > 0 {
            let tb = self.active_pts_time_base;
            let num = tb.numerator() as i128;
            let den = tb.denominator() as i128;
            let dur_ms = if num > 0 && den > 0 {
                ((raw_dur as i128 * num * 1000) / den).clamp(1, 10_000) as u64
            } else {
                (raw_dur as u64).clamp(1, 10_000)
            };
            self.fallback_frame_duration_ms = dur_ms;
            had_explicit_dur = true;
        }

        let valid_raw = decoded
            .timestamp()
            .filter(|&t| t != ffmpeg::ffi::AV_NOPTS_VALUE)
            .or_else(|| decoded.pts().filter(|&t| t != ffmpeg::ffi::AV_NOPTS_VALUE));

        let pts_ms = match valid_raw {
            Some(raw_pts) => {
                let resolved = self.raw_pts_to_ms(raw_pts);
                if !had_explicit_dur && self.has_emitted_frame && resolved > self.last_emitted_pts_ms
                {
                    let delta = resolved - self.last_emitted_pts_ms;
                    if delta <= 1000 {
                        self.fallback_frame_duration_ms = delta;
                    }
                }
                resolved
            }
            None => {
                if !self.has_emitted_frame {
                    self.last_pts_ms
                } else {
                    let step = self.fallback_frame_duration_ms.max(1);
                    self.last_emitted_pts_ms.saturating_add(step)
                }
            }
        };

        self.last_emitted_pts_ms = pts_ms;
        self.has_emitted_frame = true;
        self.last_pts_ms = pts_ms;
        pts_ms
    }

    /// Receives the next decoded video frame mapped into memory-aligned `VideoFrameYUV420p`.
    pub fn receive_frame(&mut self) -> Result<Option<VideoFrameYUV420p>, CodecError> {
        let mut decoded = ffmpeg::util::frame::Video::empty();
        match self.receive_raw_decoded(&mut decoded) {
            Ok(()) => {
                let pts_ms = self.extract_frame_pts_ms(&decoded);
                self.last_pts_ms = pts_ms;
                if hwaccel::is_hw_surface_pixel_format(decoded.format()) {
                    match self.transfer_hw_into_staging(&decoded) {
                        Ok(sw) => {
                            let res = self.map_frame_to_yuv420p(&sw, pts_ms);
                            self.sw_transfer_frame = Some(sw);
                            Ok(Some(res?))
                        }
                        Err(code) => {
                            let _ = self.fall_back(HwFallbackReason::TransferFailed { code });
                            Ok(None)
                        }
                    }
                } else {
                    let frame = self.map_frame_to_yuv420p(&decoded, pts_ms)?;
                    Ok(Some(frame))
                }
            }
            Err(ref e) if Self::is_eagain(e) => Ok(None),
            Err(ffmpeg::Error::Eof) => Ok(None),
            Err(e) => Err(CodecError::Decoder(format!("receive_frame error: {e}"))),
        }
    }

    /// Receives the next decoded video frame converted directly to packed `VideoFrameRGBA` via cached `sws_scale`.
    pub fn receive_frame_rgba(&mut self) -> Result<Option<VideoFrameRGBA>, CodecError> {
        self.receive_rgba_internal(None, None, 0)
    }

    /// Receives the next decoded video frame directly into a pooled `VideoFrameRGBA` tagged with `generation`.
    pub fn receive_frame_rgba_pooled(
        &mut self,
        pool: &RgbaFramePool,
        generation: u64,
    ) -> Result<Option<VideoFrameRGBA>, CodecError> {
        self.receive_rgba_internal(None, Some(pool), generation)
    }

    /// Receives the next decoded video frame, discarding preroll frames before `min_pts_ms` without
    /// performing expensive pixel format or color space conversions.
    pub fn receive_preroll_or_rgba(
        &mut self,
        min_pts_ms: Option<u64>,
    ) -> Result<Option<VideoFrameRGBA>, CodecError> {
        self.receive_rgba_internal(min_pts_ms, None, 0)
    }

    /// Receives the next decoded video frame directly into a pooled `VideoFrameRGBA` tagged with `generation`,
    /// discarding preroll frames before `min_pts_ms` without performing pixel format conversion.
    pub fn receive_preroll_or_rgba_pooled(
        &mut self,
        min_pts_ms: u64,
        pool: &RgbaFramePool,
        generation: u64,
    ) -> Result<Option<VideoFrameRGBA>, CodecError> {
        self.receive_rgba_internal(Some(min_pts_ms), Some(pool), generation)
    }

    /// Shared drain/preroll/direct-RGBA conversion loop.
    fn receive_rgba_internal(
        &mut self,
        min_pts_ms: Option<u64>,
        pool: Option<&RgbaFramePool>,
        generation: u64,
    ) -> Result<Option<VideoFrameRGBA>, CodecError> {
        let mut decoded = ffmpeg::util::frame::Video::empty();
        loop {
            match self.receive_raw_decoded(&mut decoded) {
                Ok(()) => {
                    let pts_ms = self.extract_frame_pts_ms(&decoded);
                    self.last_pts_ms = pts_ms;
                    if let Some(min_pts) = min_pts_ms {
                        if pts_ms + 15 < min_pts {
                            // Frame is before seek target: skip expensive GPU readback and pixel conversion.
                            continue;
                        }
                    }
                    if hwaccel::is_hw_surface_pixel_format(decoded.format()) {
                        match self.transfer_hw_into_staging(&decoded) {
                            Ok(sw) => {
                                let res = self.scale_frame_to_rgba(&sw, pts_ms, pool, generation);
                                self.sw_transfer_frame = Some(sw);
                                return Ok(Some(res?));
                            }
                            Err(code) => {
                                let _ = self.fall_back(HwFallbackReason::TransferFailed { code });
                                return Ok(None);
                            }
                        }
                    }
                    let rgba = self.scale_frame_to_rgba(&decoded, pts_ms, pool, generation)?;
                    return Ok(Some(rgba));
                }
                Err(ref e) if Self::is_eagain(e) => return Ok(None),
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(e) => return Err(CodecError::Decoder(format!("receive_frame error: {e}"))),
            }
        }
    }

    /// Scales a decoded FFmpeg video frame directly into a packed `VideoFrameRGBA` (zero YUV420p copy).
    fn scale_frame_to_rgba(
        &mut self,
        decoded: &ffmpeg::util::frame::Video,
        pts_ms: u64,
        pool: Option<&RgbaFramePool>,
        generation: u64,
    ) -> Result<VideoFrameRGBA, CodecError> {
        let width = decoded.width();
        let height = decoded.height();
        let mut rgba = match pool {
            Some(p) => p.acquire(width, height, pts_ms, generation),
            None => VideoFrameRGBA::new_uninit_zeroed(width, height, pts_ms)
                .with_generation(generation),
        };

        if width == 0 || height == 0 {
            return Ok(rgba);
        }

        let src_fmt = decoded.format();
        if src_fmt == ffmpeg::format::Pixel::None {
            return Err(CodecError::Decoder(
                "decoded video frame has Pixel::None format".into(),
            ));
        }
        if rgba.stride > std::os::raw::c_int::MAX as usize
            || height as usize > std::os::raw::c_int::MAX as usize
            || rgba.data.len() < rgba.stride.saturating_mul(height as usize)
        {
            return Err(CodecError::Decoder(format!(
                "invalid RGBA destination geometry {width}x{height} (stride {})",
                rgba.stride
            )));
        }

        // SAFETY: `decoded.as_ptr()` points to the active `AVFrame`; we verify the primary plane
        // pointer and linesize are non-null/non-zero before handing it to `sws_scale`.
        let src_valid = unsafe {
            let src_av = decoded.as_ptr();
            !src_av.is_null() && !(*src_av).data[0].is_null() && (*src_av).linesize[0] != 0
        };
        if !src_valid {
            return Err(CodecError::Decoder(
                "decoded video frame has unallocated plane buffer or zero stride".into(),
            ));
        }

        let src_space = decoded.color_space();
        let src_range_enum = decoded.color_range();
        let key = RgbaScalerKey {
            width,
            height,
            pixel_format: src_fmt,
            color_space: src_space,
            color_range: src_range_enum,
            color_standard: self.color_standard,
        };
        let needs_new = match &self.rgba_scaler {
            Some((cached_key, _)) => *cached_key != key,
            None => true,
        };
        if needs_new {
            let mut ctx = ScalerContext::get(
                src_fmt,
                width,
                height,
                ffmpeg::format::Pixel::RGBA,
                width,
                height,
                Flags::BILINEAR,
            )
            .map_err(|e| CodecError::Decoder(format!("rgba swscale init failed: {e}")))?;

            let cs = match src_space {
                ffmpeg::color::Space::BT709 => ffmpeg::ffi::SWS_CS_ITU709,
                ffmpeg::color::Space::BT2020NCL | ffmpeg::color::Space::BT2020CL => {
                    ffmpeg::ffi::SWS_CS_BT2020
                }
                ffmpeg::color::Space::BT470BG
                | ffmpeg::color::Space::SMPTE170M
                | ffmpeg::color::Space::SMPTE240M => ffmpeg::ffi::SWS_CS_ITU601,
                _ => {
                    if self.color_standard == ColorStandard::Bt709 || height >= 720 {
                        ffmpeg::ffi::SWS_CS_ITU709
                    } else {
                        ffmpeg::ffi::SWS_CS_ITU601
                    }
                }
            };
            let src_range = std::os::raw::c_int::from(
                src_range_enum == ffmpeg::color::Range::JPEG
                    || src_fmt == ffmpeg::format::Pixel::YUVJ420P
                    || src_fmt == ffmpeg::format::Pixel::YUVJ422P
                    || src_fmt == ffmpeg::format::Pixel::YUVJ444P,
            );
            // SAFETY: `ctx.as_mut_ptr()` is a valid initialized SwsContext; `sws_getCoefficients`
            // returns static coefficient tables for valid SWS_CS_* constants.
            unsafe {
                let inv_table = ffmpeg::ffi::sws_getCoefficients(cs as std::os::raw::c_int);
                let dst_table = ffmpeg::ffi::sws_getCoefficients(ffmpeg::ffi::SWS_CS_DEFAULT as std::os::raw::c_int);
                if !inv_table.is_null() && !dst_table.is_null() {
                    let _ = ffmpeg::ffi::sws_setColorspaceDetails(
                        ctx.as_mut_ptr(),
                        inv_table,
                        src_range,
                        dst_table,
                        1,
                        0,
                        1 << 16,
                        1 << 16,
                    );
                }
            }

            self.rgba_scaler = Some((key, ctx));
        }

        let (_, scaler_ctx) = self.rgba_scaler.as_mut().expect("rgba_scaler initialized");
        let dst_stride = rgba.stride as std::os::raw::c_int;
        let dst_ptr = rgba.data.as_mut_slice().as_mut_ptr();
        let mut dst_slices = [
            dst_ptr,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ];
        let mut dst_strides = [dst_stride, 0, 0, 0];

        // SAFETY:
        // - `scaler_ctx.as_mut_ptr()` is a valid SwsContext configured for `(src_fmt, width, height) -> (RGBA, width, height)`.
        // - `decoded.as_ptr()` was validated non-null with allocated plane data covering `width x height`.
        // - `dst_slices[0]` points to `rgba.data` which was verified to have at least `rgba.stride * height` writable bytes.
        let scaled_h = unsafe {
            let src_av = decoded.as_ptr();
            ffmpeg::ffi::sws_scale(
                scaler_ctx.as_mut_ptr(),
                (*src_av).data.as_ptr() as *const *const u8,
                (*src_av).linesize.as_ptr() as *const std::os::raw::c_int,
                0,
                height as std::os::raw::c_int,
                dst_slices.as_mut_ptr(),
                dst_strides.as_mut_ptr(),
            )
        };
        if scaled_h <= 0 {
            return Err(CodecError::Decoder(format!(
                "direct RGBA sws_scale failed with height {scaled_h}"
            )));
        }

        Ok(rgba)
    }

    /// Decodes a packet and returns a reconstructed `VideoFrameYUV420p` if ready.
    pub fn decode_packet(
        &mut self,
        data: &[u8],
        pts_ms: u64,
    ) -> Result<Option<VideoFrameYUV420p>, CodecError> {
        self.send_packet(data, pts_ms, None, false)?;
        self.receive_frame()
    }

    /// Decodes a packet and returns a reconstructed `VideoFrameRGBA` if ready.
    pub fn decode_packet_rgba(
        &mut self,
        data: &[u8],
        pts_ms: u64,
    ) -> Result<Option<VideoFrameRGBA>, CodecError> {
        self.send_packet(data, pts_ms, None, false)?;
        self.receive_frame_rgba()
    }

    /// Drains all buffered frames from the decoder at end-of-stream.
    pub fn drain(&mut self) -> Result<Vec<VideoFrameYUV420p>, CodecError> {
        self.send_eof()?;
        let mut frames = Vec::new();
        while let Some(frame) = self.receive_frame()? {
            frames.push(frame);
        }
        Ok(frames)
    }

    /// Flushes internal decoder buffers (call immediately after random-access seek).
    ///
    /// Preserves cached stateless `swscale` contexts (`rgba_scaler`, `scaler`) across seeks
    /// so scrubbing does not rebuild scaling tables on every seek step; geometry, pixel-format,
    /// or colorimetry changes automatically invalidate the keyed cache.
    pub fn flush(&mut self) {
        self.pending_replay.clear();
        if let Some(hw) = self.hw.as_mut() {
            // Pre-seek packets are obsolete; avcodec_flush_buffers also recycles hw surfaces.
            hw.probation.clear();
        }
        self.decoder.flush();
        self.last_pts_ms = 0;
        self.has_emitted_frame = false;
        self.last_emitted_pts_ms = 0;
    }

    /// Visible width in pixels.
    pub fn width(&self) -> u32 {
        self.decoder.width()
    }

    /// Visible height in pixels.
    pub fn height(&self) -> u32 {
        self.decoder.height()
    }

    /// Active color standard.
    pub fn color_standard(&self) -> ColorStandard {
        self.color_standard
    }

    /// Sets explicit color standard.
    pub fn set_color_standard(&mut self, standard: ColorStandard) {
        self.color_standard = standard;
    }

    /// Infers fallback per-frame duration in milliseconds from decoder frame rate (default 33 ms).
    fn infer_frame_duration_ms(decoder: &ffmpeg::decoder::Video) -> u64 {
        if let Some(r) = decoder.frame_rate() {
            if r.numerator() > 0 && r.denominator() > 0 {
                return ((r.denominator() as i128 * 1000) / r.numerator() as i128)
                    .clamp(1, 10_000) as u64;
            }
        }
        33
    }

    /// Returns `true` if `required_planes` of `frame` all have non-null data pointers and strictly
    /// positive `linesize` values suitable for direct row-by-row slice copies.
    #[inline]
    fn frame_has_valid_positive_strides(
        frame: &ffmpeg::util::frame::Video,
        required_planes: usize,
    ) -> bool {
        // SAFETY: `frame.as_ptr()` points to an `AVFrame` owned by `frame`; we only inspect the
        // fixed 4-plane metadata arrays `data` and `linesize` with `p < 4`.
        unsafe {
            let raw = frame.as_ptr();
            if raw.is_null() {
                return false;
            }
            for p in 0..required_planes.min(4) {
                if (*raw).data[p].is_null() || (*raw).linesize[p] <= 0 {
                    return false;
                }
            }
            true
        }
    }

    /// Bounds-checked, zero-allocation row-by-row plane copy that zeros any destination stride
    /// padding and guards against corrupt or mismatched mid-stream strides.
    #[inline]
    fn copy_plane_checked(
        src_plane: &[u8],
        src_stride: usize,
        dst_plane: &mut [u8],
        dst_stride: usize,
        row_bytes: usize,
        rows: usize,
    ) -> Result<(), CodecError> {
        if rows == 0 || row_bytes == 0 {
            return Ok(());
        }
        if src_stride < row_bytes || dst_stride < row_bytes {
            return Err(CodecError::Decoder(format!(
                "plane stride mismatch: src_stride={src_stride}, dst_stride={dst_stride}, row_bytes={row_bytes}"
            )));
        }
        let needed_src = (rows - 1)
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or_else(|| CodecError::Decoder("source plane size overflow".into()))?;
        let needed_dst = rows
            .checked_mul(dst_stride)
            .ok_or_else(|| CodecError::Decoder("destination plane size overflow".into()))?;
        if src_plane.len() < needed_src || dst_plane.len() < needed_dst {
            return Err(CodecError::Decoder(format!(
                "plane buffer underflow: src={} (need {needed_src}), dst={} (need {needed_dst})",
                src_plane.len(),
                dst_plane.len()
            )));
        }

        for r in 0..rows {
            let s_start = r * src_stride;
            let d_start = r * dst_stride;
            dst_plane[d_start..d_start + row_bytes]
                .copy_from_slice(&src_plane[s_start..s_start + row_bytes]);
            if dst_stride > row_bytes {
                dst_plane[d_start + row_bytes..d_start + dst_stride].fill(0);
            }
        }
        Ok(())
    }

    /// Infers color standard from decoder context color space, falling back to ITU-R 709 for HD.
    fn infer_color_standard(decoder: &ffmpeg::decoder::Video) -> ColorStandard {
        match decoder.color_space() {
            ffmpeg::color::Space::BT709 => ColorStandard::Bt709,
            ffmpeg::color::Space::BT470BG
            | ffmpeg::color::Space::SMPTE170M
            | ffmpeg::color::Space::SMPTE240M => ColorStandard::Bt601,
            _ => {
                if decoder.height() >= 720 {
                    ColorStandard::Bt709
                } else {
                    ColorStandard::Bt601
                }
            }
        }
    }

    /// Maps an FFmpeg decoded video frame into in-tree `VideoFrameYUV420p`
    /// strictly enforcing:
    /// - 64-byte aligned planar heap buffers (`y_plane`, `u_plane`, `v_plane`).
    /// - 16-byte aligned row strides (`(width + 15) & !15`).
    /// - +16B SIMD tail padding at the end of each plane buffer.
    pub fn map_frame_to_yuv420p(
        &mut self,
        src: &ffmpeg::util::frame::Video,
        pts_ms: u64,
    ) -> Result<VideoFrameYUV420p, CodecError> {
        let width = src.width();
        let height = src.height();
        if width == 0 || height == 0 {
            return Ok(VideoFrameYUV420p::new(width, height, pts_ms));
        }
        let src_fmt = src.format();
        if src_fmt == ffmpeg::format::Pixel::None {
            return Err(CodecError::Decoder(
                "cannot map Pixel::None video frame to YUV420p".into(),
            ));
        }

        let direct_yuv420p = (src_fmt == ffmpeg::format::Pixel::YUV420P
            || src_fmt == ffmpeg::format::Pixel::YUVJ420P)
            && Self::frame_has_valid_positive_strides(src, 3);

        let yuv_src = if direct_yuv420p {
            src
        } else {
            // Lazy format conversion via swscale if source is NV12, P010, RGB, negative-stride, etc.
            let dst_pix = ffmpeg::format::Pixel::YUV420P;
            let needs_new_scaler = self.scaler.is_none()
                || self.last_scaler_format != Some(src_fmt)
                || self.last_scaler_dst_format != Some(dst_pix)
                || self.last_scaler_width != width
                || self.last_scaler_height != height;

            if needs_new_scaler {
                let s = ScalerContext::get(
                    src_fmt,
                    width,
                    height,
                    dst_pix,
                    width,
                    height,
                    Flags::BILINEAR,
                ).map_err(|e| CodecError::Decoder(format!("swscale context initialization failed: {e}")))?;
                self.scaler = Some(s);
                self.last_scaler_format = Some(src_fmt);
                self.last_scaler_dst_format = Some(dst_pix);
                self.last_scaler_width = width;
                self.last_scaler_height = height;
                self.intermediate_frame = ffmpeg::util::frame::Video::empty();
            } else if self.intermediate_frame.width() != width
                || self.intermediate_frame.height() != height
                || self.intermediate_frame.format() != dst_pix
            {
                self.intermediate_frame = ffmpeg::util::frame::Video::empty();
            }
            let s = self.scaler.as_mut().unwrap();
            s.run(src, &mut self.intermediate_frame)
                .map_err(|e| CodecError::Decoder(format!("swscale frame conversion failed: {e}")))?;
            &self.intermediate_frame
        };

        let mut out = VideoFrameYUV420p::new(width, height, pts_ms);

        let w_usize = width as usize;
        let h_usize = height as usize;
        let chroma_w = w_usize.div_ceil(2);
        let chroma_h = h_usize.div_ceil(2);

        Self::copy_plane_checked(
            yuv_src.data(0),
            yuv_src.stride(0),
            out.y_plane.as_mut_slice(),
            out.stride_y,
            w_usize,
            h_usize,
        )?;
        let y_cap = out.y_plane.len();
        if y_cap >= 16 {
            out.y_plane.as_mut_slice()[y_cap - 16..y_cap].fill(0);
        }

        Self::copy_plane_checked(
            yuv_src.data(1),
            yuv_src.stride(1),
            out.u_plane.as_mut_slice(),
            out.stride_u,
            chroma_w,
            chroma_h,
        )?;
        let u_cap = out.u_plane.len();
        if u_cap >= 16 {
            out.u_plane.as_mut_slice()[u_cap - 16..u_cap].fill(0);
        }

        Self::copy_plane_checked(
            yuv_src.data(2),
            yuv_src.stride(2),
            out.v_plane.as_mut_slice(),
            out.stride_v,
            chroma_w,
            chroma_h,
        )?;
        let v_cap = out.v_plane.len();
        if v_cap >= 16 {
            out.v_plane.as_mut_slice()[v_cap - 16..v_cap].fill(0);
        }

        Ok(out)
    }

    /// Extracts complete colorimetry and HDR transfer metadata from a decoded FFmpeg video frame.
    ///
    /// Designed for Wave 2 GPU YUV-to-RGB + HDR tone-mapping shaders so color space, quantization
    /// range, transfer function (SDR/PQ/HLG), primaries, and bit depth travel with each frame.
    pub fn extract_colorimetry(&self, frame: &ffmpeg::util::frame::Video) -> VideoColorimetry {
        self.extract_colorimetry_for_format(frame, frame.format())
    }

    /// Extracts complete colorimetry and HDR metadata from `frame`, resolving bit depth and
    /// full-range JPEG-YUV heuristics using `effective_fmt` (allowing hardware frames to inspect
    /// their target software transfer format such as `NV12` / `P010LE`).
    fn extract_colorimetry_for_format(
        &self,
        frame: &ffmpeg::util::frame::Video,
        effective_fmt: ffmpeg::format::Pixel,
    ) -> VideoColorimetry {
        let color_space = match frame.color_space() {
            ffmpeg::color::Space::BT709 => VideoColorSpace::Bt709,
            ffmpeg::color::Space::BT2020NCL => VideoColorSpace::Bt2020Ncl,
            ffmpeg::color::Space::BT2020CL => VideoColorSpace::Bt2020Cl,
            ffmpeg::color::Space::BT470BG
            | ffmpeg::color::Space::SMPTE170M
            | ffmpeg::color::Space::SMPTE240M => VideoColorSpace::Bt601,
            _ => match self.color_standard {
                ColorStandard::Bt709 => VideoColorSpace::Bt709,
                ColorStandard::Bt601 => VideoColorSpace::Bt601,
            },
        };

        let color_range = match frame.color_range() {
            ffmpeg::color::Range::JPEG => VideoColorRange::Full,
            ffmpeg::color::Range::MPEG => VideoColorRange::Limited,
            _ => {
                if matches!(
                    effective_fmt,
                    ffmpeg::format::Pixel::YUVJ420P
                        | ffmpeg::format::Pixel::YUVJ422P
                        | ffmpeg::format::Pixel::YUVJ444P
                ) {
                    VideoColorRange::Full
                } else {
                    VideoColorRange::Limited
                }
            }
        };

        // SAFETY: `frame.as_ptr()` returns a valid `AVFrame` owned by `frame`,
        // `av_pix_fmt_desc_get` returns a static descriptor pointer (or NULL) for the pixel format,
        // and `av_frame_get_side_data` returns either NULL or a valid `AVFrameSideData` whose byte
        // slice (`data`, `size`) is bounds-checked before unaligned struct read.
        let (transfer, primaries, bit_depth, max_cll_nits, mastering_max_nits) = unsafe {
            let raw = frame.as_ptr();
            let trc = match (*raw).color_trc {
                ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084 => {
                    VideoTransferFunction::Pq
                }
                ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67 => {
                    VideoTransferFunction::Hlg
                }
                ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_LINEAR => {
                    VideoTransferFunction::Linear
                }
                ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED => {
                    VideoTransferFunction::Unspecified
                }
                _ => VideoTransferFunction::Sdr,
            };
            let prim = match (*raw).color_primaries {
                ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT709 => VideoColorPrimaries::Bt709,
                ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT470BG => VideoColorPrimaries::Bt601Pal,
                ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_SMPTE170M
                | ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_SMPTE240M => {
                    VideoColorPrimaries::Bt601Ntsc
                }
                ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT2020 => VideoColorPrimaries::Bt2020,
                ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_SMPTE432 => VideoColorPrimaries::DisplayP3,
                _ => VideoColorPrimaries::Unspecified,
            };
            let desc = ffmpeg::ffi::av_pix_fmt_desc_get(effective_fmt.into());
            let depth = if !desc.is_null() && (*desc).nb_components > 0 && (*desc).comp[0].depth > 0
            {
                (*desc).comp[0].depth.clamp(8, 16) as u8
            } else {
                8
            };

            let mut max_cll: Option<f32> = None;
            let cll_sd = ffmpeg::ffi::av_frame_get_side_data(
                raw,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
            );
            if !cll_sd.is_null()
                && !(*cll_sd).data.is_null()
                && (*cll_sd).size >= std::mem::size_of::<AvContentLightMetadata>()
            {
                let cll =
                    std::ptr::read_unaligned((*cll_sd).data as *const AvContentLightMetadata);
                if cll.max_cll > 0 {
                    max_cll = Some(cll.max_cll as f32);
                }
            }

            let mut mastering_max: Option<f32> = None;
            let mdcv_sd = ffmpeg::ffi::av_frame_get_side_data(
                raw,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
            );
            if !mdcv_sd.is_null()
                && !(*mdcv_sd).data.is_null()
                && (*mdcv_sd).size >= std::mem::size_of::<AvMasteringDisplayMetadata>()
            {
                let mdcv =
                    std::ptr::read_unaligned((*mdcv_sd).data as *const AvMasteringDisplayMetadata);
                if mdcv.has_luminance != 0
                    && mdcv.max_luminance.den > 0
                    && mdcv.max_luminance.num > 0
                {
                    let nits = (mdcv.max_luminance.num as f64) / (mdcv.max_luminance.den as f64);
                    if nits.is_finite() && nits > 0.0 {
                        mastering_max = Some(nits as f32);
                    }
                }
            }

            (trc, prim, depth, max_cll, mastering_max)
        };

        VideoColorimetry {
            color_space,
            color_range,
            transfer,
            primaries,
            bit_depth,
            max_cll_nits,
            mastering_max_nits,
        }
    }

    /// Maps a decoded FFmpeg video frame into a GPU-ready planar/bi-planar [`VideoFramePlanar`]
    /// (`Yuv420p8`, `Nv12`, or `P010Le`) along with its full [`VideoColorimetry`].
    ///
    /// - `YUV420P` / `YUVJ420P` -> direct zero-swscale copy into [`PlanarPixelFormat::Yuv420p8`].
    /// - `NV12` -> direct zero-swscale copy into [`PlanarPixelFormat::Nv12`].
    /// - `P010LE` -> direct zero-swscale copy into [`PlanarPixelFormat::P010Le`].
    /// - Other 10-bit+ formats -> swscale to `P010LE` preserving 10-bit HDR precision.
    /// - Other 8-bit formats -> swscale to `YUV420P`.
    pub fn map_frame_to_planar(
        &mut self,
        src: &ffmpeg::util::frame::Video,
        pts_ms: u64,
        generation: u64,
    ) -> Result<VideoFramePlanar, CodecError> {
        self.map_frame_to_planar_internal(src, pts_ms, generation, None)
    }

    /// Like [`Self::map_frame_to_planar`], but acquires backing plane buffers from `pool`
    /// so planar GPU playback runs with zero per-frame plane allocations.
    pub fn map_frame_to_planar_pooled(
        &mut self,
        src: &ffmpeg::util::frame::Video,
        pts_ms: u64,
        generation: u64,
        pool: &PlanarFramePool,
    ) -> Result<VideoFramePlanar, CodecError> {
        self.map_frame_to_planar_internal(src, pts_ms, generation, Some(pool))
    }

    /// Fast direct conversion from 10-bit tri-planar `YUV420P10LE` (LSB-aligned 10-bit samples in
    /// little-endian `u16` across Y, U, V planes) into bi-planar `P010LE` (MSB-aligned 10-bit
    /// samples `sample << 6` in little-endian `u16` across Y and interleaved UV planes), completely
    /// bypassing CPU `swscale` for 10-bit software HEVC/AV1 decoding.
    fn convert_yuv420p10le_to_p010le(
        src: &ffmpeg::util::frame::Video,
        out: &mut VideoFramePlanar,
    ) -> Result<(), CodecError> {
        let w = out.width as usize;
        let h = out.height as usize;
        let chroma_w = w.div_ceil(2);
        let chroma_h = h.div_ceil(2);

        let src_y = src.data(0);
        let src_y_stride = src.stride(0);
        let src_u = src.data(1);
        let src_u_stride = src.stride(1);
        let src_v = src.data(2);
        let src_v_stride = src.stride(2);

        let y_row_bytes = w
            .checked_mul(2)
            .ok_or_else(|| CodecError::Decoder("YUV420P10LE Y row byte overflow".into()))?;
        let uv_src_row_bytes = chroma_w
            .checked_mul(2)
            .ok_or_else(|| CodecError::Decoder("YUV420P10LE chroma row byte overflow".into()))?;
        let uv_dst_row_bytes = chroma_w
            .checked_mul(4)
            .ok_or_else(|| CodecError::Decoder("P010LE UV row byte overflow".into()))?;

        if src_y_stride < y_row_bytes
            || out.stride_y < y_row_bytes
            || src_u_stride < uv_src_row_bytes
            || src_v_stride < uv_src_row_bytes
            || out.stride_uv < uv_dst_row_bytes
        {
            return Err(CodecError::Decoder(
                "YUV420P10LE -> P010LE plane stride mismatch".into(),
            ));
        }

        if h > 0 {
            let needed_src_y = (h - 1)
                .checked_mul(src_y_stride)
                .and_then(|v| v.checked_add(y_row_bytes))
                .ok_or_else(|| CodecError::Decoder("YUV420P10LE Y plane size overflow".into()))?;
            let needed_dst_y = h
                .checked_mul(out.stride_y)
                .ok_or_else(|| CodecError::Decoder("P010LE Y plane size overflow".into()))?;
            let dst_y = out.y_plane.as_mut_slice();
            if src_y.len() < needed_src_y || dst_y.len() < needed_dst_y {
                return Err(CodecError::Decoder(
                    "YUV420P10LE -> P010LE Y plane buffer underflow".into(),
                ));
            }
            for r in 0..h {
                let s_row = &src_y[r * src_y_stride..r * src_y_stride + y_row_bytes];
                let d_start = r * out.stride_y;
                let d_row = &mut dst_y[d_start..d_start + y_row_bytes];
                let (s_chunks, _) = s_row.as_chunks::<2>();
                let (d_chunks, _) = d_row.as_chunks_mut::<2>();
                for (s_px, d_px) in s_chunks.iter().zip(d_chunks.iter_mut()) {
                    let v = u16::from_le_bytes(*s_px) << 6;
                    *d_px = v.to_le_bytes();
                }
                if out.stride_y > y_row_bytes {
                    dst_y[d_start + y_row_bytes..d_start + out.stride_y].fill(0);
                }
            }
        }

        if chroma_h > 0 {
            let needed_src_u = (chroma_h - 1)
                .checked_mul(src_u_stride)
                .and_then(|v| v.checked_add(uv_src_row_bytes))
                .ok_or_else(|| CodecError::Decoder("YUV420P10LE U plane size overflow".into()))?;
            let needed_src_v = (chroma_h - 1)
                .checked_mul(src_v_stride)
                .and_then(|v| v.checked_add(uv_src_row_bytes))
                .ok_or_else(|| CodecError::Decoder("YUV420P10LE V plane size overflow".into()))?;
            let needed_dst_uv = chroma_h
                .checked_mul(out.stride_uv)
                .ok_or_else(|| CodecError::Decoder("P010LE UV plane size overflow".into()))?;
            let dst_uv = out.uv_plane.as_mut_slice();
            if src_u.len() < needed_src_u
                || src_v.len() < needed_src_v
                || dst_uv.len() < needed_dst_uv
            {
                return Err(CodecError::Decoder(
                    "YUV420P10LE -> P010LE chroma plane buffer underflow".into(),
                ));
            }
            for r in 0..chroma_h {
                let u_row = &src_u[r * src_u_stride..r * src_u_stride + uv_src_row_bytes];
                let v_row = &src_v[r * src_v_stride..r * src_v_stride + uv_src_row_bytes];
                let d_start = r * out.stride_uv;
                let d_row = &mut dst_uv[d_start..d_start + uv_dst_row_bytes];
                let (u_chunks, _) = u_row.as_chunks::<2>();
                let (v_chunks, _) = v_row.as_chunks::<2>();
                let (d_chunks, _) = d_row.as_chunks_mut::<4>();
                for ((u_px, v_px), d_pair) in u_chunks
                    .iter()
                    .zip(v_chunks.iter())
                    .zip(d_chunks.iter_mut())
                {
                    let u_val = (u16::from_le_bytes(*u_px) << 6).to_le_bytes();
                    let v_val = (u16::from_le_bytes(*v_px) << 6).to_le_bytes();
                    *d_pair = [u_val[0], u_val[1], v_val[0], v_val[1]];
                }
                if out.stride_uv > uv_dst_row_bytes {
                    dst_uv[d_start + uv_dst_row_bytes..d_start + out.stride_uv].fill(0);
                }
            }
        }

        Ok(())
    }

    /// Shared implementation for pooled and unpooled planar frame mapping.
    fn map_frame_to_planar_internal(
        &mut self,
        src: &ffmpeg::util::frame::Video,
        pts_ms: u64,
        generation: u64,
        pool: Option<&PlanarFramePool>,
    ) -> Result<VideoFramePlanar, CodecError> {
        let width = src.width();
        let height = src.height();
        let colorimetry = self.extract_colorimetry(src);

        if width == 0 || height == 0 {
            let fallback_layout = if colorimetry.bit_depth > 8 {
                PlanarPixelFormat::P010Le
            } else {
                PlanarPixelFormat::Yuv420p8
            };
            return Ok(VideoFramePlanar::new(
                width,
                height,
                pts_ms,
                generation,
                fallback_layout,
                colorimetry,
            ));
        }

        let src_fmt = src.format();
        if src_fmt == ffmpeg::format::Pixel::None {
            return Err(CodecError::Decoder(
                "cannot map Pixel::None video frame to planar".into(),
            ));
        }

        let direct_yuv420p10le = src_fmt == ffmpeg::format::Pixel::YUV420P10LE
            && Self::frame_has_valid_positive_strides(src, 3);

        let (target_layout, converted_src): (PlanarPixelFormat, bool) = if direct_yuv420p10le {
            (PlanarPixelFormat::P010Le, false)
        } else {
            match src_fmt {
                ffmpeg::format::Pixel::YUV420P | ffmpeg::format::Pixel::YUVJ420P
                    if Self::frame_has_valid_positive_strides(src, 3) =>
                {
                    (PlanarPixelFormat::Yuv420p8, false)
                }
                ffmpeg::format::Pixel::NV12 if Self::frame_has_valid_positive_strides(src, 2) => {
                    (PlanarPixelFormat::Nv12, false)
                }
                ffmpeg::format::Pixel::P010LE if Self::frame_has_valid_positive_strides(src, 2) => {
                    (PlanarPixelFormat::P010Le, false)
                }
                other => {
                    let (dst_pix, layout) = if colorimetry.bit_depth > 8 {
                        (ffmpeg::format::Pixel::P010LE, PlanarPixelFormat::P010Le)
                    } else {
                        (ffmpeg::format::Pixel::YUV420P, PlanarPixelFormat::Yuv420p8)
                    };
                    let needs_new_scaler = self.scaler.is_none()
                        || self.last_scaler_format != Some(other)
                        || self.last_scaler_dst_format != Some(dst_pix)
                        || self.last_scaler_width != width
                        || self.last_scaler_height != height;
                    if needs_new_scaler {
                        let s = ScalerContext::get(
                            other,
                            width,
                            height,
                            dst_pix,
                            width,
                            height,
                            Flags::BILINEAR,
                        )
                        .map_err(|e| {
                            CodecError::Decoder(format!("planar swscale context init failed: {e}"))
                        })?;
                        self.scaler = Some(s);
                        self.last_scaler_format = Some(other);
                        self.last_scaler_dst_format = Some(dst_pix);
                        self.last_scaler_width = width;
                        self.last_scaler_height = height;
                        self.intermediate_frame = ffmpeg::util::frame::Video::empty();
                    } else if self.intermediate_frame.width() != width
                        || self.intermediate_frame.height() != height
                        || self.intermediate_frame.format() != dst_pix
                    {
                        self.intermediate_frame = ffmpeg::util::frame::Video::empty();
                    }
                    let s = self.scaler.as_mut().expect("planar scaler initialized");
                    s.run(src, &mut self.intermediate_frame)
                        .map_err(|e| {
                            CodecError::Decoder(format!("planar swscale conversion failed: {e}"))
                        })?;
                    (layout, true)
                }
            }
        };

        let frame_src = if converted_src {
            &self.intermediate_frame
        } else {
            src
        };

        let mut out = match pool {
            Some(p) => p.acquire(
                width,
                height,
                pts_ms,
                generation,
                target_layout,
                colorimetry,
            ),
            None => VideoFramePlanar::new(
                width,
                height,
                pts_ms,
                generation,
                target_layout,
                colorimetry,
            ),
        };

        let w = width as usize;
        let h = height as usize;
        let chroma_w = w.div_ceil(2);
        let chroma_h = h.div_ceil(2);

        if direct_yuv420p10le {
            Self::convert_yuv420p10le_to_p010le(src, &mut out)?;
        } else {
            match target_layout {
                PlanarPixelFormat::Yuv420p8 => {
                    Self::copy_plane_checked(
                        frame_src.data(0),
                        frame_src.stride(0),
                        out.y_plane.as_mut_slice(),
                        out.stride_y,
                        w,
                        h,
                    )?;
                    Self::copy_plane_checked(
                        frame_src.data(1),
                        frame_src.stride(1),
                        out.uv_plane.as_mut_slice(),
                        out.stride_uv,
                        chroma_w,
                        chroma_h,
                    )?;
                    if let Some(ref mut v_buf) = out.v_plane {
                        Self::copy_plane_checked(
                            frame_src.data(2),
                            frame_src.stride(2),
                            v_buf.as_mut_slice(),
                            out.stride_v,
                            chroma_w,
                            chroma_h,
                        )?;
                    }
                }
                PlanarPixelFormat::Nv12 => {
                    Self::copy_plane_checked(
                        frame_src.data(0),
                        frame_src.stride(0),
                        out.y_plane.as_mut_slice(),
                        out.stride_y,
                        w,
                        h,
                    )?;
                    Self::copy_plane_checked(
                        frame_src.data(1),
                        frame_src.stride(1),
                        out.uv_plane.as_mut_slice(),
                        out.stride_uv,
                        chroma_w * 2,
                        chroma_h,
                    )?;
                }
                PlanarPixelFormat::P010Le => {
                    Self::copy_plane_checked(
                        frame_src.data(0),
                        frame_src.stride(0),
                        out.y_plane.as_mut_slice(),
                        out.stride_y,
                        w * 2,
                        h,
                    )?;
                    Self::copy_plane_checked(
                        frame_src.data(1),
                        frame_src.stride(1),
                        out.uv_plane.as_mut_slice(),
                        out.stride_uv,
                        chroma_w * 4,
                        chroma_h,
                    )?;
                }
            }
        }

        // Zero +16B SIMD tail padding on each active plane (important when reusing pooled buffers).
        let y_len = out.y_plane.len();
        if y_len >= 16 {
            out.y_plane.as_mut_slice()[y_len - 16..y_len].fill(0);
        }
        let uv_len = out.uv_plane.len();
        if uv_len >= 16 {
            out.uv_plane.as_mut_slice()[uv_len - 16..uv_len].fill(0);
        }
        if let Some(ref mut v_buf) = out.v_plane {
            let v_len = v_buf.len();
            if v_len >= 16 {
                v_buf.as_mut_slice()[v_len - 16..v_len].fill(0);
            }
        }

        Ok(out)
    }

    /// Receives the next decoded video frame as a GPU-ready planar [`VideoFramePlanar`]
    /// (`Yuv420p8`, `Nv12`, or `P010Le`) carrying full colorimetry/HDR metadata.
    pub fn receive_frame_planar(
        &mut self,
        generation: u64,
    ) -> Result<Option<VideoFramePlanar>, CodecError> {
        self.receive_planar_internal(None, None, generation)
    }

    /// Receives the next decoded video frame into a pooled GPU-ready [`VideoFramePlanar`]
    /// tagged with `generation`, eliminating per-frame plane allocations.
    pub fn receive_frame_planar_pooled(
        &mut self,
        pool: &PlanarFramePool,
        generation: u64,
    ) -> Result<Option<VideoFramePlanar>, CodecError> {
        self.receive_planar_internal(None, Some(pool), generation)
    }

    /// Receives the next decoded video frame as a GPU-ready [`VideoFramePlanar`], discarding
    /// preroll frames before `min_pts_ms` without performing pixel format conversions.
    pub fn receive_preroll_or_planar(
        &mut self,
        min_pts_ms: Option<u64>,
        generation: u64,
    ) -> Result<Option<VideoFramePlanar>, CodecError> {
        self.receive_planar_internal(min_pts_ms, None, generation)
    }

    /// Receives the next decoded video frame into a pooled GPU-ready [`VideoFramePlanar`]
    /// tagged with `generation`, discarding preroll frames before `min_pts_ms` without
    /// performing pixel format conversions.
    pub fn receive_preroll_or_planar_pooled(
        &mut self,
        min_pts_ms: u64,
        pool: &PlanarFramePool,
        generation: u64,
    ) -> Result<Option<VideoFramePlanar>, CodecError> {
        self.receive_planar_internal(Some(min_pts_ms), Some(pool), generation)
    }

    /// Shared drain/preroll/planar mapping loop.
    ///
    /// For hardware-decoded surfaces whose driver transfer format is `NV12` or `P010LE`,
    /// attempts direct `av_hwframe_transfer_data` into a 64-byte aligned [`VideoFramePlanar`]
    /// acquired from `pool` (eliminating staging allocation and extra CPU memcpy), automatically
    /// falling back to the persistent reusable `sw_transfer_frame` if the driver rejects custom
    /// destination strides.
    fn receive_planar_internal(
        &mut self,
        min_pts_ms: Option<u64>,
        pool: Option<&PlanarFramePool>,
        generation: u64,
    ) -> Result<Option<VideoFramePlanar>, CodecError> {
        let mut decoded = ffmpeg::util::frame::Video::empty();
        loop {
            match self.receive_raw_decoded(&mut decoded) {
                Ok(()) => {
                    let pts_ms = self.extract_frame_pts_ms(&decoded);
                    self.last_pts_ms = pts_ms;
                    if let Some(min_pts) = min_pts_ms {
                        if pts_ms + 15 < min_pts {
                            continue;
                        }
                    }
                    if hwaccel::is_hw_surface_pixel_format(decoded.format()) {
                        let width = decoded.width();
                        let height = decoded.height();
                        // Fast path: direct HW-to-PlanarFramePool transfer for NV12 / P010LE.
                        if width > 0 && height > 0 {
                            if let Some((planar_fmt, av_sw_fmt)) =
                                hwaccel::query_hw_transfer_planar_format(&decoded)
                            {
                                let colorimetry = self.extract_colorimetry_for_format(
                                    &decoded,
                                    ffmpeg::format::Pixel::from(av_sw_fmt),
                                );
                                let mut planar = match pool {
                                    Some(p) => p.acquire(
                                        width,
                                        height,
                                        pts_ms,
                                        generation,
                                        planar_fmt,
                                        colorimetry,
                                    ),
                                    None => VideoFramePlanar::new(
                                        width,
                                        height,
                                        pts_ms,
                                        generation,
                                        planar_fmt,
                                        colorimetry,
                                    ),
                                };
                                let start = std::time::Instant::now();
                                if hwaccel::transfer_hw_to_planar_direct(
                                    &decoded,
                                    av_sw_fmt,
                                    &mut planar,
                                )
                                .is_ok()
                                {
                                    let elapsed_us =
                                        start.elapsed().as_micros().min(u32::MAX as u128) as u32;
                                    let bytes =
                                        (planar.y_plane.len() + planar.uv_plane.len()) as u64;
                                    self.hw_transfer_stats.record_download(elapsed_us, bytes);
                                    // Zero +16B SIMD tail padding on each active plane.
                                    let y_len = planar.y_plane.len();
                                    if y_len >= 16 {
                                        planar.y_plane.as_mut_slice()[y_len - 16..y_len].fill(0);
                                    }
                                    let uv_len = planar.uv_plane.len();
                                    if uv_len >= 16 {
                                        planar.uv_plane.as_mut_slice()[uv_len - 16..uv_len].fill(0);
                                    }
                                    return Ok(Some(planar));
                                }
                                // Driver rejected custom strides: drop `planar` (recycles to pool)
                                // and fall through to persistent reusable staging frame fallback.
                                drop(planar);
                            }
                        }

                        // Persistent reusable staging fallback (no per-frame mmap/munmap churn).
                        match self.transfer_hw_into_staging(&decoded) {
                            Ok(sw) => {
                                let res =
                                    self.map_frame_to_planar_internal(&sw, pts_ms, generation, pool);
                                self.sw_transfer_frame = Some(sw);
                                return Ok(Some(res?));
                            }
                            Err(code) => {
                                let _ = self.fall_back(HwFallbackReason::TransferFailed { code });
                                return Ok(None);
                            }
                        }
                    }
                    let planar =
                        self.map_frame_to_planar_internal(&decoded, pts_ms, generation, pool)?;
                    return Ok(Some(planar));
                }
                Err(ref e) if Self::is_eagain(e) => return Ok(None),
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(e) => return Err(CodecError::Decoder(format!("receive_frame_planar error: {e}"))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decoder_instantiation_all_codecs() {
        ffmpeg::init().expect("ffmpeg init");

        let test_codecs = [
            ("h264", ffmpeg::codec::Id::H264),
            ("hevc", ffmpeg::codec::Id::HEVC),
            ("vp8", ffmpeg::codec::Id::VP8),
            ("vp9", ffmpeg::codec::Id::VP9),
            ("av1", ffmpeg::codec::Id::AV1),
            ("mpeg2video", ffmpeg::codec::Id::MPEG2VIDEO),
            ("mpeg4", ffmpeg::codec::Id::MPEG4),
            ("vc1", ffmpeg::codec::Id::VC1),
        ];

        for (name, id) in &test_codecs {
            let dec = UniversalVideoDecoder::from_codec_id(*id, Some(640), Some(480), None);
            assert!(dec.is_ok(), "Failed to instantiate decoder for {name} ({id:?}): {:?}", dec.err());
            assert_eq!(UniversalVideoDecoder::map_codec_name(name), Some(*id));
        }
    }

    #[test]
    fn test_yuv420p_mapping_alignments() {
        ffmpeg::init().expect("ffmpeg init");

        let mut dec = UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::H264, Some(854), Some(480), None)
            .expect("init decoder");

        // Simulate NV12 frame to test swscale conversion path
        let nv12 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::NV12, 854, 480);
        let yuv = dec.map_frame_to_yuv420p(&nv12, 1234).expect("map nv12");

        assert_eq!(yuv.width, 854);
        assert_eq!(yuv.height, 480);
        assert_eq!(yuv.pts_ms, 1234);

        // Invariant 1: 64-byte aligned planar buffers
        assert!(yuv.y_plane.is_64_aligned(), "Y plane must be 64B aligned");
        assert!(yuv.u_plane.is_64_aligned(), "U plane must be 64B aligned");
        assert!(yuv.v_plane.is_64_aligned(), "V plane must be 64B aligned");

        // Invariant 2: 16-byte row stride alignment ((width + 15) & !15)
        assert_eq!(yuv.stride_y, 864);
        assert_eq!(yuv.stride_u, 432);
        assert_eq!(yuv.stride_v, 432);
        assert_eq!(yuv.stride_y % 16, 0);
        assert_eq!(yuv.stride_u % 16, 0);
        assert_eq!(yuv.stride_v % 16, 0);

        // Invariant 3: +16B SIMD tail padding
        assert_eq!(yuv.y_plane.len(), 864 * 480 + 16);
        assert_eq!(yuv.u_plane.len(), 432 * 240 + 16);
        assert_eq!(yuv.v_plane.len(), 432 * 240 + 16);
    }

    fn ensure_bframe_h264_mp4() -> std::path::PathBuf {
        let dir = std::path::PathBuf::from("/tmp/syncplay_codecs_challenge");
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let path = dir.join("bframe_90k_test.mp4");
        if !path.exists() {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=0.6:size=320x240:rate=25",
                    "-c:v",
                    "libx264",
                    "-bf",
                    "2",
                    "-g",
                    "15",
                    "-video_track_timescale",
                    "90000",
                    "-f",
                    "mp4",
                ])
                .arg(&path)
                .status()
                .expect("run ffmpeg for bframe fixture");
            assert!(status.success(), "ffmpeg must produce bframe_90k_test.mp4");
        }
        path
    }

    #[test]
    fn test_from_stream_pts_roundtrip_and_bframe_monotonicity() {
        ffmpeg::init().expect("ffmpeg init");
        let path = ensure_bframe_h264_mp4();

        let mut ictx = ffmpeg::format::input(&path).expect("open mp4");
        let stream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .expect("video stream");
        let stream_index = stream.index();
        let tb = stream.time_base();
        assert_ne!(tb, ffmpeg::Rational(1, 1000), "MP4 fixture should use non-1/1000 timescale");

        let mut dec = UniversalVideoDecoder::from_stream(&stream).expect("from_stream");

        // 1. Decode via send_raw_packet: B-frame presentation PTS must be monotonically non-decreasing.
        let mut raw_packets: Vec<Vec<u8>> = Vec::new();
        let mut raw_pts_list: Vec<u64> = Vec::new();
        for (s, pkt) in ictx.packets() {
            if s.index() == stream_index {
                raw_packets.push(pkt.data().unwrap_or(&[]).to_vec());
                while !dec.try_send_raw_packet(&pkt).expect("try_send_raw_packet") {
                    if let Some(frame) = dec.receive_frame().expect("receive_frame") {
                        raw_pts_list.push(frame.pts_ms);
                    }
                }
                while let Some(frame) = dec.receive_frame().expect("receive_frame") {
                    raw_pts_list.push(frame.pts_ms);
                }
            }
        }
        dec.send_eof().expect("send_eof");
        while let Some(frame) = dec.receive_frame().expect("receive_frame drain") {
            raw_pts_list.push(frame.pts_ms);
        }
        assert!(raw_pts_list.len() >= 10, "expected >= 10 decoded frames");
        for win in raw_pts_list.windows(2) {
            assert!(
                win[1] >= win[0],
                "B-frame PTS must be monotonically non-decreasing, got {} -> {}",
                win[0],
                win[1]
            );
        }
        assert!(
            *raw_pts_list.last().unwrap() >= 300,
            "90kHz stream PTS must not be divided by 90 (last={}ms)",
            raw_pts_list.last().unwrap()
        );

        // 2. Flush and feed the same packets via send_packet(data, pts_ms) on the SAME from_stream decoder.
        dec.flush();
        assert_eq!(dec.last_pts_ms, 0);

        let mut ms_pts_list = Vec::new();
        for (idx, payload) in raw_packets.iter().enumerate() {
            let pts_ms = (idx as u64) * 40 + 5000;
            while !dec.try_send_packet(payload, pts_ms).expect("try_send_packet") {
                if let Some(f) = dec.receive_frame_rgba().expect("receive_frame_rgba") {
                    ms_pts_list.push(f.pts_ms);
                }
            }
            while let Some(f) = dec.receive_frame_rgba().expect("receive_frame_rgba") {
                ms_pts_list.push(f.pts_ms);
            }
        }
        dec.send_eof().expect("send_eof");
        while let Some(f) = dec.receive_frame_rgba().expect("receive_frame_rgba drain") {
            ms_pts_list.push(f.pts_ms);
        }
        assert_eq!(ms_pts_list.len(), raw_packets.len());
        assert!(
            ms_pts_list.iter().all(|&p| p >= 5000),
            "send_packet ms PTS on from_stream decoder must round-trip without timescale corruption: {:?}",
            ms_pts_list
        );
    }

    #[test]
    fn test_direct_rgba_pool_preroll_and_send_packet_us() {
        ffmpeg::init().expect("ffmpeg init");
        let path = ensure_bframe_h264_mp4();
        let mut ictx = ffmpeg::format::input(&path).expect("open mp4");
        let stream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .expect("video stream");
        let stream_index = stream.index();

        let mut dec = UniversalVideoDecoder::from_stream(&stream).expect("from_stream");
        let pool = RgbaFramePool::new(4);

        let payloads: Vec<Vec<u8>> = ictx
            .packets()
            .filter(|(s, _)| s.index() == stream_index)
            .map(|(_, p)| p.data().unwrap_or(&[]).to_vec())
            .collect();

        let mut presented_pts = Vec::new();
        let mut first_ptr: Option<usize> = None;

        for (i, payload) in payloads.iter().enumerate() {
            let pts_us = (i as i64) * 40_000; // 0ms, 40ms, 80ms, 120ms, ...
            while !dec.send_packet_us(payload, pts_us).expect("send_packet_us") {
                if let Some(rgba) = dec
                    .receive_preroll_or_rgba_pooled(100, &pool, 7)
                    .expect("preroll pooled")
                {
                    assert_eq!(rgba.generation, 7);
                    assert_eq!(rgba.data[3], 255);
                    if first_ptr.is_none() {
                        first_ptr = Some(rgba.data.as_ptr() as usize);
                    }
                    presented_pts.push(rgba.pts_ms);
                    pool.recycle(rgba);
                }
            }
            while let Some(rgba) = dec
                .receive_preroll_or_rgba_pooled(100, &pool, 7)
                .expect("preroll pooled")
            {
                assert_eq!(rgba.generation, 7);
                assert_eq!(rgba.data[3], 255);
                if first_ptr.is_none() {
                    first_ptr = Some(rgba.data.as_ptr() as usize);
                }
                presented_pts.push(rgba.pts_ms);
                pool.recycle(rgba);
            }
        }
        dec.send_eof().expect("send_eof");
        while let Some(rgba) = dec
            .receive_preroll_or_rgba_pooled(100, &pool, 7)
            .expect("preroll pooled drain")
        {
            presented_pts.push(rgba.pts_ms);
            pool.recycle(rgba);
        }

        // Preroll threshold 100ms with 15ms margin skips 0ms, 40ms, and keeps >= 85ms (actually 120ms, or 80+15=95<100 so 120ms!)
        assert!(!presented_pts.is_empty());
        assert!(
            presented_pts.iter().all(|&p| p + 15 >= 100),
            "Preroll must skip frames before target: {:?}",
            presented_pts
        );
        assert!(!pool.is_empty(), "Recycled buffers should remain in pool");

        // Verify direct pooled acquire reuses the recycled pointer
        let reused = pool.acquire(320, 240, 999, 8);
        assert_eq!(reused.generation, 8);
        assert!(reused.data.is_64_aligned());
    }

    #[test]
    fn test_rgba_scaler_preserved_across_flush_and_keyed_by_colorimetry() {
        ffmpeg::init().expect("ffmpeg init");
        let mut dec =
            UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::H264, Some(64), Some(64), None)
                .expect("init decoder");

        let mut f1 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        f1.set_color_space(ffmpeg::color::Space::BT709);
        f1.set_color_range(ffmpeg::color::Range::MPEG);
        let _ = dec.scale_frame_to_rgba(&f1, 0, None, 1).expect("scale f1");
        assert!(dec.rgba_scaler.is_some());
        let key_before_flush = dec.rgba_scaler.as_ref().unwrap().0;

        // flush() must preserve cached rgba_scaler to avoid rebuilds during seek scrubbing
        dec.flush();
        assert!(dec.rgba_scaler.is_some(), "rgba_scaler must survive flush()");
        assert_eq!(dec.rgba_scaler.as_ref().unwrap().0, key_before_flush);

        // Changing color_space or color_range must invalidate and rebuild the cached scaler key
        let mut f2 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        f2.set_color_space(ffmpeg::color::Space::BT2020NCL);
        f2.set_color_range(ffmpeg::color::Range::JPEG);
        let _ = dec.scale_frame_to_rgba(&f2, 16, None, 1).expect("scale f2");
        let key_after_change = dec.rgba_scaler.as_ref().unwrap().0;
        assert_ne!(key_before_flush, key_after_change);
        assert_eq!(key_after_change.color_space, ffmpeg::color::Space::BT2020NCL);
        assert_eq!(key_after_change.color_range, ffmpeg::color::Range::JPEG);
    }

    #[test]
    fn test_map_frame_to_planar_and_hdr_colorimetry() {
        ffmpeg::init().expect("ffmpeg init");
        let mut dec =
            UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::HEVC, Some(64), Some(64), None)
                .expect("init decoder");

        // 1. NV12 zero-swscale extraction
        let mut nv12 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::NV12, 64, 64);
        nv12.set_color_space(ffmpeg::color::Space::BT709);
        nv12.set_color_range(ffmpeg::color::Range::MPEG);
        let planar_nv12 = dec.map_frame_to_planar(&nv12, 100, 2).expect("planar nv12");
        assert_eq!(planar_nv12.format, PlanarPixelFormat::Nv12);
        assert_eq!(planar_nv12.colorimetry.color_space, VideoColorSpace::Bt709);
        assert_eq!(planar_nv12.colorimetry.color_range, VideoColorRange::Limited);
        assert_eq!(planar_nv12.colorimetry.bit_depth, 8);
        assert!(!planar_nv12.colorimetry.is_hdr());
        assert!(planar_nv12.v_plane.is_none());

        // 2. P010LE 10-bit HDR10 (BT.2020 + PQ)
        let mut p010 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::P010LE, 64, 64);
        p010.set_color_space(ffmpeg::color::Space::BT2020NCL);
        p010.set_color_range(ffmpeg::color::Range::MPEG);
        // SAFETY: `p010.as_mut_ptr()` points to a valid allocated AVFrame.
        unsafe {
            let raw = p010.as_mut_ptr();
            (*raw).color_trc = ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
            (*raw).color_primaries = ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT2020;
        }
        let planar_hdr = dec.map_frame_to_planar(&p010, 200, 3).expect("planar p010");
        assert_eq!(planar_hdr.format, PlanarPixelFormat::P010Le);
        assert_eq!(planar_hdr.colorimetry.color_space, VideoColorSpace::Bt2020Ncl);
        assert_eq!(planar_hdr.colorimetry.transfer, VideoTransferFunction::Pq);
        assert_eq!(planar_hdr.colorimetry.primaries, VideoColorPrimaries::Bt2020);
        assert_eq!(planar_hdr.colorimetry.bit_depth, 10);
        assert!(planar_hdr.colorimetry.is_hdr());

        // 3. YUV420P full range
        let mut yuv = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        yuv.set_color_space(ffmpeg::color::Space::SMPTE170M);
        yuv.set_color_range(ffmpeg::color::Range::JPEG);
        let planar_i420 = dec.map_frame_to_planar(&yuv, 300, 4).expect("planar i420");
        assert_eq!(planar_i420.format, PlanarPixelFormat::Yuv420p8);
        assert_eq!(planar_i420.colorimetry.color_space, VideoColorSpace::Bt601);
        assert!(planar_i420.colorimetry.is_full_range());
        assert!(planar_i420.v_plane.is_some());

        // 4. Direct 10-bit YUV420P10LE -> P010LE conversion (bypasses CPU swscale!)
        dec.scaler = None;
        let mut yuv10 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P10LE, 8, 4);
        let y_stride = yuv10.stride(0);
        let u_stride = yuv10.stride(1);
        let v_stride = yuv10.stride(2);
        for r in 0..4 {
            let row = &mut yuv10.data_mut(0)[r * y_stride..r * y_stride + 16];
            for px in row.as_chunks_mut::<2>().0 {
                *px = 512u16.to_le_bytes();
            }
        }
        for r in 0..2 {
            let u_row = &mut yuv10.data_mut(1)[r * u_stride..r * u_stride + 8];
            for px in u_row.as_chunks_mut::<2>().0 {
                *px = 256u16.to_le_bytes();
            }
            let v_row = &mut yuv10.data_mut(2)[r * v_stride..r * v_stride + 8];
            for px in v_row.as_chunks_mut::<2>().0 {
                *px = 768u16.to_le_bytes();
            }
        }
        let planar_10 = dec.map_frame_to_planar(&yuv10, 400, 5).expect("direct yuv420p10le -> p010le");
        assert_eq!(planar_10.format, PlanarPixelFormat::P010Le);
        assert!(dec.scaler.is_none(), "YUV420P10LE -> P010LE must bypass CPU swscale");
        assert_eq!(u16::from_le_bytes([planar_10.y_plane[0], planar_10.y_plane[1]]), 512u16 << 6);
        assert_eq!(u16::from_le_bytes([planar_10.uv_plane[0], planar_10.uv_plane[1]]), 256u16 << 6);
        assert_eq!(u16::from_le_bytes([planar_10.uv_plane[2], planar_10.uv_plane[3]]), 768u16 << 6);
    }

    #[test]
    fn test_mid_stream_resolution_and_pixel_format_changes_across_all_paths() {
        ffmpeg::init().expect("ffmpeg init");
        let mut dec =
            UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::H264, Some(64), Some(48), None)
                .expect("init decoder");
        let pool = RgbaFramePool::new(4);

        let configs = [
            (64u32, 48u32, ffmpeg::format::Pixel::YUV420P, ffmpeg::color::Space::SMPTE170M),
            (128, 96, ffmpeg::format::Pixel::NV12, ffmpeg::color::Space::BT709),
            (137, 99, ffmpeg::format::Pixel::YUV420P10LE, ffmpeg::color::Space::BT2020NCL),
            (80, 60, ffmpeg::format::Pixel::RGB24, ffmpeg::color::Space::BT709),
            (320, 180, ffmpeg::format::Pixel::YUV420P, ffmpeg::color::Space::BT709),
            (48, 32, ffmpeg::format::Pixel::P010LE, ffmpeg::color::Space::BT2020NCL),
        ];

        for (idx, &(w, h, pix, cs)) in configs.iter().enumerate() {
            let mut f = ffmpeg::util::frame::Video::new(pix, w, h);
            f.set_color_space(cs);
            let pts = (idx as u64) * 33;

            let rgba = dec
                .scale_frame_to_rgba(&f, pts, Some(&pool), idx as u64)
                .unwrap_or_else(|e| panic!("scale_frame_to_rgba failed for {w}x{h} {pix:?}: {e}"));
            assert_eq!(rgba.width, w);
            assert_eq!(rgba.height, h);
            assert_eq!(rgba.stride % 64, 0);
            assert!(rgba.data.len() >= rgba.stride * h as usize);
            drop(rgba);

            let yuv = dec
                .map_frame_to_yuv420p(&f, pts)
                .unwrap_or_else(|e| panic!("map_frame_to_yuv420p failed for {w}x{h} {pix:?}: {e}"));
            assert_eq!(yuv.width, w);
            assert_eq!(yuv.height, h);
            assert_eq!(yuv.stride_y % 16, 0);
            assert!(yuv.y_plane.is_64_aligned());

            let planar = dec
                .map_frame_to_planar(&f, pts, idx as u64)
                .unwrap_or_else(|e| panic!("map_frame_to_planar failed for {w}x{h} {pix:?}: {e}"));
            assert_eq!(planar.width, w);
            assert_eq!(planar.height, h);
            assert_eq!(planar.stride_y % 16, 0);
            assert!(planar.y_plane.is_64_aligned());
        }

        // Zero-dimension frame must return safely without swscale error or panic
        let empty = ffmpeg::util::frame::Video::empty();
        assert_eq!(dec.scale_frame_to_rgba(&empty, 0, Some(&pool), 9).unwrap().width, 0);
        assert_eq!(dec.map_frame_to_yuv420p(&empty, 0).unwrap().width, 0);
        assert_eq!(dec.map_frame_to_planar(&empty, 0, 9).unwrap().width, 0);
    }

    #[test]
    fn test_video_zero_byte_packets_and_nopts_monotonic_synthesis() {
        ffmpeg::init().expect("ffmpeg init");
        let mut dec =
            UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::H264, Some(64), Some(64), None)
                .expect("init decoder");

        // 0-byte packets must be O(1) no-ops that never enter FFmpeg EOF or return errors
        dec.send_packet(&[], 0, None, false).expect("send_packet empty");
        assert!(dec.try_send_packet(&[], 0).expect("try_send_packet empty"));
        assert!(dec.send_packet_us(&[], 0).expect("send_packet_us empty"));
        let empty_raw = ffmpeg::Packet::empty();
        dec.send_raw_packet(&empty_raw).expect("send_raw_packet empty");
        assert!(dec
            .try_send_raw_packet(&empty_raw)
            .expect("try_send_raw_packet empty"));

        // Consecutive decoded frames without PTS/timestamp must synthesize strictly monotonic PTS
        dec.fallback_frame_duration_ms = 40;
        let mut f = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        f.set_pts(None);
        let p0 = dec.extract_frame_pts_ms(&f);
        let p1 = dec.extract_frame_pts_ms(&f);
        let p2 = dec.extract_frame_pts_ms(&f);
        assert_eq!((p0, p1, p2), (0, 40, 80));

        // Explicit AV_NOPTS_VALUE must also synthesize monotonically
        f.set_pts(Some(ffmpeg::ffi::AV_NOPTS_VALUE));
        let p3 = dec.extract_frame_pts_ms(&f);
        assert_eq!(p3, 120);

        // Flush resets emitted-frame PTS synthesis cleanly
        dec.flush();
        let after_flush = dec.extract_frame_pts_ms(&f);
        assert_eq!(after_flush, 0);
    }

    #[test]
    fn test_extract_colorimetry_hdr10_max_cll_and_mdcv_side_data() {
        ffmpeg::init().expect("ffmpeg init");
        let dec =
            UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::HEVC, Some(64), Some(64), None)
                .expect("init hevc decoder");

        let mut frame = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::P010LE, 64, 64);
        // SAFETY: `frame.as_mut_ptr()` is a valid AVFrame owned by `frame`. We configure standard
        // HDR10 colorimetry fields and attach properly sized Content Light Level and Mastering
        // Display side data buffers allocated by FFmpeg.
        unsafe {
            let raw = frame.as_mut_ptr();
            (*raw).colorspace = ffmpeg::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL;
            (*raw).color_range = ffmpeg::ffi::AVColorRange::AVCOL_RANGE_MPEG;
            (*raw).color_trc = ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
            (*raw).color_primaries = ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT2020;

            let cll_sd = ffmpeg::ffi::av_frame_new_side_data(
                raw,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
                std::mem::size_of::<AvContentLightMetadata>(),
            );
            assert!(!cll_sd.is_null());
            let cll = AvContentLightMetadata {
                max_cll: 1400,
                max_fall: 450,
            };
            std::ptr::write_unaligned((*cll_sd).data as *mut AvContentLightMetadata, cll);

            let mdcv_sd = ffmpeg::ffi::av_frame_new_side_data(
                raw,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
                std::mem::size_of::<AvMasteringDisplayMetadata>(),
            );
            assert!(!mdcv_sd.is_null());
            let mut mdcv: AvMasteringDisplayMetadata = std::mem::zeroed();
            mdcv.has_luminance = 1;
            mdcv.max_luminance = ffmpeg::ffi::AVRational {
                num: 40_000_000,
                den: 10_000,
            };
            mdcv.min_luminance = ffmpeg::ffi::AVRational { num: 50, den: 10_000 };
            std::ptr::write_unaligned((*mdcv_sd).data as *mut AvMasteringDisplayMetadata, mdcv);
        }

        let col = dec.extract_colorimetry(&frame);
        assert!(col.is_hdr());
        assert_eq!(col.color_space, VideoColorSpace::Bt2020Ncl);
        assert_eq!(col.transfer, VideoTransferFunction::Pq);
        assert_eq!(col.primaries, VideoColorPrimaries::Bt2020);
        assert_eq!(col.bit_depth, 10);
        assert_eq!(col.max_cll_nits, Some(1400.0));
        assert_eq!(col.mastering_max_nits, Some(4000.0));
        assert_eq!(col.effective_hdr_peak_nits(1000.0), 1400.0);

        // Plain frame without HDR10 side data leaves both metadata fields as None
        let sdr = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        let sdr_col = dec.extract_colorimetry(&sdr);
        assert_eq!(sdr_col.max_cll_nits, None);
        assert_eq!(sdr_col.mastering_max_nits, None);
    }

    #[test]
    fn test_vulkan_and_cuda_policy_bad_device_fallback_to_software() {
        ffmpeg::init().expect("ffmpeg init");
        for policy in [HwdecPolicy::Vulkan, HwdecPolicy::Cuda] {
            let cfg = HwdecConfig::new(policy).with_device("/nonexistent_gpu_device");
            let dec = UniversalVideoDecoder::from_codec_name_with_hw(
                "h264",
                Some(320),
                Some(240),
                None,
                &cfg,
            )
            .expect("must fall back cleanly to software");
            assert_eq!(dec.active_backend(), DecoderBackend::Software);
            assert!(dec.fallback_reason().is_some());
        }
    }
}
