//! Build script for `syncverse-core` that embeds the Windows application icon,
//! version metadata, and Per-Monitor DPI Awareness V2 manifest on Windows targets.
//!
//! Uses `rc.exe` (MSVC) or `windres` (GNU) when available on `PATH` with zero
//! external build-dependencies.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let rc_path = Path::new("../../packaging/windows/syncverse.rc");
    let manifest_path = Path::new("../../packaging/windows/syncverse.manifest");

    println!("cargo:rerun-if-changed={}", rc_path.display());
    println!("cargo:rerun-if-changed={}", manifest_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if !rc_path.exists() {
        println!(
            "cargo:warning=Windows resource script not found at {}; skipping resource embedding",
            rc_path.display()
        );
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set by Cargo"));
    let res_path = out_dir.join("syncverse.res");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let compiled = if target_env == "msvc" {
        try_rc(rc_path, &res_path) || try_windres(rc_path, &res_path)
    } else if try_windres(rc_path, &res_path) {
        true
    } else {
        try_rc(rc_path, &res_path)
    };

    if compiled && res_path.exists() {
        println!("cargo:rustc-link-arg={}", res_path.display());
    } else {
        println!(
            "cargo:warning=Neither rc.exe nor windres succeeded on PATH; skipping Windows resource embedding"
        );
    }
}

fn try_rc(rc_path: &Path, res_path: &Path) -> bool {
    let status = Command::new("rc.exe")
        .arg("/nologo")
        .arg("/fo")
        .arg(res_path)
        .arg(rc_path)
        .status();
    matches!(status, Ok(s) if s.success())
}

fn try_windres(rc_path: &Path, res_path: &Path) -> bool {
    let status = Command::new("windres")
        .arg("-i")
        .arg(rc_path)
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(res_path)
        .status();
    matches!(status, Ok(s) if s.success())
}
