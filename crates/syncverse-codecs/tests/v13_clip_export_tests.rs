//! Deterministic integration tests for Syncverse v1.3.0 Frame-Accurate Smart Clip Export
//! (`export_smart_clip`, `ClipExportMode`, `ClipExportOptions`, progress tracking, and cancellation).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use ffmpeg_next as ffmpeg;
use ffmpeg::format::sample::Type as SampleType;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::{codec, encoder, format, media, ChannelLayout, Rational};

use syncverse_codecs::clip_export::{
    export_lossless_clip, export_smart_clip, ClipExportError, ClipExportMode, ClipExportOptions,
};

/// Creates a unique temporary directory for a test case.
fn test_temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v13_clip_{}_{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

/// Synthesizes a deterministic 4-second multi-GOP MKV file (160x120 @ 25 fps, GOP = 50 frames = 2s,
/// keyframes at 0.0s and 2.0s, plus 48 kHz stereo 440 Hz sine audio) in-process using `ffmpeg-next`.
fn synthesize_multi_gop_mkv(path: &Path) {
    ffmpeg::init().expect("ffmpeg init");
    ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);

    let width: u32 = 160;
    let height: u32 = 120;
    let fps = Rational(25, 1);
    let total_video_frames: usize = 100; // 4.0 seconds @ 25 fps
    let gop_size: u32 = 50; // 2.0-second GOP interval (keyframes at 0s and 2s)
    let sample_rate: u32 = 48_000;
    let total_audio_samples: usize = sample_rate as usize * 4; // 4.0 seconds

    let mut octx = format::output(path).expect("open synthetic mkv output");
    let global_header = octx
        .format()
        .flags()
        .contains(format::Flags::GLOBAL_HEADER);

    // Pick first available portable video encoder (`mpeg4`, `libx264`, `libopenh264`, `libvpx`, `ffv1`).
    let mut opened_video = None;
    for name in ["mpeg4", "libx264", "libopenh264", "libvpx", "ffv1"] {
        let Some(c) = encoder::find_by_name(name) else {
            continue;
        };
        let ctx = codec::context::Context::new_with_codec(c);
        let Ok(mut enc) = ctx.encoder().video() else {
            continue;
        };
        enc.set_width(width);
        enc.set_height(height);
        enc.set_format(Pixel::YUV420P);
        enc.set_time_base(Rational(1, 25));
        enc.set_frame_rate(Some(fps));
        enc.set_gop(gop_size);
        enc.set_max_b_frames(0);
        if global_header {
            enc.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let mut opts = ffmpeg::Dictionary::new();
        if name == "libx264" {
            opts.set("preset", "ultrafast");
            opts.set("scenecut", "0");
            opts.set("x264-params", "keyint=50:min-keyint=50:scenecut=0");
        }
        if let Ok(opened) = enc.open_as_with(c, opts) {
            opened_video = Some((opened, c));
            break;
        }
    }
    let (mut v_enc, v_codec) =
        opened_video.expect("at least one portable video encoder must be available");

    let mut v_ost = octx.add_stream(v_codec).expect("add video stream");
    v_ost.set_parameters(&v_enc);
    v_ost.set_avg_frame_rate(fps);
    let v_ost_idx = v_ost.index();

    // Pick first available portable audio encoder (`aac`, `mp2`, `pcm_s16le`).
    let mut opened_audio = None;
    for (name, fmt) in [
        ("aac", Sample::F32(SampleType::Planar)),
        ("mp2", Sample::I16(SampleType::Packed)),
        ("pcm_s16le", Sample::I16(SampleType::Packed)),
    ] {
        let Some(c) = encoder::find_by_name(name) else {
            continue;
        };
        let ctx = codec::context::Context::new_with_codec(c);
        let Ok(mut enc) = ctx.encoder().audio() else {
            continue;
        };
        enc.set_rate(sample_rate as i32);
        enc.set_channel_layout(ChannelLayout::STEREO);
        enc.set_format(fmt);
        enc.set_time_base(Rational(1, sample_rate as i32));
        if name != "pcm_s16le" {
            enc.set_bit_rate(128_000);
        }
        if global_header {
            enc.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        if let Ok(opened) = enc.open_as(c) {
            opened_audio = Some((opened, c, fmt));
            break;
        }
    }
    let (mut a_enc, a_codec, a_fmt) =
        opened_audio.expect("at least one portable audio encoder must be available");

    let mut a_ost = octx.add_stream(a_codec).expect("add audio stream");
    a_ost.set_parameters(&a_enc);
    let a_ost_idx = a_ost.index();

    octx.write_header().expect("write synthetic header");

    let v_enc_tb = Rational(1, 25);
    let v_ost_tb = octx.stream(v_ost_idx).unwrap().time_base();
    let a_enc_tb = Rational(1, sample_rate as i32);
    let a_ost_tb = octx.stream(a_ost_idx).unwrap().time_base();

    // Encode 100 video frames with smooth moving luma pattern (keyframes at frame 0 and 50).
    let mut pkt = ffmpeg::Packet::empty();
    for i in 0..total_video_frames {
        let mut frame = ffmpeg::frame::Video::new(Pixel::YUV420P, width, height);
        frame.set_pts(Some(i as i64));
        if i % (gop_size as usize) == 0 {
            frame.set_kind(ffmpeg::picture::Type::I);
        } else {
            frame.set_kind(ffmpeg::picture::Type::P);
        }

        let y_stride = frame.stride(0);
        let y_data = frame.data_mut(0);
        for row in 0..height as usize {
            for col in 0..width as usize {
                y_data[row * y_stride + col] = ((col + row + i * 3) % 220 + 16) as u8;
            }
        }
        for plane in [1, 2] {
            let p_data = frame.data_mut(plane);
            p_data.fill(128);
        }

        v_enc.send_frame(&frame).expect("send synthetic video frame");
        while v_enc.receive_packet(&mut pkt).is_ok() {
            pkt.rescale_ts(v_enc_tb, v_ost_tb);
            pkt.set_stream(v_ost_idx);
            pkt.set_position(-1);
            pkt.write_interleaved(&mut octx)
                .expect("write synthetic video pkt");
        }
    }
    v_enc.send_eof().expect("flush video encoder");
    while v_enc.receive_packet(&mut pkt).is_ok() {
        pkt.rescale_ts(v_enc_tb, v_ost_tb);
        pkt.set_stream(v_ost_idx);
        pkt.set_position(-1);
        pkt.write_interleaved(&mut octx)
            .expect("write flushed video pkt");
    }

    // Encode 4 seconds of 440 Hz stereo sine wave audio.
    let a_frame_size = match a_enc.frame_size() as usize {
        0 => 1024,
        n => n,
    };
    let mut written_samples = 0usize;
    while written_samples < total_audio_samples {
        let mut aframe = ffmpeg::frame::Audio::new(a_fmt, a_frame_size, ChannelLayout::STEREO);
        aframe.set_rate(sample_rate);
        aframe.set_pts(Some(written_samples as i64));

        match a_fmt {
            Sample::F32(SampleType::Planar) => {
                for ch in 0..2 {
                    let plane = aframe.data_mut(ch);
                    for s in 0..a_frame_size {
                        let t = (written_samples + s) as f32 / sample_rate as f32;
                        let val = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                        plane[s * 4..s * 4 + 4].copy_from_slice(&val.to_ne_bytes());
                    }
                }
            }
            Sample::I16(SampleType::Packed) => {
                let plane = aframe.data_mut(0);
                for s in 0..a_frame_size {
                    let t = (written_samples + s) as f32 / sample_rate as f32;
                    let val = (0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 32767.0)
                        as i16;
                    let bytes = val.to_ne_bytes();
                    let off = s * 4;
                    plane[off..off + 2].copy_from_slice(&bytes);
                    plane[off + 2..off + 4].copy_from_slice(&bytes);
                }
            }
            _ => panic!("unexpected synthetic audio sample format"),
        }

        a_enc.send_frame(&aframe).expect("send synthetic audio frame");
        while a_enc.receive_packet(&mut pkt).is_ok() {
            pkt.rescale_ts(a_enc_tb, a_ost_tb);
            pkt.set_stream(a_ost_idx);
            pkt.set_position(-1);
            pkt.write_interleaved(&mut octx)
                .expect("write synthetic audio pkt");
        }
        written_samples += a_frame_size;
    }
    a_enc.send_eof().expect("flush audio encoder");
    while a_enc.receive_packet(&mut pkt).is_ok() {
        pkt.rescale_ts(a_enc_tb, a_ost_tb);
        pkt.set_stream(a_ost_idx);
        pkt.set_position(-1);
        pkt.write_interleaved(&mut octx)
            .expect("write flushed audio pkt");
    }

    octx.write_trailer().expect("write synthetic trailer");
}

/// Decodes all video frames from `path` and returns `(frame_count, width, height, duration_ms)`.
fn probe_decoded_video_clip(path: &Path) -> (usize, u32, u32, u64) {
    let mut ictx = format::input(path).expect("re-open exported clip");
    let v_stream = ictx
        .streams()
        .best(media::Type::Video)
        .expect("exported clip must contain video stream");
    let v_idx = v_stream.index();
    let v_tb = v_stream.time_base();

    let dec_ctx =
        codec::context::Context::from_parameters(v_stream.parameters()).expect("decoder context");
    let mut decoder = dec_ctx.decoder().video().expect("open video decoder");

    let mut frame_count = 0usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut first_pts_ms: Option<i64> = None;
    let mut last_pts_ms: i64 = 0;

    let mut frame = ffmpeg::frame::Video::empty();
    for (stream, packet) in ictx.packets() {
        if stream.index() != v_idx {
            continue;
        }
        if decoder.send_packet(&packet).is_ok() {
            while decoder.receive_frame(&mut frame).is_ok() {
                frame_count += 1;
                width = frame.width();
                height = frame.height();
                if let Some(pts) = frame.timestamp().or_else(|| frame.pts()) {
                    let ms = (pts as i128 * v_tb.numerator() as i128 * 1_000
                        / v_tb.denominator().max(1) as i128) as i64;
                    if first_pts_ms.is_none() {
                        first_pts_ms = Some(ms);
                    }
                    if ms > last_pts_ms {
                        last_pts_ms = ms;
                    }
                }
            }
        }
    }
    let _ = decoder.send_eof();
    while decoder.receive_frame(&mut frame).is_ok() {
        frame_count += 1;
        width = frame.width();
        height = frame.height();
        if let Some(pts) = frame.timestamp().or_else(|| frame.pts()) {
            let ms = (pts as i128 * v_tb.numerator() as i128 * 1_000
                / v_tb.denominator().max(1) as i128) as i64;
            if first_pts_ms.is_none() {
                first_pts_ms = Some(ms);
            }
            if ms > last_pts_ms {
                last_pts_ms = ms;
            }
        }
    }

    let duration_ms = first_pts_ms
        .map(|f| (last_pts_ms - f).max(0) as u64 + 40)
        .unwrap_or(0);
    (frame_count, width, height, duration_ms)
}

#[test]
fn test_lossless_keyframe_export_with_progress() {
    let dir = test_temp_dir("lossless_progress");
    let src = dir.join("multi_gop.mkv");
    let out = dir.join("lossless_clip.mkv");
    synthesize_multi_gop_mkv(&src);

    let progress = Arc::new(AtomicU8::new(0));
    let opts = ClipExportOptions {
        mode: ClipExportMode::LosslessKeyframe,
        cancel_flag: None,
        progress_pct: Some(Arc::clone(&progress)),
    };

    let res = export_smart_clip(&src, &out, 1000, 2500, &opts)
        .expect("lossless keyframe export should succeed");
    assert_eq!(progress.load(Ordering::Acquire), 100);
    assert!(res.bytes_written > 0);
    assert!(res.video_packets > 0);
    assert!(res.audio_packets > 0);
    assert!(out.exists());

    // Verify backwards-compatible wrapper works identically.
    let out_compat = dir.join("lossless_compat.mkv");
    let res_compat =
        export_lossless_clip(&src, &out_compat, 1000, 2500).expect("export_lossless_clip");
    assert!(res_compat.bytes_written > 0);
    assert_eq!(res_compat.video_packets, res.video_packets);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_frame_accurate_mid_gop_cut_and_decoded_frames() {
    let dir = test_temp_dir("frame_accurate");
    let src = dir.join("multi_gop.mkv");
    let out = dir.join("exact_1000_2500.mkv");
    synthesize_multi_gop_mkv(&src);

    let progress = Arc::new(AtomicU8::new(0));
    let opts = ClipExportOptions {
        mode: ClipExportMode::FrameAccurate,
        cancel_flag: None,
        progress_pct: Some(Arc::clone(&progress)),
    };

    // Cut interior mid-GOP slice [1000ms, 2500ms] (target duration = 1500ms).
    // Source keyframes are at 0ms and 2000ms, so keyframe copy snaps back to 0ms (~2500ms),
    // whereas FrameAccurate must trim pre-roll and produce ~1500ms!
    let res = export_smart_clip(&src, &out, 1000, 2500, &opts)
        .expect("frame-accurate clip export should succeed");

    assert_eq!(progress.load(Ordering::Acquire), 100);
    assert!(res.bytes_written > 0);
    assert!(res.video_packets >= 30, "expected >= 30 video packets, got {}", res.video_packets);
    assert!(res.audio_packets >= 20, "expected >= 20 audio packets, got {}", res.audio_packets);
    assert!(
        res.actual_start_ms >= 950 && res.actual_start_ms <= 1100,
        "expected actual_start_ms near 1000ms, got {}ms",
        res.actual_start_ms
    );
    assert!(
        res.actual_duration_ms >= 1300 && res.actual_duration_ms <= 1700,
        "expected frame-accurate duration near 1500ms, got {}ms",
        res.actual_duration_ms
    );

    // Decode exported video frames and verify exact frame count, dimensions, and decoded duration.
    let (decoded_frames, w, h, decoded_dur_ms) = probe_decoded_video_clip(&out);
    assert_eq!((w, h), (160, 120));
    assert!(
        (33..=42).contains(&decoded_frames),
        "expected ~37 decoded video frames for 1500ms @ 25fps, got {decoded_frames}"
    );
    assert!(
        (1300..=1700).contains(&decoded_dur_ms),
        "expected decoded video duration near 1500ms, got {decoded_dur_ms}ms"
    );

    // Verify audio stream is also present in exported container.
    let probed = format::input(&out).expect("open exported clip");
    let has_audio = probed
        .streams()
        .any(|s| s.parameters().medium() == media::Type::Audio);
    assert!(has_audio, "exported clip must preserve audio stream");

    // Also verify FrameAccurate export to MP4 container with GLOBAL_HEADER + faststart.
    let out_mp4 = dir.join("exact_1000_2500.mp4");
    let progress_mp4 = Arc::new(AtomicU8::new(0));
    let opts_mp4 = ClipExportOptions {
        mode: ClipExportMode::FrameAccurate,
        cancel_flag: None,
        progress_pct: Some(Arc::clone(&progress_mp4)),
    };
    let res_mp4 = export_smart_clip(&src, &out_mp4, 1000, 2500, &opts_mp4)
        .expect("frame-accurate MP4 export should succeed");
    assert_eq!(progress_mp4.load(Ordering::Acquire), 100);
    assert!(res_mp4.bytes_written > 0);
    assert!(
        res_mp4.actual_duration_ms >= 1300 && res_mp4.actual_duration_ms <= 1700,
        "expected MP4 frame-accurate duration near 1500ms, got {}ms",
        res_mp4.actual_duration_ms
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_cancellation_aborts_and_cleans_up_partial_output() {
    let dir = test_temp_dir("cancel");
    let src = dir.join("multi_gop.mkv");
    synthesize_multi_gop_mkv(&src);

    for (label, mode) in [
        ("lossless", ClipExportMode::LosslessKeyframe),
        ("accurate", ClipExportMode::FrameAccurate),
    ] {
        let out = dir.join(format!("cancelled_{label}.mkv"));
        // Pre-seed a dummy file at `out`? No, check_cancelled happens before writing, so verify
        // that no output file exists after cancellation.
        let cancel_flag = Arc::new(AtomicBool::new(true));
        let opts = ClipExportOptions {
            mode,
            cancel_flag: Some(cancel_flag),
            progress_pct: None,
        };

        let err = export_smart_clip(&src, &out, 1000, 2500, &opts).unwrap_err();
        assert!(
            matches!(err, ClipExportError::Cancelled),
            "expected ClipExportError::Cancelled for {label}, got {err:?}"
        );
        assert!(
            !out.exists(),
            "cancelled {label} export must not leave a partial output file behind"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_invalid_range_returns_error() {
    let dir = test_temp_dir("invalid_range");
    let src = dir.join("dummy.mkv");
    let out = dir.join("out.mkv");
    std::fs::write(&src, b"dummy").expect("write dummy input");

    for mode in [
        ClipExportMode::LosslessKeyframe,
        ClipExportMode::FrameAccurate,
    ] {
        let opts = ClipExportOptions {
            mode,
            cancel_flag: None,
            progress_pct: None,
        };
        let err_eq = export_smart_clip(&src, &out, 2000, 2000, &opts).unwrap_err();
        assert!(matches!(
            err_eq,
            ClipExportError::InvalidRange {
                start_ms: 2000,
                end_ms: 2000
            }
        ));

        let err_gt = export_smart_clip(&src, &out, 3000, 1500, &opts).unwrap_err();
        assert!(matches!(
            err_gt,
            ClipExportError::InvalidRange {
                start_ms: 3000,
                end_ms: 1500
            }
        ));
    }

    let _ = std::fs::remove_dir_all(&dir);
}
