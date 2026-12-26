//! Pure-Rust, zero-dependency ISO/IEC 18004 QR Code encoder and pixel-snapped
//! `egui` renderer for shareable `syncverse://` watch-party invite links.
//!
//! Supports **Byte Mode**, **Error Correction Level L**, and **Versions 1 through 10**
//! (up to 271 bytes, covering every `syncverse://host:port/room?pw=...&relay=...` URL).
//!
//! All Reed-Solomon arithmetic over $\mathrm{GF}(2^8)$ (`0x11D`), function pattern
//! placement, BCH(15, 5) format information, BCH(18, 6) version information, mask
//! evaluation (N1–N4 penalties), and pixel-snapped rendering are implemented entirely
//! in safe Rust with zero external crates.

#![deny(unsafe_code)]

use egui::{Color32, CornerRadius, Pos2, Rect, Sense, Vec2};

/// Quiet zone width (in modules) surrounding every rendered QR code per ISO/IEC 18004.
pub const QUIET_ZONE: usize = 4;

/// Maximum byte-mode payload capacity at Version 10, Error Correction Level L.
pub const MAX_BYTE_CAPACITY: usize = 271;

/// Primitive polynomial for $\mathrm{GF}(2^8)$ used by QR Code Reed-Solomon ECC:
/// $x^8 + x^4 + x^3 + x^2 + 1$.
const GF_PRIMITIVE: u16 = 0x11D;

/// BCH(15, 5) generator polynomial for format information.
const FORMAT_BCH_POLY: u32 = 0x537;

/// XOR mask applied to encoded 15-bit format information.
const FORMAT_XOR_MASK: u32 = 0x5412;

/// 2-bit format indicator for Error Correction Level L (`01`).
const EC_LEVEL_L_BITS: u32 = 0b01;

/// BCH(18, 6) generator polynomial for version information (Versions 7–10).
const VERSION_BCH_POLY: u32 = 0x1F25;

/// Strongly typed error returned when QR encoding fails.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum QrError {
    /// Input payload was empty.
    #[error("cannot encode empty QR code payload")]
    EmptyInput,
    /// Input payload exceeded the maximum Version 10-L byte capacity (271 bytes).
    #[error("QR payload length {len} exceeds maximum Version 10-L byte capacity of {max} bytes")]
    TooLong {
        /// Actual payload length in bytes.
        len: usize,
        /// Maximum supported payload length in bytes.
        max: usize,
    },
}

/// Per-version ISO/IEC 18004 Table 9 parameters for Error Correction Level L.
#[derive(Clone, Copy)]
struct VersionSpec {
    /// Symbol version number (`1..=10`).
    version: u8,
    /// Maximum byte-mode payload length in bytes.
    byte_capacity: usize,
    /// Number of error correction codewords per block.
    ec_per_block: usize,
    /// Group 1 block count.
    g1_blocks: usize,
    /// Group 1 data codewords per block.
    g1_data: usize,
    /// Group 2 block count.
    g2_blocks: usize,
    /// Group 2 data codewords per block.
    g2_data: usize,
    /// Alignment pattern center coordinates (ISO/IEC 18004 Table E.1).
    alignment_coords: &'static [usize],
}

impl VersionSpec {
    #[inline]
    const fn total_data_codewords(&self) -> usize {
        self.g1_blocks * self.g1_data + self.g2_blocks * self.g2_data
    }

    #[inline]
    const fn count_indicator_bits(&self) -> usize {
        if self.version <= 9 {
            8
        } else {
            16
        }
    }
}

/// Exact ISO/IEC 18004 Table 9 & Table E.1 specs for Versions 1-L through 10-L.
const VERSION_SPECS: [VersionSpec; 10] = [
    VersionSpec {
        version: 1,
        byte_capacity: 17,
        ec_per_block: 7,
        g1_blocks: 1,
        g1_data: 19,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[],
    },
    VersionSpec {
        version: 2,
        byte_capacity: 32,
        ec_per_block: 10,
        g1_blocks: 1,
        g1_data: 34,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 18],
    },
    VersionSpec {
        version: 3,
        byte_capacity: 53,
        ec_per_block: 15,
        g1_blocks: 1,
        g1_data: 55,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 22],
    },
    VersionSpec {
        version: 4,
        byte_capacity: 78,
        ec_per_block: 20,
        g1_blocks: 1,
        g1_data: 80,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 26],
    },
    VersionSpec {
        version: 5,
        byte_capacity: 106,
        ec_per_block: 26,
        g1_blocks: 1,
        g1_data: 108,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 30],
    },
    VersionSpec {
        version: 6,
        byte_capacity: 134,
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data: 68,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 34],
    },
    VersionSpec {
        version: 7,
        byte_capacity: 154,
        ec_per_block: 20,
        g1_blocks: 2,
        g1_data: 78,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 22, 38],
    },
    VersionSpec {
        version: 8,
        byte_capacity: 192,
        ec_per_block: 24,
        g1_blocks: 2,
        g1_data: 97,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 24, 42],
    },
    VersionSpec {
        version: 9,
        byte_capacity: 230,
        ec_per_block: 30,
        g1_blocks: 2,
        g1_data: 116,
        g2_blocks: 0,
        g2_data: 0,
        alignment_coords: &[6, 26, 46],
    },
    VersionSpec {
        version: 10,
        byte_capacity: 271,
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data: 68,
        g2_blocks: 2,
        g2_data: 69,
        alignment_coords: &[6, 28, 50],
    },
];

/// Compile-time generated $\mathrm{GF}(2^8)$ exponentiation and logarithm tables.
const fn build_gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut val: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = val as u8;
        exp[i + 255] = val as u8;
        log[val as usize] = i as u8;
        val <<= 1;
        if val & 0x100 != 0 {
            val ^= GF_PRIMITIVE;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    (exp, log)
}

const GF_TABLES: ([u8; 512], [u8; 256]) = build_gf_tables();

#[inline]
fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        let log_sum = GF_TABLES.1[a as usize] as usize + GF_TABLES.1[b as usize] as usize;
        GF_TABLES.0[log_sum]
    }
}

/// Computes the monic Reed-Solomon generator polynomial of degree `ec_len`:
/// $\prod_{i=0}^{n-1} (x - \alpha^i)$.
fn rs_generator_poly(ec_len: usize) -> Vec<u8> {
    let mut poly = vec![1u8];
    poly.reserve(ec_len);
    for i in 0..ec_len {
        let root = GF_TABLES.0[i];
        let mut next = vec![0u8; poly.len() + 1];
        for (j, &coeff) in poly.iter().enumerate() {
            next[j] ^= coeff;
            next[j + 1] ^= gf_mul(coeff, root);
        }
        poly = next;
    }
    poly
}

/// Computes `ec_len` Reed-Solomon error correction codewords for `data`.
fn rs_compute_ecc(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator_poly(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[ec_len - 1] = 0;
        if factor != 0 {
            for (r, &g) in rem.iter_mut().zip(gen[1..].iter()) {
                *r ^= gf_mul(g, factor);
            }
        }
    }
    rem
}

/// Encodes a 5-bit `(ec_level << 3) | mask` value into the 15-bit BCH(15, 5) format word.
fn encode_format_info(mask: u8) -> u32 {
    let data = (EC_LEVEL_L_BITS << 3) | (mask as u32 & 0b111);
    let mut rem = data << 10;
    for bit in (10..=14).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= FORMAT_BCH_POLY << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ FORMAT_XOR_MASK
}

/// Encodes a version number (`7..=10`) into the 18-bit BCH(18, 6) version word.
fn encode_version_info(version: u8) -> u32 {
    let data = version as u32;
    let mut rem = data << 12;
    for bit in (12..=17).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= VERSION_BCH_POLY << (bit - 12);
        }
    }
    (data << 12) | rem
}

/// Simple MSB-first bit buffer for assembling QR data codewords.
struct BitBuffer {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitBuffer {
    fn with_capacity_bytes(bytes_cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes_cap),
            bit_len: 0,
        }
    }

    fn push_bits(&mut self, value: u32, count: usize) {
        for shift in (0..count).rev() {
            let bit = ((value >> shift) & 1) as u8;
            if self.bit_len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let byte_idx = self.bit_len >> 3;
            let bit_pos = 7 - (self.bit_len & 7);
            self.bytes[byte_idx] |= bit << bit_pos;
            self.bit_len += 1;
        }
    }
}

/// Builds the padded byte-mode data codeword sequence for the selected version.
fn encode_data_codewords(data: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let total_data = spec.total_data_codewords();
    let total_bits = total_data * 8;
    let mut buf = BitBuffer::with_capacity_bytes(total_data);

    // Byte mode indicator (0100) + character count indicator (8 or 16 bits).
    buf.push_bits(0b0100, 4);
    buf.push_bits(data.len() as u32, spec.count_indicator_bits());
    for &byte in data {
        buf.push_bits(byte as u32, 8);
    }

    // Terminator (up to 4 zero bits) without exceeding capacity.
    let terminator_len = (total_bits - buf.bit_len).min(4);
    buf.push_bits(0, terminator_len);

    // Pad to a byte boundary with zero bits.
    let align_bits = (8 - (buf.bit_len & 7)) & 7;
    buf.push_bits(0, align_bits);

    // Alternate pad bytes 0xEC and 0x11 until full data codeword length is reached.
    let mut pad_toggle = false;
    while buf.bytes.len() < total_data {
        buf.bytes.push(if pad_toggle { 0x11 } else { 0xEC });
        pad_toggle = !pad_toggle;
    }

    buf.bytes
}

/// Splits data codewords into ISO/IEC 18004 blocks, generates RS ECC, and interleaves.
fn interleave_with_ecc(data_codewords: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.g1_blocks + spec.g2_blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.g1_blocks + spec.g2_blocks);
    let mut offset = 0usize;

    for _ in 0..spec.g1_blocks {
        let block = &data_codewords[offset..offset + spec.g1_data];
        offset += spec.g1_data;
        ec_blocks.push(rs_compute_ecc(block, spec.ec_per_block));
        data_blocks.push(block);
    }
    for _ in 0..spec.g2_blocks {
        let block = &data_codewords[offset..offset + spec.g2_data];
        offset += spec.g2_data;
        ec_blocks.push(rs_compute_ecc(block, spec.ec_per_block));
        data_blocks.push(block);
    }

    let max_data_len = spec.g1_data.max(spec.g2_data);
    let total_len = data_codewords.len() + ec_blocks.len() * spec.ec_per_block;
    let mut out = Vec::with_capacity(total_len);

    // Interleave data codewords column by column across all blocks.
    for i in 0..max_data_len {
        for block in &data_blocks {
            if let Some(&byte) = block.get(i) {
                out.push(byte);
            }
        }
    }
    // Interleave EC codewords column by column across all blocks.
    for i in 0..spec.ec_per_block {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }

    out
}

/// Encoded ISO/IEC 18004 QR Code symbol matrix (Byte Mode, Error Correction Level L).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    version: u8,
    size: usize,
    /// Row-major module storage where `true` represents a dark module.
    modules: Vec<bool>,
}

impl QrCode {
    /// Encodes an arbitrary byte slice into the smallest fitting QR Code version
    /// (`1..=10`) at Error Correction Level L.
    ///
    /// # Errors
    /// Returns [`QrError::EmptyInput`] if `data` is empty, or [`QrError::TooLong`]
    /// if `data.len() > 271`.
    pub fn encode(data: &[u8]) -> Result<Self, QrError> {
        if data.is_empty() {
            return Err(QrError::EmptyInput);
        }
        let spec = VERSION_SPECS
            .iter()
            .find(|s| data.len() <= s.byte_capacity)
            .ok_or(QrError::TooLong {
                len: data.len(),
                max: MAX_BYTE_CAPACITY,
            })?;

        let data_codewords = encode_data_codewords(data, spec);
        let codewords = interleave_with_ecc(&data_codewords, spec);

        let size = 17 + 4 * spec.version as usize;
        let mut base = vec![false; size * size];
        let mut is_function = vec![false; size * size];

        place_function_patterns(spec, size, &mut base, &mut is_function);
        place_codewords(size, &codewords, &mut base, &is_function);

        let mut best_mask = 0u8;
        let mut best_penalty = u32::MAX;
        let mut best_modules = Vec::new();
        let mut candidate = vec![false; size * size];

        for mask in 0u8..8 {
            candidate.copy_from_slice(&base);
            apply_mask(size, mask, &mut candidate, &is_function);
            place_format_info(size, mask, &mut candidate);
            let penalty = evaluate_penalty(size, &candidate);
            if penalty < best_penalty {
                best_penalty = penalty;
                best_mask = mask;
                best_modules.clone_from(&candidate);
            }
        }
        let _ = best_mask;

        Ok(Self {
            version: spec.version,
            size,
            modules: best_modules,
        })
    }

    /// Encodes a UTF-8 string (such as a `syncverse://` invite URL) into a QR Code.
    ///
    /// # Errors
    /// Returns [`QrError::EmptyInput`] if `text` is empty, or [`QrError::TooLong`]
    /// if `text.len() > 271` bytes.
    pub fn encode_str(text: &str) -> Result<Self, QrError> {
        Self::encode(text.as_bytes())
    }

    /// Returns the QR Code version (`1..=10`).
    #[inline]
    pub fn version(&self) -> u8 {
        self.version
    }

    /// Returns the matrix edge dimension (`17 + 4 * version`, ranging from `21` to `57`).
    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Returns whether the module at column `x`, row `y` is dark (`true`) or light (`false`).
    ///
    /// Out-of-bounds coordinates return `false` (matching the surrounding light quiet zone).
    #[inline]
    pub fn module(&self, x: usize, y: usize) -> bool {
        if x < self.size && y < self.size {
            self.modules[y * self.size + x]
        } else {
            false
        }
    }

    /// Formats the QR Code (including its 4-module light quiet zone) as Unicode block art
    /// suitable for terminal inspection and debugging.
    pub fn to_ascii_art(&self) -> String {
        let total = self.size + 2 * QUIET_ZONE;
        let mut out = String::with_capacity(total * (total * 2 + 1));
        for ry in 0..total {
            for rx in 0..total {
                let dark = if rx >= QUIET_ZONE && ry >= QUIET_ZONE {
                    self.module(rx - QUIET_ZONE, ry - QUIET_ZONE)
                } else {
                    false
                };
                out.push_str(if dark { "██" } else { "  " });
            }
            if ry + 1 < total {
                out.push('\n');
            }
        }
        out
    }
}

#[inline]
fn set_function_module(
    size: usize,
    x: usize,
    y: usize,
    dark: bool,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    let idx = y * size + x;
    modules[idx] = dark;
    is_function[idx] = true;
}

/// Draws a 7×7 finder pattern anchored at top-left `(ox, oy)` plus its 1-module separator.
fn draw_finder_pattern(
    size: usize,
    ox: usize,
    oy: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    for dy in -1isize..=7 {
        let y = oy as isize + dy;
        if y < 0 || y >= size as isize {
            continue;
        }
        for dx in -1isize..=7 {
            let x = ox as isize + dx;
            if x < 0 || x >= size as isize {
                continue;
            }
            let in_finder = (0..=6).contains(&dx) && (0..=6).contains(&dy);
            let dark = if in_finder {
                let outer_ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                let inner_core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                outer_ring || inner_core
            } else {
                false
            };
            set_function_module(size, x as usize, y as usize, dark, modules, is_function);
        }
    }
}

/// Draws a 5×5 alignment pattern centered at `(cx, cy)`.
fn draw_alignment_pattern(
    size: usize,
    cx: usize,
    cy: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    for dy in -2isize..=2 {
        for dx in -2isize..=2 {
            let dist = dx.abs().max(dy.abs());
            let dark = dist != 1;
            set_function_module(
                size,
                (cx as isize + dx) as usize,
                (cy as isize + dy) as usize,
                dark,
                modules,
                is_function,
            );
        }
    }
}

/// Populates all fixed function modules (finders, separators, timing, alignment,
/// dark module, reserved format slots, and version info for V7–V10).
fn place_function_patterns(
    spec: &VersionSpec,
    size: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    // 1. Finder patterns + 1-module separators.
    draw_finder_pattern(size, 0, 0, modules, is_function);
    draw_finder_pattern(size, size - 7, 0, modules, is_function);
    draw_finder_pattern(size, 0, size - 7, modules, is_function);

    // 2. Timing patterns on row 6 and column 6.
    for i in 8..size - 8 {
        let dark = i.is_multiple_of(2);
        set_function_module(size, i, 6, dark, modules, is_function);
        set_function_module(size, 6, i, dark, modules, is_function);
    }

    // 3. Alignment patterns (skipping the three corners that overlap finder patterns).
    // Note: Do NOT check `is_function[cy * size + cx]` here because timing patterns
    // already occupy row 6 and column 6 where V7–V10 alignment centers legitimately sit.
    let n = spec.alignment_coords.len();
    for (iy, &cy) in spec.alignment_coords.iter().enumerate() {
        for (ix, &cx) in spec.alignment_coords.iter().enumerate() {
            let is_finder_corner =
                (ix == 0 && iy == 0) || (ix == n - 1 && iy == 0) || (ix == 0 && iy == n - 1);
            if is_finder_corner {
                continue;
            }
            draw_alignment_pattern(size, cx, cy, modules, is_function);
        }
    }

    // 4. Always-dark module at (col = 8, row = 4*v + 9).
    let dark_y = 4 * spec.version as usize + 9;
    set_function_module(size, 8, dark_y, true, modules, is_function);

    // 5. Reserve format information modules so data zig-zag skips them.
    for i in 0..=8 {
        if i != 6 {
            is_function[i * size + 8] = true;
            is_function[8 * size + i] = true;
        }
    }
    for i in 0..8 {
        is_function[8 * size + (size - 1 - i)] = true;
    }
    for i in 0..7 {
        is_function[(size - 1 - i) * size + 8] = true;
    }

    // 6. Version information (18-bit BCH) for Versions 7 through 10.
    if spec.version >= 7 {
        let version_bits = encode_version_info(spec.version);
        for i in 0..18 {
            let dark = ((version_bits >> i) & 1) != 0;
            let a = i / 3;
            let b = i % 3;
            // Top-right 3×6 block.
            set_function_module(size, size - 11 + b, a, dark, modules, is_function);
            // Bottom-left 6×3 block.
            set_function_module(size, a, size - 11 + b, dark, modules, is_function);
        }
    }
}

/// Writes the interleaved data + EC codewords using the standard bottom-right zig-zag scan.
fn place_codewords(size: usize, codewords: &[u8], modules: &mut [bool], is_function: &[bool]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut x = size as isize - 1;
    let mut upward = true;

    while x > 0 {
        if x == 6 {
            x -= 1; // Skip vertical timing pattern column.
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let cx = (x - dx) as usize;
                let idx = y * size + cx;
                if !is_function[idx] {
                    let dark = if bit_idx < total_bits {
                        ((codewords[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1) != 0
                    } else {
                        false // ISO remainder bits are zero.
                    };
                    modules[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        x -= 2;
        upward = !upward;
    }
}

/// Returns whether mask `mask` (`0..8`) inverts the data module at column `x`, row `y`.
#[inline]
fn mask_predicate(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (y + x).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (y + x).is_multiple_of(3),
        4 => (y / 2 + x / 3).is_multiple_of(2),
        5 => (y * x) % 2 + (y * x) % 3 == 0,
        6 => ((y * x) % 2 + (y * x) % 3).is_multiple_of(2),
        7 => ((y + x) % 2 + (y * x) % 3).is_multiple_of(2),
        _ => false,
    }
}

fn apply_mask(size: usize, mask: u8, modules: &mut [bool], is_function: &[bool]) {
    for y in 0..size {
        for x in 0..size {
            let idx = y * size + x;
            if !is_function[idx] && mask_predicate(mask, x, y) {
                modules[idx] = !modules[idx];
            }
        }
    }
}

/// Writes both redundant copies of the 15-bit BCH(15, 5) format information word.
fn place_format_info(size: usize, mask: u8, modules: &mut [bool]) {
    let bits = encode_format_info(mask);

    // Copy 1: adjacent to the top-left finder pattern.
    for i in 0..6 {
        let dark = ((bits >> i) & 1) != 0;
        modules[i * size + 8] = dark;
    }
    modules[7 * size + 8] = ((bits >> 6) & 1) != 0;
    modules[8 * size + 8] = ((bits >> 7) & 1) != 0;
    modules[8 * size + 7] = ((bits >> 8) & 1) != 0;
    for i in 9..15 {
        let dark = ((bits >> i) & 1) != 0;
        modules[8 * size + (14 - i)] = dark;
    }

    // Copy 2: split adjacent to top-right and bottom-left finder patterns.
    for i in 0..8 {
        let dark = ((bits >> i) & 1) != 0;
        modules[8 * size + (size - 1 - i)] = dark;
    }
    for i in 8..15 {
        let dark = ((bits >> i) & 1) != 0;
        modules[(size - 15 + i) * size + 8] = dark;
    }
}

/// Evaluates ISO/IEC 18004 Section 7.8.3 penalty score (N1 + N2 + N3 + N4).
fn evaluate_penalty(size: usize, modules: &[bool]) -> u32 {
    let mut penalty = 0u32;

    // N1 (runs >= 5) and N3 (finder-like 1:1:3:1:1 with 4 light modules) on rows and columns.
    for axis in 0..2 {
        for outer in 0..size {
            let mut run_color = false;
            let mut run_len = 0u32;
            let mut window = 0u16;
            let mut window_len = 0usize;

            for inner in 0..size {
                let dark = if axis == 0 {
                    modules[outer * size + inner]
                } else {
                    modules[inner * size + outer]
                };

                // N1: consecutive same-color modules.
                if inner == 0 {
                    run_color = dark;
                    run_len = 1;
                } else if dark == run_color {
                    run_len += 1;
                } else {
                    if run_len >= 5 {
                        penalty += run_len - 2;
                    }
                    run_color = dark;
                    run_len = 1;
                }

                // N3: 11-module finder-like pattern (0b10111010000 or 0b00001011101).
                window = ((window << 1) | u16::from(dark)) & 0x07FF;
                window_len += 1;
                if window_len >= 11 && (window == 0x05D0 || window == 0x005D) {
                    penalty += 40;
                }
            }
            if run_len >= 5 {
                penalty += run_len - 2;
            }
        }
    }

    // N2: 2×2 blocks of identical color.
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = modules[y * size + x];
            if c == modules[y * size + x + 1]
                && c == modules[(y + 1) * size + x]
                && c == modules[(y + 1) * size + x + 1]
            {
                penalty += 3;
            }
        }
    }

    // N4: balance of dark modules relative to 50%.
    let dark_count = modules.iter().filter(|&&m| m).count();
    let total = modules.len();
    let k = (dark_count * 20).abs_diff(total * 10) / total;
    penalty += (k as u32) * 10;

    penalty
}

/// Renders a crisp, pixel-snapped QR Code with a 4-module white quiet zone into `ui`.
///
/// Adjacent dark modules along each row are merged into single axis-aligned spans
/// snapped to whole physical pixels so mobile cameras scan reliably with zero
/// bilinear blurring or sub-pixel seam artifacts.
pub fn render_qr_code(ui: &mut egui::Ui, qr: &QrCode, target_size_px: f32) -> egui::Response {
    let sanitized_target = if target_size_px.is_finite() && target_size_px > 0.0 {
        target_size_px
    } else {
        0.0
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(sanitized_target), Sense::hover());

    if sanitized_target <= 0.0 || !ui.is_rect_visible(rect) {
        return response;
    }

    let size = qr.size();
    let total_modules = size + 2 * QUIET_ZONE;
    let total_f = total_modules as f32;

    let raw_ppp = ui.ctx().pixels_per_point();
    let ppp = if raw_ppp.is_finite() && raw_ppp > 0.0 {
        raw_ppp
    } else {
        1.0
    };

    // Snap module width to whole physical pixels when possible to prevent blurry edges.
    let mod_phys = ((sanitized_target * ppp) / total_f).floor();
    let (span_pts, mod_pts) = if mod_phys >= 1.0 {
        let mp = mod_phys / ppp;
        (mp * total_f, mp)
    } else {
        (sanitized_target, sanitized_target / total_f)
    };

    let origin_x = ((rect.center().x - span_pts * 0.5) * ppp).round() / ppp;
    let origin_y = ((rect.center().y - span_pts * 0.5) * ppp).round() / ppp;
    let bg_rect = Rect::from_min_size(Pos2::new(origin_x, origin_y), Vec2::splat(span_pts));

    let painter = ui.painter();
    painter.rect_filled(bg_rect, CornerRadius::ZERO, Color32::WHITE);

    let snap = |val: f32| (val * ppp).round() / ppp;

    for y in 0..size {
        let y0 = snap(origin_y + (y + QUIET_ZONE) as f32 * mod_pts);
        let y1 = snap(origin_y + (y + QUIET_ZONE + 1) as f32 * mod_pts);
        let mut x = 0usize;
        while x < size {
            if !qr.module(x, y) {
                x += 1;
                continue;
            }
            let run_start = x;
            while x < size && qr.module(x, y) {
                x += 1;
            }
            let x0 = snap(origin_x + (run_start + QUIET_ZONE) as f32 * mod_pts);
            let x1 = snap(origin_x + (x + QUIET_ZONE) as f32 * mod_pts);
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1)),
                CornerRadius::ZERO,
                Color32::BLACK,
            );
        }
    }

    response
}
