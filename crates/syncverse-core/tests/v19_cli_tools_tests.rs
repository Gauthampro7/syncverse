//! Deterministic unit and end-to-end integration tests for the Syncverse v1.9.0
//! Developer CLI Media Toolkit (`probe`, `clip`, `contact-sheet`).

use std::path::{Path, PathBuf};

use ffmpeg_next as ffmpeg;
use ffmpeg::format::sample::Type as SampleType;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::{codec, encoder, format, ChannelLayout, Rational};

use syncverse_core::cli_tools::{
    format_clip_usage, format_contact_sheet_usage, format_hms, format_probe_usage,
    parse_cli_timestamp_ms, parse_clip_cli_args, parse_contact_sheet_cli_args,
    parse_probe_cli_args, probe_media, run_clip_cli, run_contact_sheet_cli, CliToolError,
    ClipCliOptions, ContactSheetCliOptions, MediaProbeReport, ProbeCliOptions, ProbeTrackSummary,
};

fn vec_strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn test_temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v19_cli_tools_{}_{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

/// Synthesizes a deterministic 4-second multi-GOP MKV file (160x120 @ 25 fps, GOP = 50 frames = 2s,
/// plus 48 kHz stereo 440 Hz sine audio) in-process via `ffmpeg-next`.
fn synthesize_test_mkv(path: &Path) {
    ffmpeg::init().expect("ffmpeg init");
    ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);

    let width: u32 = 160;
    let height: u32 = 120;
    let fps = Rational(25, 1);
    let total_video_frames: usize = 100; // 4.0s @ 25 fps
    let gop_size: u32 = 50; // keyframes at 0.0s and 2.0s
    let sample_rate: u32 = 48_000;
    let total_audio_samples: usize = sample_rate as usize * 4;

    let mut octx = format::output(path).expect("open synthetic mkv output");
    let global_header = octx
        .format()
        .flags()
        .contains(format::Flags::GLOBAL_HEADER);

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
            frame.data_mut(plane).fill(128);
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

// =============================================================================
// Argument Parsing & Timestamp Tests
// =============================================================================

#[test]
fn parse_probe_args_valid_help_and_errors() {
    let opts = parse_probe_cli_args(&vec_strings(&["movie.mkv"])).unwrap();
    assert_eq!(
        opts,
        ProbeCliOptions {
            target: "movie.mkv".into(),
            json: false,
            show_help: false,
            timeout_secs: 15,
        }
    );

    let json_opts = parse_probe_cli_args(&vec_strings(&["--json", "https://example.com/a.m3u8"]))
        .unwrap();
    assert_eq!(json_opts.target, "https://example.com/a.m3u8");
    assert!(json_opts.json);
    assert!(!json_opts.show_help);

    let file_uri = parse_probe_cli_args(&vec_strings(&["file:///tmp/My%20Movie.mkv", "-j"]))
        .unwrap();
    assert_eq!(file_uri.target, "/tmp/My Movie.mkv");
    assert!(file_uri.json);

    let dashed = parse_probe_cli_args(&vec_strings(&["--", "-weird.mkv"])).unwrap();
    assert_eq!(dashed.target, "-weird.mkv");

    let help_short = parse_probe_cli_args(&vec_strings(&["-h"])).unwrap();
    assert!(help_short.show_help);
    let help_long = parse_probe_cli_args(&vec_strings(&["movie.mkv", "--help"])).unwrap();
    assert!(help_long.show_help);
    assert!(format_probe_usage().contains("syncverse probe"));

    assert!(matches!(
        parse_probe_cli_args(&[]),
        Err(CliToolError::MissingArgument(_))
    ));
    assert!(matches!(
        parse_probe_cli_args(&vec_strings(&["--bogus"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_probe_cli_args(&vec_strings(&["a.mkv", "b.mkv"])),
        Err(CliToolError::InvalidArguments(_))
    ));
}

#[test]
fn parse_timestamps_valid_and_invalid() {
    assert_eq!(parse_cli_timestamp_ms("0").unwrap(), 0);
    assert_eq!(parse_cli_timestamp_ms("12.5").unwrap(), 12_500);
    assert_eq!(parse_cli_timestamp_ms("12.5s").unwrap(), 12_500);
    assert_eq!(parse_cli_timestamp_ms("0.29").unwrap(), 290);
    assert_eq!(parse_cli_timestamp_ms("1500ms").unwrap(), 1_500);
    assert_eq!(parse_cli_timestamp_ms("250MS").unwrap(), 250);
    assert_eq!(parse_cli_timestamp_ms("01:30").unwrap(), 90_000);
    assert_eq!(parse_cli_timestamp_ms("01:30.250").unwrap(), 90_250);
    assert_eq!(parse_cli_timestamp_ms("01:02:03").unwrap(), 3_723_000);
    assert_eq!(parse_cli_timestamp_ms("01:02:03.500").unwrap(), 3_723_500);

    assert_eq!(format_hms(0), "00:00:00");
    assert_eq!(format_hms(3_723_500), "01:02:03");

    for bad in [
        "",
        "   ",
        "-5",
        "-5s",
        "+10s",
        "ms",
        "s",
        "abc",
        "NaN",
        "inf",
        "01:60",
        "01:60:00",
        "01:02:60",
        "1:2:3:4",
    ] {
        assert!(
            parse_cli_timestamp_ms(bad).is_err(),
            "expected '{bad}' to be rejected"
        );
    }
}

#[test]
fn parse_clip_args_valid_help_and_errors() {
    let opts = parse_clip_cli_args(&vec_strings(&[
        "input.mkv",
        "--start",
        "00:01:00",
        "--end",
        "00:01:30",
        "-o",
        "out.mkv",
    ]))
    .unwrap();
    assert_eq!(
        opts,
        ClipCliOptions {
            input: PathBuf::from("input.mkv"),
            output: PathBuf::from("out.mkv"),
            start_ms: 60_000,
            end_ms: 90_000,
            frame_accurate: false,
            show_help: false,
        }
    );

    let eq_opts = parse_clip_cli_args(&vec_strings(&[
        "-s",
        "1500ms",
        "-e",
        "12.5",
        "--output=exact.mkv",
        "--accurate",
        "file:///tmp/in%201.mkv",
    ]))
    .unwrap();
    assert_eq!(eq_opts.input, PathBuf::from("/tmp/in 1.mkv"));
    assert_eq!(eq_opts.output, PathBuf::from("exact.mkv"));
    assert_eq!(eq_opts.start_ms, 1_500);
    assert_eq!(eq_opts.end_ms, 12_500);
    assert!(eq_opts.frame_accurate);

    assert!(parse_clip_cli_args(&vec_strings(&["-h"])).unwrap().show_help);
    assert!(parse_clip_cli_args(&vec_strings(&["--help"])).unwrap().show_help);
    assert!(format_clip_usage().contains("syncverse clip"));

    // Missing required arguments
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["-s", "0", "-e", "5", "-o", "out.mkv"])),
        Err(CliToolError::MissingArgument(_))
    ));
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "-e", "5", "-o", "out.mkv"])),
        Err(CliToolError::MissingArgument(_))
    ));
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "-s", "0", "-o", "out.mkv"])),
        Err(CliToolError::MissingArgument(_))
    ));
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "-s", "0", "-e", "5"])),
        Err(CliToolError::MissingArgument(_))
    ));

    // Invalid ranges: start == end and start > end
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "-s", "10", "-e", "10", "-o", "out.mkv"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "-s", "20", "-e", "10", "-o", "out.mkv"])),
        Err(CliToolError::InvalidArguments(_))
    ));

    // Unknown flag & extra positional
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in.mkv", "--unknown", "-s", "0", "-e", "5", "-o", "o.mkv"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_clip_cli_args(&vec_strings(&["in1.mkv", "in2.mkv", "-s", "0", "-e", "5", "-o", "o.mkv"])),
        Err(CliToolError::InvalidArguments(_))
    ));
}

#[test]
fn parse_contact_sheet_args_valid_help_and_errors() {
    let default_opts =
        parse_contact_sheet_cli_args(&vec_strings(&["movie.mkv", "-o", "sheet.png"])).unwrap();
    assert_eq!(
        default_opts,
        ContactSheetCliOptions {
            input: PathBuf::from("movie.mkv"),
            output: PathBuf::from("sheet.png"),
            cols: 4,
            rows: 4,
            tile_width: 320,
            tile_height: 180,
            show_help: false,
        }
    );

    let custom = parse_contact_sheet_cli_args(&vec_strings(&[
        "movie.mkv",
        "--output=preview.png",
        "--cols",
        "3",
        "--rows=2",
        "--tile-width",
        "240",
        "--tile-height=135",
    ]))
    .unwrap();
    assert_eq!(custom.cols, 3);
    assert_eq!(custom.rows, 2);
    assert_eq!(custom.tile_width, 240);
    assert_eq!(custom.tile_height, 135);
    assert_eq!(custom.output, PathBuf::from("preview.png"));

    assert!(parse_contact_sheet_cli_args(&vec_strings(&["-h"])).unwrap().show_help);
    assert!(parse_contact_sheet_cli_args(&vec_strings(&["--help"])).unwrap().show_help);
    assert!(format_contact_sheet_usage().contains("syncverse contact-sheet"));

    // Missing required args
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["-o", "sheet.png"])),
        Err(CliToolError::MissingArgument(_))
    ));
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["movie.mkv"])),
        Err(CliToolError::MissingArgument(_))
    ));

    // Bounds & invalid flags
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["m.mkv", "-o", "s.png", "--cols", "0"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["m.mkv", "-o", "s.png", "--rows", "9"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["m.mkv", "-o", "s.png", "--tile-width", "16"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["m.mkv", "-o", "s.png", "--tile-height", "999"])),
        Err(CliToolError::InvalidArguments(_))
    ));
    assert!(matches!(
        parse_contact_sheet_cli_args(&vec_strings(&["m.mkv", "-o", "s.png", "--bogus"])),
        Err(CliToolError::InvalidArguments(_))
    ));
}

// =============================================================================
// Formatting & Pure-Rust RFC 8259 JSON Serialization Tests
// =============================================================================

#[test]
fn probe_report_json_escapes_control_chars_and_unicode() {
    let report = MediaProbeReport {
        target: "C:\\Videos\\Clip \"01\"\tLine\nBreak\u{0007}日本語.mkv".into(),
        container_format: "matroska,webm".into(),
        duration_ms: Some(3_661_000),
        is_live_stream: false,
        tracks: vec![
            ProbeTrackSummary {
                id: 0,
                kind: "video".into(),
                codec: "hevc".into(),
                language: Some("und".into()),
                title: Some("Main \"4K\" Video\\HDR".into()),
                dimensions: Some((3840, 2160)),
                sample_rate: None,
                channels: None,
            },
            ProbeTrackSummary {
                id: 1,
                kind: "audio".into(),
                codec: "opus".into(),
                language: Some("jpn".into()),
                title: None,
                dimensions: None,
                sample_rate: Some(48_000),
                channels: Some(2),
            },
        ],
        chapters: vec![
            (0, 90_000, "Intro \"Opening\"".into()),
            (90_000, 3_661_000, "Part 1\nMain".into()),
        ],
        embedded_fonts_count: 3,
    };

    let json_text = report.format_json();
    let parsed: serde_json::Value =
        serde_json::from_str(&json_text).expect("format_json must emit valid RFC 8259 JSON");

    assert_eq!(parsed["target"].as_str(), Some(report.target.as_str()));
    assert_eq!(parsed["container_format"].as_str(), Some("matroska,webm"));
    assert_eq!(parsed["duration_ms"].as_u64(), Some(3_661_000));
    assert_eq!(parsed["duration_hms"].as_str(), Some("01:01:01"));
    assert_eq!(parsed["is_live_stream"].as_bool(), Some(false));
    assert_eq!(parsed["embedded_fonts_count"].as_u64(), Some(3));

    let tracks = parsed["tracks"].as_array().expect("tracks array");
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0]["dimensions"], serde_json::json!([3840, 2160]));
    assert_eq!(
        tracks[0]["title"].as_str(),
        Some("Main \"4K\" Video\\HDR")
    );
    assert_eq!(tracks[1]["sample_rate"].as_u64(), Some(48_000));
    assert_eq!(tracks[1]["channels"].as_u64(), Some(2));
    assert!(tracks[1]["title"].is_null());

    let chapters = parsed["chapters"].as_array().expect("chapters array");
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0]["title"].as_str(), Some("Intro \"Opening\""));
    assert_eq!(chapters[1]["title"].as_str(), Some("Part 1\nMain"));
    assert_eq!(chapters[1]["start_hms"].as_str(), Some("00:01:30"));

    let human = report.format_human();
    assert!(human.contains("01:01:01"));
    assert!(human.contains("3840x2160"));
    assert!(human.contains("48000 Hz, 2 ch"));
    assert!(human.contains("Embedded Fonts: 3"));
    assert!(human.contains("Chapters (2):"));
    assert!(human.contains("Intro \"Opening\""));
}

#[test]
fn probe_report_live_stream_human_and_json() {
    let report = MediaProbeReport {
        target: "https://example.com/live/index.m3u8".into(),
        container_format: "hls".into(),
        duration_ms: None,
        is_live_stream: true,
        tracks: Vec::new(),
        chapters: Vec::new(),
        embedded_fonts_count: 0,
    };

    let human = report.format_human();
    assert!(human.contains("LIVE (unbounded)"));
    assert!(human.contains("Live Stream:    yes"));

    let parsed: serde_json::Value =
        serde_json::from_str(&report.format_json()).expect("valid JSON");
    assert!(parsed["duration_ms"].is_null());
    assert!(parsed["duration_hms"].is_null());
    assert_eq!(parsed["is_live_stream"].as_bool(), Some(true));
}

// =============================================================================
// End-to-End Media Pipeline Tests (`probe`, `clip`, `contact-sheet`)
// =============================================================================

#[test]
fn e2e_probe_clip_and_contact_sheet_on_synthesized_mkv() {
    let dir = test_temp_dir("e2e_mkv");
    let src_mkv = dir.join("sample_4s.mkv");
    synthesize_test_mkv(&src_mkv);

    // 1. Probe synthesized MKV.
    let report = probe_media(src_mkv.to_str().unwrap()).expect("probe_media must succeed");
    assert!(
        report.container_format.to_ascii_lowercase().contains("matroska"),
        "expected matroska container format, got '{}'",
        report.container_format
    );
    assert!(!report.is_live_stream);
    let dur = report.duration_ms.expect("duration_ms should be populated");
    assert!(
        (3_500..=4_500).contains(&dur),
        "expected ~4000ms duration, got {dur}ms"
    );
    assert_eq!(report.tracks.len(), 2);

    let video_track = report
        .tracks
        .iter()
        .find(|t| t.kind == "video")
        .expect("video track present");
    assert_eq!(video_track.dimensions, Some((160, 120)));

    let audio_track = report
        .tracks
        .iter()
        .find(|t| t.kind == "audio")
        .expect("audio track present");
    assert_eq!(audio_track.sample_rate, Some(48_000));
    assert_eq!(audio_track.channels, Some(2));

    let human = report.format_human();
    assert!(human.contains("00:00:04"));
    assert!(human.contains("160x120"));
    assert!(human.contains("48000 Hz, 2 ch"));

    let parsed_json: serde_json::Value =
        serde_json::from_str(&report.format_json()).expect("probe JSON must parse cleanly");
    assert_eq!(parsed_json["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(parsed_json["is_live_stream"].as_bool(), Some(false));

    // 2. Headless lossless clip export (`clip` subcommand backend).
    let lossless_out = dir.join("clip_lossless.mkv");
    let clip_opts = parse_clip_cli_args(&vec_strings(&[
        src_mkv.to_str().unwrap(),
        "--start",
        "00:00:00",
        "--end",
        "2.0",
        "-o",
        lossless_out.to_str().unwrap(),
    ]))
    .expect("parse lossless clip args");
    let clip_res = run_clip_cli(&clip_opts).expect("lossless clip export must succeed");
    assert_eq!(clip_res.output_path, lossless_out);
    assert!(clip_res.bytes_written > 0);
    assert!(clip_res.video_packets > 0);
    assert!(clip_res.audio_packets > 0);
    assert!(lossless_out.is_file());

    // Re-probe the exported clip to confirm valid container integrity.
    let clip_probe = probe_media(lossless_out.to_str().unwrap()).expect("probe exported clip");
    assert!(clip_probe.tracks.iter().any(|t| t.kind == "video"));

    // 3. Headless frame-accurate clip export (`--accurate`).
    let accurate_out = dir.join("clip_accurate.mkv");
    let acc_opts = parse_clip_cli_args(&vec_strings(&[
        src_mkv.to_str().unwrap(),
        "-s",
        "500ms",
        "-e",
        "2500ms",
        "-o",
        accurate_out.to_str().unwrap(),
        "--accurate",
    ]))
    .expect("parse accurate clip args");
    assert!(acc_opts.frame_accurate);
    let acc_res = run_clip_cli(&acc_opts).expect("frame-accurate clip export must succeed");
    assert!(acc_res.bytes_written > 0);
    assert!(acc_res.video_packets > 0);
    assert!(accurate_out.is_file());

    // 4. Headless contact sheet PNG export (`contact-sheet` subcommand backend).
    let sheet_out = dir.join("storyboard.png");
    let cs_opts = parse_contact_sheet_cli_args(&vec_strings(&[
        src_mkv.to_str().unwrap(),
        "-o",
        sheet_out.to_str().unwrap(),
        "--cols",
        "2",
        "--rows",
        "2",
        "--tile-width",
        "120",
        "--tile-height",
        "80",
    ]))
    .expect("parse contact-sheet args");
    let cs_res = run_contact_sheet_cli(&cs_opts).expect("contact-sheet export must succeed");
    assert_eq!(cs_res.output_path, sheet_out);
    assert!(cs_res.frames_captured > 0);
    assert!(cs_res.file_size_bytes > 0);
    let png_bytes = std::fs::read(&sheet_out).expect("read exported contact-sheet PNG");
    assert!(
        png_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "contact sheet output must carry a valid PNG signature"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_missing_file_and_invalid_clip_range_return_typed_errors() {
    let missing = probe_media("/nonexistent/syncverse_v19_missing_media.mkv");
    assert!(matches!(missing, Err(CliToolError::ProbeFailed(_))));

    let empty = probe_media("   ");
    assert!(matches!(empty, Err(CliToolError::MissingArgument(_))));

    let bad_clip = run_clip_cli(&ClipCliOptions {
        input: PathBuf::from("/nonexistent/in.mkv"),
        output: PathBuf::from("/nonexistent/out.mkv"),
        start_ms: 5_000,
        end_ms: 5_000,
        frame_accurate: false,
        show_help: false,
    });
    assert!(matches!(bad_clip, Err(CliToolError::InvalidArguments(_))));
}
