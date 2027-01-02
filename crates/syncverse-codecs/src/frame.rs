//! Planar YUV420p, packed RGBA, and audio frame memory representations.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use crate::error::CodecError;

/// 64-byte aligned heap buffer with end-of-buffer SIMD tail padding.
pub struct AlignedBuffer {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
    cap: usize,
}

// SAFETY: AlignedBuffer owns unique heap allocation, can be safely sent across threads.
unsafe impl Send for AlignedBuffer {}
// SAFETY: AlignedBuffer provides synchronized immutable access when shared.
unsafe impl Sync for AlignedBuffer {}

impl AlignedBuffer {
    /// Constructs a zero-capacity empty buffer without performing a heap allocation.
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            ptr: std::ptr::without_provenance_mut(64),
            layout: Layout::from_size_align(1, 64).expect("invalid 64-byte alignment layout"),
            len: 0,
            cap: 0,
        }
    }

    /// Allocates a 64-byte cache-aligned buffer with additional tail padding.
    pub fn new(capacity: usize) -> Self {
        if capacity == 0 {
            return Self::empty();
        }
        let align = 64;
        let layout = Layout::from_size_align(capacity, align)
            .expect("invalid 64-byte alignment layout");

        // SAFETY: Allocating zeroed memory using Layout with valid non-zero size and 64-byte alignment.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }

        Self {
            ptr,
            layout,
            len: capacity,
            cap: capacity,
        }
    }

    /// Returns the underlying allocated byte capacity of this buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Adjusts the logical byte length within the already-allocated capacity without reallocating.
    #[inline]
    pub(crate) fn set_len_within_capacity(&mut self, new_len: usize) {
        assert!(
            new_len <= self.cap,
            "new_len {} exceeds AlignedBuffer capacity {}",
            new_len,
            self.cap
        );
        self.len = new_len;
    }

    /// Returns a mutable 32-bit slice view when the buffer length is a multiple of 4 bytes.
    #[inline]
    pub(crate) fn as_mut_u32_slice(&mut self) -> &mut [u32] {
        if self.len == 0 {
            return &mut [];
        }
        assert!(
            self.len.is_multiple_of(4),
            "AlignedBuffer length {} must be a multiple of 4 for u32 view",
            self.len
        );
        // SAFETY:
        // - `self.ptr` is non-null and 64-byte aligned (therefore strictly 4-byte aligned).
        // - `self.len` is verified to be a multiple of 4 and `self.len <= self.cap <= self.layout.size()`.
        // - `&mut self` guarantees exclusive mutable access for the returned slice lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u32, self.len / 4) }
    }

    /// Returns a slice to the allocated buffer.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: Pointer is non-null, aligned, and valid for `len` bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// Returns a mutable slice to the allocated buffer.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: Pointer is non-null, aligned, and valid for `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// Returns true if the pointer is aligned to 64 bytes.
    #[inline]
    pub fn is_64_aligned(&self) -> bool {
        (self.ptr as usize).is_multiple_of(64)
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        if self.cap > 0 {
            // SAFETY: ptr was allocated with self.layout and is non-null when self.cap > 0.
            unsafe {
                dealloc(self.ptr, self.layout);
            }
        }
    }
}

impl Deref for AlignedBuffer {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for AlignedBuffer {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl Clone for AlignedBuffer {
    fn clone(&self) -> Self {
        let mut copy = Self::new(self.len);
        copy.copy_from_slice(self.as_slice());
        copy
    }
}

impl fmt::Debug for AlignedBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AlignedBuffer(len={}, align=64, ptr={:p})",
            self.len, self.ptr
        )
    }
}

/// Planar YUV420p (I420) video frame.
///
/// Features:
/// - 64-byte aligned Y, U, and V plane buffers.
/// - 16-byte row stride alignment `(width + 15) & !15`.
/// - +16 bytes end-of-buffer SIMD tail padding to prevent vector over-reads.
#[derive(Debug, Clone)]
pub struct VideoFrameYUV420p {
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Video visible width in pixels.
    pub width: u32,
    /// Video visible height in pixels.
    pub height: u32,
    /// Row stride of luminance (Y) plane in bytes (>= (width + 15) & !15).
    pub stride_y: usize,
    /// Row stride of chroma blue-difference (U) plane in bytes.
    pub stride_u: usize,
    /// Row stride of chroma red-difference (V) plane in bytes.
    pub stride_v: usize,
    /// Luminance plane buffer.
    pub y_plane: AlignedBuffer,
    /// Chroma U (Cb) plane buffer.
    pub u_plane: AlignedBuffer,
    /// Chroma V (Cr) plane buffer.
    pub v_plane: AlignedBuffer,
}

impl VideoFrameYUV420p {
    /// Allocates a new `VideoFrameYUV420p` with aligned strides and SIMD tail padding.
    pub fn new(width: u32, height: u32, pts_ms: u64) -> Self {
        let stride_y = ((width as usize) + 15) & !15;
        let chroma_w = (width as usize).div_ceil(2);
        let stride_u = (chroma_w + 15) & !15;
        let stride_v = stride_u;
        let chroma_h = (height as usize).div_ceil(2);

        // Plane capacity = stride * height + 16 bytes SIMD tail padding
        let y_capacity = stride_y * (height as usize) + 16;
        let u_capacity = stride_u * chroma_h + 16;
        let v_capacity = stride_v * chroma_h + 16;

        Self {
            pts_ms,
            width,
            height,
            stride_y,
            stride_u,
            stride_v,
            y_plane: AlignedBuffer::new(y_capacity),
            u_plane: AlignedBuffer::new(u_capacity),
            v_plane: AlignedBuffer::new(v_capacity),
        }
    }
}

/// YCbCr color matrix standard carried by a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorSpace {
    /// ITU-R BT.601 (SD video: SMPTE 170M / BT.470BG).
    Bt601,
    /// ITU-R BT.709 (HD video).
    Bt709,
    /// ITU-R BT.2020 non-constant luminance (UHD / HDR).
    Bt2020Ncl,
    /// ITU-R BT.2020 constant luminance.
    Bt2020Cl,
    /// Unspecified by bitstream/container; infer from frame resolution.
    #[default]
    Unspecified,
}

/// Signal quantization range carried by a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorRange {
    /// Video / TV limited range (`Y: 16..=235`, `Cb/Cr: 16..=240` for 8-bit).
    Limited,
    /// PC / JPEG full range (`0..=255` for 8-bit).
    Full,
    /// Unspecified by bitstream/container; defaults to limited range for YUV.
    #[default]
    Unspecified,
}

/// Electro-optical transfer function (EOTF) carried by a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoTransferFunction {
    /// Standard dynamic range (BT.709 / BT.601 / sRGB gamma).
    Sdr,
    /// Perceptual Quantizer (SMPTE ST 2084 / HDR10).
    Pq,
    /// Hybrid Log-Gamma (ARIB STD-B67 / HLG).
    Hlg,
    /// Linear light.
    Linear,
    /// Unspecified by bitstream/container; treated as SDR.
    #[default]
    Unspecified,
}

/// Color primaries gamut carried by a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorPrimaries {
    /// ITU-R BT.709 / sRGB primaries.
    Bt709,
    /// SMPTE 170M (NTSC) primaries.
    Bt601Ntsc,
    /// ITU-R BT.470BG (PAL) primaries.
    Bt601Pal,
    /// ITU-R BT.2020 / BT.2100 wide color gamut primaries.
    Bt2020,
    /// Display P3 (SMPTE EG 432-1 / DCI-P3 D65) wide color gamut primaries.
    DisplayP3,
    /// Unspecified by bitstream/container.
    #[default]
    Unspecified,
}

/// Complete frame colorimetry and HDR metadata for GPU YUV-to-RGB shader conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoColorimetry {
    /// YCbCr matrix coefficients.
    pub color_space: VideoColorSpace,
    /// Signal quantization range (limited vs full).
    pub color_range: VideoColorRange,
    /// Transfer function (SDR vs PQ / HLG HDR).
    pub transfer: VideoTransferFunction,
    /// Color primaries gamut.
    pub primaries: VideoColorPrimaries,
    /// Component bit depth (e.g. `8`, `10`, `12`).
    pub bit_depth: u8,
    /// Content Light Level maximum luminance (`MaxCLL`) in nits, if signaled by HDR10 metadata.
    pub max_cll_nits: Option<f32>,
    /// Mastering Display Color Volume (`MDCV`) peak luminance in nits, if signaled by HDR10 metadata.
    pub mastering_max_nits: Option<f32>,
}

impl Default for VideoColorimetry {
    fn default() -> Self {
        Self {
            color_space: VideoColorSpace::Unspecified,
            color_range: VideoColorRange::Unspecified,
            transfer: VideoTransferFunction::Unspecified,
            primaries: VideoColorPrimaries::Unspecified,
            bit_depth: 8,
            max_cll_nits: None,
            mastering_max_nits: None,
        }
    }
}

impl VideoColorimetry {
    /// Returns `true` if this frame uses an HDR transfer function (PQ / SMPTE 2084 or HLG).
    #[inline]
    pub fn is_hdr(&self) -> bool {
        matches!(
            self.transfer,
            VideoTransferFunction::Pq | VideoTransferFunction::Hlg
        )
    }

    /// Resolves `Unspecified` color space using frame height (`>= 720` -> BT.709, otherwise BT.601).
    #[inline]
    pub fn effective_color_space(&self, height: u32) -> VideoColorSpace {
        match self.color_space {
            VideoColorSpace::Unspecified => {
                if height >= 720 {
                    VideoColorSpace::Bt709
                } else {
                    VideoColorSpace::Bt601
                }
            }
            other => other,
        }
    }

    /// Returns `true` if the frame uses full-range quantization.
    #[inline]
    pub fn is_full_range(&self) -> bool {
        self.color_range == VideoColorRange::Full
    }

    /// Resolves the effective HDR mastering/content peak luminance in nits for adaptive tone-mapping.
    ///
    /// Prefers positive finite `max_cll_nits`, then `mastering_max_nits`, falling back to
    /// `default_peak_nits` (typically `1000.0`). Values are clamped to `[203.0, 10_000.0]`.
    #[inline]
    pub fn effective_hdr_peak_nits(&self, default_peak_nits: f32) -> f32 {
        let raw = self
            .max_cll_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| self.mastering_max_nits.filter(|v| v.is_finite() && *v > 0.0))
            .unwrap_or(default_peak_nits);
        raw.clamp(203.0, 10_000.0)
    }
}

/// Planar / bi-planar pixel layout supported by [`VideoFramePlanar`] for direct GPU upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanarPixelFormat {
    /// 8-bit 4:2:0 tri-planar (`Y`, `U`, `V`), 1 byte per sample.
    Yuv420p8,
    /// 8-bit 4:2:0 bi-planar (`Y`, interleaved `UV`), 1 byte per sample.
    Nv12,
    /// 10-bit 4:2:0 bi-planar (`Y`, interleaved `UV`) in MSB-aligned 16-bit little-endian words.
    P010Le,
}

/// Planar or bi-planar YUV/NV12/P010 video frame with colorimetry metadata for direct GPU shaders.
///
/// All planes are 64-byte cache-aligned with 16-byte aligned row strides and +16B SIMD tail padding.
/// When acquired from a [`PlanarFramePool`], dropping this frame automatically returns its
/// 64-byte aligned plane buffers to the pool so planar GPU playback runs with zero per-frame
/// plane allocations.
#[derive(Debug)]
pub struct VideoFramePlanar {
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Seek/epoch generation counter.
    pub generation: u64,
    /// Visible width in pixels.
    pub width: u32,
    /// Visible height in pixels.
    pub height: u32,
    /// Planar/bi-planar pixel layout (`Yuv420p8`, `Nv12`, or `P010Le`).
    pub format: PlanarPixelFormat,
    /// Color space, quantization range, transfer function, primaries, and bit depth.
    pub colorimetry: VideoColorimetry,
    /// Row stride of plane 0 (Y luma) in bytes.
    pub stride_y: usize,
    /// Row stride of plane 1 (U for `Yuv420p8`, interleaved UV for `Nv12`/`P010Le`) in bytes.
    pub stride_uv: usize,
    /// Row stride of plane 2 (V for `Yuv420p8`, `0` for bi-planar `Nv12`/`P010Le`) in bytes.
    pub stride_v: usize,
    /// 64-byte aligned luma plane buffer.
    pub y_plane: AlignedBuffer,
    /// 64-byte aligned chroma U (or interleaved UV) plane buffer.
    pub uv_plane: AlignedBuffer,
    /// Optional 64-byte aligned chroma V plane buffer (`Some` for `Yuv420p8`, `None` for bi-planar).
    pub v_plane: Option<AlignedBuffer>,
    /// Optional pool handle for automatic buffer recycling on `Drop`.
    pool: Option<Arc<PlanarFramePoolInner>>,
}

impl Clone for VideoFramePlanar {
    fn clone(&self) -> Self {
        Self {
            pts_ms: self.pts_ms,
            generation: self.generation,
            width: self.width,
            height: self.height,
            format: self.format,
            colorimetry: self.colorimetry,
            stride_y: self.stride_y,
            stride_uv: self.stride_uv,
            stride_v: self.stride_v,
            y_plane: self.y_plane.clone(),
            uv_plane: self.uv_plane.clone(),
            v_plane: self.v_plane.clone(),
            // Cloned frames own independent allocations outside the pool.
            pool: None,
        }
    }
}

impl Drop for VideoFramePlanar {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let y = std::mem::replace(&mut self.y_plane, AlignedBuffer::empty());
            let uv = std::mem::replace(&mut self.uv_plane, AlignedBuffer::empty());
            let v = self.v_plane.take();
            pool.return_planes(y, uv, v);
        }
    }
}

impl VideoFramePlanar {
    /// Computes `(stride_y, stride_uv, stride_v, y_size, uv_size, v_size)` for the given
    /// dimensions and planar format, including +16B SIMD tail padding on each active plane.
    #[inline]
    fn geometry(
        width: u32,
        height: u32,
        format: PlanarPixelFormat,
    ) -> (usize, usize, usize, usize, usize, usize) {
        let w = width as usize;
        let h = height as usize;
        let chroma_w = w.div_ceil(2);
        let chroma_h = h.div_ceil(2);

        match format {
            PlanarPixelFormat::Yuv420p8 => {
                let stride_y = (w + 15) & !15;
                let stride_u = (chroma_w + 15) & !15;
                let stride_v = stride_u;
                (
                    stride_y,
                    stride_u,
                    stride_v,
                    stride_y * h + 16,
                    stride_u * chroma_h + 16,
                    stride_v * chroma_h + 16,
                )
            }
            PlanarPixelFormat::Nv12 => {
                let stride_y = (w + 15) & !15;
                let uv_row_bytes = chroma_w * 2;
                let stride_uv = (uv_row_bytes + 15) & !15;
                (
                    stride_y,
                    stride_uv,
                    0,
                    stride_y * h + 16,
                    stride_uv * chroma_h + 16,
                    0,
                )
            }
            PlanarPixelFormat::P010Le => {
                let y_row_bytes = w * 2;
                let stride_y = (y_row_bytes + 15) & !15;
                let uv_row_bytes = chroma_w * 4; // 2 bytes U + 2 bytes V per chroma sample
                let stride_uv = (uv_row_bytes + 15) & !15;
                (
                    stride_y,
                    stride_uv,
                    0,
                    stride_y * h + 16,
                    stride_uv * chroma_h + 16,
                    0,
                )
            }
        }
    }

    /// Allocates a new `VideoFramePlanar` for the given dimensions, format, and colorimetry.
    pub fn new(
        width: u32,
        height: u32,
        pts_ms: u64,
        generation: u64,
        format: PlanarPixelFormat,
        colorimetry: VideoColorimetry,
    ) -> Self {
        let (stride_y, stride_uv, stride_v, y_size, uv_size, v_size) =
            Self::geometry(width, height, format);
        Self {
            pts_ms,
            generation,
            width,
            height,
            format,
            colorimetry,
            stride_y,
            stride_uv,
            stride_v,
            y_plane: AlignedBuffer::new(y_size),
            uv_plane: AlignedBuffer::new(uv_size),
            v_plane: (v_size > 0).then(|| AlignedBuffer::new(v_size)),
            pool: None,
        }
    }

    /// Returns `true` if this frame is attached to a [`PlanarFramePool`] and will auto-recycle on drop.
    #[inline]
    pub fn is_pooled(&self) -> bool {
        self.pool.is_some()
    }
}

/// Default maximum number of pooled planar frame slots retained by [`PlanarFramePool`].
const DEFAULT_PLANAR_POOL_CAPACITY: usize = 48;

#[derive(Debug)]
struct PlanarPoolState {
    y_buffers: Vec<AlignedBuffer>,
    uv_buffers: Vec<AlignedBuffer>,
    v_buffers: Vec<AlignedBuffer>,
    last_y_size: usize,
    last_uv_size: usize,
    last_v_size: usize,
}

#[derive(Debug)]
struct PlanarFramePoolInner {
    state: Mutex<PlanarPoolState>,
    max_frames: usize,
}

impl PlanarFramePoolInner {
    /// Returns a single plane buffer to `bucket` respecting `max_frames` and `OVERSIZED_TRIM_RATIO`.
    /// Returns any evicted buffer to be dropped outside the pool lock.
    fn return_one(
        bucket: &mut Vec<AlignedBuffer>,
        last_requested: usize,
        max_frames: usize,
        buf: AlignedBuffer,
    ) -> Option<AlignedBuffer> {
        let cap = buf.capacity();
        if cap == 0 || max_frames == 0 {
            return Some(buf);
        }
        let max_retain = last_requested.saturating_mul(OVERSIZED_TRIM_RATIO);
        if max_retain > 0 && cap > max_retain {
            Some(buf)
        } else if bucket.len() < max_frames {
            bucket.push(buf);
            None
        } else if let Some((min_idx, _)) = bucket
            .iter()
            .enumerate()
            .min_by_key(|(_, b)| b.capacity())
            .filter(|(_, b)| b.capacity() < cap)
        {
            Some(std::mem::replace(&mut bucket[min_idx], buf))
        } else {
            Some(buf)
        }
    }

    fn return_planes(
        &self,
        y: AlignedBuffer,
        uv: AlignedBuffer,
        v: Option<AlignedBuffer>,
    ) {
        if self.max_frames == 0 {
            return;
        }
        let (ev_y, ev_uv, ev_v) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let last_y = guard.last_y_size;
            let last_uv = guard.last_uv_size;
            let last_v = guard.last_v_size;
            let ev_y = Self::return_one(&mut guard.y_buffers, last_y, self.max_frames, y);
            let ev_uv = Self::return_one(&mut guard.uv_buffers, last_uv, self.max_frames, uv);
            let ev_v = v.and_then(|vb| {
                Self::return_one(&mut guard.v_buffers, last_v, self.max_frames, vb)
            });
            (ev_y, ev_uv, ev_v)
        };
        drop(ev_y);
        drop(ev_uv);
        drop(ev_v);
    }
}

/// Thread-safe bounded pool of 64-byte aligned planar video frame buffers (`Yuv420p8`, `Nv12`, `P010Le`).
///
/// Reuses `AlignedBuffer` heap allocations for Y, UV, and optional V planes across video playback
/// so planar GPU decoders avoid per-frame `mmap`/`munmap` kernel page faults. Frames returned by
/// [`Self::acquire`] automatically recycle their plane buffers on `Drop`. Cloning a
/// `PlanarFramePool` shares the same underlying pool via `Arc`.
#[derive(Debug, Clone)]
pub struct PlanarFramePool {
    inner: Arc<PlanarFramePoolInner>,
}

impl Default for PlanarFramePool {
    fn default() -> Self {
        Self::new(DEFAULT_PLANAR_POOL_CAPACITY)
    }
}

impl PlanarFramePool {
    /// Creates a new `PlanarFramePool` retaining up to `max_frames` recycled frame plane sets.
    pub fn new(max_frames: usize) -> Self {
        let initial_cap = max_frames.min(DEFAULT_PLANAR_POOL_CAPACITY);
        Self {
            inner: Arc::new(PlanarFramePoolInner {
                state: Mutex::new(PlanarPoolState {
                    y_buffers: Vec::with_capacity(initial_cap),
                    uv_buffers: Vec::with_capacity(initial_cap),
                    v_buffers: Vec::with_capacity(initial_cap),
                    last_y_size: 0,
                    last_uv_size: 0,
                    last_v_size: 0,
                }),
                max_frames,
            }),
        }
    }

    /// Trims buffers strictly exceeding `max_reuse_cap` from `bucket` into `trimmed` and
    /// best-fit pops a buffer with capacity `>= req_size`.
    fn take_plane(
        bucket: &mut Vec<AlignedBuffer>,
        req_size: usize,
        trimmed: &mut Vec<AlignedBuffer>,
    ) -> Option<AlignedBuffer> {
        let max_reuse_cap = req_size.saturating_mul(OVERSIZED_TRIM_RATIO);
        let mut i = 0;
        while i < bucket.len() {
            if bucket[i].capacity() > max_reuse_cap {
                trimmed.push(bucket.swap_remove(i));
            } else {
                i += 1;
            }
        }
        let (idx, _) = bucket
            .iter()
            .enumerate()
            .filter(|(_, buf)| buf.capacity() >= req_size)
            .min_by_key(|(_, buf)| buf.capacity())?;
        let mut buf = bucket.swap_remove(idx);
        buf.set_len_within_capacity(req_size);
        Some(buf)
    }

    /// Acquires a [`VideoFramePlanar`] backed by pooled 64-byte aligned plane buffers when
    /// available, or allocates fresh plane buffers otherwise.
    ///
    /// The returned frame holds a reference to this pool and automatically returns its plane
    /// buffers upon `Drop`. Stale oversized buffers (`> 4x` requested plane size) are trimmed
    /// outside the mutex on resolution downgrades.
    pub fn acquire(
        &self,
        width: u32,
        height: u32,
        pts_ms: u64,
        generation: u64,
        format: PlanarPixelFormat,
        colorimetry: VideoColorimetry,
    ) -> VideoFramePlanar {
        if width == 0 || height == 0 {
            return VideoFramePlanar::new(width, height, pts_ms, generation, format, colorimetry);
        }

        let (stride_y, stride_uv, stride_v, y_size, uv_size, v_size) =
            VideoFramePlanar::geometry(width, height, format);
        let mut trimmed: Vec<AlignedBuffer> = Vec::new();

        let (reused_y, reused_uv, reused_v) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.last_y_size = y_size;
            guard.last_uv_size = uv_size;
            if v_size > 0 {
                guard.last_v_size = v_size;
            }

            let y = Self::take_plane(&mut guard.y_buffers, y_size, &mut trimmed);
            let uv = Self::take_plane(&mut guard.uv_buffers, uv_size, &mut trimmed);
            let v = if v_size > 0 {
                Self::take_plane(&mut guard.v_buffers, v_size, &mut trimmed)
            } else {
                None
            };
            (y, uv, v)
        };
        drop(trimmed);

        let y_plane = reused_y.unwrap_or_else(|| AlignedBuffer::new(y_size));
        let uv_plane = reused_uv.unwrap_or_else(|| AlignedBuffer::new(uv_size));
        let v_plane = if v_size > 0 {
            Some(reused_v.unwrap_or_else(|| AlignedBuffer::new(v_size)))
        } else {
            None
        };

        VideoFramePlanar {
            pts_ms,
            generation,
            width,
            height,
            format,
            colorimetry,
            stride_y,
            stride_uv,
            stride_v,
            y_plane,
            uv_plane,
            v_plane,
            pool: Some(Arc::clone(&self.inner)),
        }
    }

    /// Explicitly returns a [`VideoFramePlanar`]'s underlying plane buffers to the pool for reuse.
    ///
    /// Frames acquired from [`Self::acquire`] also auto-recycle on `Drop`; calling `recycle`
    /// detaches the drop hook so the buffers are returned exactly once.
    pub fn recycle(&self, mut frame: VideoFramePlanar) {
        frame.pool = None;
        let y = std::mem::replace(&mut frame.y_plane, AlignedBuffer::empty());
        let uv = std::mem::replace(&mut frame.uv_plane, AlignedBuffer::empty());
        let v = frame.v_plane.take();
        self.inner.return_planes(y, uv, v);
    }

    /// Evicts any pooled plane buffers whose capacity strictly exceeds `max_capacity` bytes,
    /// freeing memory outside the pool mutex. Returns the total number of evicted plane buffers.
    pub fn trim_oversized(&self, max_capacity: usize) -> usize {
        let mut evicted = Vec::new();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = &mut *guard;
            for bucket in [
                &mut state.y_buffers,
                &mut state.uv_buffers,
                &mut state.v_buffers,
            ] {
                let mut i = 0;
                while i < bucket.len() {
                    if bucket[i].capacity() > max_capacity {
                        evicted.push(bucket.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let count = evicted.len();
        drop(evicted);
        count
    }

    /// Returns the number of pooled luma (Y) plane buffers currently available in the pool.
    pub fn len(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .y_buffers
            .len()
    }

    /// Returns `true` if the pool currently holds zero recycled luma buffers.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the maximum number of planar frame buffer sets this pool can retain.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.max_frames
    }
}

/// Packed 32-bit RGBA presentation frame buffer.
///
/// When acquired from an [`RgbaFramePool`], dropping this frame automatically returns its
/// 64-byte aligned backing buffer to the pool so downstream consumers achieve ~100% buffer
/// reuse without manual `recycle()` calls.
#[derive(Debug)]
pub struct VideoFrameRGBA {
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Seek/epoch generation counter used to discard stale frames after seeks or track switches.
    pub generation: u64,
    /// Visible width in pixels.
    pub width: u32,
    /// Visible height in pixels.
    pub height: u32,
    /// Row stride in bytes (aligned to 64 bytes).
    pub stride: usize,
    /// Packed pixel buffer `[R, G, B, A]`.
    pub data: AlignedBuffer,
    /// Optional pool handle for automatic buffer recycling on `Drop`.
    pool: Option<Arc<RgbaFramePoolInner>>,
}

impl Clone for VideoFrameRGBA {
    fn clone(&self) -> Self {
        Self {
            pts_ms: self.pts_ms,
            generation: self.generation,
            width: self.width,
            height: self.height,
            stride: self.stride,
            data: self.data.clone(),
            // Cloned frames own an independent allocation outside the pool.
            pool: None,
        }
    }
}

impl Drop for VideoFrameRGBA {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::replace(&mut self.data, AlignedBuffer::empty());
            pool.return_buffer(buf);
        }
    }
}

impl VideoFrameRGBA {
    /// Computes the 64-byte aligned row stride and total byte size for an RGBA frame.
    #[inline]
    fn geometry(width: u32, height: u32) -> (usize, usize) {
        let stride = (((width as usize) * 4) + 63) & !63;
        let total_size = stride * (height as usize);
        (stride, total_size)
    }

    /// Allocates a new `VideoFrameRGBA` with 64-byte row alignment and Alpha pre-initialized to 255.
    pub fn new(width: u32, height: u32, pts_ms: u64) -> Self {
        let (stride, total_size) = Self::geometry(width, height);
        let mut buffer = AlignedBuffer::new(total_size);

        if width > 0 && height > 0 {
            // Pre-initialize alpha channel to 255 in a vectorized 32-bit pass:
            // [R=0, G=0, B=0, A=255] == 0xFF00_0000 in little-endian u32 representation.
            let alpha_pixel = 0xFF00_0000_u32.to_le();
            let w = width as usize;
            let stride_u32 = stride / 4;
            let u32_slice = buffer.as_mut_u32_slice();
            if stride_u32 == w {
                u32_slice.fill(alpha_pixel);
            } else {
                for row in u32_slice.chunks_exact_mut(stride_u32) {
                    row[..w].fill(alpha_pixel);
                }
            }
        }

        Self {
            pts_ms,
            generation: 0,
            width,
            height,
            stride,
            data: buffer,
            pool: None,
        }
    }

    /// Allocates a zeroed `VideoFrameRGBA` without filling alpha bytes.
    ///
    /// Intended for decoders and color converters (`sws_scale`, `convert_yuv420p_to_rgba`)
    /// that immediately overwrite every RGBA pixel in the frame.
    pub fn new_uninit_zeroed(width: u32, height: u32, pts_ms: u64) -> Self {
        let (stride, total_size) = Self::geometry(width, height);
        let buffer = AlignedBuffer::new(total_size);

        Self {
            pts_ms,
            generation: 0,
            width,
            height,
            stride,
            data: buffer,
            pool: None,
        }
    }

    /// Builder method tagging this frame with a seek/epoch `generation`.
    #[inline]
    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    /// Updates the seek/epoch `generation` tag in place.
    #[inline]
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    /// Returns `true` if this frame is attached to an [`RgbaFramePool`] and will auto-recycle on drop.
    #[inline]
    pub fn is_pooled(&self) -> bool {
        self.pool.is_some()
    }
}

/// Default maximum number of pooled RGBA buffers retained by [`RgbaFramePool`].
const DEFAULT_RGBA_POOL_CAPACITY: usize = 48;

/// Maximum ratio of pooled buffer capacity to requested frame size before a stale buffer
/// is trimmed on resolution downgrade (e.g., 4K -> 480p drops 33 MB buffers, while 1080p -> 720p
/// at 2.25x still reuses without reallocating).
const OVERSIZED_TRIM_RATIO: usize = 4;

#[derive(Debug)]
struct RgbaPoolState {
    buffers: Vec<AlignedBuffer>,
    last_requested_size: usize,
}

#[derive(Debug)]
struct RgbaFramePoolInner {
    state: Mutex<RgbaPoolState>,
    max_buffers: usize,
}

impl RgbaFramePoolInner {
    fn return_buffer(&self, buf: AlignedBuffer) {
        let cap = buf.capacity();
        if cap == 0 || self.max_buffers == 0 {
            return;
        }

        let evicted: Option<AlignedBuffer> = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Drop stale oversized buffers from a prior higher-resolution file instead of hoarding RAM.
            let max_retain = guard
                .last_requested_size
                .saturating_mul(OVERSIZED_TRIM_RATIO);
            if max_retain > 0 && cap > max_retain {
                Some(buf)
            } else if guard.buffers.len() < self.max_buffers {
                guard.buffers.push(buf);
                None
            } else if let Some((min_idx, _)) = guard
                .buffers
                .iter()
                .enumerate()
                .min_by_key(|(_, b)| b.capacity())
                .filter(|(_, b)| b.capacity() < cap)
            {
                let old = std::mem::replace(&mut guard.buffers[min_idx], buf);
                Some(old)
            } else {
                Some(buf)
            }
        };
        drop(evicted);
    }
}

/// Thread-safe bounded pool of 64-byte aligned RGBA frame buffers.
///
/// Reuses `AlignedBuffer` heap allocations across 1080p/4K video playback so the
/// decoder avoids per-frame `mmap`/`munmap` kernel page faults. Frames returned by
/// [`Self::acquire`] automatically recycle their backing buffer on `Drop`. Cloning an
/// `RgbaFramePool` shares the same underlying pool via `Arc`.
#[derive(Debug, Clone)]
pub struct RgbaFramePool {
    inner: Arc<RgbaFramePoolInner>,
}

impl Default for RgbaFramePool {
    fn default() -> Self {
        Self::new(DEFAULT_RGBA_POOL_CAPACITY)
    }
}

impl RgbaFramePool {
    /// Creates a new `RgbaFramePool` retaining up to `max_buffers` recycled buffers.
    pub fn new(max_buffers: usize) -> Self {
        Self {
            inner: Arc::new(RgbaFramePoolInner {
                state: Mutex::new(RgbaPoolState {
                    buffers: Vec::with_capacity(max_buffers.min(DEFAULT_RGBA_POOL_CAPACITY)),
                    last_requested_size: 0,
                }),
                max_buffers,
            }),
        }
    }

    /// Acquires a `VideoFrameRGBA` backed by a pooled `AlignedBuffer` when one with
    /// appropriate capacity is available, or allocates a new 64-byte aligned buffer otherwise.
    ///
    /// The returned frame holds a reference to this pool and automatically returns its buffer
    /// upon `Drop`. Any stale pooled buffers significantly larger than the requested frame
    /// (`> 4x` byte size) are trimmed outside the lock to reclaim memory on resolution downgrades.
    pub fn acquire(&self, width: u32, height: u32, pts_ms: u64, generation: u64) -> VideoFrameRGBA {
        let (stride, total_size) = VideoFrameRGBA::geometry(width, height);
        if total_size == 0 {
            return VideoFrameRGBA::new_uninit_zeroed(width, height, pts_ms)
                .with_generation(generation);
        }

        let max_reuse_cap = total_size.saturating_mul(OVERSIZED_TRIM_RATIO);
        let mut trimmed: Vec<AlignedBuffer> = Vec::new();

        let reused = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.last_requested_size = total_size;

            // Trim stale oversized buffers on major resolution downgrades (e.g., 4K -> 480p).
            let mut i = 0;
            while i < guard.buffers.len() {
                if guard.buffers[i].capacity() > max_reuse_cap {
                    trimmed.push(guard.buffers.swap_remove(i));
                } else {
                    i += 1;
                }
            }

            // Pick the smallest fitting buffer (best-fit) to preserve larger buffers if needed.
            if let Some((idx, _)) = guard
                .buffers
                .iter()
                .enumerate()
                .filter(|(_, buf)| buf.capacity() >= total_size)
                .min_by_key(|(_, buf)| buf.capacity())
            {
                let mut buf = guard.buffers.swap_remove(idx);
                buf.set_len_within_capacity(total_size);
                Some(buf)
            } else {
                None
            }
        };
        drop(trimmed);

        let data = reused.unwrap_or_else(|| AlignedBuffer::new(total_size));
        VideoFrameRGBA {
            pts_ms,
            generation,
            width,
            height,
            stride,
            data,
            pool: Some(Arc::clone(&self.inner)),
        }
    }

    /// Explicitly returns a `VideoFrameRGBA`'s underlying `AlignedBuffer` to the pool for reuse.
    ///
    /// Note that frames obtained from [`Self::acquire`] also auto-recycle on `Drop`; calling
    /// `recycle` detaches the frame's drop hook so the buffer is returned exactly once.
    pub fn recycle(&self, mut frame: VideoFrameRGBA) {
        frame.pool = None;
        let buf = std::mem::replace(&mut frame.data, AlignedBuffer::empty());
        self.inner.return_buffer(buf);
    }

    /// Evicts any pooled buffers whose capacity strictly exceeds `max_capacity` bytes,
    /// freeing memory outside the pool mutex. Returns the number of evicted buffers.
    pub fn trim_oversized(&self, max_capacity: usize) -> usize {
        let mut evicted = Vec::new();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut i = 0;
            while i < guard.buffers.len() {
                if guard.buffers[i].capacity() > max_capacity {
                    evicted.push(guard.buffers.swap_remove(i));
                } else {
                    i += 1;
                }
            }
        }
        let count = evicted.len();
        drop(evicted);
        count
    }

    /// Returns the number of buffers currently available in the pool.
    pub fn len(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .buffers
            .len()
    }

    /// Returns `true` if the pool currently holds zero buffers.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the maximum number of buffers this pool can retain.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.max_buffers
    }
}

/// Interleaved 32-bit floating-point audio PCM frame representation.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFramePCM {
    /// Audio sampling rate in Hz (e.g. 48,000 or 44,100).
    pub sample_rate: u32,
    /// Number of audio channels (e.g. 2 for stereo).
    pub channels: u16,
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Interleaved normalized audio samples in linear range `[-1.0, 1.0]`.
    pub samples: Vec<f32>,
}

impl AudioFramePCM {
    /// Constructs a new `AudioFramePCM`, verifying sample boundedness.
    pub fn new(
        sample_rate: u32,
        channels: u16,
        pts_ms: u64,
        samples: Vec<f32>,
    ) -> Result<Self, CodecError> {
        if sample_rate == 0 || channels == 0 {
            return Err(CodecError::InvalidAudio(
                "sample_rate and channels must be > 0".into(),
            ));
        }
        for &s in &samples {
            if s.is_nan() || !(-1.0..=1.0).contains(&s) {
                return Err(CodecError::InvalidAudio(format!(
                    "sample value {} exceeds [-1.0, 1.0] bounds",
                    s
                )));
            }
        }
        Ok(Self {
            sample_rate,
            channels,
            pts_ms,
            samples,
        })
    }

    /// Computes the effective audio frame duration in seconds.
    #[inline]
    pub fn duration_secs(&self) -> f64 {
        if self.channels == 0 || self.sample_rate == 0 {
            0.0
        } else {
            (self.samples.len() / (self.channels as usize)) as f64 / (self.sample_rate as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_yuv420p_stride_and_padding_1080p() {
        let frame = VideoFrameYUV420p::new(1920, 1080, 0);
        assert_eq!(frame.stride_y, 1920);
        assert_eq!(frame.stride_u, 960);
        assert_eq!(frame.stride_v, 960);
        assert!(frame.y_plane.is_64_aligned());
        assert!(frame.u_plane.is_64_aligned());
        assert!(frame.v_plane.is_64_aligned());

        // Check tail padding: size must be stride * height + 16
        assert_eq!(frame.y_plane.len(), 1920 * 1080 + 16);
        assert_eq!(frame.u_plane.len(), 960 * 540 + 16);
    }

    #[test]
    fn test_yuv420p_stride_480p_unaligned() {
        let frame = VideoFrameYUV420p::new(854, 480, 0);
        assert_eq!(frame.stride_y, 864); // (854 + 15) & !15 = 864
        assert_eq!(frame.stride_u, 432); // ((854+1)/2 = 427; (427+15)&!15 = 432)
        assert_eq!(frame.stride_v, 432);
        assert_eq!(frame.y_plane.len(), 864 * 480 + 16);
    }

    #[test]
    fn test_rgba_frame_geometry() {
        let frame = VideoFrameRGBA::new(1920, 1080, 0);
        assert_eq!(frame.stride, 1920 * 4); // 7680 (multiple of 64)
        assert_eq!(frame.data.len(), 7680 * 1080);
        assert_eq!(frame.generation, 0);
        assert_eq!(frame.data[3], 255); // Alpha initialized
        assert_eq!(frame.data[7], 255);
        assert_eq!(frame.data[frame.data.len() - 1], 255);
    }

    #[test]
    fn test_rgba_frame_odd_width_and_generation() {
        let mut frame = VideoFrameRGBA::new(854, 480, 123).with_generation(7);
        assert_eq!(frame.pts_ms, 123);
        assert_eq!(frame.generation, 7);
        assert_eq!(frame.stride, 3456); // (854*4 + 63) & !63 = 3456
        // Verify alpha=255 for active pixels and 0 in stride padding
        assert_eq!(frame.data[853 * 4 + 3], 255);
        assert_eq!(frame.data[854 * 4 + 3], 0);
        assert_eq!(frame.data[frame.stride + 853 * 4 + 3], 255);

        frame.set_generation(9);
        assert_eq!(frame.generation, 9);

        let uninit = VideoFrameRGBA::new_uninit_zeroed(64, 64, 50).with_generation(3);
        assert_eq!(uninit.generation, 3);
        assert_eq!(uninit.data[3], 0);
        assert!(uninit.data.is_64_aligned());
    }

    #[test]
    fn test_rgba_frame_pool_reuse_and_bounds() {
        let pool = RgbaFramePool::new(2);
        assert_eq!(pool.capacity(), 2);
        assert!(pool.is_empty());

        let f1 = pool.acquire(1920, 1080, 100, 1);
        let ptr1 = f1.data.as_ptr() as usize;
        assert_eq!(f1.generation, 1);
        assert_eq!(f1.pts_ms, 100);
        assert!(f1.data.is_64_aligned());

        pool.recycle(f1);
        assert_eq!(pool.len(), 1);

        // Re-acquiring same or smaller size reuses the exact same allocation pointer!
        let f2 = pool.acquire(1280, 720, 200, 2);
        assert_eq!(f2.data.as_ptr() as usize, ptr1);
        assert_eq!(f2.data.len(), f2.stride * 720);
        assert_eq!(f2.generation, 2);
        assert_eq!(f2.pts_ms, 200);
        assert!(pool.is_empty());

        // Returning f2 and upgrading to 4K allocates a larger buffer, and pool retains larger
        pool.recycle(f2);
        let f3 = pool.acquire(3840, 2160, 300, 3);
        assert_ne!(f3.data.as_ptr() as usize, ptr1);
        assert_eq!(pool.len(), 1); // 1080p buffer stayed in pool since 4K needed larger

        // Pool capacity bound respected
        let f4 = pool.acquire(640, 480, 400, 4); // reuses the 1080p buffer
        let f5 = pool.acquire(640, 480, 500, 5);
        pool.recycle(f3);
        pool.recycle(f4);
        pool.recycle(f5);
        assert_eq!(pool.len(), 2);
    }

    #[test]
    fn test_rgba_frame_pool_auto_drop_recycling() {
        let pool = RgbaFramePool::new(4);
        assert!(pool.is_empty());

        let ptr1 = {
            let frame = pool.acquire(1920, 1080, 100, 1);
            assert!(frame.is_pooled());
            frame.data.as_ptr() as usize
        };
        // Dropping `frame` without calling `pool.recycle()` must auto-return its buffer!
        assert_eq!(pool.len(), 1);

        // Next 100 frames acquire and drop in a loop, reusing the exact same allocation every time.
        for i in 0..100u64 {
            let frame = pool.acquire(1920, 1080, 200 + i * 16, 1);
            assert_eq!(
                frame.data.as_ptr() as usize,
                ptr1,
                "frame {i} should reuse the exact same aligned allocation on Drop"
            );
            assert!(pool.is_empty());
        }
        assert_eq!(pool.len(), 1);

        // Cloned frames detach from the pool and must not inflate pool length when dropped.
        let orig = pool.acquire(1920, 1080, 500, 1);
        let cloned = orig.clone();
        assert!(!cloned.is_pooled());
        drop(cloned);
        assert!(pool.is_empty());
        drop(orig);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn test_rgba_frame_pool_trims_oversized_on_resolution_downgrade() {
        let pool = RgbaFramePool::new(4);

        // Populate pool with two 4K buffers (~33 MB each).
        let a = pool.acquire(3840, 2160, 0, 1);
        let b = pool.acquire(3840, 2160, 16, 1);
        let cap_4k_a = a.data.capacity();
        let cap_4k_b = b.data.capacity();
        drop(a);
        drop(b);
        assert_eq!(pool.len(), 2);

        // Switch to 480p (ratio ~27x > 4x): acquire must trim stale 4K buffers and allocate 480p.
        // Note: verify trimmed reallocation via buffer capacity rather than comparing raw pointers
        // against freed allocations (OS allocators / mmap frequently reuse freed virtual addresses).
        let small = pool.acquire(640, 480, 32, 2);
        assert_eq!(small.data.capacity(), small.stride * 480);
        assert!(
            small.data.capacity() * 4 < cap_4k_a && small.data.capacity() * 4 < cap_4k_b,
            "downgraded 480p buffer capacity {} must be freshly sized, not reused 4K ({}, {})",
            small.data.capacity(),
            cap_4k_a,
            cap_4k_b
        );
        assert_eq!(pool.len(), 0, "stale 4K buffers must be trimmed on downgrade");
        let ptr_small = small.data.as_ptr() as usize;
        drop(small);
        assert_eq!(pool.len(), 1);

        // Subsequent 480p acquire reuses the live pooled 480p buffer (never freed).
        let small2 = pool.acquire(640, 480, 48, 2);
        assert_eq!(small2.data.as_ptr() as usize, ptr_small);
        drop(small2);

        // Explicit trim_oversized also works on demand.
        assert_eq!(pool.trim_oversized(1024), 1);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_video_frame_planar_layouts_and_colorimetry() {
        let hdr = VideoColorimetry {
            color_space: VideoColorSpace::Bt2020Ncl,
            color_range: VideoColorRange::Limited,
            transfer: VideoTransferFunction::Pq,
            primaries: VideoColorPrimaries::Bt2020,
            bit_depth: 10,
            max_cll_nits: Some(1500.0),
            mastering_max_nits: Some(4000.0),
        };
        assert!(hdr.is_hdr());
        assert!(!hdr.is_full_range());
        assert_eq!(hdr.effective_color_space(2160), VideoColorSpace::Bt2020Ncl);
        assert_eq!(hdr.effective_hdr_peak_nits(1000.0), 1500.0);

        let mdcv_only = VideoColorimetry {
            max_cll_nits: Some(0.0),
            mastering_max_nits: Some(4000.0),
            ..hdr
        };
        assert_eq!(mdcv_only.effective_hdr_peak_nits(1000.0), 4000.0);

        let fallback_default = VideoColorimetry::default();
        assert_eq!(fallback_default.max_cll_nits, None);
        assert_eq!(fallback_default.mastering_max_nits, None);
        assert_eq!(fallback_default.effective_hdr_peak_nits(1000.0), 1000.0);

        let p010 = VideoFramePlanar::new(1920, 1080, 500, 3, PlanarPixelFormat::P010Le, hdr);
        assert_eq!(p010.stride_y, 3840);
        assert_eq!(p010.stride_uv, 3840);
        assert_eq!(p010.stride_v, 0);
        assert!(p010.y_plane.is_64_aligned());
        assert!(p010.uv_plane.is_64_aligned());
        assert!(p010.v_plane.is_none());

        let nv12 = VideoFramePlanar::new(
            854,
            480,
            600,
            4,
            PlanarPixelFormat::Nv12,
            VideoColorimetry::default(),
        );
        assert!(!nv12.colorimetry.is_hdr());
        assert_eq!(nv12.colorimetry.effective_color_space(480), VideoColorSpace::Bt601);
        assert_eq!(nv12.colorimetry.effective_color_space(1080), VideoColorSpace::Bt709);
        assert_eq!(nv12.stride_y, 864);
        assert_eq!(nv12.stride_uv, 864);
        assert!(nv12.v_plane.is_none());
    }

    #[test]
    fn test_planar_frame_pool_auto_drop_recycling_and_reuse() {
        let pool = PlanarFramePool::new(4);
        assert_eq!(pool.capacity(), 4);
        assert!(pool.is_empty());

        let (y_ptr, u_ptr, v_ptr) = {
            let f = pool.acquire(
                1920,
                1080,
                100,
                1,
                PlanarPixelFormat::Yuv420p8,
                VideoColorimetry::default(),
            );
            assert!(f.is_pooled());
            assert!(f.y_plane.is_64_aligned());
            assert!(f.uv_plane.is_64_aligned());
            let v = f.v_plane.as_ref().expect("yuv420p8 has v_plane");
            assert!(v.is_64_aligned());
            (
                f.y_plane.as_ptr() as usize,
                f.uv_plane.as_ptr() as usize,
                v.as_ptr() as usize,
            )
        };
        assert_eq!(pool.len(), 1);

        // 100 consecutive frames must achieve 100% plane buffer reuse on Drop with zero allocations.
        for i in 0..100u64 {
            let f = pool.acquire(
                1920,
                1080,
                200 + i * 16,
                1,
                PlanarPixelFormat::Yuv420p8,
                VideoColorimetry::default(),
            );
            assert_eq!(f.y_plane.as_ptr() as usize, y_ptr);
            assert_eq!(f.uv_plane.as_ptr() as usize, u_ptr);
            assert_eq!(f.v_plane.as_ref().unwrap().as_ptr() as usize, v_ptr);
            assert!(pool.is_empty());
        }
        assert_eq!(pool.len(), 1);

        // Cloned planar frames detach from pool and do not inflate pool len on Drop.
        let orig = pool.acquire(
            1920,
            1080,
            500,
            2,
            PlanarPixelFormat::Yuv420p8,
            VideoColorimetry::default(),
        );
        let cloned = orig.clone();
        assert!(!cloned.is_pooled());
        drop(cloned);
        assert!(pool.is_empty());
        drop(orig);
        assert_eq!(pool.len(), 1);

        // Bi-planar NV12 also achieves 100% reuse on Drop.
        let nv12_pool = PlanarFramePool::new(2);
        let (ny, nuv) = {
            let f = nv12_pool.acquire(
                1280,
                720,
                0,
                1,
                PlanarPixelFormat::Nv12,
                VideoColorimetry::default(),
            );
            assert!(f.v_plane.is_none());
            (f.y_plane.as_ptr() as usize, f.uv_plane.as_ptr() as usize)
        };
        assert_eq!(nv12_pool.len(), 1);
        for i in 0..20u64 {
            let f = nv12_pool.acquire(
                1280,
                720,
                i * 16,
                1,
                PlanarPixelFormat::Nv12,
                VideoColorimetry::default(),
            );
            assert_eq!(f.y_plane.as_ptr() as usize, ny);
            assert_eq!(f.uv_plane.as_ptr() as usize, nuv);
        }
        assert_eq!(nv12_pool.len(), 1);
    }

    #[test]
    fn test_planar_frame_pool_trims_oversized_on_resolution_downgrade() {
        let pool = PlanarFramePool::new(4);

        let a = pool.acquire(
            3840,
            2160,
            0,
            1,
            PlanarPixelFormat::P010Le,
            VideoColorimetry::default(),
        );
        let b = pool.acquire(
            3840,
            2160,
            16,
            1,
            PlanarPixelFormat::P010Le,
            VideoColorimetry::default(),
        );
        let cap_4k_y = a.y_plane.capacity();
        drop(a);
        drop(b);
        assert_eq!(pool.len(), 2);

        // Downgrade to 480p 8-bit (> 4x smaller): stale 4K P010 buffers must be trimmed.
        let small = pool.acquire(
            640,
            480,
            32,
            2,
            PlanarPixelFormat::Yuv420p8,
            VideoColorimetry::default(),
        );
        assert!(
            small.y_plane.capacity() * 4 < cap_4k_y,
            "downgraded 480p Y plane capacity {} must be freshly sized, not 4K P010 {}",
            small.y_plane.capacity(),
            cap_4k_y
        );
        assert_eq!(pool.len(), 0, "stale 4K planar buffers must be trimmed");
        let small_y_ptr = small.y_plane.as_ptr() as usize;
        drop(small);
        assert_eq!(pool.len(), 1);

        // Subsequent 480p acquire reuses the live pooled buffer.
        let small2 = pool.acquire(
            640,
            480,
            48,
            2,
            PlanarPixelFormat::Yuv420p8,
            VideoColorimetry::default(),
        );
        assert_eq!(small2.y_plane.as_ptr() as usize, small_y_ptr);
        pool.recycle(small2);
        assert_eq!(pool.len(), 1);

        // Explicit trim_oversized evicts all 3 planes exceeding threshold.
        assert_eq!(pool.trim_oversized(1024), 3);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_audio_pcm_frame() {
        let samples = vec![0.0f32; 1920]; // 960 stereo pairs
        let frame = AudioFramePCM::new(48000, 2, 0, samples).unwrap();
        assert!((frame.duration_secs() - 0.020).abs() < 1e-6);
    }
}
