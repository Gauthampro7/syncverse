//! Deterministic 5,500+ iteration adversarial fuzz hardening suite for `syncverse-chat`:
//! - [`SlashCommandParser::parse`] & [`parse_moderation_or_export_command`]
//! - [`export_chat_records`] across all 4 [`ChatExportFormat`]s with strict JSONL validation
//! - [`ChatRecord::from_bytes`] & [`ChatRecoveryScanner::recover_from_slice`]

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::time::Instant;

use syncverse_chat::{
    export_chat_records, make_file_header, parse_moderation_or_export_command, ChatExportFormat,
    ChatRecord, ChatRecoveryScanner, SlashCommandParser, RECORD_TYPE_BOOKMARK, RECORD_TYPE_TEXT,
    UNANCHORED_MEDIA_PTS,
};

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

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    fn mutate_bytes(&mut self, buf: &mut Vec<u8>) {
        match self.next_usize(5) {
            0 => {
                if !buf.is_empty() {
                    let flips = 1 + self.next_usize(4);
                    for _ in 0..flips {
                        let idx = self.next_usize(buf.len());
                        buf[idx] ^= 1u8 << self.next_usize(8);
                    }
                }
            }
            1 => {
                if !buf.is_empty() {
                    let new_len = self.next_usize(buf.len());
                    buf.truncate(new_len);
                }
            }
            2 => {
                let extra = 1 + self.next_usize(48);
                let start = buf.len();
                buf.resize(start + extra, 0);
                self.fill_bytes(&mut buf[start..]);
            }
            3 => {
                if buf.len() > 2 {
                    let a = self.next_usize(buf.len() - 1);
                    let b = a + 1 + self.next_usize(buf.len() - a - 1);
                    buf.drain(a..b);
                }
            }
            _ => {
                if !buf.is_empty() {
                    let idx = self.next_usize(buf.len());
                    buf[idx] = (self.next_u64() & 0xFF) as u8;
                }
            }
        }
    }
}

/// Verifies that a single JSONL line is a structurally balanced JSON object with
/// zero raw control characters (`0x00..=0x1F`) and valid backslash escapes inside strings.
fn assert_valid_jsonl_line(line: &str) {
    assert!(
        line.starts_with('{') && line.ends_with('}'),
        "JSONL line must be a single JSON object: {:?}",
        line
    );
    assert!(
        !line.bytes().any(|b| b <= 0x1F),
        "JSONL line must contain zero unescaped control chars (0x00..=0x1F): {:?}",
        line
    );

    let mut in_string = false;
    let mut escaped = false;
    let mut brace_depth: i32 = 0;

    for ch in line.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else {
            match ch {
                '"' => in_string = true,
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    assert!(brace_depth >= 0, "Unbalanced closing brace in JSONL: {:?}", line);
                }
                _ => {}
            }
        }
    }
    assert!(!in_string, "Unterminated string in JSONL line: {:?}", line);
    assert!(!escaped, "Trailing escape in JSONL line: {:?}", line);
    assert_eq!(brace_depth, 0, "Unbalanced braces in JSONL line: {:?}", line);
}

#[test]
fn fuzz_slash_commands_and_moderation_2500_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0xC4A7_C0D3_0000_0001);

    let prefixes = [
        "/kick",
        "/ban",
        "/unban",
        "/lock",
        "/unlock",
        "/export-chat",
        "/clip",
        "/seek",
        "/poll",
        "/dj",
        "/bookmark",
        "/sync-status",
        "/clear",
        "/transfer-host",
        "/delay",
        "/",
        "   /   ",
        "plain text",
    ];
    let payloads = [
        "",
        " ",
        "\"unterminated",
        "Alice spam\0null",
        "999999999999999999999999999",
        "-99999999999999999999",
        "00:00:00 99:99:99",
        "jsonl",
        "md",
        "txt",
        "bookmarks",
        "日本語 | 🎬 | 中文",
        "\"a\" \"b\" \"c\" \"d\"",
        "\r\n\t\x01\x1F",
    ];

    for i in 0..2_500usize {
        let input = if i < prefixes.len() {
            prefixes[i].to_string()
        } else if i % 3 == 0 {
            let p = prefixes[rng.next_usize(prefixes.len())];
            let a = payloads[rng.next_usize(payloads.len())];
            let b = payloads[rng.next_usize(payloads.len())];
            format!("{} {} {}", p, a, b)
        } else {
            let len = rng.next_usize(96);
            let mut s = String::with_capacity(len + 1);
            if i % 2 == 0 {
                s.push('/');
            }
            for _ in 0..len {
                let code = match rng.next_usize(6) {
                    0 => ' ',
                    1 => '"',
                    2 => '\0',
                    3 => ':',
                    4 => '🎬',
                    _ => (0x20u8 + (rng.next_usize(95) as u8)) as char,
                };
                s.push(code);
            }
            s
        };

        let pts = match i % 4 {
            0 => None,
            1 => Some(0),
            2 => Some(u64::MAX),
            _ => Some(rng.next_u64()),
        };

        let _ = SlashCommandParser::parse(&input, pts);
        let _ = parse_moderation_or_export_command(&input);
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Slash command fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_chat_export_and_jsonl_invariants_1500_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0xE0F0_1234_5678_0002);

    let adversarial_chunks = [
        "\"",
        "\\",
        "\\\"",
        "\r\n",
        "\n",
        "\r",
        "\0",
        "\x01\x08\x0C\x1F",
        "| pipe |",
        "*bold* _italic_ `code` <tag>",
        "日本語テスト",
        "🎬🔥🚀",
        "normal text",
    ];

    let formats = [
        ChatExportFormat::Markdown,
        ChatExportFormat::PlainText,
        ChatExportFormat::JsonLines,
        ChatExportFormat::BookmarksCueSheet,
    ];

    for i in 0..1_500usize {
        let num_records = 1 + rng.next_usize(4);
        let mut records = Vec::with_capacity(num_records);
        for r in 0..num_records {
            let mut text = String::new();
            let pieces = 1 + rng.next_usize(6);
            for _ in 0..pieces {
                text.push_str(adversarial_chunks[rng.next_usize(adversarial_chunks.len())]);
            }
            let mut sender = String::new();
            for _ in 0..2 {
                sender.push_str(adversarial_chunks[rng.next_usize(adversarial_chunks.len())]);
            }
            let mut sender_id = [0u8; 16];
            rng.fill_bytes(&mut sender_id);

            let media_ts = if (i + r) % 5 == 0 {
                UNANCHORED_MEDIA_PTS
            } else {
                rng.next_u64() % 36_000_000
            };

            let rec = ChatRecord {
                record_type: if (i + r) % 4 == 0 {
                    RECORD_TYPE_BOOKMARK
                } else {
                    RECORD_TYPE_TEXT
                },
                flags: 0,
                wall_timestamp_utc_ms: rng.next_u64(),
                media_timestamp_ms: media_ts,
                sender_id,
                sender_name: sender,
                payload: text.into_bytes(),
            };
            records.push(rec);
        }

        let title = if i % 3 == 0 {
            Some("Room | \"Test\"\n\0🎬")
        } else {
            None
        };

        for &fmt in &formats {
            let out = export_chat_records(&records, fmt, title, |_| String::new());
            if fmt == ChatExportFormat::JsonLines {
                let lines: Vec<&str> = out.lines().collect();
                assert_eq!(lines.len(), records.len(), "1 JSONL line per live record");
                for line in lines {
                    assert_valid_jsonl_line(line);
                }
            }
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Chat export fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_chat_record_decode_and_recovery_1500_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0xAA55_BEEF_CAFE_0003);

    let valid_rec = ChatRecord {
        record_type: RECORD_TYPE_TEXT,
        flags: 0,
        wall_timestamp_utc_ms: 1_700_000_000_000,
        media_timestamp_ms: 42_000,
        sender_id: [0x11; 16],
        sender_name: "Alice".to_string(),
        payload: b"Hello Syncverse!".to_vec(),
    };
    let valid_frame = valid_rec.serialize_record();
    let mut valid_log = make_file_header(0).to_vec();
    valid_log.extend_from_slice(&valid_frame);
    valid_log.extend_from_slice(&valid_frame);

    for i in 0..1_500usize {
        // 1. Mutated single frame -> ChatRecord::from_bytes
        let mut frame = if i % 2 == 0 {
            let mut f = valid_frame.clone();
            let rounds = 1 + rng.next_usize(3);
            for _ in 0..rounds {
                rng.mutate_bytes(&mut f);
            }
            f
        } else {
            let len = rng.next_usize(160);
            let mut f = vec![0u8; len];
            rng.fill_bytes(&mut f);
            f
        };
        if i % 7 == 0 && frame.len() >= 6 {
            // Inject valid 0xAA55 sync word with huge length
            frame[0] = 0x55;
            frame[1] = 0xAA;
            frame[2..6].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        let _ = ChatRecord::from_bytes(&frame);

        // 2. Mutated multi-frame binary log -> ChatRecoveryScanner::recover_from_slice
        let mut log_buf = if i % 2 == 0 {
            let mut b = valid_log.clone();
            let rounds = 1 + rng.next_usize(3);
            for _ in 0..rounds {
                rng.mutate_bytes(&mut b);
            }
            b
        } else {
            let len = rng.next_usize(256);
            let mut b = vec![0u8; len];
            rng.fill_bytes(&mut b);
            b
        };
        let _ = ChatRecoveryScanner::recover_from_slice(&log_buf);
        log_buf.clear();
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Chat record & recovery fuzz loop must stay bounded"
    );
}
