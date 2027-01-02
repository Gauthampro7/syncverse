//! Universal Audio Decoder for `syncverse-codecs`.
//!
//! Powered by `ffmpeg-next` (`libavcodec` and `libswresample`).
//! Decodes all standard audio codecs: AAC, MP3, Opus, Vorbis, FLAC, AC3, E-AC3, DTS, and PCM.
//! Defaults to 48,000 Hz, 2 channels (stereo), interleaved 32-bit float samples in `[-1.0, 1.0]`,
//! and supports live switching to native Hi-Res sample-rate preservation, dialogue-boosted stereo,
//! 5.1/7.1 surround passthrough, and mono downmix.

use ffmpeg_next::codec::{decoder, Context as CodecContext, Id, Parameters};
use ffmpeg_next::format::sample::Type;
use ffmpeg_next::format::Sample;
use ffmpeg_next::frame::Audio as AudioFrame;
use ffmpeg_next::packet::Ref as _;
use ffmpeg_next::software::resampling::Context as ResamplerContext;
use ffmpeg_next::{ChannelLayout, Error as FfmpegError, Packet, Rational};

use super::true_peak_limit_sample;
use crate::error::CodecError;
use crate::frame::AudioFramePCM;

/// Passes untouched unity-gain samples (`|s| <= 1.0`) bit-transparently so lossless 24-bit
/// FLAC/ALAC masters experience zero soft-clipping distortion, while silencing `NaN` to `0.0`
/// and smoothly limiting true-peak overshoots (`|s| > 1.0`) into `[-1.0, 1.0]`.
#[inline(always)]
fn limit_decoded_sample(s: f32) -> f32 {
    if s.is_nan() {
        0.0
    } else if s.abs() <= 1.0 {
        s
    } else {
        true_peak_limit_sample(s)
    }
}

/// Target audio sampling rate across the entire Syncverse presentation pipeline (48 kHz).
pub const TARGET_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Target audio channel count (Stereo = 2).
pub const TARGET_AUDIO_CHANNELS: u16 = 2;

/// Minimum supported output sample rate in Hertz (`8 kHz`).
pub const MIN_AUDIO_SAMPLE_RATE: u32 = 8_000;

/// Maximum supported output sample rate in Hertz (`384 kHz`).
pub const MAX_AUDIO_SAMPLE_RATE: u32 = 384_000;

/// Default ITU-R BS.775 center-channel downmix coefficient (`-3 dB` = `1 / sqrt(2)`) used when
/// downmixing 5.1/7.1 surround streams to stereo.
pub const DEFAULT_CENTER_MIX_LEVEL: f64 = std::f64::consts::FRAC_1_SQRT_2;

/// Maximum supported center-channel dialogue boost multiplier (`+6 dB` = `2.0`).
pub const MAX_CENTER_MIX_LEVEL: f64 = 2.0;

/// Output channel layout mode for [`UniversalAudioDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioOutputMode {
    /// Standard ITU-R BS.775 stereo downmix (`2` channels).
    #[default]
    Stereo,
    /// Stereo downmix with a `+3 dB` center-channel boost for clear dialogue on 5.1/7.1 movies.
    StereoDialogueBoost,
    /// Preserves source multichannel layout (`3..=8` channels, e.g. 5.1/7.1) without downmixing to stereo.
    SurroundPassthrough,
    /// Clean `1`-channel mono downmix.
    Mono,
}

/// Resolves the output FFmpeg channel layout and channel count for a given [`AudioOutputMode`]
/// and decoded input channel layout.
#[inline]
fn resolve_output_layout(mode: AudioOutputMode, in_layout: ChannelLayout) -> (ChannelLayout, u16) {
    let in_ch = in_layout.channels().max(1);
    match mode {
        AudioOutputMode::Stereo | AudioOutputMode::StereoDialogueBoost => {
            (ChannelLayout::STEREO, TARGET_AUDIO_CHANNELS)
        }
        AudioOutputMode::Mono => (ChannelLayout::MONO, 1),
        AudioOutputMode::SurroundPassthrough => {
            if (3..=8).contains(&in_ch) {
                (in_layout, in_ch as u16)
            } else if in_ch > 8 {
                (ChannelLayout::_7POINT1, 8)
            } else {
                (ChannelLayout::STEREO, TARGET_AUDIO_CHANNELS)
            }
        }
    }
}

/// Strongly typed operational errors for universal audio decoding.
#[derive(Debug, thiserror::Error)]
pub enum UniversalAudioError {
    /// Underlying FFmpeg library error.
    #[error("FFmpeg error: {0}")]
    Ffmpeg(#[from] FfmpegError),

    /// Decoder could not be located for the specified codec.
    #[error("Decoder not found for codec: {0}")]
    DecoderNotFound(String),

    /// Codec frame error or invalid parameters.
    #[error("Invalid audio frame: {0}")]
    Frame(#[from] CodecError),

    /// Invalid channel layout or sample rate.
    #[error("Invalid audio configuration: {0}")]
    InvalidConfig(String),
}

impl From<UniversalAudioError> for CodecError {
    fn from(err: UniversalAudioError) -> Self {
        CodecError::Decoder(err.to_string())
    }
}

/// Helper extracting or computing a valid non-empty channel layout from a decoded audio frame,
/// falling back to the decoder context layout or stereo when frame metadata is incomplete.
#[inline]
fn effective_layout(frame: &AudioFrame, decoder: &ffmpeg_next::decoder::Audio) -> ChannelLayout {
    let layout = frame.channel_layout();
    if !layout.is_empty() && layout.channels() > 0 {
        return layout;
    }
    let frame_ch = frame.channels();
    if frame_ch > 0 {
        let def = ChannelLayout::default(frame_ch as i32);
        if !def.is_empty() && def.channels() > 0 {
            return def;
        }
    }
    let dec_layout = decoder.channel_layout();
    if !dec_layout.is_empty() && dec_layout.channels() > 0 {
        return dec_layout;
    }
    let dec_ch = decoder.channels();
    if dec_ch > 0 {
        let def = ChannelLayout::default(dec_ch as i32);
        if !def.is_empty() && def.channels() > 0 {
            return def;
        }
    }
    ChannelLayout::STEREO
}

/// Universal audio decoder supporting AAC, MP3, Opus, Vorbis, FLAC, AC3, E-AC3, DTS, and uncompressed PCM.
pub struct UniversalAudioDecoder {
    decoder: ffmpeg_next::decoder::Audio,
    resampler: Option<ResamplerContext>,
    /// Persistent reusable decoded raw audio frame (reused across packets via `av_frame_unref`
    /// to eliminate per-packet `av_frame_alloc`/`av_frame_free` churn).
    raw_frame: AudioFrame,
    time_base: Option<Rational>,
    anchored: bool,
    base_pts_us: i64,
    samples_since_anchor: u64,
    last_in_format: Option<Sample>,
    last_in_layout: Option<ChannelLayout>,
    last_in_channels: Option<u16>,
    last_in_rate: Option<u32>,
    last_out_layout: Option<ChannelLayout>,
    last_out_channels: Option<u16>,
    last_out_rate: Option<u32>,
    /// Output channel layout mode (defaults to ITU-R BS.775 stereo downmix).
    output_mode: AudioOutputMode,
    /// Target output sample rate (`Some(48_000)` default; `None` preserves native source rate).
    target_sample_rate: Option<u32>,
    /// Center-channel downmix coefficient (`center_mix_level` in `libswresample`), defaulting to
    /// ITU-R BS.775 (`1 / sqrt(2)`). Values above `0.707` boost dialogue clarity on 5.1/7.1 tracks
    /// while `rematrix_maxval = 1.0` guards against clipping.
    center_mix_level: f64,
    /// Remaining leading samples (in source stream sample units) to trim for gapless playback.
    pending_skip_samples: u64,
    /// Trailing samples (in source stream sample units) to discard from the next decoded frame(s).
    pending_discard_padding: u64,
}

/// Disjoint-field borrow view over [`UniversalAudioDecoder`] (excluding `raw_frame`), allowing
/// `process_and_resample` to borrow `self.raw_frame` mutably without temporary allocations.
struct ResampleStateMut<'a> {
    decoder: &'a ffmpeg_next::decoder::Audio,
    resampler: &'a mut Option<ResamplerContext>,
    anchored: &'a mut bool,
    base_pts_us: &'a mut i64,
    samples_since_anchor: &'a mut u64,
    last_in_format: &'a mut Option<Sample>,
    last_in_layout: &'a mut Option<ChannelLayout>,
    last_in_channels: &'a mut Option<u16>,
    last_in_rate: &'a mut Option<u32>,
    last_out_layout: &'a mut Option<ChannelLayout>,
    last_out_channels: &'a mut Option<u16>,
    last_out_rate: &'a mut Option<u32>,
    output_mode: AudioOutputMode,
    target_sample_rate: Option<u32>,
    center_mix_level: f64,
    pending_skip_samples: &'a mut u64,
    pending_discard_padding: &'a mut u64,
}

impl ResampleStateMut<'_> {
    #[inline]
    fn effective_output_rate(&self, in_rate: u32) -> u32 {
        match self.target_sample_rate {
            Some(r) => r.clamp(MIN_AUDIO_SAMPLE_RATE, MAX_AUDIO_SAMPLE_RATE),
            None => in_rate.clamp(MIN_AUDIO_SAMPLE_RATE, MAX_AUDIO_SAMPLE_RATE),
        }
    }

    #[inline]
    fn active_output_rate(&self) -> u32 {
        if let Some(r) = *self.last_out_rate {
            return r.max(MIN_AUDIO_SAMPLE_RATE);
        }
        let fallback_in = self
            .last_in_rate
            .unwrap_or_else(|| self.decoder.rate())
            .max(MIN_AUDIO_SAMPLE_RATE);
        self.effective_output_rate(fallback_in)
    }

    #[inline]
    fn effective_center_mix_level(&self) -> f64 {
        match self.output_mode {
            AudioOutputMode::StereoDialogueBoost => {
                (self.center_mix_level * std::f64::consts::SQRT_2).min(MAX_CENTER_MIX_LEVEL)
            }
            _ => self.center_mix_level,
        }
    }

    #[inline]
    fn expected_pts_us(&self) -> i64 {
        let rate = self.active_output_rate() as i128;
        let delta_us = ((*self.samples_since_anchor as i128 * 1_000_000) / rate) as i64;
        self.base_pts_us.saturating_add(delta_us)
    }
}

impl UniversalAudioDecoder {
    /// Constructs a `UniversalAudioDecoder` from demuxer track parameters.
    pub fn from_parameters(
        params: Parameters,
        time_base: Option<(i32, i32)>,
    ) -> Result<Self, UniversalAudioError> {
        let codec_id = params.id();
        let codec = decoder::find(codec_id).ok_or_else(|| {
            UniversalAudioError::DecoderNotFound(format!("{:?}", codec_id))
        })?;

        let context = CodecContext::from_parameters(params)?;
        let mut decoder = context.decoder().open_as(codec)?.audio()?;
        decoder.set_packet_time_base(Rational(1, 1_000_000));

        let rational_tb = time_base.map(|(num, den)| Rational(num, den));

        Ok(Self {
            decoder,
            resampler: None,
            raw_frame: AudioFrame::empty(),
            time_base: rational_tb,
            anchored: false,
            base_pts_us: 0,
            samples_since_anchor: 0,
            last_in_format: None,
            last_in_layout: None,
            last_in_channels: None,
            last_in_rate: None,
            last_out_layout: None,
            last_out_channels: None,
            last_out_rate: None,
            output_mode: AudioOutputMode::default(),
            target_sample_rate: Some(TARGET_AUDIO_SAMPLE_RATE),
            center_mix_level: DEFAULT_CENTER_MIX_LEVEL,
            pending_skip_samples: 0,
            pending_discard_padding: 0,
        })
    }

    /// Constructs a `UniversalAudioDecoder` directly from an FFmpeg codec ID and optional extradata.
    pub fn from_codec_id(
        codec_id: Id,
        time_base: Option<(i32, i32)>,
        extradata: Option<&[u8]>,
    ) -> Result<Self, UniversalAudioError> {
        let codec = decoder::find(codec_id).ok_or_else(|| {
            UniversalAudioError::DecoderNotFound(format!("{:?}", codec_id))
        })?;

        let mut context = CodecContext::new_with_codec(codec);

        // SAFETY: Context pointer is valid. Configure default rate/layout for raw decoders like PCM, and extradata if provided.
        unsafe {
            let raw = context.as_mut_ptr();
            if (*raw).sample_rate == 0 {
                (*raw).sample_rate = 48_000;
            }
            if (*raw).ch_layout.nb_channels == 0 {
                ffmpeg_next::ffi::av_channel_layout_default(&mut (*raw).ch_layout, 2);
            }
            if let Some(extra) = extradata {
                if !extra.is_empty() {
                    let extra_size = std::os::raw::c_int::try_from(extra.len()).map_err(|_| {
                        UniversalAudioError::InvalidConfig(format!(
                            "audio extradata size {} exceeds c_int::MAX",
                            extra.len()
                        ))
                    })?;
                    let padded_len = extra
                        .len()
                        .checked_add(ffmpeg_next::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize)
                        .ok_or_else(|| {
                            UniversalAudioError::InvalidConfig(
                                "audio extradata allocation size overflow".into(),
                            )
                        })?;
                    let buf = ffmpeg_next::ffi::av_malloc(padded_len) as *mut u8;
                    if buf.is_null() {
                        return Err(UniversalAudioError::InvalidConfig(format!(
                            "av_malloc failed for {padded_len} bytes of audio extradata"
                        )));
                    }
                    std::ptr::copy_nonoverlapping(extra.as_ptr(), buf, extra.len());
                    std::ptr::write_bytes(
                        buf.add(extra.len()),
                        0,
                        ffmpeg_next::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize,
                    );
                    (*raw).extradata = buf;
                    (*raw).extradata_size = extra_size;
                }
            }
        }

        let mut decoder = context.decoder().open_as(codec)?.audio()?;
        decoder.set_packet_time_base(Rational(1, 1_000_000));

        let rational_tb = time_base.map(|(num, den)| Rational(num, den));

        Ok(Self {
            decoder,
            resampler: None,
            raw_frame: AudioFrame::empty(),
            time_base: rational_tb,
            anchored: false,
            base_pts_us: 0,
            samples_since_anchor: 0,
            last_in_format: None,
            last_in_layout: None,
            last_in_channels: None,
            last_in_rate: None,
            last_out_layout: None,
            last_out_channels: None,
            last_out_rate: None,
            output_mode: AudioOutputMode::default(),
            target_sample_rate: Some(TARGET_AUDIO_SAMPLE_RATE),
            center_mix_level: DEFAULT_CENTER_MIX_LEVEL,
            pending_skip_samples: 0,
            pending_discard_padding: 0,
        })
    }

    /// Maps an audio codec name string or alias into an `ffmpeg_next::codec::Id`.
    pub fn map_codec_name(name: &str) -> Option<Id> {
        let lower = name.trim().to_ascii_lowercase();
        match lower.as_str() {
            "aac" | "mp4a" | "a_aac" | "a_aac/mpeg4/lc" | "a_aac/mpeg4/sbr" => Some(Id::AAC),
            "mp3" | "mp3lame" | "lame" | "a_mpeg/l3" => Some(Id::MP3),
            "opus" | "libopus" | "a_opus" => Some(Id::OPUS),
            "vorbis" | "libvorbis" | "a_vorbis" => Some(Id::VORBIS),
            "flac" | "a_flac" => Some(Id::FLAC),
            "alac" | "a_alac" => Some(Id::ALAC),
            "truehd" | "a_truehd" => Some(Id::TRUEHD),
            "ac3" | "a_ac3" => Some(Id::AC3),
            "eac3" | "ec-3" | "a_eac3" => Some(Id::EAC3),
            "dts" | "dca" | "a_dts" => Some(Id::DTS),
            "pcm" | "pcm_s16le" | "a_pcm/int/lit" => Some(Id::PCM_S16LE),
            "pcm_s16be" | "a_pcm/int/big" => Some(Id::PCM_S16BE),
            "pcm_s24le" => Some(Id::PCM_S24LE),
            "pcm_s32le" => Some(Id::PCM_S32LE),
            "pcm_f32le" | "a_pcm/float/ieee" => Some(Id::PCM_F32LE),
            _ => decoder::find_by_name(&lower).map(|d| d.id()),
        }
    }

    /// Constructs a `UniversalAudioDecoder` from a codec name string (e.g. "aac", "opus", "dts", "flac") and optional extradata.
    pub fn from_codec_name(
        codec_name: &str,
        time_base: Option<(i32, i32)>,
        extradata: Option<&[u8]>,
    ) -> Result<Self, UniversalAudioError> {
        let codec_id = Self::map_codec_name(codec_name).ok_or_else(|| {
            UniversalAudioError::DecoderNotFound(codec_name.to_string())
        })?;

        Self::from_codec_id(codec_id, time_base, extradata)
    }

    /// Returns the active FFmpeg codec ID.
    #[inline]
    pub fn codec_id(&self) -> Id {
        self.decoder.id()
    }

    /// Returns the memory address of the persistent reusable `AVFrame` backing decoded audio
    /// frames, allowing diagnostics and tests to verify zero per-packet `AVFrame` churn.
    #[inline]
    pub fn persistent_raw_frame_addr(&self) -> usize {
        // SAFETY: `self.raw_frame` owns a valid allocated `AVFrame`; we only inspect its address
        // as an integer without dereferencing or aliasing it.
        unsafe { self.raw_frame.as_ptr() as usize }
    }

    /// Sets or updates the stream timescale (numerator, denominator).
    pub fn set_time_base(&mut self, num: i32, den: i32) {
        self.time_base = Some(Rational(num, den));
    }

    /// Returns the active center-channel downmix coefficient (`center_mix_level`) used when
    /// downmixing 5.1/7.1 surround streams to stereo.
    #[inline]
    pub fn center_mix_level(&self) -> f64 {
        self.center_mix_level
    }

    /// Configures the center-channel downmix coefficient (`center_mix_level`) for 5.1/7.1 -> 2.0
    /// surround downmixing (clamped to `[0.0, MAX_CENTER_MIX_LEVEL]`, default `FRAC_1_SQRT_2`).
    ///
    /// Invalidates the cached `libswresample` context so the updated downmix matrix (with
    /// `rematrix_maxval = 1.0` clipping protection) takes effect immediately on the next frame.
    pub fn set_center_mix_level(&mut self, level: f64) {
        let clamped = if level.is_finite() {
            level.clamp(0.0, MAX_CENTER_MIX_LEVEL)
        } else {
            DEFAULT_CENTER_MIX_LEVEL
        };
        if (self.center_mix_level - clamped).abs() > f64::EPSILON {
            self.center_mix_level = clamped;
            self.resampler = None;
        }
    }

    /// Returns the active output channel layout mode.
    #[inline]
    pub fn output_mode(&self) -> AudioOutputMode {
        self.output_mode
    }

    /// Updates the output channel layout mode (`Stereo`, `StereoDialogueBoost`,
    /// `SurroundPassthrough`, or `Mono`).
    ///
    /// Invalidates the cached `libswresample` context so live switching takes effect immediately
    /// on the next decoded frame.
    pub fn set_output_mode(&mut self, mode: AudioOutputMode) {
        if self.output_mode != mode {
            self.output_mode = mode;
            self.resampler = None;
            self.last_out_layout = None;
            self.last_out_channels = None;
        }
    }

    /// Returns the configured target output sample rate, or `None` when native Hi-Res sample-rate
    /// preservation is active. Defaults to `Some(48_000)`.
    #[inline]
    pub fn target_sample_rate(&self) -> Option<u32> {
        self.target_sample_rate
    }

    /// Configures the target output sample rate.
    ///
    /// - `Some(rate)` resamples all audio to `rate` clamped to `8_000..=384_000` Hz.
    /// - `None` enables native Hi-Res mode, preserving the stream's native sample rate
    ///   (clamped safely to `8_000..=384_000` Hz, e.g. 44.1 / 48 / 88.2 / 96 / 192 kHz FLAC/PCM)
    ///   without lossy resampling.
    ///
    /// Invalidates the cached `libswresample` context so changes take effect immediately.
    pub fn set_target_sample_rate(&mut self, rate: Option<u32>) {
        let normalized = rate.map(|r| r.clamp(MIN_AUDIO_SAMPLE_RATE, MAX_AUDIO_SAMPLE_RATE));
        if self.target_sample_rate != normalized {
            if self.anchored {
                self.base_pts_us = self.expected_pts_us();
                self.samples_since_anchor = 0;
            }
            self.target_sample_rate = normalized;
            self.resampler = None;
            self.last_out_rate = None;
        }
    }

    /// Returns the detected source stream sample rate in Hz (falls back to the decoder context rate).
    #[inline]
    pub fn source_sample_rate(&self) -> u32 {
        self.last_in_rate.unwrap_or_else(|| self.decoder.rate())
    }

    /// Returns the detected source stream channel count (falls back to the decoder context count).
    #[inline]
    pub fn source_channels(&self) -> u16 {
        self.last_in_channels
            .unwrap_or_else(|| self.decoder.channels())
    }

    /// Resolves the effective output sample rate in Hz for an input frame rate `in_rate`.
    #[inline]
    fn effective_output_rate(&self, in_rate: u32) -> u32 {
        match self.target_sample_rate {
            Some(r) => r.clamp(MIN_AUDIO_SAMPLE_RATE, MAX_AUDIO_SAMPLE_RATE),
            None => in_rate.clamp(MIN_AUDIO_SAMPLE_RATE, MAX_AUDIO_SAMPLE_RATE),
        }
    }

    /// Returns the active output sample rate used for sample-accurate clock progression.
    #[inline]
    fn active_output_rate(&self) -> u32 {
        if let Some(r) = self.last_out_rate {
            return r.max(MIN_AUDIO_SAMPLE_RATE);
        }
        let fallback_in = self.source_sample_rate().max(MIN_AUDIO_SAMPLE_RATE);
        self.effective_output_rate(fallback_in)
    }

    /// Maximum tolerated drift (in microseconds) before re-anchoring the continuous sample clock.
    const CONTINUITY_REANCHOR_THRESHOLD_US: i64 = 2_000;

    /// Computes the expected continuous sample clock timestamp in microseconds.
    #[inline]
    fn expected_pts_us(&self) -> i64 {
        let rate = self.active_output_rate() as i128;
        let delta_us = ((self.samples_since_anchor as i128 * 1_000_000) / rate) as i64;
        self.base_pts_us.saturating_add(delta_us)
    }

    /// Drains all currently available decoded audio frames from `self.decoder` using the
    /// persistent `self.raw_frame` buffer (reused via `av_frame_unref`), resampling and
    /// appending them to `output_frames`.
    fn receive_frames_into(
        &mut self,
        fallback_pts_us: Option<i64>,
        output_frames: &mut Vec<AudioFramePCM>,
    ) -> Result<(), UniversalAudioError> {
        loop {
            // SAFETY: `self.raw_frame.as_mut_ptr()` points to a valid `AVFrame` owned by `self`.
            // Unreferencing before `receive_frame` clears stale buffers/side-data while retaining
            // the persistent `AVFrame` struct itself across packets.
            unsafe {
                ffmpeg_next::ffi::av_frame_unref(self.raw_frame.as_mut_ptr());
            }
            if self.decoder.receive_frame(&mut self.raw_frame).is_err() {
                break;
            }
            let mut state = ResampleStateMut {
                decoder: &self.decoder,
                resampler: &mut self.resampler,
                anchored: &mut self.anchored,
                base_pts_us: &mut self.base_pts_us,
                samples_since_anchor: &mut self.samples_since_anchor,
                last_in_format: &mut self.last_in_format,
                last_in_layout: &mut self.last_in_layout,
                last_in_channels: &mut self.last_in_channels,
                last_in_rate: &mut self.last_in_rate,
                last_out_layout: &mut self.last_out_layout,
                last_out_channels: &mut self.last_out_channels,
                last_out_rate: &mut self.last_out_rate,
                output_mode: self.output_mode,
                target_sample_rate: self.target_sample_rate,
                center_mix_level: self.center_mix_level,
                pending_skip_samples: &mut self.pending_skip_samples,
                pending_discard_padding: &mut self.pending_discard_padding,
            };
            if let Some(pcm_frame) =
                Self::process_and_resample_with_state(&mut state, &mut self.raw_frame, fallback_pts_us)?
            {
                output_frames.push(pcm_frame);
            }
        }
        Ok(())
    }

    /// Sends an `AVPacket` pointer to `self.decoder` (handling `EAGAIN` backpressure) and drains
    /// all decoded, resampled, and gapless-trimmed [`AudioFramePCM`] chunks.
    ///
    /// # Safety
    /// `av_pkt` must be a valid non-null pointer to an `AVPacket` whose buffer remains live for
    /// the duration of this call.
    // SAFETY: Caller must provide a valid non-null `AVPacket` pointer outliving `avcodec_send_packet`.
    unsafe fn send_av_packet_and_drain(
        &mut self,
        av_pkt: *const ffmpeg_next::ffi::AVPacket,
        valid_pts_us: Option<i64>,
    ) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        let mut output_frames = Vec::new();
        // SAFETY: Caller guarantees `av_pkt` is a valid `AVPacket` pointer; `self.decoder.as_mut_ptr()`
        // is a valid opened `AVCodecContext`. `avcodec_send_packet` does not free `av_pkt`.
        let send_ret = unsafe { ffmpeg_next::ffi::avcodec_send_packet(self.decoder.as_mut_ptr(), av_pkt) };
        if send_ret < 0 {
            let err = FfmpegError::from(send_ret);
            if matches!(
                err,
                FfmpegError::Other { errno }
                    if errno == ffmpeg_next::ffi::EAGAIN || errno == ffmpeg_next::ffi::EWOULDBLOCK
            ) {
                self.receive_frames_into(valid_pts_us, &mut output_frames)?;
                // SAFETY: Same invariants as the initial `avcodec_send_packet` call above.
                let retry_ret = unsafe {
                    ffmpeg_next::ffi::avcodec_send_packet(self.decoder.as_mut_ptr(), av_pkt)
                };
                if retry_ret < 0 {
                    return Err(FfmpegError::from(retry_ret).into());
                }
            } else {
                return Err(err.into());
            }
        }

        self.receive_frames_into(valid_pts_us, &mut output_frames)?;
        Ok(output_frames)
    }

    /// Decodes raw compressed audio packet bytes with an optional presentation timestamp in
    /// microseconds.
    ///
    /// - `0`-byte payloads are safely ignored as a zero-allocation no-op so FFmpeg never enters
    ///   spurious EOF draining mode.
    /// - When `pts_us` is `None` or `AV_NOPTS_VALUE`, the continuous sample clock
    ///   (`base_pts_us + samples * 1_000_000 / 48_000`) synthesizes monotonic sample-accurate
    ///   timestamps without re-anchoring to invalid sentinel values.
    pub fn decode_packet_optional_pts_us(
        &mut self,
        data: &[u8],
        pts_us: Option<i64>,
    ) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        if data.is_empty() {
            return Ok(Vec::new());
        }

        let valid_pts_us = pts_us.filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE);
        let mut pkt = Packet::copy(data);
        if let Some(ts) = valid_pts_us {
            pkt.set_pts(Some(ts));
        }

        // SAFETY: `pkt` owns a valid `AVPacket` for the entire duration of `send_av_packet_and_drain`.
        unsafe { self.send_av_packet_and_drain(pkt.as_ptr(), valid_pts_us) }
    }

    /// Decodes raw compressed audio packet bytes with explicit presentation timestamp in microseconds.
    ///
    /// Tracks continuous sample progression in exact integer samples (`base_pts_us + samples * 1_000_000 / 48_000`)
    /// and only re-anchors `base_pts_us` when the decoded frame PTS diverges from the expected
    /// continuous sample clock by more than `2_000 us` (2 ms).
    pub fn decode_packet_us(
        &mut self,
        data: &[u8],
        pts_us: i64,
    ) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        let opt_pts = (pts_us != ffmpeg_next::ffi::AV_NOPTS_VALUE).then_some(pts_us);
        self.decode_packet_optional_pts_us(data, opt_pts)
    }

    /// Decodes raw compressed audio packet bytes with explicit presentation timestamp in milliseconds.
    pub fn decode_packet(
        &mut self,
        packet_data: &[u8],
        pts_ms: u64,
    ) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        if packet_data.is_empty() {
            return Ok(Vec::new());
        }
        let pts_us = (pts_ms as i64).saturating_mul(1000);
        self.decode_packet_us(packet_data, pts_us)
    }

    /// Decodes raw compressed audio packet bytes with optional microsecond PTS and Opus/AAC
    /// gapless trim metadata (`skip_samples` leading samples to skip, `discard_padding` trailing
    /// samples to discard from `AV_PKT_DATA_SKIP_SAMPLES`).
    pub fn decode_packet_with_gapless(
        &mut self,
        data: &[u8],
        pts_us: Option<i64>,
        skip_samples: u32,
        discard_padding: u32,
    ) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        if skip_samples > 0 {
            self.pending_skip_samples = self
                .pending_skip_samples
                .saturating_add(u64::from(skip_samples));
        }
        if discard_padding > 0 {
            self.pending_discard_padding = self
                .pending_discard_padding
                .saturating_add(u64::from(discard_padding));
        }
        self.decode_packet_optional_pts_us(data, pts_us)
    }

    /// Decodes a raw FFmpeg [`Packet`] directly without copying its compressed payload bytes into
    /// a Rust `Vec<u8>`, applying optional presentation timestamp (`pts_ms` in milliseconds) and
    /// Opus/AAC gapless trim counts (`skip_samples`, `discard_padding`).
    ///
    /// Shares the persistent `raw_frame`, resampler, sample clock, and gapless trimming pipeline
    /// with [`Self::decode_packet_with_gapless`].
    pub fn decode_raw_packet_with_gapless(
        &mut self,
        pkt: &Packet,
        pts_ms: Option<i64>,
        skip_samples: u32,
        discard_padding: u32,
    ) -> Result<Vec<AudioFramePCM>, CodecError> {
        let pts_us = pts_ms
            .filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE)
            .map(|ms| ms.saturating_mul(1000));
        self.decode_raw_packet_us_with_gapless(pkt, pts_us, skip_samples, discard_padding)
    }

    /// Like [`Self::decode_raw_packet_with_gapless`], accepting sub-millisecond `pts_us` directly.
    pub fn decode_raw_packet_us_with_gapless(
        &mut self,
        pkt: &Packet,
        pts_us: Option<i64>,
        skip_samples: u32,
        discard_padding: u32,
    ) -> Result<Vec<AudioFramePCM>, CodecError> {
        if pkt.size() == 0 || pkt.data().is_none_or(|d| d.is_empty()) {
            return Ok(Vec::new());
        }

        let valid_pts_us = pts_us.filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE);

        // Build a shallow stack view of `*pkt.as_ptr()` so normalized microsecond timestamps can
        // be supplied without mutating `pkt` or copying its compressed payload buffer.
        // `avcodec_send_packet` takes `const AVPacket *` and calls `av_packet_ref` (atomic
        // refcount increment, zero payload copy); `shallow` is never passed to `av_packet_unref`.
        // SAFETY: `pkt.as_ptr()` points to a valid `AVPacket` owned by `pkt` for the duration of
        // this call. Side-data pointer and length are validated before reading 8 bytes.
        let (shallow, eff_skip, eff_discard) = unsafe {
            let raw_ptr = pkt.as_ptr();
            let mut copy: ffmpeg_next::ffi::AVPacket = *raw_ptr;
            copy.pts = valid_pts_us.unwrap_or(ffmpeg_next::ffi::AV_NOPTS_VALUE);
            copy.dts = ffmpeg_next::ffi::AV_NOPTS_VALUE;
            // Clear `AV_PKT_FLAG_DISCARD` so libavcodec (notably FFmpeg 6.x on MP4 AAC edit-list
            // priming packets) never drops the priming frame before our post-resample gapless
            // trimmer processes `skip_samples`/`discard_padding`, preventing double-trimming and
            // preserving bit-exact parity with `decode_packet_with_gapless`.
            copy.flags &= !ffmpeg_next::ffi::AV_PKT_FLAG_DISCARD;

            // Avoid double-trimming `AV_PKT_DATA_SKIP_SAMPLES`:
            // When `AV_PKT_DATA_SKIP_SAMPLES` is the sole side-data entry, hide it from `shallow`
            // so our post-resample trimmer handles it bit-identically to `decode_packet_with_gapless`.
            // When additional side-data entries coexist, subtract the packet's own skip/discard
            // counts so FFmpeg trims once and Rust does not trim a second time.
            let mut eff_skip = skip_samples;
            let mut eff_discard = discard_padding;
            let mut sd_size: usize = 0;
            let sd_ptr = ffmpeg_next::ffi::av_packet_get_side_data(
                raw_ptr,
                ffmpeg_next::ffi::AVPacketSideDataType::AV_PKT_DATA_SKIP_SAMPLES,
                &mut sd_size,
            );
            if !sd_ptr.is_null() && sd_size >= 8 {
                if copy.side_data_elems == 1 {
                    copy.side_data = std::ptr::null_mut();
                    copy.side_data_elems = 0;
                } else {
                    let bytes = std::slice::from_raw_parts(sd_ptr, 8);
                    let pkt_skip = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    let pkt_discard = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                    eff_skip = eff_skip.saturating_sub(pkt_skip);
                    eff_discard = eff_discard.saturating_sub(pkt_discard);
                }
            }
            (copy, eff_skip, eff_discard)
        };

        if eff_skip > 0 {
            self.pending_skip_samples = self
                .pending_skip_samples
                .saturating_add(u64::from(eff_skip));
        }
        if eff_discard > 0 {
            self.pending_discard_padding = self
                .pending_discard_padding
                .saturating_add(u64::from(eff_discard));
        }

        // SAFETY: `&shallow` points to a valid stack `AVPacket` whose backing `AVBufferRef` is
        // kept alive by `pkt` for the entire `send_av_packet_and_drain` call.
        let res = unsafe { self.send_av_packet_and_drain(&shallow, valid_pts_us) };
        res.map_err(CodecError::from)
    }

    /// Resets internal decoder buffers and resampler state (for random-access seek).
    pub fn flush_buffers(&mut self) {
        self.decoder.flush();
        // SAFETY: `self.raw_frame.as_mut_ptr()` is a valid `AVFrame` owned by `self`.
        unsafe {
            ffmpeg_next::ffi::av_frame_unref(self.raw_frame.as_mut_ptr());
        }
        self.resampler = None;
        self.last_in_format = None;
        self.last_in_layout = None;
        self.last_in_channels = None;
        self.last_in_rate = None;
        self.last_out_layout = None;
        self.last_out_channels = None;
        self.last_out_rate = None;
        self.anchored = false;
        self.base_pts_us = 0;
        self.samples_since_anchor = 0;
        self.pending_skip_samples = 0;
        self.pending_discard_padding = 0;
    }

    /// Flushes residual buffered frames from the decoder and the resampler delay line,
    /// and resets the decoder state (`avcodec_flush_buffers`, resampler, and sample counters)
    /// so subsequent post-seek packets decode cleanly.
    pub fn flush(&mut self) -> Result<Vec<AudioFramePCM>, UniversalAudioError> {
        let _ = self.decoder.send_eof();

        let mut output_frames = Vec::new();
        loop {
            // SAFETY: `self.raw_frame.as_mut_ptr()` points to a valid `AVFrame` owned by `self`.
            unsafe {
                ffmpeg_next::ffi::av_frame_unref(self.raw_frame.as_mut_ptr());
            }
            if self.decoder.receive_frame(&mut self.raw_frame).is_err() {
                break;
            }
            let fallback_us = Some(self.expected_pts_us());
            let mut state = ResampleStateMut {
                decoder: &self.decoder,
                resampler: &mut self.resampler,
                anchored: &mut self.anchored,
                base_pts_us: &mut self.base_pts_us,
                samples_since_anchor: &mut self.samples_since_anchor,
                last_in_format: &mut self.last_in_format,
                last_in_layout: &mut self.last_in_layout,
                last_in_channels: &mut self.last_in_channels,
                last_in_rate: &mut self.last_in_rate,
                last_out_layout: &mut self.last_out_layout,
                last_out_channels: &mut self.last_out_channels,
                last_out_rate: &mut self.last_out_rate,
                output_mode: self.output_mode,
                target_sample_rate: self.target_sample_rate,
                center_mix_level: self.center_mix_level,
                pending_skip_samples: &mut self.pending_skip_samples,
                pending_discard_padding: &mut self.pending_discard_padding,
            };
            if let Ok(Some(pcm_frame)) =
                Self::process_and_resample_with_state(&mut state, &mut self.raw_frame, fallback_us)
            {
                output_frames.push(pcm_frame);
            }
        }

        // Flush resampler internal delay buffer if active
        let flush_dst_layout = self.last_out_layout.unwrap_or(ChannelLayout::STEREO);
        let flush_dst_channels = self.last_out_channels.unwrap_or(TARGET_AUDIO_CHANNELS);
        let flush_dst_rate = self.active_output_rate();
        if let Some(ref mut resampler) = self.resampler {
            if let Some(delay) = resampler.delay() {
                if delay.output > 0 {
                    let delay_samples = delay.output as usize;
                    let dst_format = Sample::F32(Type::Packed);
                    let mut flush_frame =
                        AudioFrame::new(dst_format, delay_samples, flush_dst_layout);
                    flush_frame.set_rate(flush_dst_rate);

                    if resampler.flush(&mut flush_frame).is_ok() && flush_frame.samples() > 0 {
                        let flushed_samples_count = flush_frame.samples();
                        let plane = flush_frame.plane::<f32>(0);
                        let expected_floats =
                            flushed_samples_count.saturating_mul(flush_dst_channels as usize);
                        let active_plane = &plane[..expected_floats.min(plane.len())];
                        let samples: Vec<f32> = active_plane
                            .iter()
                            .map(|&s| limit_decoded_sample(s))
                            .collect();
                        let pts_us = self.expected_pts_us();
                        let pts_ms = (pts_us.max(0) / 1000) as u64;
                        self.samples_since_anchor += flushed_samples_count as u64;

                        if let Ok(pcm_frame) = AudioFramePCM::new(
                            flush_dst_rate,
                            flush_dst_channels,
                            pts_ms,
                            samples,
                        ) {
                            output_frames.push(pcm_frame);
                        }
                    }
                }
            }
        }

        // Reset the codec context buffers, resampler, and sample clock so future post-seek packets decode cleanly.
        self.flush_buffers();

        Ok(output_frames)
    }

    /// Resamples a decoded raw frame into the configured output layout and sample rate
    /// (default: 48 kHz stereo f32) and packages it into `AudioFramePCM`.
    ///
    /// Automatically re-initializes the `libswresample` context whenever input or target
    /// format, sample rate, channel layout, or channel count changes mid-stream.
    /// Returns `Ok(None)` when the input frame has zero samples or the resampler buffers a small
    /// priming frame without emitting output samples yet.
    #[cfg_attr(not(test), allow(dead_code))]
    fn process_and_resample(
        &mut self,
        raw_frame: &mut AudioFrame,
        fallback_pts_us: Option<i64>,
    ) -> Result<Option<AudioFramePCM>, UniversalAudioError> {
        let mut state = ResampleStateMut {
            decoder: &self.decoder,
            resampler: &mut self.resampler,
            anchored: &mut self.anchored,
            base_pts_us: &mut self.base_pts_us,
            samples_since_anchor: &mut self.samples_since_anchor,
            last_in_format: &mut self.last_in_format,
            last_in_layout: &mut self.last_in_layout,
            last_in_channels: &mut self.last_in_channels,
            last_in_rate: &mut self.last_in_rate,
            last_out_layout: &mut self.last_out_layout,
            last_out_channels: &mut self.last_out_channels,
            last_out_rate: &mut self.last_out_rate,
            output_mode: self.output_mode,
            target_sample_rate: self.target_sample_rate,
            center_mix_level: self.center_mix_level,
            pending_skip_samples: &mut self.pending_skip_samples,
            pending_discard_padding: &mut self.pending_discard_padding,
        };
        Self::process_and_resample_with_state(&mut state, raw_frame, fallback_pts_us)
    }

    /// Core resampler + continuous sample clock + gapless trim implementation operating on
    /// disjoint mutable field borrows so `self.raw_frame` can be reused with zero allocation.
    fn process_and_resample_with_state(
        state: &mut ResampleStateMut<'_>,
        raw_frame: &mut AudioFrame,
        fallback_pts_us: Option<i64>,
    ) -> Result<Option<AudioFramePCM>, UniversalAudioError> {
        if raw_frame.samples() == 0 {
            return Ok(None);
        }

        let frame_in_pts_us = raw_frame
            .timestamp()
            .filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE)
            .or_else(|| {
                raw_frame
                    .pts()
                    .filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE)
            })
            .or_else(|| fallback_pts_us.filter(|&t| t != ffmpeg_next::ffi::AV_NOPTS_VALUE));

        match frame_in_pts_us {
            Some(in_pts) => {
                let expected_us = state.expected_pts_us();
                if !*state.anchored
                    || in_pts.abs_diff(expected_us) > Self::CONTINUITY_REANCHOR_THRESHOLD_US as u64
                {
                    *state.base_pts_us = in_pts;
                    *state.samples_since_anchor = 0;
                    *state.anchored = true;
                }
            }
            None => {
                // Missing / AV_NOPTS_VALUE timestamp: keep continuous sample clock monotonic.
                if !*state.anchored {
                    *state.base_pts_us = 0;
                    *state.samples_since_anchor = 0;
                    *state.anchored = true;
                }
            }
        }

        let in_format = match raw_frame.format() {
            Sample::None => match state.decoder.format() {
                Sample::None => {
                    return Err(UniversalAudioError::InvalidConfig(
                        "decoded audio frame has Sample::None format".into(),
                    ));
                }
                dec_fmt => {
                    raw_frame.set_format(dec_fmt);
                    dec_fmt
                }
            },
            fmt => fmt,
        };

        let in_layout = effective_layout(raw_frame, state.decoder);
        if raw_frame.channel_layout() != in_layout {
            raw_frame.set_channel_layout(in_layout);
        }
        let in_channels = (in_layout.channels().max(1)) as u16;

        let in_rate = if raw_frame.rate() > 0 {
            raw_frame.rate()
        } else if state.decoder.rate() > 0 {
            state.decoder.rate()
        } else {
            state.last_in_rate.unwrap_or(TARGET_AUDIO_SAMPLE_RATE)
        };
        if raw_frame.rate() != in_rate {
            raw_frame.set_rate(in_rate);
        }

        let dst_format = Sample::F32(Type::Packed);
        let (dst_layout, dst_channels) = resolve_output_layout(state.output_mode, in_layout);
        let dst_rate = state.effective_output_rate(in_rate);

        // Preserve continuous sample-clock PTS if the effective output rate changes mid-stream.
        if let Some(prev_out_rate) = *state.last_out_rate {
            if prev_out_rate != dst_rate && *state.anchored {
                *state.base_pts_us = state.expected_pts_us();
                *state.samples_since_anchor = 0;
            }
        }

        // Reconfigure resampler if input or output format, layout, channel count, or rate changed
        let needs_new_resampler = match (
            &*state.resampler,
            *state.last_in_format,
            *state.last_in_layout,
            *state.last_in_channels,
            *state.last_in_rate,
            *state.last_out_layout,
            *state.last_out_channels,
            *state.last_out_rate,
        ) {
            (Some(_), Some(f), Some(l), Some(c), Some(r), Some(ol), Some(oc), Some(or_)) => {
                f != in_format
                    || l != in_layout
                    || c != in_channels
                    || r != in_rate
                    || ol != dst_layout
                    || oc != dst_channels
                    || or_ != dst_rate
            }
            _ => true,
        };

        if needs_new_resampler {
            *state.resampler = None;
            let mut swr = ResamplerContext::get(
                in_format,
                in_layout,
                in_rate,
                dst_format,
                dst_layout,
                dst_rate,
            )?;
            let apply_downmix_matrix = matches!(
                state.output_mode,
                AudioOutputMode::Stereo | AudioOutputMode::StereoDialogueBoost
            ) || (in_channels > dst_channels && dst_channels <= 2);
            if apply_downmix_matrix {
                let effective_center = state.effective_center_mix_level();
                // Configure ITU-R BS.775 / dialogue-boosted downmix matrix with clipping guard
                // (`rematrix_maxval = 1.0`, `center_mix_level = effective_center`) and re-init
                // SwrContext so 5.1/7.1 -> 2.0/1.0 downmixes preserve dialogue clarity without clipping.
                // SAFETY: `swr.as_mut_ptr()` is a valid initialized `SwrContext` owned by `swr`;
                // option names are static NUL-terminated C strings and `swr_init` re-initializes the
                // matrix in place.
                unsafe {
                    let raw_swr = swr.as_mut_ptr();
                    if !raw_swr.is_null() {
                        let obj = raw_swr as *mut std::os::raw::c_void;
                        let _ = ffmpeg_next::ffi::av_opt_set_double(
                            obj,
                            c"rematrix_maxval".as_ptr(),
                            1.0,
                            0,
                        );
                        let _ = ffmpeg_next::ffi::av_opt_set_double(
                            obj,
                            c"center_mix_level".as_ptr(),
                            effective_center,
                            0,
                        );
                        let init_ret = ffmpeg_next::ffi::swr_init(raw_swr);
                        if init_ret < 0 {
                            return Err(UniversalAudioError::Ffmpeg(FfmpegError::from(init_ret)));
                        }
                    }
                }
            }
            *state.resampler = Some(swr);
            *state.last_in_format = Some(in_format);
            *state.last_in_layout = Some(in_layout);
            *state.last_in_channels = Some(in_channels);
            *state.last_in_rate = Some(in_rate);
            *state.last_out_layout = Some(dst_layout);
            *state.last_out_channels = Some(dst_channels);
            *state.last_out_rate = Some(dst_rate);
        }

        let resampler = state.resampler.as_mut().expect("resampler initialized");
        let mut out_frame = AudioFrame::empty();
        let _ = resampler.run(raw_frame, &mut out_frame)?;

        let out_samples_count = out_frame.samples();
        if out_samples_count == 0 {
            return Ok(None);
        }

        let plane = out_frame.plane::<f32>(0);
        let expected_floats = out_samples_count.saturating_mul(dst_channels as usize);
        let active_plane = &plane[..expected_floats.min(plane.len())];
        let mut samples: Vec<f32> = active_plane
            .iter()
            .map(|&s| limit_decoded_sample(s))
            .collect();

        let mut remaining_frames = samples.len() / (dst_channels as usize);
        let mut trimmed_leading_frames: u64 = 0;

        // Apply Opus/AAC gapless leading sample trim (`skip_samples` scaled from `in_rate` to `dst_rate`).
        if *state.pending_skip_samples > 0 && remaining_frames > 0 {
            let skip_out_total = if in_rate == dst_rate {
                *state.pending_skip_samples
            } else {
                ((*state.pending_skip_samples as u128 * dst_rate as u128 + (in_rate as u128 / 2))
                    / in_rate.max(1) as u128) as u64
            };
            let to_skip = (skip_out_total as usize).min(remaining_frames);
            if to_skip > 0 {
                samples.drain(..to_skip * (dst_channels as usize));
                remaining_frames -= to_skip;
                trimmed_leading_frames = to_skip as u64;
                let consumed_in = if in_rate == dst_rate {
                    to_skip as u64
                } else {
                    ((to_skip as u128 * in_rate as u128 + (dst_rate as u128 / 2))
                        / dst_rate as u128) as u64
                };
                *state.pending_skip_samples =
                    state.pending_skip_samples.saturating_sub(consumed_in);
            }
        }

        // Apply Opus/AAC gapless trailing sample discard (`discard_padding` scaled to `dst_rate`).
        if *state.pending_discard_padding > 0 && remaining_frames > 0 {
            let discard_out_total = if in_rate == dst_rate {
                *state.pending_discard_padding
            } else {
                ((*state.pending_discard_padding as u128 * dst_rate as u128
                    + (in_rate as u128 / 2))
                    / in_rate.max(1) as u128) as u64
            };
            let to_discard = (discard_out_total as usize).min(remaining_frames);
            if to_discard > 0 {
                remaining_frames -= to_discard;
                samples.truncate(remaining_frames * (dst_channels as usize));
                let consumed_in = if in_rate == dst_rate {
                    to_discard as u64
                } else {
                    ((to_discard as u128 * in_rate as u128 + (dst_rate as u128 / 2))
                        / dst_rate as u128) as u64
                };
                *state.pending_discard_padding =
                    state.pending_discard_padding.saturating_sub(consumed_in);
            }
        }

        if remaining_frames == 0 {
            *state.samples_since_anchor += out_samples_count as u64;
            return Ok(None);
        }

        *state.samples_since_anchor += trimmed_leading_frames;
        let frame_pts_us = state.expected_pts_us();
        let frame_pts_ms = (frame_pts_us.max(0) / 1000) as u64;
        *state.samples_since_anchor += remaining_frames as u64;

        AudioFramePCM::new(dst_rate, dst_channels, frame_pts_ms, samples)
            .map(Some)
            .map_err(UniversalAudioError::Frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_universal_audio_decoder_instantiation() {
        let _ = ffmpeg_next::init();
        let test_codecs = [
            ("aac", Id::AAC),
            ("mp3", Id::MP3),
            ("opus", Id::OPUS),
            ("flac", Id::FLAC),
            ("ac3", Id::AC3),
            ("eac3", Id::EAC3),
            ("dts", Id::DTS),
            ("pcm_s16le", Id::PCM_S16LE),
        ];

        for (name, id) in test_codecs {
            let dec = UniversalAudioDecoder::from_codec_id(id, Some((1, 48000)), None);
            assert!(dec.is_ok(), "Failed to instantiate audio decoder for {name}: {:?}", dec.err());
            assert_eq!(dec.unwrap().codec_id(), id);
        }

        // Vorbis decoder availability in host system
        assert!(decoder::find(Id::VORBIS).is_some(), "Vorbis decoder must be available in system FFmpeg");

        // Verify alias mapping for DTS and DCA
        let dec_dts = UniversalAudioDecoder::from_codec_name("dts", Some((1, 48000)), None);
        assert!(dec_dts.is_ok(), "from_codec_name('dts') must succeed: {:?}", dec_dts.err());
        assert_eq!(dec_dts.unwrap().codec_id(), Id::DTS);

        let dec_dca = UniversalAudioDecoder::from_codec_name("dca", Some((1, 48000)), None);
        assert!(dec_dca.is_ok(), "from_codec_name('dca') must succeed: {:?}", dec_dca.err());
        assert_eq!(dec_dca.unwrap().codec_id(), Id::DTS);
    }

    fn ensure_48k_aac_fixture() -> std::path::PathBuf {
        let dir = std::path::PathBuf::from("/tmp/syncplay_codecs_challenge");
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let path = dir.join("aac_48k_subms.aac");
        if !path.exists() {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=0.4",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-c:a",
                    "aac",
                    "-f",
                    "adts",
                ])
                .arg(&path)
                .status()
                .expect("run ffmpeg for aac fixture");
            assert!(status.success(), "ffmpeg must create aac_48k_subms.aac");
        }
        path
    }

    #[test]
    fn test_aac_sub_ms_continuous_pts_and_reanchor() {
        let _ = ffmpeg_next::init();
        let path = ensure_48k_aac_fixture();
        let mut ictx = ffmpeg_next::format::input(&path).expect("open aac");
        let stream = ictx
            .streams()
            .best(ffmpeg_next::media::Type::Audio)
            .expect("audio stream");
        let stream_index = stream.index();

        let mut dec = UniversalAudioDecoder::from_parameters(
            stream.parameters(),
            Some((stream.time_base().0, stream.time_base().1)),
        )
        .expect("aac decoder");

        let packets: Vec<Vec<u8>> = ictx
            .packets()
            .filter(|(s, _)| s.index() == stream_index)
            .map(|(_, p)| p.data().unwrap_or(&[]).to_vec())
            .collect();
        assert!(packets.len() >= 10, "expected >= 10 AAC packets");

        // Feed truncated millisecond timestamps (21.333ms per 1024-sample frame -> 0, 21, 42, 64, 85, ...)
        let mut emitted_pts = Vec::new();
        for (idx, pkt) in packets.iter().take(6).enumerate() {
            let truncated_ms = ((idx as u64) * 1024 * 1000) / 48_000;
            let frames = dec.decode_packet(pkt, truncated_ms).expect("decode_packet");
            for f in frames {
                emitted_pts.push((f.pts_ms, f.samples.len() / 2));
            }
        }
        assert!(emitted_pts.len() >= 4, "expected >= 4 decoded frames");

        // Verify continuous sample-accurate PTS progression (no re-anchor drift)
        let mut cumulative_samples = 0u64;
        for (pts_ms, sample_count) in &emitted_pts {
            let expected_ms = (cumulative_samples * 1000) / 48_000;
            assert_eq!(
                *pts_ms, expected_ms,
                "Expected sample-accurate PTS {}ms, got {}ms",
                expected_ms, pts_ms
            );
            cumulative_samples += *sample_count as u64;
        }

        // Now feed a discontinuous PTS jump (+500_000 us = +500 ms > 2_000 us threshold) via decode_packet_us
        let jump_us = ((cumulative_samples as i64) * 1_000_000 / 48_000) + 500_000;
        let jump_frames = dec
            .decode_packet_us(&packets[6], jump_us)
            .expect("decode_packet_us jump");
        assert!(!jump_frames.is_empty());
        assert_eq!(jump_frames[0].pts_ms, (jump_us / 1000) as u64);
    }

    #[test]
    fn test_audio_flush_resets_counters_and_resumes_cleanly() {
        let _ = ffmpeg_next::init();
        let path = ensure_48k_aac_fixture();
        let mut ictx = ffmpeg_next::format::input(&path).expect("open aac");
        let stream = ictx
            .streams()
            .best(ffmpeg_next::media::Type::Audio)
            .expect("audio stream");
        let stream_index = stream.index();

        let mut dec = UniversalAudioDecoder::from_parameters(
            stream.parameters(),
            Some((stream.time_base().0, stream.time_base().1)),
        )
        .expect("aac decoder");

        let packets: Vec<Vec<u8>> = ictx
            .packets()
            .filter(|(s, _)| s.index() == stream_index)
            .map(|(_, p)| p.data().unwrap_or(&[]).to_vec())
            .collect();

        let _ = dec.decode_packet_us(&packets[0], 0).expect("pkt 0");
        let _ = dec.decode_packet_us(&packets[1], 21_333).expect("pkt 1");

        let _ = dec.flush().expect("flush");
        assert!(!dec.anchored);
        assert_eq!(dec.base_pts_us, 0);
        assert_eq!(dec.samples_since_anchor, 0);
        assert!(dec.resampler.is_none());

        // Immediately decode post-seek packet at 120s
        let resumed = dec
            .decode_packet_us(&packets[2], 120_000_000)
            .expect("post-flush decode");
        assert!(!resumed.is_empty(), "post-seek packet must decode cleanly");
        assert_eq!(resumed[0].pts_ms, 120_000);
    }

    #[test]
    fn test_mid_stream_audio_resampler_parameter_changes() {
        let _ = ffmpeg_next::init();
        let mut dec =
            UniversalAudioDecoder::from_codec_id(Id::PCM_S16LE, Some((1, 48_000)), None)
                .expect("pcm decoder");

        // Switch across sample formats, sample rates, and channel layouts mid-stream
        let transitions = [
            (Sample::I16(Type::Packed), ChannelLayout::MONO, 44_100u32, 1024usize),
            (Sample::F32(Type::Planar), ChannelLayout::_5POINT1, 48_000u32, 1024usize),
            (Sample::I32(Type::Packed), ChannelLayout::STEREO, 96_000u32, 2048usize),
            (Sample::F32(Type::Packed), ChannelLayout::MONO, 22_050u32, 1024usize),
            (Sample::I16(Type::Planar), ChannelLayout::STEREO, 48_000u32, 1024usize),
        ];

        let mut prev_pts_ms = 0u64;
        for (idx, &(fmt, layout, rate, samples)) in transitions.iter().enumerate() {
            let mut frame = AudioFrame::new(fmt, samples, layout);
            frame.set_rate(rate);
            frame.set_pts(None);
            let out = dec
                .process_and_resample(&mut frame, None)
                .unwrap_or_else(|e| {
                    panic!(
                        "mid-stream resampler switch #{idx} ({fmt:?}, {layout:?}, {rate}Hz) failed: {e}"
                    )
                })
                .expect("non-empty resampled frame expected");

            assert_eq!(out.sample_rate, TARGET_AUDIO_SAMPLE_RATE);
            assert_eq!(out.channels, TARGET_AUDIO_CHANNELS);
            assert!(!out.samples.is_empty());
            assert!(out.samples.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
            if idx > 0 {
                assert!(
                    out.pts_ms > prev_pts_ms,
                    "monotonic PTS expected across resampler switches: prev={prev_pts_ms}, cur={}",
                    out.pts_ms
                );
            }
            prev_pts_ms = out.pts_ms;
            assert_eq!(dec.last_in_format, Some(fmt));
            assert_eq!(dec.last_in_layout, Some(layout));
            assert_eq!(dec.last_in_rate, Some(rate));
        }

        // Empty 0-sample frame must return Ok(None) cleanly without panicking
        let mut empty_frame = AudioFrame::empty();
        assert!(dec.process_and_resample(&mut empty_frame, None).unwrap().is_none());
    }

    #[test]
    fn test_surround_downmix_center_boost_and_gapless_trimming() {
        let _ = ffmpeg_next::init();
        let mut dec =
            UniversalAudioDecoder::from_codec_id(Id::PCM_S16LE, Some((1, 48_000)), None)
                .expect("pcm decoder");
        assert!((dec.center_mix_level() - DEFAULT_CENTER_MIX_LEVEL).abs() < 1e-6);

        // Build a 5.1 planar f32 frame with a pure dialogue signal in the Center channel (plane 2)
        // and moderate L/R background so rematrix normalization reflects center boost cleanly.
        let make_51_frame = || {
            let mut f = AudioFrame::new(Sample::F32(Type::Planar), 256, ChannelLayout::_5POINT1);
            f.set_rate(48_000);
            for p in 0..6 {
                let slice = f.plane_mut::<f32>(p);
                slice.fill(0.0);
            }
            f.plane_mut::<f32>(0)[..256].fill(0.2); // FL
            f.plane_mut::<f32>(1)[..256].fill(0.2); // FR
            f.plane_mut::<f32>(2)[..256].fill(0.5); // FC (dialogue)
            f
        };

        dec.set_center_mix_level(0.5);
        let mut f_low = make_51_frame();
        let out_low = dec
            .process_and_resample(&mut f_low, Some(0))
            .expect("downmix low")
            .expect("frame low");
        let peak_low = out_low.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);

        dec.set_center_mix_level(1.4);
        assert!(dec.resampler.is_none(), "changing center_mix_level must invalidate resampler");
        let mut f_boost = make_51_frame();
        let out_boost = dec
            .process_and_resample(&mut f_boost, Some(0))
            .expect("downmix boost")
            .expect("frame boost");
        let peak_boost = out_boost.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);

        assert!(
            peak_boost > peak_low,
            "higher center_mix_level must boost center dialogue: low={peak_low}, boost={peak_boost}"
        );
        assert!(
            peak_boost <= 1.0,
            "rematrix_maxval=1.0 + limiter must prevent clipping: peak={peak_boost}"
        );

        // Verify gapless leading skip_samples and trailing discard_padding trimming on 48kHz stereo PCM.
        dec.flush_buffers();
        let mut pcm_bytes = Vec::with_capacity(100 * 4);
        for i in 0..100i16 {
            let sample = i * 100;
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let frames = dec
            .decode_packet_with_gapless(&pcm_bytes, Some(10_000), 10, 20)
            .expect("gapless decode");
        assert_eq!(frames.len(), 1);
        // 100 total stereo frames - 10 skipped - 20 discarded = 70 stereo frames (140 floats).
        assert_eq!(frames[0].samples.len(), 70 * 2);
    }

    #[test]
    fn test_audio_zero_byte_packets_and_nopts_monotonic_pts() {
        let _ = ffmpeg_next::init();
        let path = ensure_48k_aac_fixture();
        let mut ictx = ffmpeg_next::format::input(&path).expect("open aac");
        let stream = ictx
            .streams()
            .best(ffmpeg_next::media::Type::Audio)
            .expect("audio stream");
        let stream_index = stream.index();

        let mut dec = UniversalAudioDecoder::from_parameters(
            stream.parameters(),
            Some((stream.time_base().0, stream.time_base().1)),
        )
        .expect("aac decoder");

        let packets: Vec<Vec<u8>> = ictx
            .packets()
            .filter(|(s, _)| s.index() == stream_index)
            .map(|(_, p)| p.data().unwrap_or(&[]).to_vec())
            .collect();
        assert!(packets.len() >= 6);

        // 0-byte packets before and between valid packets must never trigger FFmpeg EOF or errors
        assert!(dec.decode_packet(&[], 0).expect("empty decode_packet").is_empty());
        assert!(dec.decode_packet_us(&[], 0).expect("empty decode_packet_us").is_empty());
        assert!(dec
            .decode_packet_optional_pts_us(&[], None)
            .expect("empty optional")
            .is_empty());

        // Feed real AAC packets with AV_NOPTS_VALUE / None and verify monotonic sample-clock PTS
        let mut emitted = Vec::new();
        for (i, pkt) in packets.iter().take(5).enumerate() {
            // Interleave 0-byte packets to prove decoder does not enter EOF
            assert!(dec.decode_packet(&[], 0).unwrap().is_empty());
            let frames = if i % 2 == 0 {
                dec.decode_packet_us(pkt, ffmpeg_next::ffi::AV_NOPTS_VALUE)
                    .expect("decode with AV_NOPTS_VALUE")
            } else {
                dec.decode_packet_optional_pts_us(pkt, None)
                    .expect("decode with None PTS")
            };
            emitted.extend(frames);
        }

        assert!(emitted.len() >= 4, "expected >= 4 decoded frames, got {}", emitted.len());
        assert_eq!(emitted[0].pts_ms, 0);
        for w in emitted.windows(2) {
            assert!(
                w[1].pts_ms > w[0].pts_ms,
                "NOPTS audio PTS must advance monotonically from sample count: {} -> {}",
                w[0].pts_ms,
                w[1].pts_ms
            );
        }
    }

    #[test]
    fn test_unity_gain_24bit_bypass_and_overshoot_limiting() {
        // Untouched unity-gain 24-bit samples in [-1.0, 1.0] must pass through bit-exact!
        let unity_samples = [
            -1.0f32,
            -((1i32 << 23) - 1) as f32 / (1i32 << 23) as f32,
            -0.99,
            -0.985,
            0.0,
            0.985,
            0.99,
            ((1i32 << 23) - 1) as f32 / (1i32 << 23) as f32,
            1.0,
        ];
        for &s in &unity_samples {
            assert_eq!(
                limit_decoded_sample(s).to_bits(),
                s.to_bits(),
                "unity-gain sample {s} must remain bit-transparent"
            );
        }

        // Overshoots |s| > 1.0 are smoothly limited into [-1.0, 1.0]
        let pos = limit_decoded_sample(1.25);
        assert!(pos > 0.98 && pos <= 1.0);
        let neg = limit_decoded_sample(-1.25);
        assert!((-1.0..-0.98).contains(&neg));
        assert!((pos + neg).abs() < 1e-6);

        // NaN is silenced to 0.0
        assert_eq!(limit_decoded_sample(f32::NAN), 0.0);
    }
}
