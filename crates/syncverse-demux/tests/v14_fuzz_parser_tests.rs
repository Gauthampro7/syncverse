//! Deterministic 10,000+ iteration adversarial fuzz hardening suite for `syncverse-demux`.
//!
//! Exercises:
//! - [`EbmlDemuxer`], [`parse_vint`], and [`unpack_lacing`] with mutated MKV vectors,
//!   oversized VINTs, deeply nested elements, truncations, and random byte streams.
//! - [`IsoBmffDemuxer`] and [`BoxHeader::parse`] with mutated MP4 vectors, `size=0`,
//!   `size=1` (64-bit largesize), `size<8`, and random byte streams.
//! - Subtitle parsers: [`parse_ass_document`], [`parse_srt`], [`parse_vtt`],
//!   [`parse_microdvd`], and [`parse_ass_styled_text`] with deeply nested tags, malformed
//!   timestamps, and UTF-8 edge cases.
//! - [`validate_stream_url`] with adversarial schemes, control characters, and long URLs.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::io::Cursor;
use std::time::Instant;

use syncverse_demux::subtitles::parse_microdvd;
use syncverse_demux::{
    get_synthetic_full_mkv, get_synthetic_full_mp4, parse_ass_document, parse_ass_styled_text,
    parse_srt, parse_vint, parse_vtt, unpack_lacing, validate_stream_url, BoxHeader, Demuxer,
    EbmlDemuxer, IsoBmffDemuxer, SYNTHETIC_EBML_VECTOR, SYNTHETIC_MP4_VECTOR,
};

/// Deterministic 64-bit XorShift PRNG for 100% reproducible CI fuzzing.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0xA076_1D64_78BD_642F } else { seed },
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

    fn mutate_in_place(&mut self, buf: &mut Vec<u8>) {
        match self.next_usize(6) {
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
                // Inject huge 8-byte VINT / 64-bit size pattern
                if buf.len() >= 8 {
                    let idx = self.next_usize(buf.len() - 7);
                    let pattern: [u8; 8] = match self.next_usize(4) {
                        0 => [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
                        1 => [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
                        2 => [0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFF],
                        _ => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
                    };
                    buf[idx..idx + 8].copy_from_slice(&pattern);
                }
            }
            3 => {
                let extra = 1 + self.next_usize(64);
                let start = buf.len();
                buf.resize(start + extra, 0);
                self.fill_bytes(&mut buf[start..]);
            }
            4 => {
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

#[test]
fn fuzz_ebml_demuxer_and_vint_3000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0xEB11_F001_0000_0001);
    let full_mkv = get_synthetic_full_mkv();

    // 1. Mutated valid MKV/EBML vectors (1,500 iterations)
    for i in 0..1_500usize {
        let mut buf = if i % 2 == 0 {
            SYNTHETIC_EBML_VECTOR.to_vec()
        } else {
            full_mkv.to_vec()
        };
        let rounds = 1 + rng.next_usize(3);
        for _ in 0..rounds {
            rng.mutate_in_place(&mut buf);
        }
        let mut demuxer = EbmlDemuxer::new();
        if demuxer.init(Box::new(Cursor::new(buf))).is_ok() {
            for _ in 0..8 {
                if demuxer.read_packet().ok().flatten().is_none() {
                    break;
                }
            }
        }
    }

    // 2. Random bytes + VINT + lacing (1,500 iterations)
    let mut scratch = Vec::with_capacity(256);
    for i in 0..1_500usize {
        let len = rng.next_usize(256);
        scratch.resize(len, 0);
        rng.fill_bytes(&mut scratch);

        let _ = parse_vint(&scratch, (i & 1) == 0);
        let _ = unpack_lacing((i & 3) as u8, &scratch);

        let mut demuxer = EbmlDemuxer::new();
        if demuxer.init(Box::new(Cursor::new(scratch.clone()))).is_ok() {
            let _ = demuxer.read_packet();
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "EBML fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_isobmff_demuxer_3000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x4D50_3400_0000_0002);
    let full_mp4 = get_synthetic_full_mp4();

    // 1. Mutated valid MP4 vectors (1,500 iterations)
    for i in 0..1_500usize {
        let mut buf = if i % 2 == 0 {
            SYNTHETIC_MP4_VECTOR.to_vec()
        } else {
            full_mp4.to_vec()
        };
        let rounds = 1 + rng.next_usize(3);
        for _ in 0..rounds {
            rng.mutate_in_place(&mut buf);
        }
        let _ = BoxHeader::parse(&buf);
        let mut demuxer = IsoBmffDemuxer::new();
        if demuxer.init(Box::new(Cursor::new(buf))).is_ok() {
            for _ in 0..8 {
                if demuxer.read_packet().ok().flatten().is_none() {
                    break;
                }
            }
        }
    }

    // 2. Pure random & boundary box headers (1,500 iterations)
    let mut scratch = Vec::with_capacity(256);
    for i in 0..1_500usize {
        let len = if i < 32 { i } else { rng.next_usize(256) };
        scratch.resize(len, 0);
        rng.fill_bytes(&mut scratch);
        let _ = BoxHeader::parse(&scratch);

        let mut demuxer = IsoBmffDemuxer::new();
        if demuxer.init(Box::new(Cursor::new(scratch.clone()))).is_ok() {
            let _ = demuxer.read_packet();
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "ISOBMFF fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_subtitle_parsers_3000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x50B7_171E_0000_0003);

    let seed_ass = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.50,Default,,0,0,0,,{\\b1\\i1\\c&HFF00AA&}Hello\\NWorld{\\r}
";
    let seed_srt = "1\n00:00:01,000 --> 00:00:03,500\n<b>Hello</b> <i>World</i>\n\n2\n00:00:04,000 --> 00:00:06,000\nSecond cue\n";
    let seed_vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.500 align:center\n<c.yellow>Hello</c> <b>VTT</b>\n";
    let seed_sub = "{1}{1}23.976\n{100}{200}{y:b}Hello|{c:$00FF00}World\n";

    // Deeply nested / pathological tag edge cases (must not hang or stack-overflow)
    let deep_braces = "{".repeat(512) + "\\b1\\i1\\c&H123456&" + &"}".repeat(512);
    let _ = parse_ass_styled_text(&deep_braces);
    let _ = parse_ass_document(&deep_braces);
    let _ = parse_srt(&"<".repeat(512));
    let _ = parse_vtt(&format!("WEBVTT\n\n00:00.000 --> 00:01.000\n{}", "<c>".repeat(256)));
    let _ = parse_microdvd(&format!("{{0}}{{100}}{}", "{y:b}".repeat(256)), Some(24.0));

    for i in 0..3_000usize {
        match i % 5 {
            0 => {
                let mut bytes = seed_ass.as_bytes().to_vec();
                rng.mutate_in_place(&mut bytes);
                let s = String::from_utf8_lossy(&bytes);
                let _ = parse_ass_document(&s);
            }
            1 => {
                let mut bytes = seed_srt.as_bytes().to_vec();
                rng.mutate_in_place(&mut bytes);
                let s = String::from_utf8_lossy(&bytes);
                let _ = parse_srt(&s);
            }
            2 => {
                let mut bytes = seed_vtt.as_bytes().to_vec();
                rng.mutate_in_place(&mut bytes);
                let s = String::from_utf8_lossy(&bytes);
                let _ = parse_vtt(&s);
            }
            3 => {
                let mut bytes = seed_sub.as_bytes().to_vec();
                rng.mutate_in_place(&mut bytes);
                let s = String::from_utf8_lossy(&bytes);
                let fps = match i % 4 {
                    0 => None,
                    1 => Some(0.0),
                    2 => Some(-24.0),
                    _ => Some(23.976),
                };
                let _ = parse_microdvd(&s, fps);
            }
            _ => {
                let mut bytes = b"{\\b1\\i1\\u1\\s1\\c&H00FF00&\\an8}Test\\NLine{\\r}".to_vec();
                rng.mutate_in_place(&mut bytes);
                let s = String::from_utf8_lossy(&bytes);
                let _ = parse_ass_styled_text(&s);
            }
        }
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "subtitle fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_validate_stream_url_1500_iterations() {
    let mut rng = XorShift64::new(0x0001_0002_0003_0004);
    let edge_urls = [
        "",
        "http://",
        "https://example.com/video.mp4",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "rtsp://[::1]:554/live",
        "http://example.com/\0evil",
        "http://example.com/\r\nX-Injected: 1",
        "http://user:pass@127.0.0.1:8080/stream.m3u8",
        "ftp://example.com/file.mkv",
    ];
    for u in edge_urls {
        let _ = validate_stream_url(u);
    }

    const URL_CHARS: &[u8] =
        b"https://rtspfile0123456789.:[]/@?&=%+-_\0\r\n\t <>\"'\\";
    for _ in 0..1_500 {
        let len = rng.next_usize(220);
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            s.push(URL_CHARS[rng.next_usize(URL_CHARS.len())] as char);
        }
        let _ = validate_stream_url(&s);
    }
}
