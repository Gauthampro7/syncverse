//! Non-blocking seekbar thumbnail preview engine with quantized LRU caching and request coalescing.
//!
//! Decodes preview thumbnails on a dedicated background thread using an independent FFmpeg
//! container demuxer, keyframe-only (`AVDISCARD_NONKEY`) video decoder, and `swscale` RGBA
//! downscaling (`160x90` aspect-preserving bounding box by default), so hover-scrubbing never
//! stalls or disturbs main playback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use ffmpeg_next as ffmpeg;
use ffmpeg::software::scaling::{context::Context as ScalerContext, flag::Flags};

/// Default maximum thumbnail width in pixels.
pub const DEFAULT_THUMBNAIL_MAX_WIDTH: u32 = 160;
/// Default maximum thumbnail height in pixels.
pub const DEFAULT_THUMBNAIL_MAX_HEIGHT: u32 = 90;
/// Default timestamp quantization bucket width in milliseconds (`2000ms`).
pub const DEFAULT_THUMBNAIL_BUCKET_MS: u64 = 2000;
/// Default maximum number of cached thumbnails retained in the LRU cache.
pub const DEFAULT_THUMBNAIL_CACHE_CAPACITY: usize = 64;
/// Maximum video packets scanned per thumbnail seek request before aborting on corrupt media.
const MAX_THUMBNAIL_PACKETS_PER_REQUEST: usize = 512;

/// Strongly typed errors returned by thumbnail decoding operations.
#[derive(Debug, thiserror::Error)]
pub enum ThumbnailError {
    /// Failed to initialize FFmpeg libraries.
    #[error("FFmpeg initialization failed: {0}")]
    Init(String),
    /// Failed to open the requested media container.
    #[error("failed to open media for thumbnailing: {0}")]
    Open(String),
    /// Media container does not contain a decodable video stream.
    #[error("media container has no video stream")]
    NoVideoStream,
    /// Failed to configure or open the video decoder.
    #[error("video decoder initialization failed: {0}")]
    Decoder(String),
    /// Failed to decode or scale a keyframe at the requested timestamp.
    #[error("thumbnail frame decode failed: {0}")]
    Decode(String),
}

/// Configuration for [`ThumbnailCache`] and [`ThumbnailWorker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailConfig {
    /// Maximum thumbnail width in pixels (aspect ratio preserved within `max_width x max_height`).
    pub max_width: u32,
    /// Maximum thumbnail height in pixels (aspect ratio preserved within `max_width x max_height`).
    pub max_height: u32,
    /// Timestamp quantization bucket width in milliseconds (`bucket = pts_ms / bucket_ms`).
    pub bucket_ms: u64,
    /// Maximum number of decoded thumbnails stored in the LRU cache.
    pub cache_capacity: usize,
}

impl Default for ThumbnailConfig {
    fn default() -> Self {
        Self {
            max_width: DEFAULT_THUMBNAIL_MAX_WIDTH,
            max_height: DEFAULT_THUMBNAIL_MAX_HEIGHT,
            bucket_ms: DEFAULT_THUMBNAIL_BUCKET_MS,
            cache_capacity: DEFAULT_THUMBNAIL_CACHE_CAPACITY,
        }
    }
}

/// A decoded, tightly packed RGBA preview thumbnail frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailFrame {
    /// Presentation timestamp of the decoded thumbnail in milliseconds.
    pub pts_ms: u64,
    /// Thumbnail width in pixels.
    pub width: u32,
    /// Thumbnail height in pixels.
    pub height: u32,
    /// Tightly packed 32-bit RGBA pixel buffer (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Computes aspect-preserving thumbnail dimensions fitting within `(max_width, max_height)`.
///
/// Accounts for an optional sample aspect ratio `(sar_num, sar_den)` when positive, and guarantees
/// output dimensions of at least `1x1`.
pub fn compute_thumbnail_dimensions(
    src_width: u32,
    src_height: u32,
    sar: Option<(u32, u32)>,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let max_w = max_width.max(1) as f64;
    let max_h = max_height.max(1) as f64;
    if src_width == 0 || src_height == 0 {
        return (max_width.max(1), max_height.max(1));
    }

    let sar_ratio = match sar {
        Some((num, den)) if num > 0 && den > 0 => num as f64 / den as f64,
        _ => 1.0,
    };

    let display_w = (src_width as f64) * sar_ratio;
    let display_h = src_height as f64;
    let scale = (max_w / display_w).min(max_h / display_h);

    let out_w = ((display_w * scale).round() as u32).clamp(1, max_width.max(1));
    let out_h = ((display_h * scale).round() as u32).clamp(1, max_height.max(1));
    (out_w, out_h)
}

/// Quantizes a presentation timestamp in milliseconds to its cache bucket key.
#[inline]
pub fn quantize_thumbnail_bucket(pts_ms: u64, bucket_ms: u64) -> u64 {
    pts_ms / bucket_ms.max(1)
}

/// LRU cache storing decoded [`ThumbnailFrame`]s keyed by quantized timestamp bucket (`pts_ms / bucket_ms`).
#[derive(Debug)]
pub struct ThumbnailCache {
    capacity: usize,
    bucket_ms: u64,
    access_clock: u64,
    entries: HashMap<u64, (Arc<ThumbnailFrame>, u64)>,
}

impl ThumbnailCache {
    /// Creates a new LRU thumbnail cache with the given capacity and timestamp bucket granularity.
    pub fn new(capacity: usize, bucket_ms: u64) -> Self {
        Self {
            capacity,
            bucket_ms: bucket_ms.max(1),
            access_clock: 0,
            entries: HashMap::with_capacity(capacity.min(256)),
        }
    }

    /// Creates a new LRU thumbnail cache using [`DEFAULT_THUMBNAIL_CACHE_CAPACITY`] and
    /// [`DEFAULT_THUMBNAIL_BUCKET_MS`].
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_THUMBNAIL_CACHE_CAPACITY, DEFAULT_THUMBNAIL_BUCKET_MS)
    }

    /// Returns the quantized bucket key for `pts_ms`.
    #[inline]
    pub fn bucket_for(&self, pts_ms: u64) -> u64 {
        quantize_thumbnail_bucket(pts_ms, self.bucket_ms)
    }

    /// Returns the configured timestamp bucket width in milliseconds.
    #[inline]
    pub fn bucket_ms(&self) -> u64 {
        self.bucket_ms
    }

    /// Returns the maximum number of thumbnails retained by this cache.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the current number of cached thumbnails.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache contains no thumbnails.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up the thumbnail for `pts_ms`'s bucket without updating LRU recency.
    pub fn peek(&self, pts_ms: u64) -> Option<Arc<ThumbnailFrame>> {
        let bucket = self.bucket_for(pts_ms);
        self.entries.get(&bucket).map(|(frame, _)| Arc::clone(frame))
    }

    /// Looks up the thumbnail for `pts_ms`'s bucket and marks it as most-recently used.
    pub fn get(&mut self, pts_ms: u64) -> Option<Arc<ThumbnailFrame>> {
        let bucket = self.bucket_for(pts_ms);
        self.get_by_bucket(bucket)
    }

    /// Looks up a thumbnail directly by bucket key and marks it as most-recently used.
    pub fn get_by_bucket(&mut self, bucket: u64) -> Option<Arc<ThumbnailFrame>> {
        let next_tick = self.next_tick();
        self.entries.get_mut(&bucket).map(|(frame, last_used)| {
            *last_used = next_tick;
            Arc::clone(frame)
        })
    }

    /// Inserts a decoded thumbnail under `pts_ms`'s quantized bucket, evicting the least-recently
    /// used entry when the cache is at capacity.
    pub fn insert(&mut self, pts_ms: u64, frame: ThumbnailFrame) -> Arc<ThumbnailFrame> {
        let bucket = self.bucket_for(pts_ms);
        self.insert_bucket(bucket, frame)
    }

    /// Inserts a decoded thumbnail directly under `bucket`, evicting the LRU entry if full.
    pub fn insert_bucket(&mut self, bucket: u64, frame: ThumbnailFrame) -> Arc<ThumbnailFrame> {
        let arc = Arc::new(frame);
        if self.capacity == 0 {
            return arc;
        }

        if !self.entries.contains_key(&bucket) && self.entries.len() >= self.capacity {
            if let Some((&lru_key, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
            {
                self.entries.remove(&lru_key);
            }
        }

        let tick = self.next_tick();
        self.entries.insert(bucket, (Arc::clone(&arc), tick));
        arc
    }

    /// Removes all cached thumbnails.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.access_clock = self.access_clock.wrapping_add(1);
        self.access_clock
    }
}

/// Cache key identifying a configured thumbnail `swscale` context (including colorspace details).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThumbnailScalerKey {
    src_fmt: ffmpeg::format::Pixel,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    color_space: ffmpeg::color::Space,
    color_range: ffmpeg::color::Range,
}

/// Snaps an arbitrary clockwise rotation angle in degrees to `0`, `90`, `180`, or `270`.
#[inline]
pub fn normalize_thumbnail_rotation(rotation_deg: i32) -> i32 {
    let snapped = ((rotation_deg.rem_euclid(360) + 45) / 90) * 90;
    snapped % 360
}

/// Rotates a tightly packed 32-bit RGBA image buffer clockwise by `rotation_deg` (`0`, `90`,
/// `180`, or `270` degrees), returning `(new_width, new_height, rotated_rgba)`.
pub fn rotate_rgba_cw(rgba: &[u8], width: u32, height: u32, rotation_deg: i32) -> (u32, u32, Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let expected = w.saturating_mul(h).saturating_mul(4);
    let rot = normalize_thumbnail_rotation(rotation_deg);
    if rot == 0 || w == 0 || h == 0 || rgba.len() < expected {
        return (width, height, rgba.to_vec());
    }

    match rot {
        90 => {
            let out_w = h;
            let out_h = w;
            let mut out = vec![0u8; expected];
            for y in 0..h {
                let dst_x = h - 1 - y;
                for x in 0..w {
                    let src_off = (y * w + x) * 4;
                    let dst_off = (x * out_w + dst_x) * 4;
                    out[dst_off..dst_off + 4].copy_from_slice(&rgba[src_off..src_off + 4]);
                }
            }
            (out_w as u32, out_h as u32, out)
        }
        180 => {
            let mut out = vec![0u8; expected];
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let dst_x = w - 1 - x;
                    let src_off = (y * w + x) * 4;
                    let dst_off = (dst_y * w + dst_x) * 4;
                    out[dst_off..dst_off + 4].copy_from_slice(&rgba[src_off..src_off + 4]);
                }
            }
            (width, height, out)
        }
        270 => {
            let out_w = h;
            let out_h = w;
            let mut out = vec![0u8; expected];
            for y in 0..h {
                for x in 0..w {
                    let dst_y = w - 1 - x;
                    let src_off = (y * w + x) * 4;
                    let dst_off = (dst_y * out_w + y) * 4;
                    out[dst_off..dst_off + 4].copy_from_slice(&rgba[src_off..src_off + 4]);
                }
            }
            (out_w as u32, out_h as u32, out)
        }
        _ => (width, height, rgba.to_vec()),
    }
}

/// Extracts normalized clockwise display rotation (`0`, `90`, `180`, `270`) from a video stream's
/// `AV_PKT_DATA_DISPLAYMATRIX` side data or legacy `"rotate"` metadata tag.
fn extract_stream_rotation_deg(stream: &ffmpeg::Stream<'_>) -> i32 {
    let params = stream.parameters();
    // SAFETY: `params.as_ptr()` points to a valid `AVCodecParameters` owned by `stream`;
    // `coded_side_data` and `sd.data` are checked non-null and length-validated before copying.
    let matrix_rot = unsafe {
        let raw = params.as_ptr();
        if !raw.is_null() && !(*raw).coded_side_data.is_null() && (*raw).nb_coded_side_data > 0 {
            let sd = ffmpeg::ffi::av_packet_side_data_get(
                (*raw).coded_side_data,
                (*raw).nb_coded_side_data,
                ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
            );
            if !sd.is_null()
                && !(*sd).data.is_null()
                && (*sd).size >= 9 * std::mem::size_of::<i32>()
            {
                let mut matrix = [0i32; 9];
                std::ptr::copy_nonoverlapping(
                    (*sd).data,
                    matrix.as_mut_ptr() as *mut u8,
                    9 * std::mem::size_of::<i32>(),
                );
                let ccw = ffmpeg::ffi::av_display_rotation_get(matrix.as_ptr());
                if ccw.is_finite() {
                    Some(normalize_thumbnail_rotation((-ccw).round() as i32))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(rot) = matrix_rot {
        return rot;
    }

    stream
        .metadata()
        .get("rotate")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|deg| deg.is_finite())
        .map(|deg| normalize_thumbnail_rotation(deg.round() as i32))
        .unwrap_or(0)
}

/// Dedicated keyframe-only (`AVDISCARD_NONKEY`) FFmpeg thumbnail decoder for a single media file.
pub struct ThumbnailDecoder {
    ictx: ffmpeg::format::context::Input,
    video_stream_index: usize,
    time_base: ffmpeg::Rational,
    start_time_us: i64,
    rotation_deg: i32,
    decoder: ffmpeg::decoder::Video,
    scaler: Option<(ThumbnailScalerKey, ScalerContext)>,
    max_width: u32,
    max_height: u32,
}

impl ThumbnailDecoder {
    /// Opens a media file with an independent FFmpeg demuxer and keyframe-only video decoder.
    pub fn open<P: AsRef<Path>>(
        media_path: P,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self, ThumbnailError> {
        ffmpeg::init().map_err(|e| ThumbnailError::Init(e.to_string()))?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);

        let mut ictx = ffmpeg::format::input(&media_path)
            .map_err(|e| ThumbnailError::Open(e.to_string()))?;

        // Select the primary video stream, skipping album-art ATTACHED_PIC streams.
        let (video_stream_index, time_base, raw_start, rotation_deg, video_params) = {
            let video_stream = ictx
                .streams()
                .find(|s| {
                    s.parameters().medium() == ffmpeg::media::Type::Video
                        && !s
                            .disposition()
                            .contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC)
                })
                .ok_or(ThumbnailError::NoVideoStream)?;
            (
                video_stream.index(),
                video_stream.time_base(),
                video_stream.start_time(),
                extract_stream_rotation_deg(&video_stream),
                video_stream.parameters(),
            )
        };

        // Discard all non-video streams at the demuxer level so hover seeks never demux or
        // allocate audio, PGS bitmap subtitle, or attachment packets.
        // SAFETY: `ictx.as_mut_ptr()` returns a valid, non-null `AVFormatContext` owned by `ictx`.
        // We check `streams` non-null and `nb_streams` bounds before indexing `streams[i]`.
        unsafe {
            let raw_ctx = ictx.as_mut_ptr();
            if !raw_ctx.is_null() && !(*raw_ctx).streams.is_null() {
                let nb_streams = (*raw_ctx).nb_streams as usize;
                for i in 0..nb_streams {
                    if i != video_stream_index {
                        let stream_ptr = *(*raw_ctx).streams.add(i);
                        if !stream_ptr.is_null() {
                            (*stream_ptr).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL;
                        }
                    }
                }
            }
        }

        let start_time_us = if raw_start != ffmpeg::ffi::AV_NOPTS_VALUE && raw_start > 0 {
            let den = if time_base.denominator() != 0 {
                time_base.denominator() as i128
            } else {
                1
            };
            ((raw_start as i128 * time_base.numerator() as i128 * 1_000_000) / den)
                .clamp(0, i64::MAX as i128) as i64
        } else {
            0
        };

        let mut codec_ctx = ffmpeg::codec::context::Context::from_parameters(video_params)
            .map_err(|e| ThumbnailError::Decoder(e.to_string()))?;
        // Single-threaded decoding prevents starving the main playback pipeline.
        codec_ctx.set_threading(ffmpeg::codec::threading::Config::count(1));

        let mut decoder = codec_ctx
            .decoder()
            .video()
            .map_err(|e| ThumbnailError::Decoder(e.to_string()))?;
        decoder.set_packet_time_base(time_base);
        // Keyframe-only decoding (AVDISCARD_NONKEY) for fast seekbar scrubbing previews.
        decoder.skip_frame(ffmpeg::Discard::NonKey);

        Ok(Self {
            ictx,
            video_stream_index,
            time_base,
            start_time_us,
            rotation_deg,
            decoder,
            scaler: None,
            max_width: max_width.max(1),
            max_height: max_height.max(1),
        })
    }

    /// Seeks to the nearest keyframe at or before `target_pts_ms`, decodes a single frame,
    /// and scales it into an aspect-preserving RGBA [`ThumbnailFrame`].
    pub fn decode_at(&mut self, target_pts_ms: u64) -> Result<ThumbnailFrame, ThumbnailError> {
        let target_us = self
            .start_time_us
            .saturating_add((target_pts_ms as i64).saturating_mul(1_000));

        // Seek backward to the nearest keyframe; fall back to any direction if before first keyframe.
        if self.ictx.seek(target_us, ..target_us).is_err() {
            let _ = self.ictx.seek(target_us, ..);
        }
        self.decoder.flush();

        let mut decoded = ffmpeg::util::frame::Video::empty();
        let mut got_frame = false;
        let mut scanned_video_packets = 0usize;

        for (stream, packet) in self.ictx.packets() {
            if stream.index() != self.video_stream_index {
                continue;
            }
            scanned_video_packets += 1;
            if scanned_video_packets > MAX_THUMBNAIL_PACKETS_PER_REQUEST {
                break;
            }

            if self.decoder.send_packet(&packet).is_err() {
                continue;
            }
            if self.decoder.receive_frame(&mut decoded).is_ok() {
                got_frame = true;
                break;
            }
        }

        if !got_frame {
            // Flush delayed frames (some codecs buffer a single frame until EOF).
            let _ = self.decoder.send_eof();
            if self.decoder.receive_frame(&mut decoded).is_ok() {
                got_frame = true;
            }
        }

        if !got_frame {
            return Err(ThumbnailError::Decode(format!(
                "no keyframe decoded near {target_pts_ms}ms"
            )));
        }

        let src_w = decoded.width();
        let src_h = decoded.height();
        let src_fmt = decoded.format();
        if src_w == 0 || src_h == 0 {
            return Err(ThumbnailError::Decode("decoded frame has zero dimensions".into()));
        }

        let sar = {
            let ar = decoded.aspect_ratio();
            if ar.numerator() > 0 && ar.denominator() > 0 {
                Some((ar.numerator() as u32, ar.denominator() as u32))
            } else {
                None
            }
        };
        let (bound_w, bound_h) = if self.rotation_deg == 90 || self.rotation_deg == 270 {
            (self.max_height, self.max_width)
        } else {
            (self.max_width, self.max_height)
        };
        let (dst_w, dst_h) =
            compute_thumbnail_dimensions(src_w, src_h, sar, bound_w, bound_h);

        let color_space = decoded.color_space();
        let color_range = decoded.color_range();
        let key = ThumbnailScalerKey {
            src_fmt,
            src_w,
            src_h,
            dst_w,
            dst_h,
            color_space,
            color_range,
        };
        let needs_rebuild = !matches!(self.scaler, Some((cached_key, _)) if cached_key == key);
        if needs_rebuild {
            let mut ctx = ScalerContext::get(
                src_fmt,
                src_w,
                src_h,
                ffmpeg::format::Pixel::RGBA,
                dst_w,
                dst_h,
                Flags::FAST_BILINEAR,
            )
            .map_err(|e| ThumbnailError::Decode(format!("swscale init failed: {e}")))?;

            let cs = match color_space {
                ffmpeg::color::Space::BT709 => ffmpeg::ffi::SWS_CS_ITU709,
                ffmpeg::color::Space::BT2020NCL | ffmpeg::color::Space::BT2020CL => {
                    ffmpeg::ffi::SWS_CS_BT2020
                }
                ffmpeg::color::Space::BT470BG
                | ffmpeg::color::Space::SMPTE170M
                | ffmpeg::color::Space::SMPTE240M => ffmpeg::ffi::SWS_CS_ITU601,
                _ => {
                    if src_h >= 720 {
                        ffmpeg::ffi::SWS_CS_ITU709
                    } else {
                        ffmpeg::ffi::SWS_CS_ITU601
                    }
                }
            };
            let src_range = std::os::raw::c_int::from(
                color_range == ffmpeg::color::Range::JPEG
                    || src_fmt == ffmpeg::format::Pixel::YUVJ420P
                    || src_fmt == ffmpeg::format::Pixel::YUVJ422P
                    || src_fmt == ffmpeg::format::Pixel::YUVJ444P,
            );
            // SAFETY: `ctx.as_mut_ptr()` is a valid initialized `SwsContext`; `sws_getCoefficients`
            // returns static coefficient tables for valid `SWS_CS_*` constants.
            unsafe {
                let inv_table = ffmpeg::ffi::sws_getCoefficients(cs as std::os::raw::c_int);
                let dst_table = ffmpeg::ffi::sws_getCoefficients(
                    ffmpeg::ffi::SWS_CS_DEFAULT as std::os::raw::c_int,
                );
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

            self.scaler = Some((key, ctx));
        }

        let (_, scaler) = self.scaler.as_mut().expect("scaler initialized above");
        let mut rgba_frame = ffmpeg::util::frame::Video::empty();
        scaler
            .run(&decoded, &mut rgba_frame)
            .map_err(|e| ThumbnailError::Decode(format!("swscale run failed: {e}")))?;

        let row_bytes = (dst_w as usize) * 4;
        let stride = rgba_frame.stride(0);
        let plane = rgba_frame.data(0);
        let mut rgba = Vec::with_capacity(row_bytes * (dst_h as usize));
        for y in 0..(dst_h as usize) {
            let start = y * stride;
            let end = start + row_bytes;
            if end <= plane.len() {
                rgba.extend_from_slice(&plane[start..end]);
            }
        }

        let pts_ms = decoded
            .timestamp()
            .or_else(|| decoded.pts())
            .map(|raw_ts| {
                let den = if self.time_base.denominator() != 0 {
                    self.time_base.denominator() as i128
                } else {
                    1
                };
                let us = (raw_ts as i128 * self.time_base.numerator() as i128 * 1_000_000) / den;
                ((us - self.start_time_us as i128).max(0) / 1_000) as u64
            })
            .unwrap_or(target_pts_ms);

        let (final_w, final_h, final_rgba) = if self.rotation_deg != 0 {
            rotate_rgba_cw(&rgba, dst_w, dst_h, self.rotation_deg)
        } else {
            (dst_w, dst_h, rgba)
        };

        Ok(ThumbnailFrame {
            pts_ms,
            width: final_w,
            height: final_h,
            rgba: final_rgba,
        })
    }
}

/// Shared synchronization state between UI/caller threads and the background thumbnail worker.
struct WorkerShared {
    cache: ThumbnailCache,
    /// Latest coalesced pending request as `(bucket, bucket_target_pts_ms)`.
    pending_request: Option<(u64, u64)>,
    /// Most recently decoded thumbnail frame.
    latest_frame: Option<Arc<ThumbnailFrame>>,
    /// Shutdown signal flag.
    shutdown: bool,
}

/// Non-blocking seekbar thumbnail preview worker running on a background thread.
///
/// Rapid hover requests overwrite a single pending slot (request coalescing) so only the most
/// recently hovered timestamp is decoded when the user drags across the seekbar.
pub struct ThumbnailWorker {
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    handle: Option<JoinHandle<()>>,
    bucket_ms: u64,
}

impl ThumbnailWorker {
    /// Spawns a non-blocking thumbnail worker for `media_path` using a dedicated FFmpeg demuxer
    /// and keyframe-only video decoder opened lazily inside the background thread.
    pub fn spawn<P: AsRef<Path>>(media_path: P, config: ThumbnailConfig) -> Self {
        let path: PathBuf = media_path.as_ref().to_path_buf();
        let max_w = config.max_width.max(1);
        let max_h = config.max_height.max(1);

        Self::spawn_with_factory(config, move || {
            let mut lazy_decoder: Option<Result<ThumbnailDecoder, ()>> = None;
            move |pts_ms| {
                let dec_state = lazy_decoder.get_or_insert_with(|| {
                    ThumbnailDecoder::open(&path, max_w, max_h).map_err(|_| ())
                });
                match dec_state {
                    Ok(decoder) => decoder.decode_at(pts_ms).ok(),
                    Err(()) => None,
                }
            }
        })
    }

    /// Spawns a thumbnail worker backed by a custom decode callback (useful for testing or custom pipelines).
    pub fn with_decoder<F>(config: ThumbnailConfig, decode_fn: F) -> Self
    where
        F: FnMut(u64) -> Option<ThumbnailFrame> + Send + 'static,
    {
        Self::spawn_with_factory(config, move || decode_fn)
    }

    /// Internal constructor creating the decode closure inside the background thread so
    /// thread-confined FFmpeg contexts (such as `SwsContext`) never cross thread boundaries.
    fn spawn_with_factory<Factory, DecodeFn>(config: ThumbnailConfig, factory: Factory) -> Self
    where
        Factory: FnOnce() -> DecodeFn + Send + 'static,
        DecodeFn: FnMut(u64) -> Option<ThumbnailFrame>,
    {
        let bucket_ms = config.bucket_ms.max(1);
        let shared = Arc::new((
            Mutex::new(WorkerShared {
                cache: ThumbnailCache::new(config.cache_capacity, bucket_ms),
                pending_request: None,
                latest_frame: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("syncverse-thumbnail-worker".into())
            .spawn(move || {
                let mut decode_fn = factory();
                let (lock, cvar) = &*worker_shared;
                loop {
                    let next_job = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.pending_request.is_none() && !guard.shutdown {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.shutdown {
                            return;
                        }
                        guard.pending_request.take()
                    };

                    if let Some((bucket, target_pts_ms)) = next_job {
                        // Yield gently before decoding so active playback threads stay prioritized.
                        thread::yield_now();
                        if let Some(frame) = decode_fn(target_pts_ms) {
                            let mut guard = match lock.lock() {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            let cached = guard.cache.insert_bucket(bucket, frame);
                            guard.latest_frame = Some(cached);
                        }
                    }
                }
            })
            .ok();

        Self {
            shared,
            handle,
            bucket_ms,
        }
    }

    /// Enqueues a non-blocking thumbnail request for `pts_ms`.
    ///
    /// If the quantized bucket is already cached, updates its LRU recency and does not wake the
    /// decoder. Otherwise overwrites any earlier pending request (coalescing) so only the latest
    /// hovered timestamp is decoded.
    pub fn request(&self, pts_ms: u64) {
        let bucket = quantize_thumbnail_bucket(pts_ms, self.bucket_ms);
        let target_pts_ms = bucket.saturating_mul(self.bucket_ms);
        let (lock, cvar) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.shutdown {
            return;
        }
        if let Some(hit) = guard.cache.get_by_bucket(bucket) {
            guard.latest_frame = Some(hit);
            return;
        }
        guard.pending_request = Some((bucket, target_pts_ms));
        cvar.notify_one();
    }

    /// Returns the cached thumbnail for `pts_ms`'s quantized bucket if immediately available.
    pub fn get(&self, pts_ms: u64) -> Option<Arc<ThumbnailFrame>> {
        let (lock, _) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.cache.get(pts_ms)
    }

    /// Returns the cached thumbnail for `pts_ms` if present; otherwise enqueues a coalesced
    /// background decode request and returns `None`.
    pub fn request_or_get(&self, pts_ms: u64) -> Option<Arc<ThumbnailFrame>> {
        let bucket = quantize_thumbnail_bucket(pts_ms, self.bucket_ms);
        let target_pts_ms = bucket.saturating_mul(self.bucket_ms);
        let (lock, cvar) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(hit) = guard.cache.get_by_bucket(bucket) {
            guard.latest_frame = Some(Arc::clone(&hit));
            return Some(hit);
        }
        if !guard.shutdown {
            guard.pending_request = Some((bucket, target_pts_ms));
            cvar.notify_one();
        }
        None
    }

    /// Returns the most recently decoded or hit thumbnail frame, if any.
    pub fn latest(&self) -> Option<Arc<ThumbnailFrame>> {
        let (lock, _) = &*self.shared;
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.latest_frame.as_ref().map(Arc::clone)
    }

    /// Returns the number of thumbnails currently stored in the LRU cache.
    pub fn cached_count(&self) -> usize {
        let (lock, _) = &*self.shared;
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.cache.len()
    }

    /// Returns the timestamp quantization bucket size in milliseconds.
    #[inline]
    pub fn bucket_ms(&self) -> u64 {
        self.bucket_ms
    }

    /// Signals the background thread to stop and joins it cleanly.
    pub fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.shutdown = true;
            guard.pending_request = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn dummy_frame(pts_ms: u64) -> ThumbnailFrame {
        ThumbnailFrame {
            pts_ms,
            width: 160,
            height: 90,
            rgba: vec![255; 160 * 90 * 4],
        }
    }

    #[test]
    fn test_compute_thumbnail_dimensions_aspect_preserving() {
        // 16:9 HD -> exact 160x90
        assert_eq!(compute_thumbnail_dimensions(1920, 1080, None, 160, 90), (160, 90));
        // 4:3 SD -> pillarboxed height 90, width 120
        assert_eq!(compute_thumbnail_dimensions(640, 480, None, 160, 90), (120, 90));
        // Ultrawide 2.40:1 -> width 160, height 67
        assert_eq!(compute_thumbnail_dimensions(1920, 800, None, 160, 90), (160, 67));
        // Vertical 9:16 video -> height 90, width 51
        assert_eq!(compute_thumbnail_dimensions(1080, 1920, None, 160, 90), (51, 90));
        // Anamorphic SAR 4:3 on 120x120 -> display 160x120 (4:3) -> 120x90
        assert_eq!(
            compute_thumbnail_dimensions(120, 120, Some((4, 3)), 160, 90),
            (120, 90)
        );
    }

    #[test]
    fn test_rotate_rgba_cw_90_180_270() {
        // 3x2 image with 6 distinct RGBA pixels:
        // Row 0: A(1), B(2), C(3)
        // Row 1: D(4), E(5), F(6)
        let src: Vec<u8> = [1u8, 2, 3, 4, 5, 6]
            .into_iter()
            .flat_map(|v| [v, 0, 0, 255])
            .collect();

        // 90° CW -> 2x3:
        // Row 0: D(4), A(1)
        // Row 1: E(5), B(2)
        // Row 2: F(6), C(3)
        let (w90, h90, r90) = rotate_rgba_cw(&src, 3, 2, 90);
        assert_eq!((w90, h90), (2, 3));
        let reds90: Vec<u8> = r90.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds90, vec![4, 1, 5, 2, 6, 3]);

        // 180° -> 3x2:
        // Row 0: F(6), E(5), D(4)
        // Row 1: C(3), B(2), A(1)
        let (w180, h180, r180) = rotate_rgba_cw(&src, 3, 2, 180);
        assert_eq!((w180, h180), (3, 2));
        let reds180: Vec<u8> = r180.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds180, vec![6, 5, 4, 3, 2, 1]);

        // 270° CW -> 2x3:
        // Row 0: C(3), F(6)
        // Row 1: B(2), E(5)
        // Row 2: A(1), D(4)
        let (w270, h270, r270) = rotate_rgba_cw(&src, 3, 2, 270);
        assert_eq!((w270, h270), (2, 3));
        let reds270: Vec<u8> = r270.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds270, vec![3, 6, 2, 5, 1, 4]);
    }

    #[test]
    fn test_thumbnail_cache_quantization_and_lru_eviction() {
        let mut cache = ThumbnailCache::new(3, 2000);
        assert_eq!(cache.bucket_for(0), 0);
        assert_eq!(cache.bucket_for(1999), 0);
        assert_eq!(cache.bucket_for(2000), 1);
        assert_eq!(cache.bucket_for(5999), 2);

        cache.insert(0, dummy_frame(0));
        cache.insert(2000, dummy_frame(2000));
        cache.insert(4000, dummy_frame(4000));
        assert_eq!(cache.len(), 3);

        // Touch bucket 0 via a timestamp inside [0, 1999] so bucket 1 becomes LRU
        let hit = cache.get(1500).expect("bucket 0 hit");
        assert_eq!(hit.pts_ms, 0);

        // Inserting bucket 3 (6000ms) must evict bucket 1 (2000ms)
        cache.insert(6000, dummy_frame(6000));
        assert_eq!(cache.len(), 3);
        assert!(cache.peek(0).is_some());
        assert!(cache.peek(2000).is_none(), "LRU bucket 1 should be evicted");
        assert!(cache.peek(4000).is_some());
        assert!(cache.peek(6000).is_some());
    }

    #[test]
    fn test_thumbnail_worker_coalesces_rapid_hover_requests_and_shuts_down_cleanly() {
        let gate_started = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let decoded_timestamps = Arc::new(Mutex::new(Vec::<u64>::new()));
        let first_call = Arc::new(AtomicBool::new(true));

        let gs = Arc::clone(&gate_started);
        let gr = Arc::clone(&gate_release);
        let log = Arc::clone(&decoded_timestamps);
        let fc = Arc::clone(&first_call);

        let mut worker = ThumbnailWorker::with_decoder(
            ThumbnailConfig {
                bucket_ms: 2000,
                cache_capacity: 16,
                ..ThumbnailConfig::default()
            },
            move |pts_ms| {
                log.lock().unwrap().push(pts_ms);
                if fc.swap(false, Ordering::SeqCst) {
                    // Signal that first decode is in flight, then pause while caller floods hover events
                    let (lock, cvar) = &*gs;
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();

                    let (rlock, rcvar) = &*gr;
                    let mut released = rlock.lock().unwrap();
                    while !*released {
                        released = rcvar.wait(released).unwrap();
                    }
                }
                Some(dummy_frame(pts_ms))
            },
        );

        // Trigger initial request (bucket 0 = 0ms) and wait until worker is busy decoding it
        worker.request(500);
        {
            let (lock, cvar) = &*gate_started;
            let mut started = lock.lock().unwrap();
            while !*started {
                started = cvar.wait(started).unwrap();
            }
        }

        // Flood rapid hover requests across many distinct buckets while worker is busy
        for ms in [2_000, 4_000, 6_000, 8_000, 10_000, 12_000, 20_500] {
            worker.request(ms);
        }

        // Release the blocked first decode
        {
            let (rlock, rcvar) = &*gate_release;
            *rlock.lock().unwrap() = true;
            rcvar.notify_all();
        }

        // Wait until the latest bucket (20_000ms) lands in cache
        let deadline = Instant::now() + Duration::from_secs(3);
        while worker.get(20_500).is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        let latest = worker.get(20_500).expect("final coalesced thumbnail decoded");
        assert_eq!(latest.pts_ms, 20_000);

        // Only the initial request (0ms) and the final coalesced hover request (20_000ms) should decode!
        let history = decoded_timestamps.lock().unwrap().clone();
        assert_eq!(history, vec![0, 20_000]);

        // Clean explicit shutdown must join immediately and subsequent requests must be no-ops
        worker.shutdown();
        let count_before = worker.cached_count();
        worker.request(30_000);
        assert_eq!(worker.cached_count(), count_before);
    }

    #[test]
    fn test_thumbnail_worker_real_ffmpeg_decode_synthetic_video() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_thumb_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mp4_path = dir.join("thumb_sample.mp4");

        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=4.5:size=320x180:rate=25",
                "-c:v",
                "libx264",
                "-g",
                "25",
                "-pix_fmt",
                "yuv420p",
                mp4_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let worker = ThumbnailWorker::spawn(&mp4_path, ThumbnailConfig::default());
        assert!(worker.request_or_get(2_100).is_none());

        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.get(2_100).is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let thumb = worker.get(2_100).expect("decoded real thumbnail frame");
        assert_eq!(thumb.width, 160);
        assert_eq!(thumb.height, 90);
        assert_eq!(thumb.rgba.len(), 160 * 90 * 4);
        // Verify non-empty pixel payload (alpha channel opaque = 255)
        assert!(thumb.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_thumbnail_worker_drop_shuts_down_idle_thread() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let worker = ThumbnailWorker::with_decoder(ThumbnailConfig::default(), move |pts| {
            c.fetch_add(1, Ordering::SeqCst);
            Some(dummy_frame(pts))
        });
        drop(worker);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
