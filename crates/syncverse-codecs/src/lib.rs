//! Pure-Rust video and audio bitstream decoders, frame representations, and Q8 color converter.

#![deny(warnings)]
#![deny(missing_docs)]

pub mod audio;
pub mod clip_export;
pub mod color;
pub mod hwaccel;
pub mod error;
pub mod frame;
pub mod h264;
pub mod subtitle_decoder;
pub mod thumbnail;
pub mod universal_video;

pub use audio::{
    apply_gain, apply_replay_gain, calculate_peak, calculate_rms, compute_replay_gain_linear,
    db_to_linear, linear_to_db, parse_r128_q78_gain_db, parse_replay_gain_db,
    parse_replay_gain_peak, soft_clip_sample, true_peak_limit_sample, unpack_opus_packet,
    unpack_pcm, unpack_vorbis_audio_packet, AudioCodec, AudioDecoder, AudioDynamicsCompressor,
    AudioEqualizer10Band, AudioEqualizerConfig, AudioOutputMode, AudioStereoPan,
    DynamicLoudnessLeveler, EqualizerPreset, LinearResampler, LoudnessNormalizerConfig,
    LoudnessTarget, MomentaryLoudnessMeter, OpusBandwidth, OpusMode,
    OpusToc, PcmFormat, ReplayGainMetadata, ReplayGainMode, SpectrumSnapshot, StereoSpatializer,
    UniversalAudioDecoder, UniversalAudioError, VorbisIdentificationHeader, WsolaTimeStretcher,
    AudioSpectrumAnalyzer, BAND_FREQUENCIES, SPECTRUM_BAR_COUNT, SPECTRUM_FFT_SIZE,
    WSOLA_MAX_SPEED, WSOLA_MIN_SPEED,
};
pub use color::{
    clamp_u8, convert_rgba_to_terminal, convert_yuv420p_to_rgba, convert_yuv420p_to_terminal,
    yuv_to_rgb_bt601, yuv_to_rgb_bt709, Bt601Converter, Bt709Converter, ColorSpaceConverter,
    ColorStandard, TerminalColorCell, TerminalTrueColorBuffer,
};
pub use error::CodecError;
pub use frame::{
    AlignedBuffer, AudioFramePCM, PlanarFramePool, PlanarPixelFormat, RgbaFramePool,
    VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry, VideoFramePlanar,
    VideoFrameRGBA, VideoFrameYUV420p, VideoTransferFunction,
};
pub use h264::{
    extract_nal_units, parse_annex_b, parse_avcc, unescape_rbsp, AnnexBScanner, H264Decoder,
    NalHeader, NalUnitType, Pps, SliceHeader, SliceType, Sps,
};
pub use clip_export::{
    export_lossless_clip, export_smart_clip, ClipExportError, ClipExportMode, ClipExportOptions,
    ClipExportResult,
};
pub use subtitle_decoder::{DecodedSubtitleEvent, UniversalSubtitleDecoder};
pub use hwaccel::{
    probe_hwdec_capabilities, DecoderBackend, HwBackendStatus, HwDeviceContext, HwFallbackReason,
    HwTransferStats, HwdecConfig, HwdecDiagnostics, HwdecPolicy, HwdecPolicyError, ENV_HWDEC,
    ENV_HWDEC_DEVICE, MAX_CONSECUTIVE_HW_ERRORS,
};
pub use thumbnail::{
    compute_thumbnail_dimensions, quantize_thumbnail_bucket, ThumbnailCache, ThumbnailConfig,
    ThumbnailDecoder, ThumbnailError, ThumbnailFrame, ThumbnailWorker,
    DEFAULT_THUMBNAIL_BUCKET_MS, DEFAULT_THUMBNAIL_CACHE_CAPACITY, DEFAULT_THUMBNAIL_MAX_HEIGHT,
    DEFAULT_THUMBNAIL_MAX_WIDTH,
};
pub use universal_video::UniversalVideoDecoder;

