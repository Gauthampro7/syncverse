//! v2.1.0 Track 3 (`v21-gpu-sub`) integration tests for [P1-6]:
//! Embedded MKV ASS `[V4+ Styles]` resolution from FFmpeg stream extradata.

use ffmpeg_next as ffmpeg;
use syncverse_codecs::subtitle_decoder::{DecodedSubtitleEvent, UniversalSubtitleDecoder};

const SAMPLE_MKV_ASS_EXTRADATA: &str = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1
Style: TopSign,DejaVu Sans,60,&H0000FFFF,&H000000FF,&H00000000,&H64000000,-1,0,-1,0,100,100,0,0,1,2,1,8,10,10,10,1
Style: ItalicNote,DejaVu Sans,40,&H00FF8000,&H000000FF,&H00000000,&H64000000,0,-1,0,0,100,100,0,0,1,2,1,7,10,10,10,1
";

/// Constructs FFmpeg `AVCodecParameters` for an embedded MKV ASS subtitle stream with the given
/// header `extradata`.
fn build_ass_stream_params(extradata: &[u8]) -> ffmpeg::codec::Parameters {
    let _ = ffmpeg::init();
    let mut params = ffmpeg::codec::Parameters::new();
    // SAFETY: `params.as_mut_ptr()` points to a valid FFmpeg-allocated `AVCodecParameters`.
    // We allocate `extradata` using `av_mallocz` with `AV_INPUT_BUFFER_PADDING_SIZE` trailing
    // zero bytes so FFmpeg's `avcodec_parameters_free` safely frees it when `params` drops.
    unsafe {
        let raw = params.as_mut_ptr();
        (*raw).codec_type = ffmpeg::ffi::AVMediaType::AVMEDIA_TYPE_SUBTITLE;
        (*raw).codec_id = ffmpeg::ffi::AVCodecID::AV_CODEC_ID_ASS;
        let alloc_size = extradata.len() + ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
        let buf = ffmpeg::ffi::av_mallocz(alloc_size) as *mut u8;
        assert!(!buf.is_null(), "av_mallocz failed for ASS extradata");
        std::ptr::copy_nonoverlapping(extradata.as_ptr(), buf, extradata.len());
        (*raw).extradata = buf;
        (*raw).extradata_size = extradata.len() as i32;
    }
    params
}

#[test]
fn test_embedded_mkv_ass_v4_plus_styles_topsign_alignment_and_fs_scaling() {
    let params = build_ass_stream_params(SAMPLE_MKV_ASS_EXTRADATA.as_bytes());
    let mut decoder =
        UniversalSubtitleDecoder::from_stream_params(&params, ffmpeg::Rational(1, 1000))
            .expect("from_stream_params must open ASS subtitle decoder");
    assert_eq!(decoder.ass_style_count(), 3);

    // Matroska 8-comma ASS packet referencing `TopSign` (Fontsize=60, Alignment=8, Bold=-1, Underline=-1, Yellow)
    // with inline `{\fs45}` -> relative scale = 45.0 / 60.0 = 0.75.
    let pkt = b"1,0,TopSign,SignAuthor,0,0,0,,{\\fs45}Station Exit";
    let events = decoder
        .decode_packet(pkt, 5_000, Some(3_000))
        .expect("decode_packet must succeed");
    assert_eq!(events.len(), 1);

    let cue = match &events[0] {
        DecodedSubtitleEvent::Cue(c) => c,
        other => panic!("expected Cue, got {other:?}"),
    };
    assert_eq!(cue.text, "Station Exit");
    assert_eq!(
        cue.alignment,
        Some(8),
        "TopSign Alignment=8 must propagate to decoded cue"
    );
    assert_eq!(cue.rich_spans.len(), 1);
    let span = &cue.rich_spans[0];
    assert!(span.bold, "TopSign Bold=-1 must propagate");
    assert!(!span.italic);
    assert!(span.underline, "TopSign Underline=-1 must propagate");
    assert_eq!(
        span.color_rgba,
        Some([255, 255, 0, 255]),
        "TopSign PrimaryColour &H0000FFFF (yellow) must propagate"
    );
    let scale = span
        .font_size_scale
        .expect("inline \\fs45 must produce font_size_scale");
    assert!(
        (scale - 0.75).abs() < 1e-5,
        "expected \\fs45 / Fontsize=60 => 0.75x, got {scale}"
    );
}

#[test]
fn test_embedded_mkv_ass_case_insensitive_star_prefix_and_default_fallback() {
    let mut decoder = UniversalSubtitleDecoder::new_packet_parser("ass")
        .with_ass_extradata(SAMPLE_MKV_ASS_EXTRADATA.as_bytes());

    // Case-insensitive + leading `*` prefix (`*topsign`) resolves to `TopSign`.
    let pkt_star = b"2,0,*topsign,,0,0,0,,Top Notice";
    let ev_star = decoder.decode_packet(pkt_star, 1_000, Some(2_000)).unwrap();
    let cue_star = match &ev_star[0] {
        DecodedSubtitleEvent::Cue(c) => c,
        other => panic!("expected Cue, got {other:?}"),
    };
    assert_eq!(cue_star.alignment, Some(8));
    assert!(cue_star.rich_spans[0].bold);

    // Unknown style falls back to `Default` (Fontsize=48, Alignment=2, White).
    // Inline `{\fs24}` against Default Fontsize=48 -> 0.5x!
    let pkt_unknown = b"3,0,NonExistentStyle,,0,0,0,,{\\fs24}Fallback Line";
    let ev_unknown = decoder
        .decode_packet(pkt_unknown, 4_000, Some(2_000))
        .unwrap();
    let cue_unknown = match &ev_unknown[0] {
        DecodedSubtitleEvent::Cue(c) => c,
        other => panic!("expected Cue, got {other:?}"),
    };
    assert_eq!(cue_unknown.alignment, Some(2));
    assert_eq!(cue_unknown.rich_spans[0].color_rgba, Some([255, 255, 255, 255]));
    let fallback_scale = cue_unknown.rich_spans[0]
        .font_size_scale
        .expect("fallback Default Fontsize=48 should compute \\fs24 scale");
    assert!(
        (fallback_scale - 0.5).abs() < 1e-5,
        "expected 24 / 48 = 0.5x, got {fallback_scale}"
    );

    // Full `Dialogue:` line format also resolves `ItalicNote` (Alignment=7, Italic=-1, Fontsize=40).
    let dlg = b"Dialogue: 0,0:00:10.00,0:00:12.00,ItalicNote,,0,0,0,,{\\fs60}Note Text";
    let ev_dlg = decoder.decode_packet(dlg, 10_000, Some(2_000)).unwrap();
    let cue_dlg = match &ev_dlg[0] {
        DecodedSubtitleEvent::Cue(c) => c,
        other => panic!("expected Cue, got {other:?}"),
    };
    assert_eq!(cue_dlg.alignment, Some(7));
    assert!(cue_dlg.rich_spans[0].italic);
    assert!((cue_dlg.rich_spans[0].font_size_scale.unwrap() - 1.5).abs() < 1e-5);
}
