//! Deterministic v1.3.0 test suite for Advanced ASS/SSA Typesetting Tags & Subtitle Model
//! Extensions (`\move`, `\clip`, `\fs`, `\alpha`/`\1a`, `\k`/`\kf`/`\K`/`\ko`, `\r`).

use syncverse_common::subtitles::{
    SubtitleCue, SubtitleMove, SubtitleStyleSpan, MAX_FONT_SIZE_SCALE, MIN_FONT_SIZE_SCALE,
};
use syncverse_common::time::MediaTime;
use syncverse_demux::subtitles::ass::{parse_ass_document, AssScriptInfo};
use syncverse_demux::subtitles::style::{
    parse_ass_alpha, parse_ass_styled_text, parse_ass_styled_text_with_defaults, AssStyleDefaults,
    DEFAULT_ASS_BASE_FONT_SIZE,
};

fn approx_eq(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

#[test]
fn test_subtitle_move_four_arg_and_six_arg_interpolation_and_clamping() {
    // 4-arg \move (t1=None -> 0, t2=None -> duration_ms=2000)
    let cue_4arg = SubtitleCue::new(
        MediaTime::from_millis(1_000),
        MediaTime::from_millis(3_000),
        "Sliding Title",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: 0.1,
        y1: 0.2,
        x2: 0.9,
        y2: 0.8,
        t1_ms: None,
        t2_ms: None,
    }));

    let p0 = cue_4arg.effective_position_at(0).unwrap();
    assert!(approx_eq(p0.0, 0.1, 1e-6) && approx_eq(p0.1, 0.2, 1e-6));

    let p_mid = cue_4arg.effective_position_at(1_000).unwrap();
    assert!(approx_eq(p_mid.0, 0.5, 1e-6) && approx_eq(p_mid.1, 0.5, 1e-6));

    let p_end = cue_4arg.effective_position_at(2_000).unwrap();
    assert!(approx_eq(p_end.0, 0.9, 1e-6) && approx_eq(p_end.1, 0.8, 1e-6));

    // Past duration clamps cleanly to (x2, y2)
    let p_after = cue_4arg.effective_position_at(9_999).unwrap();
    assert!(approx_eq(p_after.0, 0.9, 1e-6) && approx_eq(p_after.1, 0.8, 1e-6));

    // 6-arg \move with explicit [t1=500, t2=1500] inside a 2000ms cue
    let cue_6arg = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(2_000),
        "Timed Move",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: 0.2,
        y1: 0.5,
        x2: 0.8,
        y2: 0.5,
        t1_ms: Some(500),
        t2_ms: Some(1_500),
    }));

    // Before t1: holds (x1, y1)
    assert_eq!(cue_6arg.effective_position_at(0), Some((0.2, 0.5)));
    assert_eq!(cue_6arg.effective_position_at(500), Some((0.2, 0.5)));

    // 25% of [500, 1500] = 750ms -> 0.2 + 0.6 * 0.25 = 0.35
    let p_q1 = cue_6arg.effective_position_at(750).unwrap();
    assert!(approx_eq(p_q1.0, 0.35, 1e-6) && approx_eq(p_q1.1, 0.5, 1e-6));

    // 50% of [500, 1500] = 1000ms -> 0.5
    let p_half = cue_6arg.effective_position_at(1_000).unwrap();
    assert!(approx_eq(p_half.0, 0.5, 1e-6) && approx_eq(p_half.1, 0.5, 1e-6));

    // At & after t2: holds (x2, y2)
    assert_eq!(cue_6arg.effective_position_at(1_500), Some((0.8, 0.5)));
    assert_eq!(cue_6arg.effective_position_at(2_000), Some((0.8, 0.5)));
}

#[test]
fn test_subtitle_move_zero_duration_inverted_and_nan_safety() {
    // Zero-duration cue (start == end -> duration_ms == 0)
    let zero_cue = SubtitleCue::new(
        MediaTime::from_millis(500),
        MediaTime::from_millis(500),
        "Zero duration",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: 0.25,
        y1: 0.25,
        x2: 0.75,
        y2: 0.75,
        t1_ms: None,
        t2_ms: None,
    }));
    let z0 = zero_cue.effective_position_at(0).unwrap();
    assert!(z0.0.is_finite() && z0.1.is_finite());
    assert_eq!(z0, (0.25, 0.25));
    let z1 = zero_cue.effective_position_at(100).unwrap();
    assert!(z1.0.is_finite() && z1.1.is_finite());
    assert_eq!(z1, (0.75, 0.75));

    // Equal timestamps (t1 == t2 == 500) must not divide by zero
    let eq_times = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(2_000),
        "Instant jump",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: 0.0,
        y1: 0.0,
        x2: 1.0,
        y2: 1.0,
        t1_ms: Some(500),
        t2_ms: Some(500),
    }));
    assert_eq!(eq_times.effective_position_at(499), Some((0.0, 0.0)));
    assert_eq!(eq_times.effective_position_at(500), Some((0.0, 0.0)));
    assert_eq!(eq_times.effective_position_at(501), Some((1.0, 1.0)));

    // Inverted timestamps (t1 > t2) and u64::MAX elapsed must stay finite
    let inverted = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(2_000),
        "Inverted",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: 0.2,
        y1: 0.3,
        x2: 0.8,
        y2: 0.9,
        t1_ms: Some(1_500),
        t2_ms: Some(500),
    }));
    let inv_mid = inverted.effective_position_at(1_000).unwrap();
    assert!(inv_mid.0.is_finite() && inv_mid.1.is_finite());
    let inv_max = inverted.effective_position_at(u64::MAX).unwrap();
    assert_eq!(inv_max, (0.8, 0.9));

    // Non-finite coordinates sanitized cleanly to finite 0.0
    let nan_cue = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(1_000),
        "NaN coords",
    )
    .with_move_anim(Some(SubtitleMove {
        x1: f32::NAN,
        y1: f32::INFINITY,
        x2: 0.5,
        y2: f32::NEG_INFINITY,
        t1_ms: None,
        t2_ms: None,
    }));
    let p = nan_cue.effective_position_at(500).unwrap();
    assert!(p.0.is_finite() && p.1.is_finite());
    assert!(approx_eq(p.0, 0.25, 1e-6));
    assert!(approx_eq(p.1, 0.0, 1e-6));

    // Static \pos fallback when move_anim is None
    let pos_cue = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(1_000),
        "Static pos",
    )
    .with_position(Some((0.5, 0.25)));
    assert_eq!(pos_cue.effective_position_at(0), Some((0.5, 0.25)));
    assert_eq!(pos_cue.effective_position_at(500), Some((0.5, 0.25)));

    // Neither \move nor \pos -> None
    let plain_cue = SubtitleCue::new(
        MediaTime::from_millis(0),
        MediaTime::from_millis(1_000),
        "Plain",
    );
    assert_eq!(plain_cue.effective_position_at(500), None);
}

#[test]
fn test_parse_ass_move_and_pos_exclusivity_semantics() {
    // 4-arg \move
    let s4 = parse_ass_styled_text(r#"{\move(192, 108, 1728, 972)}Flying Sign"#);
    assert_eq!(s4.plain_text(), "Flying Sign");
    assert_eq!(s4.position, None);
    assert_eq!(
        s4.move_anim,
        Some(SubtitleMove {
            x1: 192.0,
            y1: 108.0,
            x2: 1728.0,
            y2: 972.0,
            t1_ms: None,
            t2_ms: None,
        })
    );

    // 6-arg \move with spaces and decimal coordinates
    let s6 = parse_ass_styled_text(r#"{\move( 0.5 , 540 , 960.5 , 540 , 200 , 1200 )}Pan"#);
    assert_eq!(
        s6.move_anim,
        Some(SubtitleMove {
            x1: 0.5,
            y1: 540.0,
            x2: 960.5,
            y2: 540.0,
            t1_ms: Some(200),
            t2_ms: Some(1_200),
        })
    );

    // ASS semantics: first of \pos or \move wins when both appear in the same dialogue line
    let pos_first = parse_ass_styled_text(r#"{\pos(100,200)\move(10,20,30,40)}Pos Wins"#);
    assert_eq!(pos_first.position, Some((100.0, 200.0)));
    assert_eq!(pos_first.move_anim, None);

    let move_first = parse_ass_styled_text(r#"{\move(10,20,30,40)\pos(100,200)}Move Wins"#);
    assert_eq!(move_first.position, None);
    assert!(move_first.move_anim.is_some());

    // Malformed \move (5 args) ignored cleanly without emitting tag text
    let malformed = parse_ass_styled_text(r#"{\move(1,2,3,4,5)}Clean Text"#);
    assert_eq!(malformed.move_anim, None);
    assert_eq!(malformed.plain_text(), "Clean Text");
}

#[test]
fn test_parse_ass_clip_rect_and_vector_skip() {
    // Rectangular \clip(x1,y1,x2,y2)
    let rect = parse_ass_styled_text(r#"{\clip(192, 108, 1728, 972)\c&H0000FF&}Clipped Red"#);
    assert_eq!(rect.clip_rect, Some([192.0, 108.0, 1728.0, 972.0]));
    assert_eq!(rect.plain_text(), "Clipped Red");
    assert_eq!(rect.spans[0].color_rgba, Some([255, 0, 0, 255]));

    // Normalized via AssScriptInfo (including reversed coordinates canonicalized to min/max)
    let info = AssScriptInfo {
        play_res_x: Some(1920),
        play_res_y: Some(1080),
    };
    let norm = info
        .normalize_clip([1728.0, 972.0, 192.0, 108.0])
        .expect("normalized clip");
    assert!(approx_eq(norm[0], 0.1, 1e-6));
    assert!(approx_eq(norm[1], 0.1, 1e-6));
    assert!(approx_eq(norm[2], 0.9, 1e-6));
    assert!(approx_eq(norm[3], 0.9, 1e-6));

    // Vector \clip(m ...) must be skipped gracefully without emitting raw tag text
    let vec_clip =
        parse_ass_styled_text(r#"{\clip(m 0 0 l 100 0 100 100 0 100)\b1}Vector Clipped"#);
    assert_eq!(vec_clip.clip_rect, None);
    assert_eq!(vec_clip.plain_text(), "Vector Clipped");
    assert!(vec_clip.spans[0].bold);

    // Scaled vector \clip(2, m ...) must also be skipped gracefully
    let scaled_vec_clip =
        parse_ass_styled_text(r#"{\clip(2, m 0 0 l 50 0 50 50)\iclip(m 0 0 l 10 10)}Clean"#);
    assert_eq!(scaled_vec_clip.clip_rect, None);
    assert_eq!(scaled_vec_clip.plain_text(), "Clean");
    assert!(!scaled_vec_clip.spans[0].italic);
}

#[test]
fn test_parse_ass_fs_relative_scaling_clamping_and_reset() {
    // With explicit style base font size = 40.0
    let defaults = AssStyleDefaults {
        bold: true,
        font_size: Some(40.0),
        ..AssStyleDefaults::default()
    };
    let styled = parse_ass_styled_text_with_defaults(
        r#"Normal{\fs60}Big{\fs20}Small{\fs500}Huge{\fs2}Tiny{\r}Restored"#,
        defaults,
    );

    assert_eq!(styled.plain_text(), "NormalBigSmallHugeTinyRestored");
    assert_eq!(styled.spans.len(), 6);
    assert_eq!(styled.spans[0].font_size_scale, None);
    assert!(approx_eq(styled.spans[1].font_size_scale.unwrap(), 1.5, 1e-6));
    assert!(approx_eq(styled.spans[2].font_size_scale.unwrap(), 0.5, 1e-6));
    assert_eq!(styled.spans[3].font_size_scale, Some(MAX_FONT_SIZE_SCALE));
    assert_eq!(styled.spans[4].font_size_scale, Some(MIN_FONT_SIZE_SCALE));
    // \r clears font_size_scale back to None and restores style bold
    assert_eq!(styled.spans[5].font_size_scale, None);
    assert!(styled.spans[5].bold);

    // Fallback default base font size when no style header is provided
    let no_header = parse_ass_styled_text(r#"{\fs30}OnePointFive{\fs}DefaultAgain"#);
    assert_eq!(no_header.spans.len(), 2);
    assert!(approx_eq(
        no_header.spans[0].font_size_scale.unwrap(),
        30.0 / DEFAULT_ASS_BASE_FONT_SIZE,
        1e-6
    ));
    assert_eq!(no_header.spans[1].font_size_scale, None);

    // \fsp, \fscx, \fscy, \fn must NOT mis-trigger \fs
    let other_f_tags = parse_ass_styled_text(r#"{\fsp2\fscx120\fscy80\fnArial}Untouched"#);
    assert_eq!(other_f_tags.spans.len(), 1);
    assert_eq!(other_f_tags.spans[0].font_size_scale, None);
    assert_eq!(other_f_tags.plain_text(), "Untouched");
}

#[test]
fn test_parse_ass_alpha_and_1a_inverted_hex() {
    // Direct helper unit assertions (ASS alpha is inverted: 00=opaque 255, FF=transparent 0)
    assert_eq!(parse_ass_alpha("&H00&"), Some(255));
    assert_eq!(parse_ass_alpha("&HFF&"), Some(0));
    assert_eq!(parse_ass_alpha("&Hff&"), Some(0));
    assert_eq!(parse_ass_alpha("&H80&"), Some(127));
    assert_eq!(parse_ass_alpha("&H40&"), Some(191));
    assert_eq!(parse_ass_alpha("H00"), Some(255));
    assert_eq!(parse_ass_alpha("ZZ"), None);
    assert_eq!(parse_ass_alpha("&H123&"), None);

    // Inline \alpha, \1a, \2a (ignored), and \r reset
    let raw = r#"{\alpha&H80&}Half{\1a&H00&}Opaque{\1a&HFF&}Hidden{\2a&H80&}StillHidden{\r}Reset"#;
    let styled = parse_ass_styled_text(raw);
    assert_eq!(styled.plain_text(), "HalfOpaqueHiddenStillHiddenReset");
    assert_eq!(styled.spans.len(), 4);
    assert_eq!(styled.spans[0].text, "Half");
    assert_eq!(styled.spans[0].alpha, Some(127));
    assert_eq!(styled.spans[1].text, "Opaque");
    assert_eq!(styled.spans[1].alpha, Some(255));
    // "Hidden" and "StillHidden" share alpha=Some(0) because \2a does not alter primary alpha
    assert_eq!(styled.spans[2].text, "HiddenStillHidden");
    assert_eq!(styled.spans[2].alpha, Some(0));
    assert_eq!(styled.spans[3].text, "Reset");
    assert_eq!(styled.spans[3].alpha, None);
}

#[test]
fn test_parse_ass_karaoke_cumulative_timeline_and_progress() {
    // Non-karaoke span returns None for karaoke_progress_at
    let plain_span = SubtitleStyleSpan {
        text: "Plain".to_string(),
        ..SubtitleStyleSpan::default()
    };
    assert_eq!(plain_span.karaoke_progress_at(0), None);
    assert_eq!(plain_span.karaoke_progress_at(500), None);

    // Full mix of \k, \kf, \K, \ko with cumulative offsets (centiseconds * 10 ms)
    let raw = r#"{\k50}Hel{\k30}lo {\kf40}Wor{\K20}ld{\ko10}!"#;
    let styled = parse_ass_styled_text(raw);
    assert_eq!(styled.plain_text(), "Hello World!");
    assert_eq!(styled.spans.len(), 5);

    // Span 0: \k50 -> start=0, dur=500, step highlight
    let s0 = &styled.spans[0];
    assert_eq!(s0.text, "Hel");
    assert_eq!(s0.karaoke_start_ms, Some(0));
    assert_eq!(s0.karaoke_duration_ms, Some(500));
    assert!(!s0.karaoke_fill);
    assert_eq!(s0.karaoke_progress_at(0), Some(1.0));
    assert_eq!(s0.karaoke_progress_at(250), Some(1.0));

    // Span 1: \k30 -> start=500, dur=300, step highlight
    let s1 = &styled.spans[1];
    assert_eq!(s1.text, "lo ");
    assert_eq!(s1.karaoke_start_ms, Some(500));
    assert_eq!(s1.karaoke_duration_ms, Some(300));
    assert!(!s1.karaoke_fill);
    assert_eq!(s1.karaoke_progress_at(499), Some(0.0));
    assert_eq!(s1.karaoke_progress_at(500), Some(1.0));

    // Span 2: \kf40 -> start=800, dur=400, smooth fill
    let s2 = &styled.spans[2];
    assert_eq!(s2.text, "Wor");
    assert_eq!(s2.karaoke_start_ms, Some(800));
    assert_eq!(s2.karaoke_duration_ms, Some(400));
    assert!(s2.karaoke_fill);
    assert_eq!(s2.karaoke_progress_at(799), Some(0.0));
    assert_eq!(s2.karaoke_progress_at(800), Some(0.0));
    assert!(approx_eq(s2.karaoke_progress_at(1_000).unwrap(), 0.5, 1e-6));
    assert_eq!(s2.karaoke_progress_at(1_200), Some(1.0));
    assert_eq!(s2.karaoke_progress_at(2_000), Some(1.0));

    // Span 3: \K20 -> start=1200, dur=200, smooth fill
    let s3 = &styled.spans[3];
    assert_eq!(s3.text, "ld");
    assert_eq!(s3.karaoke_start_ms, Some(1_200));
    assert_eq!(s3.karaoke_duration_ms, Some(200));
    assert!(s3.karaoke_fill);
    assert!(approx_eq(s3.karaoke_progress_at(1_300).unwrap(), 0.5, 1e-6));
    assert_eq!(s3.karaoke_progress_at(1_400), Some(1.0));

    // Span 4: \ko10 -> start=1400, dur=100, step highlight
    let s4 = &styled.spans[4];
    assert_eq!(s4.text, "!");
    assert_eq!(s4.karaoke_start_ms, Some(1_400));
    assert_eq!(s4.karaoke_duration_ms, Some(100));
    assert!(!s4.karaoke_fill);
    assert_eq!(s4.karaoke_progress_at(1_399), Some(0.0));
    assert_eq!(s4.karaoke_progress_at(1_400), Some(1.0));

    // Leading silence delay {\k100}{\kf50}Sing + zero-duration {\kf0}End
    let lead = parse_ass_styled_text(r#"{\k100}{\kf50}Sing{\kf0}End"#);
    assert_eq!(lead.spans.len(), 2);
    assert_eq!(lead.spans[0].karaoke_start_ms, Some(1_000));
    assert_eq!(lead.spans[0].karaoke_duration_ms, Some(500));
    assert!(lead.spans[0].karaoke_fill);
    assert_eq!(lead.spans[1].karaoke_start_ms, Some(1_500));
    assert_eq!(lead.spans[1].karaoke_duration_ms, Some(0));
    assert_eq!(lead.spans[1].karaoke_progress_at(1_499), Some(0.0));
    assert_eq!(lead.spans[1].karaoke_progress_at(1_500), Some(1.0));
}

#[test]
fn test_full_v4_plus_ass_document_integration() {
    let ass = r#"[Script Info]
Title: v1.3.0 Advanced ASS Typesetting Integration
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Noto Sans,40,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,30,1
Style: OPKaraoke,Noto Sans,60,&H0000FFFF,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\move(192,540,1728,540,500,1500)\clip(96,270,1824,810)\fs80\alpha&H40&}Sliding{\r} Normal
Dialogue: 0,0:00:04.00,0:00:06.00,OPKaraoke,,0,0,0,,{\pos(960,108)\kf100}Shi{\K100}ne
Dialogue: 0,0:00:07.00,0:00:09.00,Default,,0,0,0,,{\clip(m 0 0 l 200 0 200 200)\1a&H80&\c&HFF0000&}Blue Translucent
"#;

    let doc = parse_ass_document(ass).expect("parse v4+ ASS document");
    assert_eq!(doc.script_info.play_res_x, Some(1920));
    assert_eq!(doc.script_info.play_res_y, Some(1080));
    assert_eq!(doc.find_style("Default").unwrap().font_size, Some(40.0));
    assert_eq!(doc.find_style("OPKaraoke").unwrap().font_size, Some(60.0));
    assert_eq!(doc.cues.len(), 3);

    // Cue 0: \move + \clip + \fs80 (80/40 = 2.0) + \alpha&H40& (191) + \r reset
    let c0 = &doc.cues[0];
    assert_eq!(c0.text, "Sliding Normal");
    assert_eq!(c0.alignment, Some(2));
    assert_eq!(c0.position, None);
    let mv = c0.move_anim.expect("move_anim");
    assert!(approx_eq(mv.x1, 0.1, 1e-6));
    assert!(approx_eq(mv.y1, 0.5, 1e-6));
    assert!(approx_eq(mv.x2, 0.9, 1e-6));
    assert!(approx_eq(mv.y2, 0.5, 1e-6));
    assert_eq!(mv.t1_ms, Some(500));
    assert_eq!(mv.t2_ms, Some(1_500));
    let mid_pos = c0.effective_position_at(1_000).unwrap();
    assert!(approx_eq(mid_pos.0, 0.5, 1e-6) && approx_eq(mid_pos.1, 0.5, 1e-6));

    let clip = c0.clip_rect.expect("clip_rect");
    assert!(approx_eq(clip[0], 0.05, 1e-6));
    assert!(approx_eq(clip[1], 0.25, 1e-6));
    assert!(approx_eq(clip[2], 0.95, 1e-6));
    assert!(approx_eq(clip[3], 0.75, 1e-6));

    assert_eq!(c0.rich_spans.len(), 2);
    assert_eq!(c0.rich_spans[0].text, "Sliding");
    assert!(approx_eq(c0.rich_spans[0].font_size_scale.unwrap(), 2.0, 1e-6));
    assert_eq!(c0.rich_spans[0].alpha, Some(191));
    assert_eq!(c0.rich_spans[1].text, " Normal");
    assert_eq!(c0.rich_spans[1].font_size_scale, None);
    assert_eq!(c0.rich_spans[1].alpha, None);

    // Cue 1: OPKaraoke style (\pos + \kf + \K + inherited bold/yellow/alignment=8)
    let c1 = &doc.cues[1];
    assert_eq!(c1.text, "Shine");
    assert_eq!(c1.alignment, Some(8));
    let pos1 = c1.effective_position_at(500).unwrap();
    assert!(approx_eq(pos1.0, 0.5, 1e-6) && approx_eq(pos1.1, 0.1, 1e-6));
    assert_eq!(c1.rich_spans.len(), 2);
    assert!(c1.rich_spans[0].bold);
    assert_eq!(c1.rich_spans[0].color_rgba, Some([255, 255, 0, 255]));
    assert_eq!(c1.rich_spans[0].karaoke_start_ms, Some(0));
    assert_eq!(c1.rich_spans[0].karaoke_duration_ms, Some(1_000));
    assert!(c1.rich_spans[0].karaoke_fill);
    assert!(approx_eq(
        c1.rich_spans[0].karaoke_progress_at(500).unwrap(),
        0.5,
        1e-6
    ));
    assert_eq!(c1.rich_spans[1].karaoke_start_ms, Some(1_000));
    assert_eq!(c1.rich_spans[1].karaoke_duration_ms, Some(1_000));
    assert!(approx_eq(
        c1.rich_spans[1].karaoke_progress_at(1_500).unwrap(),
        0.5,
        1e-6
    ));

    // Cue 2: vector \clip skipped cleanly + \1a&H80& + blue color
    let c2 = &doc.cues[2];
    assert_eq!(c2.text, "Blue Translucent");
    assert_eq!(c2.clip_rect, None);
    assert_eq!(c2.rich_spans.len(), 1);
    assert_eq!(c2.rich_spans[0].alpha, Some(127));
    assert_eq!(c2.rich_spans[0].color_rgba, Some([0, 0, 255, 255]));
    // Backwards-compatible style_spans also reflects combined alpha
    assert_eq!(c2.style_spans[0].color_rgba, Some([0, 0, 255, 127]));
}
