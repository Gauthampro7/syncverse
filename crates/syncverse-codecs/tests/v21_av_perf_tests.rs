//! Syncverse v2.1.0 AV Demux & Codec Performance and Safety Verification Suite.
//!
//! Exercises:
//! 1. `[P0-1]` `safe_av_pixel_format` bounds checking (negative / out-of-range / valid variants).
//! 2. `[U1-Part A]` Direct HW-to-Planar `NonOwningPlanarAvFrame` bit-exact NV12/P010LE parity,
//!    zero steady-state pool allocation, error-path unref safety, and `clear_frame_side_data`.
//! 3. `[U1-Part B]` Zero-copy `UniversalDemuxer::read_raw_packet_into` ->
//!    `UniversalVideoDecoder::send_raw_packet` & `UniversalAudioDecoder::decode_raw_packet_with_gapless`
//!    parity, counting-allocator allocation reduction, post-seek peek parity, persistent
//!    `raw_frame` reuse, and gapless non-double-trim verification.
//! 4. `[U4 Prep]` `AVCOL_PRI_SMPTE432` -> `VideoColorPrimaries::DisplayP3` mapping.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::os::raw::c_int;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use ffmpeg_next as ffmpeg;
use ffmpeg::packet::Mut as _;
use syncverse_codecs::hwaccel::{
    clear_frame_side_data, copy_sw_frame_into_planar_direct, is_reusable_sw_frame_compatible,
    query_hw_transfer_planar_format, transfer_hw_to_planar_direct, transfer_to_system_reusable,
};
use syncverse_codecs::{
    PlanarFramePool, PlanarPixelFormat, UniversalAudioDecoder, UniversalVideoDecoder,
    VideoColorPrimaries, VideoColorimetry,
};
use syncverse_demux::traits::{Demuxer, TrackType};
use syncverse_demux::universal::{safe_av_pixel_format, UniversalDemuxer};

// ============================================================================
// Thread-local Counting Global Allocator (zero-allocation TLS tracking)
// ============================================================================

struct CountingAlloc;

thread_local! {
    static TLS_COUNTING: Cell<bool> = const { Cell::new(false) };
    static TLS_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static TLS_ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` and only updates `const`-initialized
// thread-local `Cell<usize>` counters (zero heap allocation inside `alloc`/`dealloc`).
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc` with caller's `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System::dealloc` with caller's `ptr` and `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with caller's `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(new_size)));
            }
        });
        // SAFETY: Forwarded directly to `System::realloc` with caller's arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

/// Measures `(allocation_count, total_allocated_bytes)` on the calling thread while executing `f`.
fn measure_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    TLS_ALLOC_COUNT.with(|c| c.set(0));
    TLS_ALLOC_BYTES.with(|b| b.set(0));
    TLS_COUNTING.with(|a| a.set(true));
    let result = f();
    TLS_COUNTING.with(|a| a.set(false));
    let count = TLS_ALLOC_COUNT.with(Cell::get);
    let bytes = TLS_ALLOC_BYTES.with(Cell::get);
    (result, count, bytes)
}

// ============================================================================
// 1. [P0-1] safe_av_pixel_format Bounds & UB Prevention
// ============================================================================

#[test]
fn test_p0_1_safe_av_pixel_format_bounds() {
    use ffmpeg::ffi::AVPixelFormat as P;
    let nb = P::AV_PIX_FMT_NB as c_int;

    // Negative sentinel and invalid values MUST return None (never UB-transmuted)
    assert_eq!(safe_av_pixel_format(P::AV_PIX_FMT_NONE as c_int), None);
    assert_eq!(safe_av_pixel_format(-1), None);
    assert_eq!(safe_av_pixel_format(-2), None);
    assert_eq!(safe_av_pixel_format(-1024), None);
    assert_eq!(safe_av_pixel_format(c_int::MIN), None);

    // Out-of-range upper bounds MUST return None
    assert_eq!(safe_av_pixel_format(nb), None);
    assert_eq!(safe_av_pixel_format(nb + 1), None);
    assert_eq!(safe_av_pixel_format(999_999), None);
    assert_eq!(safe_av_pixel_format(c_int::MAX), None);

    // Valid non-negative discriminants MUST map cleanly to exact AVPixelFormat variants
    assert_eq!(safe_av_pixel_format(0), Some(P::AV_PIX_FMT_YUV420P));
    assert_eq!(
        safe_av_pixel_format(P::AV_PIX_FMT_NV12 as c_int),
        Some(P::AV_PIX_FMT_NV12)
    );
    assert_eq!(
        safe_av_pixel_format(P::AV_PIX_FMT_P010LE as c_int),
        Some(P::AV_PIX_FMT_P010LE)
    );
    assert!(nb > 0);
    assert!(safe_av_pixel_format(nb - 1).is_some());
}

// ============================================================================
// 2. [U4 Prep] VideoColorPrimaries::DisplayP3 Mapping
// ============================================================================

#[test]
fn test_u4_display_p3_primaries_mapping() {
    ffmpeg::init().expect("ffmpeg init");
    let dec = UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::HEVC, Some(64), Some(64), None)
        .expect("init hevc decoder");

    let mut frame = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::P010LE, 64, 64);
    // SAFETY: `frame.as_mut_ptr()` is a valid allocated `AVFrame` owned by `frame`.
    unsafe {
        (*frame.as_mut_ptr()).color_primaries =
            ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_SMPTE432;
    }

    let col = dec.extract_colorimetry(&frame);
    assert_eq!(col.primaries, VideoColorPrimaries::DisplayP3);
}

// ============================================================================
// 3. [U1-Part A] Direct HW-to-Planar Wrapper Parity & Staging Reuse Helpers
// ============================================================================

#[test]
fn test_u1_direct_planar_wrapper_parity_pool_reuse_and_side_data_cleanup() {
    ffmpeg::init().expect("ffmpeg init");
    let mut dec =
        UniversalVideoDecoder::from_codec_id(ffmpeg::codec::Id::H264, Some(130), Some(90), None)
            .expect("init decoder");
    let pool = PlanarFramePool::new(4);

    // Non-16-aligned dimensions exercise stride padding (130 -> stride_y 144 for NV12, 272 for P010LE)
    let w = 130u32;
    let h = 90u32;
    let chroma_w = (w as usize).div_ceil(2);
    let chroma_h = (h as usize).div_ceil(2);

    // 1. NV12 bit-exact parity via NonOwningPlanarAvFrame
    let mut nv12 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::NV12, w, h);
    let y_stride = nv12.stride(0);
    for r in 0..h as usize {
        for c in 0..w as usize {
            nv12.data_mut(0)[r * y_stride + c] = ((r * 7 + c * 3) & 0xFF) as u8;
        }
    }
    let uv_stride = nv12.stride(1);
    for r in 0..chroma_h {
        for c in 0..(chroma_w * 2) {
            nv12.data_mut(1)[r * uv_stride + c] = ((r * 11 + c * 5 + 17) & 0xFF) as u8;
        }
    }

    let ref_nv12 = dec
        .map_frame_to_planar(&nv12, 100, 1)
        .expect("reference map nv12");
    let mut direct_nv12 = pool.acquire(
        w,
        h,
        100,
        1,
        PlanarPixelFormat::Nv12,
        VideoColorimetry::default(),
    );
    copy_sw_frame_into_planar_direct(&nv12, &mut direct_nv12)
        .expect("direct NonOwningPlanarAvFrame copy nv12");

    for r in 0..h as usize {
        let s = r * ref_nv12.stride_y;
        assert_eq!(
            &direct_nv12.y_plane[s..s + w as usize],
            &ref_nv12.y_plane[s..s + w as usize],
            "NV12 Y row {r} mismatch"
        );
    }
    for r in 0..chroma_h {
        let s = r * ref_nv12.stride_uv;
        assert_eq!(
            &direct_nv12.uv_plane[s..s + chroma_w * 2],
            &ref_nv12.uv_plane[s..s + chroma_w * 2],
            "NV12 UV row {r} mismatch"
        );
    }
    drop(direct_nv12);

    // 2. P010LE bit-exact parity via NonOwningPlanarAvFrame
    let mut p010 = ffmpeg::util::frame::Video::new(ffmpeg::format::Pixel::P010LE, w, h);
    let y10_stride = p010.stride(0);
    for r in 0..h as usize {
        for c in 0..(w as usize * 2) {
            p010.data_mut(0)[r * y10_stride + c] = ((r * 13 + c * 9 + 3) & 0xFF) as u8;
        }
    }
    let uv10_stride = p010.stride(1);
    for r in 0..chroma_h {
        for c in 0..(chroma_w * 4) {
            p010.data_mut(1)[r * uv10_stride + c] = ((r * 19 + c * 7 + 29) & 0xFF) as u8;
        }
    }

    let ref_p010 = dec
        .map_frame_to_planar(&p010, 200, 2)
        .expect("reference map p010");
    let mut direct_p010 = pool.acquire(
        w,
        h,
        200,
        2,
        PlanarPixelFormat::P010Le,
        VideoColorimetry::default(),
    );
    copy_sw_frame_into_planar_direct(&p010, &mut direct_p010)
        .expect("direct NonOwningPlanarAvFrame copy p010");

    for r in 0..h as usize {
        let s = r * ref_p010.stride_y;
        assert_eq!(
            &direct_p010.y_plane[s..s + w as usize * 2],
            &ref_p010.y_plane[s..s + w as usize * 2],
            "P010LE Y row {r} mismatch"
        );
    }
    for r in 0..chroma_h {
        let s = r * ref_p010.stride_uv;
        assert_eq!(
            &direct_p010.uv_plane[s..s + chroma_w * 4],
            &ref_p010.uv_plane[s..s + chroma_w * 4],
            "P010LE UV row {r} mismatch"
        );
    }
    drop(direct_p010);

    // 3. Steady-state pool reuse: 100 iterations perform 0 Rust heap allocations
    let (_, steady_allocs, steady_bytes) = measure_thread_allocs(|| {
        for i in 0..100u64 {
            let mut f = pool.acquire(
                w,
                h,
                i,
                1,
                PlanarPixelFormat::P010Le,
                VideoColorimetry::default(),
            );
            copy_sw_frame_into_planar_direct(&p010, &mut f).expect("steady-state copy");
            drop(f);
        }
    });
    assert_eq!(
        steady_allocs, 0,
        "steady-state pooled direct planar transfers must perform 0 Rust heap allocations (got {steady_allocs} / {steady_bytes}B)"
    );
    assert!(!pool.is_empty() && pool.len() <= pool.capacity());

    // 4. Error-path safety: passing a software frame to HW transfer helpers returns Err cleanly
    // without freeing or corrupting the pooled VideoFramePlanar.
    assert!(query_hw_transfer_planar_format(&nv12).is_none());
    let mut target_nv12 = pool.acquire(
        w,
        h,
        300,
        3,
        PlanarPixelFormat::Nv12,
        VideoColorimetry::default(),
    );
    let y_ptr_before = target_nv12.y_plane.as_ptr();
    assert!(
        transfer_hw_to_planar_direct(&nv12, ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12, &mut target_nv12)
            .is_err()
    );
    assert_eq!(target_nv12.y_plane.as_ptr(), y_ptr_before);
    drop(target_nv12);

    let mut staging = ffmpeg::util::frame::Video::empty();
    assert!(!is_reusable_sw_frame_compatible(&nv12, &staging));
    assert!(transfer_to_system_reusable(&nv12, &mut staging).is_err());

    // 5. clear_frame_side_data removes side data without freeing the frame's pixel plane buffers
    let data0_before = nv12.data(0).as_ptr();
    // SAFETY: `nv12.as_mut_ptr()` is a valid allocated `AVFrame`; attaching standard CLL side data.
    unsafe {
        let sd = ffmpeg::ffi::av_frame_new_side_data(
            nv12.as_mut_ptr(),
            ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
            8,
        );
        assert!(!sd.is_null());
        assert_eq!((*nv12.as_ptr()).nb_side_data, 1);
    }
    clear_frame_side_data(&mut nv12);
    // SAFETY: `nv12.as_ptr()` is valid.
    unsafe {
        assert_eq!((*nv12.as_ptr()).nb_side_data, 0);
    }
    assert_eq!(
        nv12.data(0).as_ptr(),
        data0_before,
        "clear_frame_side_data must preserve plane buffer allocations"
    );
}

// ============================================================================
// 4. [U1-Part B] Persistent Audio raw_frame Reuse & Gapless Non-Double-Trim
// ============================================================================

#[test]
fn test_u1_audio_persistent_raw_frame_and_gapless_parity() {
    ffmpeg::init().expect("ffmpeg init");
    let mut dec_legacy =
        UniversalAudioDecoder::from_codec_id(ffmpeg::codec::Id::PCM_S16LE, Some((1, 48_000)), None)
            .expect("legacy pcm decoder");
    let mut dec_raw =
        UniversalAudioDecoder::from_codec_id(ffmpeg::codec::Id::PCM_S16LE, Some((1, 48_000)), None)
            .expect("raw pcm decoder");

    let initial_addr = dec_raw.persistent_raw_frame_addr();
    assert_ne!(initial_addr, 0, "persistent raw_frame must be allocated");

    // Build synthetic stereo 48kHz PCM packet (240 stereo frames = 5ms = 960 bytes)
    let mut pcm_bytes = Vec::with_capacity(240 * 4);
    for i in 0..240i16 {
        let l = (i.wrapping_mul(113)).wrapping_sub(8000);
        let r = (i.wrapping_mul(79)).wrapping_add(4000);
        pcm_bytes.extend_from_slice(&l.to_le_bytes());
        pcm_bytes.extend_from_slice(&r.to_le_bytes());
    }

    // 1. Decode 50 packets via both paths and assert bit-exact parity + constant raw_frame address
    for idx in 0..50i64 {
        let pts_ms = idx * 5;
        let skip = if idx == 0 { 12 } else { 0 };
        let discard = if idx == 49 { 18 } else { 0 };

        let leg = dec_legacy
            .decode_packet_with_gapless(&pcm_bytes, Some(pts_ms * 1000), skip, discard)
            .expect("legacy decode");

        let mut raw_pkt = ffmpeg::Packet::copy(&pcm_bytes);
        // Attach AV_PKT_DATA_SKIP_SAMPLES on the raw packet when skip/discard are non-zero
        // to prove `decode_raw_packet_with_gapless` NEVER double-trims!
        if skip > 0 || discard > 0 {
            // SAFETY: `raw_pkt.as_mut_ptr()` is a valid `AVPacket` owned by `raw_pkt`.
            unsafe {
                let sd = ffmpeg::ffi::av_packet_new_side_data(
                    raw_pkt.as_mut_ptr(),
                    ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_SKIP_SAMPLES,
                    10,
                );
                assert!(!sd.is_null());
                let slice = std::slice::from_raw_parts_mut(sd, 10);
                slice[0..4].copy_from_slice(&skip.to_le_bytes());
                slice[4..8].copy_from_slice(&discard.to_le_bytes());
                slice[8] = 0;
                slice[9] = 0;
            }
        }
        let raw = dec_raw
            .decode_raw_packet_with_gapless(&raw_pkt, Some(pts_ms), skip, discard)
            .expect("raw decode");

        assert_eq!(
            dec_raw.persistent_raw_frame_addr(),
            initial_addr,
            "persistent raw_frame address must remain constant across packets"
        );
        assert_eq!(raw.len(), leg.len(), "frame count mismatch at packet {idx}");
        for (rf, lf) in raw.iter().zip(leg.iter()) {
            assert_eq!(rf.sample_rate, lf.sample_rate);
            assert_eq!(rf.channels, lf.channels);
            assert_eq!(rf.pts_ms, lf.pts_ms);
            assert_eq!(
                rf.samples, lf.samples,
                "PCM sample parity mismatch at packet {idx} (skip={skip}, discard={discard})"
            );
        }
    }

    // Empty packet is a clean no-op and flush_buffers preserves persistent raw_frame
    let empty_pkt = ffmpeg::Packet::empty();
    assert!(dec_raw
        .decode_raw_packet_with_gapless(&empty_pkt, None, 0, 0)
        .expect("empty raw pkt")
        .is_empty());
    dec_raw.flush_buffers();
    assert_eq!(dec_raw.persistent_raw_frame_addr(), initial_addr);
}

// ============================================================================
// 5. [U1-Part B] End-to-End Zero-Copy Demux -> Decode Parity & Alloc Reduction
// ============================================================================

fn build_temp_av_fixture(tag: &str) -> Option<(PathBuf, PathBuf)> {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v21_av_perf_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("av_perf_fixture.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.2:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2:sample_rate=48000",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-movflags",
            "+faststart",
        ])
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() && path.exists() => Some((dir, path)),
        _ => {
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

#[test]
fn test_u1_raw_packet_demux_decode_parity_and_zero_rust_allocs() {
    ffmpeg::init().expect("ffmpeg init");
    let Some((dir, path)) = build_temp_av_fixture("demux_decode") else {
        // Skip FFmpeg CLI generation cleanly if ffmpeg CLI binary is not installed in PATH.
        return;
    };

    // --- Path A: Legacy read_packet() (copies every packet payload into Rust Vec<u8>) ---
    let mut demux_legacy = UniversalDemuxer::open_file(&path).expect("open legacy demuxer");
    let info = demux_legacy.container_info().expect("container info").clone();
    let video_track = info
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Video)
        .expect("video track");
    let audio_track = info
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Audio)
        .expect("audio track");

    let (v_params, v_tb) = demux_legacy
        .stream_params(video_track.track_id)
        .expect("video stream params");
    let (a_params, a_tb) = demux_legacy
        .stream_params(audio_track.track_id)
        .expect("audio stream params");

    let mut legacy_packets = Vec::new();
    let ((), legacy_demux_allocs, legacy_demux_bytes) = measure_thread_allocs(|| {
        while let Some(pkt) = demux_legacy.read_packet().expect("legacy read_packet") {
            legacy_packets.push(pkt);
        }
    });
    assert!(
        legacy_packets.len() >= 40,
        "expected >= 40 demuxed AV packets, got {}",
        legacy_packets.len()
    );
    let total_payload_bytes: usize = legacy_packets.iter().map(|p| p.data.len()).sum();
    assert!(legacy_demux_allocs >= legacy_packets.len());
    assert!(legacy_demux_bytes >= total_payload_bytes);

    // --- Path B: Zero-copy read_raw_packet_into(&mut reusable_pkt) ---
    let mut demux_raw = UniversalDemuxer::open_file(&path).expect("open raw demuxer");
    let mut reusable_pkt = ffmpeg::Packet::empty();
    let mut raw_count = 0usize;
    let mut mismatch_found = false;

    // Measure ONLY the demux loop itself (comparing payload in-place without allocating!).
    let ((), raw_demux_allocs, raw_demux_bytes) = measure_thread_allocs(|| {
        while let Some(meta) = demux_raw
            .read_raw_packet_into(&mut reusable_pkt)
            .expect("read_raw_packet_into")
        {
            let leg = &legacy_packets[raw_count];
            let expected_type = if meta.track_id == video_track.track_id {
                TrackType::Video
            } else if meta.track_id == audio_track.track_id {
                TrackType::Audio
            } else {
                TrackType::Unknown
            };
            if meta.track_id != leg.track_id
                || meta.stream_index != leg.track_id as usize
                || meta.media_type != expected_type
                || meta.pts_ms != leg.pts_ms
                || meta.pts_us != leg.pts_us
                || meta.dts_ms != leg.dts_ms
                || meta.duration_ms != leg.duration_ms
                || meta.is_keyframe != leg.is_keyframe
                || meta.skip_samples != leg.skip_samples
                || meta.discard_padding != leg.discard_padding
                || reusable_pkt.data().unwrap_or(&[]) != leg.data.as_slice()
            {
                mismatch_found = true;
            }
            raw_count += 1;
        }
    });

    assert!(!mismatch_found, "read_raw_packet_into metadata/payload mismatch vs read_packet");
    assert_eq!(raw_count, legacy_packets.len());
    assert_eq!(
        raw_demux_allocs, 0,
        "read_raw_packet_into must perform 0 Rust heap allocations (got {raw_demux_allocs} allocs, {raw_demux_bytes}B vs legacy {legacy_demux_allocs} allocs, {legacy_demux_bytes}B)"
    );
    assert_eq!(raw_demux_bytes, 0);

    // --- Verify post-seek peeked packet parity between read_packet and read_raw_packet_into ---
    let landed_leg = demux_legacy.seek_to(500).expect("seek legacy");
    let landed_raw = demux_raw.seek_to(500).expect("seek raw");
    assert_eq!(landed_raw, landed_leg);

    let first_leg = demux_legacy
        .read_packet()
        .expect("post-seek legacy")
        .expect("post-seek legacy pkt");
    let first_meta = demux_raw
        .read_raw_packet_into(&mut reusable_pkt)
        .expect("post-seek raw")
        .expect("post-seek raw pkt");
    assert_eq!(first_meta.track_id, first_leg.track_id);
    assert_eq!(first_meta.pts_ms, first_leg.pts_ms);
    assert_eq!(reusable_pkt.data().unwrap_or(&[]), first_leg.data.as_slice());

    // --- Decode parity: Legacy Vec<u8> path vs Zero-Copy Raw-Packet path ---
    let _ = v_tb;
    let mut vdec_leg =
        UniversalVideoDecoder::from_parameters(&v_params).expect("legacy video decoder");
    let mut vdec_raw =
        UniversalVideoDecoder::from_parameters(&v_params).expect("raw video decoder");
    let mut adec_leg =
        UniversalAudioDecoder::from_parameters(a_params.clone(), Some((a_tb.0, a_tb.1)))
            .expect("legacy audio decoder");
    let mut adec_raw = UniversalAudioDecoder::from_parameters(a_params, Some((a_tb.0, a_tb.1)))
        .expect("raw audio decoder");

    let mut v_frames_leg = 0usize;
    let mut a_frames_leg = Vec::new();
    for pkt in &legacy_packets {
        if pkt.track_id == video_track.track_id {
            while !vdec_leg
                .try_send_packet(&pkt.data, pkt.pts_ms)
                .expect("vdec_leg send")
            {
                if vdec_leg.receive_frame_planar(1).expect("vdec_leg rx").is_some() {
                    v_frames_leg += 1;
                }
            }
            while vdec_leg.receive_frame_planar(1).expect("vdec_leg rx").is_some() {
                v_frames_leg += 1;
            }
        } else if pkt.track_id == audio_track.track_id {
            let frames = adec_leg
                .decode_packet_with_gapless(
                    &pkt.data,
                    Some((pkt.pts_ms as i64).saturating_mul(1000)),
                    pkt.skip_samples,
                    pkt.discard_padding,
                )
                .expect("adec_leg decode");
            a_frames_leg.extend(frames);
        }
    }
    vdec_leg.send_eof().expect("vdec_leg eof");
    while vdec_leg.receive_frame_planar(1).expect("vdec_leg drain").is_some() {
        v_frames_leg += 1;
    }

    let mut demux_raw2 = UniversalDemuxer::open_file(&path).expect("reopen raw demuxer");
    let mut pkt = ffmpeg::Packet::empty();
    let mut v_frames_raw = 0usize;
    let mut a_frames_raw = Vec::new();
    let raw_audio_addr = adec_raw.persistent_raw_frame_addr();
    while let Some(meta) = demux_raw2
        .read_raw_packet_into(&mut pkt)
        .expect("raw read 2")
    {
        if meta.media_type == TrackType::Video {
            while !vdec_raw.try_send_raw_packet(&pkt).expect("vdec_raw send") {
                if vdec_raw.receive_frame_planar(1).expect("vdec_raw rx").is_some() {
                    v_frames_raw += 1;
                }
            }
            while vdec_raw.receive_frame_planar(1).expect("vdec_raw rx").is_some() {
                v_frames_raw += 1;
            }
        } else if meta.media_type == TrackType::Audio {
            let frames = adec_raw
                .decode_raw_packet_with_gapless(
                    &pkt,
                    Some(meta.pts_ms as i64),
                    meta.skip_samples,
                    meta.discard_padding,
                )
                .expect("adec_raw decode");
            a_frames_raw.extend(frames);
        }
    }
    vdec_raw.send_eof().expect("vdec_raw eof");
    while vdec_raw.receive_frame_planar(1).expect("vdec_raw drain").is_some() {
        v_frames_raw += 1;
    }

    assert_eq!(adec_raw.persistent_raw_frame_addr(), raw_audio_addr);
    assert!(v_frames_raw >= 20, "expected >= 20 decoded video frames");
    assert_eq!(v_frames_raw, v_frames_leg, "video decoded frame count parity");
    assert!(a_frames_raw.len() >= 20, "expected >= 20 decoded audio frames");
    assert_eq!(a_frames_raw.len(), a_frames_leg.len(), "audio decoded frame count parity");
    for (idx, (rf, lf)) in a_frames_raw.iter().zip(a_frames_leg.iter()).enumerate() {
        assert_eq!(rf.sample_rate, lf.sample_rate, "audio rate mismatch at {idx}");
        assert_eq!(rf.channels, lf.channels, "audio channels mismatch at {idx}");
        assert_eq!(rf.pts_ms, lf.pts_ms, "audio pts mismatch at {idx}");
        assert_eq!(rf.samples, lf.samples, "audio PCM sample mismatch at {idx}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
