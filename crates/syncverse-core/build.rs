//! Build script for `syncverse-core` that embeds the Windows application icon,
//! version metadata, and Per-Monitor DPI Awareness V2 manifest into the `syncverse`
//! binary on Windows targets.
//!
//! Uses `rc.exe` (MSVC, from `PATH` or the Windows 10/11 SDK) or `windres` (GNU)
//! with zero external build-dependencies.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set by Cargo"),
    );
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.join("..").join(".."));

    let win_pkg_dir = workspace_root.join("packaging").join("windows");
    let rc_path = win_pkg_dir.join("syncverse.rc");
    let manifest_path = win_pkg_dir.join("syncverse.manifest");
    let ico_path = workspace_root.join("assets").join("syncverse.ico");

    println!("cargo:rerun-if-changed={}", rc_path.display());
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    for (label, path) in [
        ("Windows resource script", &rc_path),
        ("Windows DPI manifest", &manifest_path),
        ("Windows application icon", &ico_path),
    ] {
        if !path.is_file() {
            println!(
                "cargo:warning={label} not found at {}; skipping resource embedding",
                path.display()
            );
            return;
        }
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set by Cargo"));
    let res_path = out_dir.join("syncverse.res");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let compiled = if target_env == "msvc" {
        try_rc(&rc_path, &win_pkg_dir, &res_path) || try_windres(&rc_path, &win_pkg_dir, &res_path)
    } else if try_windres(&rc_path, &win_pkg_dir, &res_path) {
        true
    } else {
        try_rc(&rc_path, &win_pkg_dir, &res_path)
    };

    if compiled && res_path.is_file() {
        // Scope resource linking strictly to the `syncverse` binary so Windows test
        // harnesses and library targets are not polluted with duplicate/conflicting manifests.
        println!("cargo:rustc-link-arg-bin=syncverse={}", res_path.display());
    } else {
        println!(
            "cargo:warning=Neither rc.exe nor windres succeeded; skipping Windows resource embedding"
        );
    }
}

fn try_rc(rc_path: &Path, include_dir: &Path, res_path: &Path) -> bool {
    if run_rc(Path::new("rc.exe"), rc_path, include_dir, res_path) {
        return true;
    }
    if let Some(sdk_rc) = find_windows_sdk_rc() {
        return run_rc(&sdk_rc, rc_path, include_dir, res_path);
    }
    false
}

fn run_rc(rc_bin: &Path, rc_path: &Path, include_dir: &Path, res_path: &Path) -> bool {
    let status = Command::new(rc_bin)
        .current_dir(include_dir)
        .arg("/nologo")
        .arg("/I")
        .arg(include_dir)
        .arg("/fo")
        .arg(res_path)
        .arg(rc_path)
        .status();
    matches!(status, Ok(s) if s.success())
}

fn find_windows_sdk_rc() -> Option<PathBuf> {
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    let mut roots = Vec::new();
    if let Some(pf86) = env::var_os("ProgramFiles(x86)").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(pf86).join("Windows Kits").join("10").join("bin"));
    }
    if let Some(pf) = env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
    }

    for bin_root in roots {
        let Ok(entries) = fs::read_dir(&bin_root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        // Prefer the newest installed Windows SDK version first.
        versions.sort();
        versions.reverse();
        for ver_dir in versions {
            let candidate = ver_dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn try_windres(rc_path: &Path, include_dir: &Path, res_path: &Path) -> bool {
    for bin in ["windres", "x86_64-w64-mingw32-windres"] {
        let status = Command::new(bin)
            .current_dir(include_dir)
            .arg("-I")
            .arg(include_dir)
            .arg("-i")
            .arg(rc_path)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(res_path)
            .status();
        if matches!(status, Ok(s) if s.success()) {
            return true;
        }
    }
    false
}
