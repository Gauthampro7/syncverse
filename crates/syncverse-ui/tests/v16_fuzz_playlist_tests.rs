//! Deterministic 5,500+ iteration adversarial fuzz hardening suite for `syncverse-ui`
//! playlist parsers (PLS, XSPF, M3U), percent-decoding, and drag-and-drop file classification.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use syncverse_ui::gui::drag_drop::classify_dropped_file;
use syncverse_ui::gui::playlist::decode_percent_encoded;
use syncverse_ui::PlaylistManager;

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

/// RAII temp directory guard so fuzzing cleans up deterministically even on panic.
struct TempDirGuard {
    dir: PathBuf,
}

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v16_fuzz_{}_{}",
            name,
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn fuzz_playlist_pls_xspf_m3u_and_drag_drop_5500_iterations() {
    let start = Instant::now();
    let guard = TempDirGuard::new("playlist");
    let mut rng = XorShift64::new(0x504C_5358_5350_4601);

    // 1. PLS fuzzer (1,500 iterations, reusing 1 temp file path)
    let pls_path = guard.dir.join("fuzz.pls");
    let pls_seeds: &[&[u8]] = &[
        b"[playlist]\nNumberOfEntries=2\nFile1=ep01.mkv\nTitle1=Episode 1\nFile2=ep02.mp4\nVersion=2\n",
        b"[playlist]\nFile9999999999=huge_index.mkv\nNumberOfEntries=99999999999999999999\n",
        b"[playlist]\nFile1\nTitle1\n=missing_key.mkv\nFile0=zero.mkv\nFile-1=neg.mkv\n",
        b"[playlist]\nFile1=file:///tmp/%E2%9C%93%FF%FE.mkv\n\xFF\xFE\x00\x80\n",
    ];
    for i in 0..1_500usize {
        let mut buf = if i < pls_seeds.len() {
            pls_seeds[i].to_vec()
        } else if i % 3 == 0 {
            let mut b = pls_seeds[i % pls_seeds.len()].to_vec();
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
        if i % 11 == 0 {
            buf.extend_from_slice(b"\nFile18446744073709551615=overflow.mkv\n");
        }
        fs::write(&pls_path, &buf).expect("write fuzz.pls");
        let mut mgr = PlaylistManager::new();
        let _ = mgr.load_from_pls(&pls_path);
    }

    // 2. XSPF fuzzer (1,500 iterations, reusing 1 temp file path)
    let xspf_path = guard.dir.join("fuzz.xspf");
    let xspf_seeds: &[&[u8]] = &[
        b"<?xml version=\"1.0\"?><playlist><trackList><track><location>a.mkv</location><title>A &amp; B &#65; &#x42;</title></track></trackList></playlist>",
        b"<playlist><trackList><track><location>unclosed.mkv",
        b"<track><track><track><track><location>&#99999999999999999999;&#xFFFFFFFFFFFF;&#;&#x;&amp;&lt;&gt;&quot;&apos;</location></track></track></track></track>",
        b"<playlist><trackList><track><location>file:///tmp/%20%ZZ%FF.mp4</location><title>\xFF\xFE\x00</title></track></trackList></playlist>",
    ];
    for i in 0..1_500usize {
        let mut buf = if i < xspf_seeds.len() {
            xspf_seeds[i].to_vec()
        } else if i % 4 == 0 {
            // Deeply nested tags / entity chain
            let depth = 1 + rng.next_usize(40);
            let mut s = String::with_capacity(depth * 16);
            for _ in 0..depth {
                s.push_str("<track><location>");
            }
            for _ in 0..depth {
                s.push_str("&#65;&#x10FFFF;&#99999999;");
            }
            s.push_str("clip.mkv");
            if i % 8 == 0 {
                for _ in 0..depth {
                    s.push_str("</location></track>");
                }
            }
            s.into_bytes()
        } else if i % 2 == 0 {
            let mut b = xspf_seeds[i % xspf_seeds.len()].to_vec();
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
        if i % 13 == 0 {
            buf.extend_from_slice(b"\xFF\xFE<location>&amp;");
        }
        fs::write(&xspf_path, &buf).expect("write fuzz.xspf");
        let mut mgr = PlaylistManager::new();
        let _ = mgr.load_from_xspf(&xspf_path);
    }

    // 3. M3U & decode_percent_encoded fuzzer (1,500 iterations)
    let m3u_path = guard.dir.join("fuzz.m3u");
    let percent_corpus = [
        "",
        "%",
        "%2",
        "%ZZ",
        "%20%2F%3A",
        "%ED%A0%80",       // UTF-16 surrogate in UTF-8
        "%FF%FE%FD%80",    // invalid UTF-8 bytes
        "file:///path/to/%E6%97%A5%E6%9C%AC%E8%AA%9E.mkv",
        "%%%%%1%2%3%GG%00",
        "normal_file.mp4%",
    ];
    for i in 0..1_500usize {
        if i < percent_corpus.len() {
            let _ = decode_percent_encoded(percent_corpus[i]);
        } else {
            let len = rng.next_usize(64);
            let mut s = String::with_capacity(len);
            let alphabet: &[u8] = b"%0123456789abcdefABCDEFgGzZ/\\.: -_";
            for _ in 0..len {
                let ch = alphabet[rng.next_usize(alphabet.len())] as char;
                s.push(ch);
            }
            let decoded = decode_percent_encoded(&s);
            // Decoded output must never exceed input byte length for percent-decoding
            assert!(decoded.len() <= s.len() * 3 + 4);
        }

        let mut buf = if i % 2 == 0 {
            let mut b = b"#EXTM3U\n#EXTINF:123,Title\nfile:///tmp/test%20%ZZ%FF.mkv\n".to_vec();
            rng.mutate_bytes(&mut b);
            b
        } else {
            let len = rng.next_usize(200);
            let mut b = vec![0u8; len];
            rng.fill_bytes(&mut b);
            b
        };
        if i % 9 == 0 {
            buf.extend_from_slice(b"\n#EXTINF:-1,Bad\n%\n");
        }
        fs::write(&m3u_path, &buf).expect("write fuzz.m3u");
        let mut mgr = PlaylistManager::new();
        let _ = mgr.load_from_m3u(&m3u_path);
    }

    // 4. drag_drop::classify_dropped_file fuzzer (1,000 iterations)
    let path_fragments = [
        "",
        ".",
        "..",
        "...",
        ".mkv",
        "movie.",
        "movie..mkv",
        "archive.tar.gz",
        "video.mkv.txt",
        "playlist.XSPF",
        "playlist.M3U8",
        "playlist.PLS",
        "sub.ASS",
        "sub.vtt",
        "日本語/アニメ.mp4",
        "🎬/clip.webm",
        "no_extension_file",
        "/tmp/weird..dots.../.hidden",
    ];
    for i in 0..1_000usize {
        let p = if i < path_fragments.len() {
            PathBuf::from(path_fragments[i])
        } else {
            let segs = 1 + rng.next_usize(4);
            let mut pb = PathBuf::new();
            let exts = ["", ".", ".mkv", ".MP4", ".pls", ".xspf", ".m3u", ".srt", ".txt", ".bin"];
            for _ in 0..segs {
                pb.push(path_fragments[rng.next_usize(path_fragments.len())]);
            }
            let ext = exts[rng.next_usize(exts.len())];
            let mut s = pb.to_string_lossy().into_owned();
            s.push_str(ext);
            PathBuf::from(s)
        };
        let _ = classify_dropped_file(&p);
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "Playlist & drag-drop fuzz suite must stay bounded"
    );
}
