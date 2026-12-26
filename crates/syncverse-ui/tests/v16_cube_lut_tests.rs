//! Integration tests for pure-Rust Adobe / DaVinci `.cube` 3D LUT parsing,
//! trilinear interpolation, in-place RGBA grading, GPU strip atlas packing,
//! built-in cinematic presets, and adversarial malformed inputs.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_ui::gui::cube_lut::{
    CubeLut3D, CubeLutError, CubeLutPreset, MAX_CUBE_FILE_BYTES, MAX_LUT_3D_SIZE,
};

fn build_identity_cube_text(size: usize, title: &str, domain: Option<([f32; 3], [f32; 3])>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Synthetic identity LUT");
    let _ = writeln!(out, "TITLE \"{title}\"");
    if let Some((lo, hi)) = domain {
        let _ = writeln!(out, "DOMAIN_MIN {} {} {}", lo[0], lo[1], lo[2]);
        let _ = writeln!(out, "DOMAIN_MAX {} {} {}", hi[0], hi[1], hi[2]);
    }
    let _ = writeln!(out, "LUT_3D_SIZE {size}");
    let _ = writeln!(out);

    let inv = 1.0_f32 / (size - 1) as f32;
    for b in 0..size {
        for g in 0..size {
            for r in 0..size {
                let _ = writeln!(
                    out,
                    "{:.6} {:.6} {:.6}",
                    r as f32 * inv,
                    g as f32 * inv,
                    b as f32 * inv
                );
            }
        }
    }
    out
}

fn assert_rgb_close(actual: [f32; 3], expected: [f32; 3], eps: f32) {
    for c in 0..3 {
        assert!(
            (actual[c] - expected[c]).abs() <= eps,
            "channel {c} mismatch: actual={actual:?}, expected={expected:?}, eps={eps}"
        );
    }
}

fn unique_temp_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after UNIX epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "syncverse_v16_cube_lut_{label}_{}_{nanos}.cube",
        std::process::id()
    ))
}

#[test]
fn parse_valid_2x2x2_and_17x17x17_identity_luts() {
    let text2 = build_identity_cube_text(2, "Identity 2", None);
    let lut2 = CubeLut3D::parse(&text2).expect("2x2x2 identity must parse");
    assert_eq!(lut2.title, "Identity 2");
    assert_eq!(lut2.size, 2);
    assert_eq!(lut2.domain_min, [0.0, 0.0, 0.0]);
    assert_eq!(lut2.domain_max, [1.0, 1.0, 1.0]);
    assert_eq!(lut2.data.len(), 8);

    // R-fastest layout check: index 1 is (r=1, g=0, b=0), index 2 is (0,1,0), index 4 is (0,0,1).
    assert_rgb_close(lut2.data[1], [1.0, 0.0, 0.0], 1e-6);
    assert_rgb_close(lut2.data[2], [0.0, 1.0, 0.0], 1e-6);
    assert_rgb_close(lut2.data[4], [0.0, 0.0, 1.0], 1e-6);

    // Trilinear exactness across the unit cube for 2x2x2 identity.
    for sample in [
        [0.0, 0.0, 0.0],
        [0.5, 0.5, 0.5],
        [0.25, 0.75, 0.1],
        [1.0, 1.0, 1.0],
    ] {
        assert_rgb_close(lut2.sample_trilinear(sample), sample, 1e-5);
    }

    let text17 = build_identity_cube_text(17, "Identity 17", None);
    let lut17 = CubeLut3D::parse(&text17).expect("17x17x17 identity must parse");
    assert_eq!(lut17.title, "Identity 17");
    assert_eq!(lut17.size, 17);
    assert_eq!(lut17.data.len(), 17 * 17 * 17);

    for r in 0..=4 {
        for g in 0..=4 {
            for b in 0..=4 {
                let rgb = [r as f32 * 0.25, g as f32 * 0.25, b as f32 * 0.25];
                assert_rgb_close(lut17.sample_trilinear(rgb), rgb, 1e-5);
            }
        }
    }
}

#[test]
fn parse_bom_comments_unquoted_title_and_custom_domain() {
    let mut text = String::from("\u{feff}# Leading comment\n\nTITLE Unquoted Look\n");
    text.push_str("DOMAIN_MIN -1.0 0.0 2.0\n");
    text.push_str("DOMAIN_MAX 3.0 2.0 10.0\n");
    text.push_str("LUT_3D_SIZE 2\n");
    text.push_str("# Data section\n");
    text.push_str("0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n");

    let lut = CubeLut3D::parse(&text).expect("valid custom-domain .cube must parse");
    assert_eq!(lut.title, "Unquoted Look");
    assert_eq!(lut.domain_min, [-1.0, 0.0, 2.0]);
    assert_eq!(lut.domain_max, [3.0, 2.0, 10.0]);

    // Domain midpoint maps to (0.5, 0.5, 0.5).
    assert_rgb_close(lut.sample_trilinear([1.0, 1.0, 6.0]), [0.5, 0.5, 0.5], 1e-6);
    // Out-of-domain values clamp cleanly to [0.0, 1.0].
    assert_rgb_close(lut.sample_trilinear([-5.0, 9.0, 2.0]), [0.0, 1.0, 0.0], 1e-6);
    // Non-finite inputs never produce NaN.
    let nan_out = lut.sample_trilinear([f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
    assert_rgb_close(nan_out, [0.0, 1.0, 0.0], 1e-6);
}

#[test]
fn trilinear_midpoint_matches_exact_8_corner_average() {
    let corners = [
        [0.10, 0.00, 0.20], // (0,0,0)
        [0.90, 0.20, 0.10], // (1,0,0)
        [0.20, 0.80, 0.00], // (0,1,0)
        [1.00, 1.00, 0.30], // (1,1,0)
        [0.00, 0.10, 0.90], // (0,0,1)
        [0.60, 0.30, 0.80], // (1,0,1)
        [0.40, 0.70, 1.00], // (0,1,1)
        [0.80, 0.90, 0.70], // (1,1,1)
    ];
    let mut text = String::from("LUT_3D_SIZE 2\n");
    for c in corners {
        let _ = writeln!(text, "{} {} {}", c[0], c[1], c[2]);
    }
    let lut = CubeLut3D::parse(&text).expect("valid 2x2x2 LUT");

    let mut expected = [0.0_f32; 3];
    for c in corners {
        for ch in 0..3 {
            expected[ch] += c[ch] / 8.0;
        }
    }
    assert_rgb_close(lut.sample_trilinear([0.5, 0.5, 0.5]), expected, 1e-6);
}

#[test]
fn apply_to_rgba_in_place_respects_intensity_and_preserves_alpha() {
    // Constant LUT mapping every input to pure teal (0, 200, 100).
    let lut = CubeLut3D {
        title: "Constant Teal".to_string(),
        size: 2,
        domain_min: [0.0, 0.0, 0.0],
        domain_max: [1.0, 1.0, 1.0],
        data: vec![[0.0, 200.0 / 255.0, 100.0 / 255.0]; 8],
    };

    let original = [255_u8, 40, 20, 173, 100, 100, 200, 0];

    let mut buf0 = original;
    lut.apply_to_rgba_in_place(&mut buf0, 0.0);
    assert_eq!(buf0, original);

    let mut buf_half = original;
    lut.apply_to_rgba_in_place(&mut buf_half, 0.5);
    assert_eq!(buf_half[3], 173);
    assert_eq!(buf_half[7], 0);
    assert_eq!(buf_half[0], 128); // round(0.5 * 255 + 0.5 * 0)
    assert_eq!(buf_half[1], 120); // round(0.5 * 40 + 0.5 * 200)
    assert_eq!(buf_half[2], 60); // round(0.5 * 20 + 0.5 * 100)

    let mut buf1 = original;
    lut.apply_to_rgba_in_place(&mut buf1, 1.0);
    assert_eq!(buf1, [0, 200, 100, 173, 0, 200, 100, 0]);

    // Clamping outside [0.0, 1.0] and NaN safety.
    let mut buf_over = original;
    lut.apply_to_rgba_in_place(&mut buf_over, 5.0);
    assert_eq!(buf_over, buf1);

    let mut buf_nan = original;
    lut.apply_to_rgba_in_place(&mut buf_nan, f32::NAN);
    assert_eq!(buf_nan, original);
}

#[test]
fn pack_rgba8_atlas_has_exact_strip_dimensions_and_coordinates() {
    let n = 4_usize;
    let mut data = Vec::with_capacity(n * n * n);
    let max_idx = (n - 1) as f32;
    for b in 0..n {
        for g in 0..n {
            for r in 0..n {
                data.push([r as f32 / max_idx, g as f32 / max_idx, b as f32 / max_idx]);
            }
        }
    }
    let lut = CubeLut3D {
        title: "Atlas Check".to_string(),
        size: n,
        domain_min: [0.0, 0.0, 0.0],
        domain_max: [1.0, 1.0, 1.0],
        data,
    };

    let (w, h, bytes) = lut.pack_rgba8_atlas();
    assert_eq!(w, (n * n) as u32);
    assert_eq!(h, n as u32);
    assert_eq!(bytes.len(), (w * h * 4) as usize);

    for b in 0..n {
        for g in 0..n {
            for r in 0..n {
                let x = b * n + r;
                let y = g;
                let offset = (y * (w as usize) + x) * 4;
                assert_eq!(bytes[offset], ((r as f32 / max_idx) * 255.0).round() as u8);
                assert_eq!(bytes[offset + 1], ((g as f32 / max_idx) * 255.0).round() as u8);
                assert_eq!(bytes[offset + 2], ((b as f32 / max_idx) * 255.0).round() as u8);
                assert_eq!(bytes[offset + 3], 255);
            }
        }
    }
}

#[test]
fn all_builtin_presets_generate_finite_unit_luts_and_noir_is_neutral() {
    assert!(CubeLutPreset::None.generate_lut().is_none());
    assert_eq!(CubeLutPreset::default(), CubeLutPreset::None);

    for preset in CubeLutPreset::ALL {
        assert!(!preset.label().is_empty());
        if preset == CubeLutPreset::None {
            continue;
        }
        let lut = preset
            .generate_lut()
            .expect("non-None preset must generate a 3D LUT");
        assert_eq!(lut.size, 17);
        assert_eq!(lut.data.len(), 17 * 17 * 17);
        assert_eq!(lut.domain_min, [0.0, 0.0, 0.0]);
        assert_eq!(lut.domain_max, [1.0, 1.0, 1.0]);

        for entry in &lut.data {
            for &ch in entry {
                assert!(ch.is_finite(), "preset {preset:?} emitted non-finite channel {ch}");
                assert!(
                    (0.0..=1.0).contains(&ch),
                    "preset {preset:?} emitted out-of-range channel {ch}"
                );
            }
            if preset == CubeLutPreset::MonochromeNoir {
                assert_eq!(entry[0], entry[1], "MonochromeNoir must keep R == G");
                assert_eq!(entry[1], entry[2], "MonochromeNoir must keep G == B");
            }
        }

        // Corners stay anchored near black and white.
        let black = lut.sample_trilinear([0.0, 0.0, 0.0]);
        let white = lut.sample_trilinear([1.0, 1.0, 1.0]);
        assert!(black.iter().all(|&v| v < 0.15), "{preset:?} black={black:?}");
        assert!(white.iter().all(|&v| v > 0.85), "{preset:?} white={white:?}");
    }
}

#[test]
fn from_file_loads_valid_file_and_rejects_oversized_file() {
    let valid_path = unique_temp_path("valid");
    let text = build_identity_cube_text(2, "Disk Identity", None);
    std::fs::write(&valid_path, text).expect("write temp .cube");
    let parsed = CubeLut3D::from_file(&valid_path).expect("from_file must succeed");
    let _ = std::fs::remove_file(&valid_path);
    assert_eq!(parsed.title, "Disk Identity");
    assert_eq!(parsed.size, 2);

    let big_path = unique_temp_path("oversized");
    let file = std::fs::File::create(&big_path).expect("create sparse oversized file");
    file.set_len(MAX_CUBE_FILE_BYTES + 1)
        .expect("set oversized length");
    drop(file);

    let err = CubeLut3D::from_file(&big_path).expect_err("oversized file must be rejected");
    let _ = std::fs::remove_file(&big_path);
    assert_eq!(
        err,
        CubeLutError::FileTooLarge {
            bytes: MAX_CUBE_FILE_BYTES + 1,
            max_bytes: MAX_CUBE_FILE_BYTES,
        }
    );
}

#[test]
fn adversarial_and_malformed_inputs_fail_cleanly() {
    // Missing size
    assert_eq!(
        CubeLut3D::parse("TITLE NoSize\n0 0 0\n"),
        Err(CubeLutError::MissingSize)
    );

    // Oversized DoS LUT_3D_SIZE
    assert_eq!(
        CubeLut3D::parse("LUT_3D_SIZE 999999\n0 0 0\n"),
        Err(CubeLutError::InvalidSize { size: 999_999 })
    );
    assert_eq!(
        CubeLut3D::parse(&format!("LUT_3D_SIZE {}\n", MAX_LUT_3D_SIZE + 1)),
        Err(CubeLutError::InvalidSize {
            size: MAX_LUT_3D_SIZE + 1,
        })
    );
    assert_eq!(
        CubeLut3D::parse("LUT_3D_SIZE 1\n0 0 0\n"),
        Err(CubeLutError::InvalidSize { size: 1 })
    );
    assert_eq!(
        CubeLut3D::parse("LUT_3D_SIZE 0\n"),
        Err(CubeLutError::InvalidSize { size: 0 })
    );

    // NaN / Inf in RGB data
    assert!(matches!(
        CubeLut3D::parse("LUT_3D_SIZE 2\nNaN 0 0\n"),
        Err(CubeLutError::MalformedLine { line: 2, .. })
    ));
    assert!(matches!(
        CubeLut3D::parse("LUT_3D_SIZE 2\ninf 0 0\n"),
        Err(CubeLutError::MalformedLine { line: 2, .. })
    ));

    // Wrong token count on RGB line
    assert!(matches!(
        CubeLut3D::parse("LUT_3D_SIZE 2\n0.1 0.2\n"),
        Err(CubeLutError::MalformedLine { line: 2, .. })
    ));
    assert!(matches!(
        CubeLut3D::parse("LUT_3D_SIZE 2\n0.1 0.2 0.3 0.4\n"),
        Err(CubeLutError::MalformedLine { line: 2, .. })
    ));

    // Mismatched entry counts (too few and too many)
    assert_eq!(
        CubeLut3D::parse("LUT_3D_SIZE 2\n0 0 0\n1 1 1\n"),
        Err(CubeLutError::EntryCountMismatch {
            expected: 8,
            found: 2,
        })
    );
    let too_many = "LUT_3D_SIZE 2\n".to_string() + &"0 0 0\n".repeat(9);
    assert_eq!(
        CubeLut3D::parse(&too_many),
        Err(CubeLutError::EntryCountMismatch {
            expected: 8,
            found: 9,
        })
    );

    // Inverted / degenerate / non-finite domains
    let mut inverted = build_identity_cube_text(2, "Bad", Some(([1.0, 0.0, 0.0], [0.0, 1.0, 1.0])));
    assert!(matches!(
        CubeLut3D::parse(&inverted),
        Err(CubeLutError::InvalidDomain(_))
    ));
    inverted = build_identity_cube_text(2, "Equal", Some(([0.5, 0.0, 0.0], [0.5, 1.0, 1.0])));
    assert!(matches!(
        CubeLut3D::parse(&inverted),
        Err(CubeLutError::InvalidDomain(_))
    ));
    assert!(matches!(
        CubeLut3D::parse("DOMAIN_MIN NaN 0 0\nLUT_3D_SIZE 2\n"),
        Err(CubeLutError::InvalidDomain(_))
    ));

    // Duplicate LUT_3D_SIZE
    assert!(matches!(
        CubeLut3D::parse("LUT_3D_SIZE 2\nLUT_3D_SIZE 2\n"),
        Err(CubeLutError::MalformedLine { line: 2, .. })
    ));

    // Huge integer overflow in LUT_3D_SIZE
    assert_eq!(
        CubeLut3D::parse("LUT_3D_SIZE 999999999999999999999999999999\n"),
        Err(CubeLutError::InvalidSize { size: usize::MAX })
    );
}
