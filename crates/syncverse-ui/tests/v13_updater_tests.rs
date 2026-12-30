//! Integration tests for Syncverse v1.3.0 pure-Rust SHA-256 updater verification
//! and Linux Flatpak / AppStream / AppImage packaging artifacts.

use std::path::PathBuf;
use syncverse_ui::gui::updater::{
    parse_release_json, parse_sha256sums_for_asset, sha256_bytes, sha256_hex, verify_sha256_hex,
    UpdateError,
};

#[test]
fn test_fips_180_4_sha256_nist_vectors() {
    // 1. Empty string
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(sha256_bytes(b"").len(), 32);

    // 2. "abc"
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // 3. 448-bit message (2-block padding boundary)
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    // 4. 1,000,000 repetitions of 'a'
    let million_a = vec![b'a'; 1_000_000];
    assert_eq!(
        sha256_hex(&million_a),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn test_verify_sha256_hex_success_mismatch_and_malformed() {
    let data = b"abc";
    let expected_lower = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let expected_upper = expected_lower.to_ascii_uppercase();

    // Lowercase, uppercase, and trimmed whitespace all succeed
    assert!(verify_sha256_hex(data, expected_lower).is_ok());
    assert!(verify_sha256_hex(data, &expected_upper).is_ok());
    assert!(verify_sha256_hex(data, &format!("  {expected_upper}\n")).is_ok());

    // Mismatched valid hex returns ChecksumMismatch
    let wrong_hex = "0000000000000000000000000000000000000000000000000000000000000000";
    let err = verify_sha256_hex(data, wrong_hex).unwrap_err();
    assert_eq!(
        err,
        UpdateError::ChecksumMismatch {
            expected: wrong_hex.to_string(),
            actual: expected_lower.to_string(),
        }
    );

    // Malformed hex (too short) rejected
    let short_err = verify_sha256_hex(data, "ba7816bf").unwrap_err();
    assert!(matches!(short_err, UpdateError::ChecksumMismatch { .. }));

    // Malformed hex (non-hex character 'z') rejected
    let bad_char = "za7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let char_err = verify_sha256_hex(data, bad_char).unwrap_err();
    assert!(matches!(char_err, UpdateError::ChecksumMismatch { .. }));
}

#[test]
fn test_parse_sha256sums_for_asset_formats() {
    let h1 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let h2 = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
    let h3 = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";

    let sums = format!(
        "# Syncverse v1.3.0 release checksums\n\
         \n\
         {h1}  Syncverse-x86_64.AppImage\n\
         {h2} *dist/linux/syncverse-linux-x86_64.tar.gz\n\
         {h3}  release\\win\\syncverse-setup.exe\n\
         not-a-valid-hash  ignored.bin\n"
    );

    assert_eq!(
        parse_sha256sums_for_asset(&sums, "Syncverse-x86_64.AppImage"),
        Some(h1.to_string())
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "syncverse-linux-x86_64.tar.gz"),
        Some(h2.to_ascii_lowercase())
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "syncverse-setup.exe"),
        Some(h3.to_string())
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "nonexistent.rpm"),
        None
    );
    assert_eq!(parse_sha256sums_for_asset(&sums, "ignored.bin"), None);
}

#[test]
fn test_parse_release_json_extracts_checksums_url() {
    let json = serde_json::json!({
        "tag_name": "v1.3.0",
        "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v1.3.0",
        "body": "v1.3.0 release",
        "assets": [
            {
                "name": "Syncverse-x86_64.AppImage",
                "browser_download_url": "https://github.com/Gauthampro7/syncverse/releases/download/v1.3.0/Syncverse-x86_64.AppImage"
            },
            {
                "name": "SHA256SUMS.txt",
                "browser_download_url": "https://github.com/Gauthampro7/syncverse/releases/download/v1.3.0/SHA256SUMS.txt"
            }
        ]
    });

    let info = parse_release_json("1.2.0", &json)
        .expect("valid release JSON")
        .expect("newer version");

    assert_eq!(info.latest_version, "1.3.0");
    assert_eq!(
        info.checksums_url.as_deref(),
        Some("https://github.com/Gauthampro7/syncverse/releases/download/v1.3.0/SHA256SUMS.txt")
    );
    assert_eq!(info.expected_sha256, None);

    // Case-insensitive match and rejection of disallowed hosts
    let bad_host_json = serde_json::json!({
        "tag_name": "v1.3.0",
        "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v1.3.0",
        "assets": [
            {
                "name": "sha256sums.txt",
                "browser_download_url": "https://evil.example/SHA256SUMS.txt"
            }
        ]
    });
    let info_bad = parse_release_json("1.2.0", &bad_host_json)
        .expect("valid release JSON")
        .expect("newer version");
    assert_eq!(info_bad.checksums_url, None);
}

#[test]
fn test_linux_packaging_artifacts_exist_and_are_valid() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let linux_dir = workspace_root.join("packaging").join("linux");

    let metainfo_path = linux_dir.join("com.syncverse.Syncverse.metainfo.xml");
    let flatpak_path = linux_dir.join("com.syncverse.Syncverse.yml");
    let appimage_path = linux_dir.join("build_appimage.sh");

    assert!(metainfo_path.is_file(), "metainfo.xml must exist");
    assert!(flatpak_path.is_file(), "Flatpak manifest must exist");
    assert!(appimage_path.is_file(), "build_appimage.sh must exist");

    let metainfo = std::fs::read_to_string(&metainfo_path).expect("read metainfo");
    assert!(metainfo.contains("<id>com.syncverse.Syncverse</id>"));
    assert!(metainfo.contains("<project_license>MIT</project_license>"));
    assert!(metainfo.contains("<launchable type=\"desktop-id\">com.syncverse.Syncverse.desktop</launchable>"));
    assert!(metainfo.contains("version=\"1.3.0\""));

    let flatpak = std::fs::read_to_string(&flatpak_path).expect("read flatpak manifest");
    assert!(flatpak.contains("app-id: com.syncverse.Syncverse"));
    assert!(flatpak.contains("runtime: org.freedesktop.Platform"));
    assert!(flatpak.contains("org.freedesktop.Platform.ffmpeg-full"));
    assert!(flatpak.contains("--socket=wayland"));
    assert!(flatpak.contains("--socket=pulseaudio"));
    assert!(flatpak.contains("--device=dri"));

    let appimage = std::fs::read_to_string(&appimage_path).expect("read build_appimage.sh");
    assert!(appimage.starts_with("#!/usr/bin/env bash"));
    assert!(appimage.contains("appimagetool"));
    assert!(appimage.contains("com.syncverse.Syncverse.metainfo.xml"));
}
