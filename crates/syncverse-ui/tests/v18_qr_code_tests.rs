//! Comprehensive ISO/IEC 18004 verification and headless `egui` rendering tests
//! for the v1.8.0 pure-Rust QR Code encoder (`syncverse_ui::qr_code`).

#![deny(warnings)]

use egui::{Context, Pos2, RawInput, Rect, Vec2};
use syncverse_ui::qr_code::{MAX_BYTE_CAPACITY, QUIET_ZONE};
use syncverse_ui::{render_qr_code, QrCode, QrError};

/// ISO/IEC 18004 Table 9 parameters for Error Correction Level L, Versions 1..=10.
struct ExpectedSpec {
    version: u8,
    byte_cap: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
    rem_bits: usize,
    align_coords: &'static [usize],
}

const EXPECTED_SPECS: &[ExpectedSpec] = &[
    ExpectedSpec { version: 1, byte_cap: 17, ec_per_block: 7, g1_blocks: 1, g1_data: 19, g2_blocks: 0, g2_data: 0, rem_bits: 0, align_coords: &[] },
    ExpectedSpec { version: 2, byte_cap: 32, ec_per_block: 10, g1_blocks: 1, g1_data: 34, g2_blocks: 0, g2_data: 0, rem_bits: 7, align_coords: &[6, 18] },
    ExpectedSpec { version: 3, byte_cap: 53, ec_per_block: 15, g1_blocks: 1, g1_data: 55, g2_blocks: 0, g2_data: 0, rem_bits: 7, align_coords: &[6, 22] },
    ExpectedSpec { version: 4, byte_cap: 78, ec_per_block: 20, g1_blocks: 1, g1_data: 80, g2_blocks: 0, g2_data: 0, rem_bits: 7, align_coords: &[6, 26] },
    ExpectedSpec { version: 5, byte_cap: 106, ec_per_block: 26, g1_blocks: 1, g1_data: 108, g2_blocks: 0, g2_data: 0, rem_bits: 7, align_coords: &[6, 30] },
    ExpectedSpec { version: 6, byte_cap: 134, ec_per_block: 18, g1_blocks: 2, g1_data: 68, g2_blocks: 0, g2_data: 0, rem_bits: 7, align_coords: &[6, 34] },
    ExpectedSpec { version: 7, byte_cap: 154, ec_per_block: 20, g1_blocks: 2, g1_data: 78, g2_blocks: 0, g2_data: 0, rem_bits: 0, align_coords: &[6, 22, 38] },
    ExpectedSpec { version: 8, byte_cap: 192, ec_per_block: 24, g1_blocks: 2, g1_data: 97, g2_blocks: 0, g2_data: 0, rem_bits: 0, align_coords: &[6, 24, 42] },
    ExpectedSpec { version: 9, byte_cap: 230, ec_per_block: 30, g1_blocks: 2, g1_data: 116, g2_blocks: 0, g2_data: 0, rem_bits: 0, align_coords: &[6, 26, 46] },
    ExpectedSpec { version: 10, byte_cap: 271, ec_per_block: 18, g1_blocks: 2, g1_data: 68, g2_blocks: 2, g2_data: 69, rem_bits: 0, align_coords: &[6, 28, 50] },
];

/// ISO/IEC 18004 Table C.1 format strings for EC Level L across masks 0..8.
const FORMAT_STRINGS_L: [u32; 8] = [
    0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
];

/// ISO/IEC 18004 Annex D 18-bit version strings for Versions 7..=10.
const VERSION_STRINGS_7_10: [u32; 4] = [0x07C94, 0x085BC, 0x09A99, 0x0A4D3];

fn gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut v: u16 = 1;
    for i in 0..255 {
        exp[i] = v as u8;
        exp[i + 255] = v as u8;
        log[v as usize] = i as u8;
        v <<= 1;
        if v & 0x100 != 0 {
            v ^= 0x11D;
        }
    }
    (exp, log)
}

fn gf_mul(a: u8, b: u8, exp: &[u8; 512], log: &[u8; 256]) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        exp[log[a as usize] as usize + log[b as usize] as usize]
    }
}

/// Evaluates a codeword polynomial `data || ec` at every root `alpha^0 .. alpha^(ec_len-1)`.
/// All syndromes MUST equal zero for a valid Reed-Solomon codeword.
fn verify_rs_syndromes(block: &[u8], ec_len: usize) {
    let (exp, log) = gf_tables();
    for i in 0..ec_len {
        let root = exp[i];
        let mut acc = 0u8;
        for &coeff in block {
            acc = gf_mul(acc, root, &exp, &log) ^ coeff;
        }
        assert_eq!(
            acc, 0,
            "non-zero RS syndrome at root alpha^{i} for block len {}",
            block.len()
        );
    }
}

fn mask_bit(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (y + x).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (y + x).is_multiple_of(3),
        4 => (y / 2 + x / 3).is_multiple_of(2),
        5 => (y * x) % 2 + (y * x) % 3 == 0,
        6 => ((y * x) % 2 + (y * x) % 3).is_multiple_of(2),
        7 => ((y + x) % 2 + (y * x) % 3).is_multiple_of(2),
        _ => unreachable!(),
    }
}

/// Builds the exact function-module mask independently of the encoder implementation.
fn build_function_mask(version: u8, align_coords: &[usize]) -> Vec<Vec<bool>> {
    let size = 17 + 4 * version as usize;
    let mut is_fn = vec![vec![false; size]; size];

    // Finder + separator zones.
    for row in is_fn.iter_mut().take(9) {
        for cell in row.iter_mut().take(9) {
            *cell = true; // Top-left finder + separator + format
        }
        for cell in row.iter_mut().skip(size - 8) {
            *cell = true; // Top-right finder + separator + format
        }
    }
    for row in is_fn.iter_mut().skip(size - 8) {
        for cell in row.iter_mut().take(9) {
            *cell = true; // Bottom-left finder + separator + format + dark module
        }
    }

    // Timing patterns.
    for (i, row) in is_fn.iter_mut().enumerate() {
        row[6] = true;
        if i == 6 {
            row.fill(true);
        }
    }

    // Alignment patterns.
    for &cy in align_coords {
        for &cx in align_coords {
            let overlaps_tl = cx <= 8 && cy <= 8;
            let overlaps_tr = cx >= size - 8 && cy <= 8;
            let overlaps_bl = cx <= 8 && cy >= size - 8;
            if overlaps_tl || overlaps_tr || overlaps_bl {
                continue;
            }
            for row in &mut is_fn[cy - 2..cy + 3] {
                row[cx - 2..cx + 3].fill(true);
            }
        }
    }

    // Version info blocks (V7..=V10).
    if version >= 7 {
        for row in is_fn.iter_mut().take(6) {
            row[size - 11..size - 8].fill(true);
        }
        for row in &mut is_fn[size - 11..size - 8] {
            row[..6].fill(true);
        }
    }

    is_fn
}

/// Checks all structural function patterns (finders, separators, timing, alignment,
/// dark module, format info copies, and version info copies) on `qr`.
fn assert_structural_patterns_valid(qr: &QrCode) {
    let v = qr.version();
    let size = qr.size();
    assert_eq!(size, 17 + 4 * v as usize);
    let spec = &EXPECTED_SPECS[(v - 1) as usize];
    assert_eq!(spec.version, v);

    // 1. All 3 finder patterns (7×7).
    for &(ox, oy) in &[(0, 0), (size - 7, 0), (0, size - 7)] {
        for dy in 0..7 {
            for dx in 0..7 {
                let outer = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                let core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                let expected = outer || core;
                assert_eq!(
                    qr.module(ox + dx, oy + dy),
                    expected,
                    "finder mismatch at ({}, {}) for V{}",
                    ox + dx,
                    oy + dy,
                    v
                );
            }
        }
    }

    // 2. Separators around all 3 finders.
    for i in 0..8 {
        assert!(!qr.module(7, i), "TL vert sep ({i})");
        assert!(!qr.module(i, 7), "TL horiz sep ({i})");
        assert!(!qr.module(size - 8, i), "TR vert sep ({i})");
        assert!(!qr.module(size - 8 + i, 7), "TR horiz sep ({i})");
        assert!(!qr.module(7, size - 8 + i), "BL vert sep ({i})");
        assert!(!qr.module(i, size - 8), "BL horiz sep ({i})");
    }

    // 3. Timing patterns (row 6 and col 6).
    for i in 8..size - 8 {
        let expected = i.is_multiple_of(2);
        assert_eq!(qr.module(i, 6), expected, "horiz timing at x={i} V{v}");
        assert_eq!(qr.module(6, i), expected, "vert timing at y={i} V{v}");
    }

    // 4. Alignment patterns.
    for &cy in spec.align_coords {
        for &cx in spec.align_coords {
            if (cx <= 8 && cy <= 8)
                || (cx >= size - 8 && cy <= 8)
                || (cx <= 8 && cy >= size - 8)
            {
                continue;
            }
            for dy in -2isize..=2 {
                for dx in -2isize..=2 {
                    let expected = dx.abs().max(dy.abs()) != 1;
                    assert_eq!(
                        qr.module((cx as isize + dx) as usize, (cy as isize + dy) as usize),
                        expected,
                        "alignment mismatch near ({cx},{cy}) V{v}"
                    );
                }
            }
        }
    }

    // 5. Always-dark module at (x = 8, y = 4*v + 9).
    assert!(
        qr.module(8, 4 * v as usize + 9),
        "dark module missing for V{v}"
    );

    // 6. Both copies of 15-bit format info must match each other and Table C.1 for EC Level L.
    let mut fmt1 = 0u32;
    for i in 0..6 {
        fmt1 |= u32::from(qr.module(8, i)) << i;
    }
    fmt1 |= u32::from(qr.module(8, 7)) << 6;
    fmt1 |= u32::from(qr.module(8, 8)) << 7;
    fmt1 |= u32::from(qr.module(7, 8)) << 8;
    for i in 9..15 {
        fmt1 |= u32::from(qr.module(14 - i, 8)) << i;
    }

    let mut fmt2 = 0u32;
    for i in 0..8 {
        fmt2 |= u32::from(qr.module(size - 1 - i, 8)) << i;
    }
    for i in 8..15 {
        fmt2 |= u32::from(qr.module(8, size - 15 + i)) << i;
    }

    assert_eq!(fmt1, fmt2, "format info copies disagree for V{v}");
    assert!(
        FORMAT_STRINGS_L.contains(&fmt1),
        "format word 0x{fmt1:04X} not in ISO/IEC 18004 Table C.1 for EC-L (V{v})"
    );

    // 7. Version info copies for V7..=V10.
    if v >= 7 {
        let mut ver_tr = 0u32;
        let mut ver_bl = 0u32;
        for i in 0..18 {
            let a = i / 3;
            let b = i % 3;
            ver_tr |= u32::from(qr.module(size - 11 + b, a)) << i;
            ver_bl |= u32::from(qr.module(a, size - 11 + b)) << i;
        }
        let expected_ver = VERSION_STRINGS_7_10[(v - 7) as usize];
        assert_eq!(ver_tr, expected_ver, "top-right version info mismatch V{v}");
        assert_eq!(
            ver_bl, expected_ver,
            "bottom-left version info mismatch V{v}"
        );
    }
}

/// Independent ISO/IEC 18004 decoder: extracts format info, unmasks, reads zig-zag
/// codewords, deinterleaves Table 9 blocks, validates every Reed-Solomon syndrome,
/// and decodes the exact byte-mode payload.
fn decode_and_verify(qr: &QrCode, expected_payload: &[u8]) {
    assert_structural_patterns_valid(qr);

    let v = qr.version();
    let size = qr.size();
    let spec = &EXPECTED_SPECS[(v - 1) as usize];
    let ec_len = spec.ec_per_block;
    let g1_blocks = spec.g1_blocks;
    let g1_data = spec.g1_data;
    let g2_blocks = spec.g2_blocks;
    let g2_data = spec.g2_data;
    let rem_bits = spec.rem_bits;
    let align_coords = spec.align_coords;

    // Recover mask pattern from format info copy 1.
    let mut fmt = 0u32;
    for i in 0..6 {
        fmt |= u32::from(qr.module(8, i)) << i;
    }
    fmt |= u32::from(qr.module(8, 7)) << 6;
    fmt |= u32::from(qr.module(8, 8)) << 7;
    fmt |= u32::from(qr.module(7, 8)) << 8;
    for i in 9..15 {
        fmt |= u32::from(qr.module(14 - i, 8)) << i;
    }
    let unmasked_fmt = fmt ^ 0x5412;
    assert_eq!((unmasked_fmt >> 13) & 0b11, 0b01, "expected EC Level L");
    let mask = ((unmasked_fmt >> 10) & 0b111) as u8;

    // Reverse zig-zag scan.
    let is_fn = build_function_mask(v, align_coords);
    let mut bits = Vec::new();
    let mut x = size as isize - 1;
    let mut upward = true;
    while x > 0 {
        if x == 6 {
            x -= 1;
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let cx = (x - dx) as usize;
                if !is_fn[y][cx] {
                    let dark = qr.module(cx, y) ^ mask_bit(mask, cx, y);
                    bits.push(u8::from(dark));
                }
            }
        }
        x -= 2;
        upward = !upward;
    }

    let total_data = g1_blocks * g1_data + g2_blocks * g2_data;
    let total_blocks = g1_blocks + g2_blocks;
    let total_codewords = total_data + total_blocks * ec_len;
    assert_eq!(
        bits.len(),
        total_codewords * 8 + rem_bits,
        "data+EC+remainder bit count mismatch for V{v}"
    );
    // All ISO remainder bits must be zero.
    for &rem in &bits[total_codewords * 8..] {
        assert_eq!(rem, 0, "non-zero remainder bit for V{v}");
    }

    let mut codewords = Vec::with_capacity(total_codewords);
    for chunk in bits[..total_codewords * 8].as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &b in chunk {
            byte = (byte << 1) | b;
        }
        codewords.push(byte);
    }

    // Deinterleave data and EC blocks.
    let mut blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);
    for _ in 0..g1_blocks {
        blocks.push(Vec::with_capacity(g1_data + ec_len));
    }
    for _ in 0..g2_blocks {
        blocks.push(Vec::with_capacity(g2_data + ec_len));
    }

    let mut cursor = 0usize;
    let max_data = g1_data.max(g2_data);
    for i in 0..max_data {
        for (bi, block) in blocks.iter_mut().enumerate() {
            let cap = if bi < g1_blocks { g1_data } else { g2_data };
            if i < cap {
                block.push(codewords[cursor]);
                cursor += 1;
            }
        }
    }
    for _ in 0..ec_len {
        for block in &mut blocks {
            block.push(codewords[cursor]);
            cursor += 1;
        }
    }
    assert_eq!(cursor, total_codewords);

    // Verify Reed-Solomon syndromes on every single block.
    let mut data_stream = Vec::with_capacity(total_data);
    for (bi, block) in blocks.iter().enumerate() {
        verify_rs_syndromes(block, ec_len);
        let cap = if bi < g1_blocks { g1_data } else { g2_data };
        data_stream.extend_from_slice(&block[..cap]);
    }

    // Decode byte mode bitstream.
    let mut read_pos = 0usize;
    let read_bits = |pos: &mut usize, count: usize| -> u32 {
        let mut val = 0u32;
        for _ in 0..count {
            let byte = data_stream[*pos >> 3];
            let bit = (byte >> (7 - (*pos & 7))) & 1;
            val = (val << 1) | u32::from(bit);
            *pos += 1;
        }
        val
    };

    assert_eq!(read_bits(&mut read_pos, 4), 0b0100, "mode != Byte");
    let count_bits = if v <= 9 { 8 } else { 16 };
    let payload_len = read_bits(&mut read_pos, count_bits) as usize;
    let mut decoded = Vec::with_capacity(payload_len);
    for _ in 0..payload_len {
        decoded.push(read_bits(&mut read_pos, 8) as u8);
    }
    assert_eq!(
        decoded, expected_payload,
        "decoded payload mismatch for V{v}"
    );

    // Verify terminator bits (up to 4 zeros) and alternating 0xEC / 0x11 padding.
    let remaining = total_data * 8 - read_pos;
    for _ in 0..remaining.min(4) {
        assert_eq!(read_bits(&mut read_pos, 1), 0, "non-zero terminator bit");
    }
    while !read_pos.is_multiple_of(8) {
        assert_eq!(read_bits(&mut read_pos, 1), 0, "non-zero alignment pad bit");
    }
    let mut pad_toggle = false;
    while read_pos < total_data * 8 {
        let expected_pad = if pad_toggle { 0x11 } else { 0xEC };
        assert_eq!(read_bits(&mut read_pos, 8) as u8, expected_pad);
        pad_toggle = !pad_toggle;
    }
}

#[test]
fn versions_1_through_10_exact_sizes_and_round_trip_decode() {
    let mut prev_cap = 0usize;
    for spec in EXPECTED_SPECS {
        let version = spec.version;
        let cap = spec.byte_cap;
        // Test minimum length that triggers this version and maximum length for this version.
        for len in [prev_cap + 1, cap] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let qr = QrCode::encode(&payload).expect("valid payload must encode");
            assert_eq!(qr.version(), version, "wrong version for len={len}");
            assert_eq!(
                qr.size(),
                17 + 4 * version as usize,
                "wrong matrix size for V{version}"
            );
            decode_and_verify(&qr, &payload);
        }
        prev_cap = cap;
    }
}

#[test]
fn encodes_syncverse_invite_urls_across_short_typical_and_v10_lengths() {
    // Short V1 invite (17 bytes).
    let short_url = "syncverse://a:1/r";
    assert_eq!(short_url.len(), 17);
    let qr_v1 = QrCode::encode_str(short_url).expect("short URL should fit V1");
    assert_eq!(qr_v1.version(), 1);
    assert_eq!(qr_v1.size(), 21);
    decode_and_verify(&qr_v1, short_url.as_bytes());

    // Typical watch-party invite with password & relay (V4–V6).
    let typical_url = "syncverse://203.0.113.42:18242/friday-movie-night?pass=hunter2&relay=svrel1.example.org:4433";
    let qr_typ = QrCode::encode_str(typical_url).expect("typical URL should encode");
    assert!(
        (4..=6).contains(&qr_typ.version()),
        "expected V4-V6 for len={}, got V{}",
        typical_url.len(),
        qr_typ.version()
    );
    decode_and_verify(&qr_typ, typical_url.as_bytes());

    // Max-length V10 invite (exact 271 bytes) with ?pass= and ?relay=.
    let prefix = "syncverse://watch-party-node-01.syncverse.example.org:18242/double-feature-marathon?pass=S3cr3tP@ssw0rd!&relay=https://relay-eu-west-01.syncverse.example.org:4433/session/0123456789abcdef0123456789abcdef&token=";
    let remaining = MAX_BYTE_CAPACITY - prefix.len();
    let max_url = format!("{prefix}{}", "x".repeat(remaining));
    assert_eq!(max_url.len(), MAX_BYTE_CAPACITY);
    let qr_v10 = QrCode::encode_str(&max_url).expect("271-byte URL should fit V10");
    assert_eq!(qr_v10.version(), 10);
    assert_eq!(qr_v10.size(), 57);
    decode_and_verify(&qr_v10, max_url.as_bytes());
}

#[test]
fn rejects_empty_and_oversized_inputs_with_typed_errors() {
    assert_eq!(QrCode::encode(&[]), Err(QrError::EmptyInput));
    assert_eq!(QrCode::encode_str(""), Err(QrError::EmptyInput));

    let too_long = vec![b'A'; MAX_BYTE_CAPACITY + 1];
    assert_eq!(
        QrCode::encode(&too_long),
        Err(QrError::TooLong {
            len: 272,
            max: MAX_BYTE_CAPACITY,
        })
    );

    let way_too_long = "z".repeat(512);
    assert_eq!(
        QrCode::encode_str(&way_too_long),
        Err(QrError::TooLong {
            len: 512,
            max: MAX_BYTE_CAPACITY,
        })
    );
}

#[test]
fn out_of_bounds_module_queries_return_false_and_ascii_art_has_quiet_zone() {
    let qr = QrCode::encode_str("syncverse://1:2/r").expect("encode");
    assert!(!qr.module(qr.size(), 0));
    assert!(!qr.module(0, qr.size()));
    assert!(!qr.module(usize::MAX, usize::MAX));

    let art = qr.to_ascii_art();
    let lines: Vec<&str> = art.lines().collect();
    let expected_lines = qr.size() + 2 * QUIET_ZONE;
    assert_eq!(lines.len(), expected_lines);
    for line in &lines[..QUIET_ZONE] {
        assert!(line.trim().is_empty(), "top quiet zone must be light");
    }
    for line in &lines[expected_lines - QUIET_ZONE..] {
        assert!(line.trim().is_empty(), "bottom quiet zone must be light");
    }
    assert!(art.contains("██"), "ASCII art must contain dark blocks");
}

fn render_qr_headless(
    qr: &QrCode,
    target_size_px: f32,
    pixels_per_point: f32,
) -> Vec<egui::epaint::ClippedShape> {
    let ctx = Context::default();
    ctx.set_pixels_per_point(pixels_per_point);
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 320.0))),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let resp = render_qr_code(ui, qr, target_size_px);
            if target_size_px.is_finite() && target_size_px > 0.0 {
                assert!((resp.rect.width() - target_size_px).abs() < 1e-3);
                assert!((resp.rect.height() - target_size_px).abs() < 1e-3);
            }
        });
    });
    output.textures_delta.clear();
    output.shapes
}

fn count_rects_of_color(shapes: &[egui::epaint::ClippedShape], color: egui::Color32) -> usize {
    fn visit(shape: &egui::epaint::Shape, color: egui::Color32) -> usize {
        match shape {
            egui::epaint::Shape::Rect(r) if r.fill == color => 1,
            egui::epaint::Shape::Vec(v) => v.iter().map(|s| visit(s, color)).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(|c| visit(&c.shape, color)).sum()
}

fn assert_all_rects_finite(shapes: &[egui::epaint::ClippedShape]) {
    fn visit(shape: &egui::epaint::Shape) {
        match shape {
            egui::epaint::Shape::Rect(r) => {
                assert!(r.rect.min.x.is_finite() && r.rect.min.y.is_finite());
                assert!(r.rect.max.x.is_finite() && r.rect.max.y.is_finite());
                assert!(r.rect.width() > 0.0 && r.rect.height() > 0.0);
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    visit(s);
                }
            }
            _ => {}
        }
    }
    for clipped in shapes {
        visit(&clipped.shape);
    }
}

#[test]
fn headless_egui_render_at_160px_96px_and_edge_sizes() {
    let qr = QrCode::encode_str("syncverse://192.168.1.42:18242/movie-night?pass=secret")
        .expect("invite URL should encode");

    for &(size_px, ppp) in &[(160.0, 1.0), (160.0, 2.0), (96.0, 1.0), (96.0, 1.5)] {
        let shapes = render_qr_headless(&qr, size_px, ppp);
        assert_all_rects_finite(&shapes);
        assert!(
            count_rects_of_color(&shapes, egui::Color32::WHITE) >= 1,
            "missing white quiet-zone background at {size_px}px @{ppp}x"
        );
        assert!(
            count_rects_of_color(&shapes, egui::Color32::BLACK) > 20,
            "expected merged dark module rects at {size_px}px @{ppp}x"
        );
    }

    // Degenerate sizes must not panic or produce NaN geometry.
    for bad_size in [0.0, -32.0, f32::NAN] {
        let shapes = render_qr_headless(&qr, bad_size, 1.0);
        assert_all_rects_finite(&shapes);
    }
}
