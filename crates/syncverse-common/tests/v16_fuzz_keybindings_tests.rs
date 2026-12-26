//! Deterministic 5,500+ iteration adversarial fuzz hardening suite for `syncverse-common`:
//! - [`KeyCombo::parse`] & [`LogicalKey::parse`]
//! - [`Settings::parse`] + [`Settings::load_keybindings`] + [`KeyBindings::detect_conflicts`]
//! - [`SubtitleCue::effective_position_at`] & [`SubtitleStyleSpan::karaoke_progress_at`]

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::time::Instant;

use syncverse_common::subtitles::{SubtitleMove, SubtitleStyleSpan};
use syncverse_common::{KeyCombo, LogicalKey, MediaTime, Settings, SubtitleCue};

/// Deterministic 64-bit XorShift PRNG for 100% reproducible CI fuzzing.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0xA076_1D64_78BD_642F
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn next_usize(&mut self, max_exclusive: usize) -> usize {
        if max_exclusive == 0 {
            return 0;
        }
        (self.next_u64() as usize) % max_exclusive
    }

    fn next_adversarial_f32(&mut self) -> f32 {
        match self.next_usize(12) {
            0 => 0.0,
            1 => -0.0,
            2 => 1.0,
            3 => -1.0,
            4 => f32::NAN,
            5 => f32::INFINITY,
            6 => f32::NEG_INFINITY,
            7 => f32::MAX,
            8 => f32::MIN,
            9 => f32::MIN_POSITIVE,
            10 => 1e30,
            _ => {
                let raw = (self.next_u64() as u32) & 0x7FFF_FFFF;
                let f = f32::from_bits(raw);
                if (self.next_u64() & 1) == 0 {
                    f
                } else {
                    -f
                }
            }
        }
    }
}

#[test]
fn fuzz_key_combo_and_logical_key_parse_2000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x4B45_5942_494E_4401);

    let tokens = [
        "",
        " ",
        "+",
        "++",
        "+++",
        "Ctrl+",
        "+A",
        "Ctrl++Shift+A",
        "Ctrl+Ctrl+Alt+Shift+Space",
        "Meta+Super+Cmd+Enter",
        "F0",
        "F12",
        "F999",
        "Space",
        "Escape",
        "Left",
        "Right",
        "Up",
        "Down",
        "日本語",
        "🎬+A",
        "Ctrl+\0",
        "Shift+Plus",
        "Alt+-",
    ];

    for i in 0..2_000usize {
        let input = if i < tokens.len() {
            tokens[i].to_string()
        } else if i % 2 == 0 {
            let parts = 1 + rng.next_usize(5);
            let mut s = String::new();
            for p in 0..parts {
                if p > 0 {
                    s.push('+');
                }
                s.push_str(tokens[rng.next_usize(tokens.len())]);
            }
            s
        } else {
            let len = rng.next_usize(32);
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                let c = match rng.next_usize(5) {
                    0 => '+',
                    1 => ' ',
                    2 => '日',
                    3 => '\0',
                    _ => (0x20u8 + (rng.next_usize(95) as u8)) as char,
                };
                s.push(c);
            }
            s
        };

        let _ = LogicalKey::parse(&input);
        if let Some(combo) = KeyCombo::parse(&input) {
            let rendered = combo.to_string();
            assert_eq!(
                KeyCombo::parse(&rendered),
                Some(combo),
                "Parsed KeyCombo must round-trip cleanly: {:?} -> {:?}",
                input,
                rendered
            );
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "KeyCombo/LogicalKey fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_settings_parse_and_keybindings_1500_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x5345_5454_494E_4702);

    let line_templates = [
        "keybind_preset = syncverse",
        "keybind_preset = mpv",
        "keybind_preset = vlc",
        "keybind_preset = invalid_preset",
        "keybind.toggle_play_pause = Space",
        "keybind.stop = Space",
        "keybind.open_file = Ctrl+O",
        "keybind.open_url = Ctrl+O",
        "keybind.unknown_action = Ctrl+Shift+Z",
        "keybind.volume_up = +++",
        "keybind.volume_down = ",
        "keybind. = A",
        "volume = 999999999",
        "volume = -5.0",
        "volume = NaN",
        "# comment line",
        "malformed line without equals",
        "= value_without_key",
        "keybind.screenshot = 日本語+🎬",
        "keybind.toggle_mute = Ctrl+Shift+Alt+M",
    ];

    for i in 0..1_500usize {
        let mut cfg = String::new();
        let num_lines = 1 + rng.next_usize(12);
        for _ in 0..num_lines {
            if rng.next_usize(4) == 0 {
                let len = rng.next_usize(40);
                for _ in 0..len {
                    let ch = (0x20u8 + (rng.next_usize(95) as u8)) as char;
                    cfg.push(ch);
                }
            } else {
                cfg.push_str(line_templates[rng.next_usize(line_templates.len())]);
            }
            cfg.push('\n');
        }
        if i % 10 == 0 {
            cfg.push_str("keybind.toggle_play_pause = Ctrl+K\nkeybind.stop = Ctrl+K\n");
        }

        let settings = Settings::parse(&cfg);
        let kb = settings.load_keybindings();
        let _conflicts = kb.detect_conflicts();

        for (action, maybe_combo) in kb.iter() {
            if let Some(combo) = maybe_combo {
                let s = combo.to_string();
                assert_eq!(
                    KeyCombo::parse(&s),
                    Some(combo),
                    "Loaded KeyCombo for {:?} must round-trip: {:?}",
                    action,
                    s
                );
            }
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Settings & KeyBindings fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_subtitle_motion_and_karaoke_2000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x5355_4254_4954_4C03);

    for i in 0..2_000usize {
        let start_ms = match i % 5 {
            0 => 0,
            1 => u64::MAX / 2,
            2 => u64::MAX,
            _ => rng.next_u64() % 10_000_000,
        };
        let end_ms = match i % 6 {
            0 => 0,
            1 => start_ms,
            2 => start_ms.saturating_sub(500), // inverted start > end
            3 => u64::MAX,
            _ => start_ms.saturating_add(rng.next_u64() % 60_000),
        };

        let t1_ms = match i % 5 {
            0 => None,
            1 => Some(0),
            2 => Some(u32::MAX),
            _ => Some(rng.next_u64() as u32),
        };
        let t2_ms = match i % 5 {
            0 => None,
            1 => Some(0),
            2 => Some(u32::MAX),
            3 => t1_ms.map(|t| t.saturating_sub(100)), // inverted t1 > t2
            _ => Some(rng.next_u64() as u32),
        };

        let move_anim = SubtitleMove {
            x1: rng.next_adversarial_f32(),
            y1: rng.next_adversarial_f32(),
            x2: rng.next_adversarial_f32(),
            y2: rng.next_adversarial_f32(),
            t1_ms,
            t2_ms,
        };

        let mut cue = SubtitleCue::new(
            MediaTime::from_millis(start_ms),
            MediaTime::from_millis(end_ms),
            "fuzz cue".to_string(),
        );
        cue.move_anim = Some(move_anim);

        let elapsed_ms = match i % 4 {
            0 => 0,
            1 => u64::MAX,
            2 => u64::from(u32::MAX),
            _ => rng.next_u64(),
        };

        if let Some((x, y)) = cue.effective_position_at(elapsed_ms) {
            assert!(
                x.is_finite() && y.is_finite(),
                "effective_position_at produced non-finite ({}, {}) for move={:?}, elapsed={}",
                x,
                y,
                move_anim,
                elapsed_ms
            );
        }

        let span = SubtitleStyleSpan {
            text: "la".to_string(),
            karaoke_start_ms: match i % 4 {
                0 => None,
                1 => Some(0),
                2 => Some(u32::MAX),
                _ => Some(rng.next_u64() as u32),
            },
            karaoke_duration_ms: match i % 4 {
                0 => Some(0),
                1 => Some(u32::MAX),
                2 => None,
                _ => Some(rng.next_u64() as u32),
            },
            karaoke_fill: (i & 1) == 0,
            ..Default::default()
        };

        if let Some(p) = span.karaoke_progress_at(elapsed_ms) {
            assert!(
                p.is_finite() && (0.0..=1.0).contains(&p),
                "karaoke_progress_at produced out-of-range {} for span={:?}, elapsed={}",
                p,
                span,
                elapsed_ms
            );
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Subtitle motion & karaoke fuzz loop must stay bounded"
    );
}
