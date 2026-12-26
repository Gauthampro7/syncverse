//! Deterministic adversarial fuzz tests for `QrCode::encode` (3,000+ iterations)
//! and `StreamBookmarkStore` (4,000+ iterations).

#![deny(warnings)]
#![deny(unsafe_code)]

use syncverse_ui::gui::stream_bookmarks::{StreamBookmarkStore, MAX_STREAM_BOOKMARKS};
use syncverse_ui::{QrCode, QrError};

/// Deterministic 64-bit XorShift PRNG for reproducible fuzzing.
struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

const ADVERSE_TOKENS: &[&str] = &[
    "",
    "\t",
    "\n",
    "\r\n",
    "\0",
    "\x07\x1b",
    "# comment",
    "0",
    "1",
    "true",
    "false",
    "not_a_bool",
    "9999999999999999999999999",
    "1700000000",
    "https://example.com/live/stream.m3u8",
    "http://127.0.0.1:8080/video.ts",
    "rtsp://cam.local:554/h264",
    "rtmp://ingest.example.org/app/key",
    "file:///etc/passwd",
    "javascript:alert(1)",
    "ftp://files.example.com/movie.mkv",
    "https://日本語.example.com/映画?q=🎬",
    "Anime Night 🎬\tInjected",
    "   ",
    "日本語テスト",
];

fn random_adversarial_string(rng: &mut XorShift64, max_parts: usize) -> String {
    let parts = 1 + rng.next_usize(max_parts.max(1));
    let mut s = String::new();
    for _ in 0..parts {
        let tok = ADVERSE_TOKENS[rng.next_usize(ADVERSE_TOKENS.len())];
        s.push_str(tok);
        match rng.next_usize(6) {
            0 => s.push('\t'),
            1 => s.push('\n'),
            2 => s.push('\r'),
            3 => s.push(' '),
            4 => s.push(char::from((rng.next_u64() % 32) as u8)),
            _ => {}
        }
    }
    s
}

#[test]
fn fuzz_qr_code_encode_3200_iterations() {
    let mut rng = XorShift64::new(0x51C0_DE19_2026_0001);
    let mut buf = Vec::with_capacity(320);

    for iter in 0..3_200usize {
        // Cover boundary lengths deterministically first, then random 0..=320.
        let len = match iter {
            0 => 0,
            1 => 1,
            2 => 17,
            3 => 18,
            4 => 32,
            5 => 270,
            6 => 271,
            7 => 272,
            8 => 320,
            _ => rng.next_usize(321),
        };

        buf.clear();
        for _ in 0..len {
            buf.push((rng.next_u64() & 0xFF) as u8);
        }

        let res = QrCode::encode(&buf);
        match len {
            0 => assert_eq!(res, Err(QrError::EmptyInput), "len=0 must fail"),
            1..=271 => {
                let qr = res.unwrap_or_else(|e| {
                    panic!("len={len} (iter={iter}) must encode cleanly, got {e:?}")
                });
                let ver = qr.version();
                assert!(
                    (1..=10).contains(&ver),
                    "version {ver} out of range 1..=10 at iter={iter}"
                );
                let expected_size = 17 + 4 * ver as usize;
                assert_eq!(
                    qr.size(),
                    expected_size,
                    "size mismatch for version {ver} at iter={iter}"
                );
                // Top-left finder corner (0, 0) is always dark.
                assert!(qr.module(0, 0));
            }
            _ => assert!(
                matches!(res, Err(QrError::TooLong { len: l, max: 271 }) if l == len),
                "len={len} must return TooLong, got {res:?}"
            ),
        }
    }
}

#[test]
fn fuzz_stream_bookmark_store_4200_iterations() {
    let mut rng = XorShift64::new(0xB00C_AA19_2026_0002);
    let mut store = StreamBookmarkStore::new();

    for iter in 0..4_200usize {
        match iter % 5 {
            0 => {
                // Adversarial TSV parse
                let raw = random_adversarial_string(&mut rng, 8);
                let parsed = StreamBookmarkStore::parse(&raw);
                assert!(parsed.entries().len() <= MAX_STREAM_BOOKMARKS);
                // Round-trip stability
                let tsv = parsed.to_tsv();
                let reparsed = StreamBookmarkStore::parse(&tsv);
                assert!(reparsed.entries().len() <= MAX_STREAM_BOOKMARKS);
                assert_eq!(parsed.entries().len(), reparsed.entries().len());
            }
            1 => {
                // Record valid/invalid URLs with adversarial labels
                let url = if rng.next_usize(3) == 0 {
                    format!("https://stream-{}.example.com/live.m3u8", rng.next_usize(128))
                } else {
                    random_adversarial_string(&mut rng, 3)
                };
                let label = random_adversarial_string(&mut rng, 3);
                let name_opt = if rng.next_usize(4) == 0 {
                    None
                } else {
                    Some(label.as_str())
                };
                let epoch = rng.next_u64();
                let _ = store.record_played(&url, name_opt, epoch);
                assert!(store.entries().len() <= MAX_STREAM_BOOKMARKS);
            }
            2 => {
                // Filter with adversarial queries
                let query = random_adversarial_string(&mut rng, 3);
                let filtered = store.filter(&query);
                assert!(filtered.len() <= store.entries().len());
            }
            3 => {
                // Pin / rename / remove on existing or random URLs
                let url = if let Some(first) = store.entries().first() {
                    first.url.clone()
                } else {
                    random_adversarial_string(&mut rng, 2)
                };
                if rng.next_usize(2) == 0 {
                    let _ = store.toggle_pin(&url);
                } else {
                    let new_name = random_adversarial_string(&mut rng, 3);
                    let _ = store.rename(&url, &new_name);
                }
                assert!(store.entries().len() <= MAX_STREAM_BOOKMARKS);
            }
            _ => {
                // Full TSV round-trip of accumulated store
                let tsv = store.to_tsv();
                let reparsed = StreamBookmarkStore::parse(&tsv);
                assert!(reparsed.entries().len() <= MAX_STREAM_BOOKMARKS);
                assert_eq!(store.entries().len(), reparsed.entries().len());
                store = reparsed;
            }
        }
    }
}
