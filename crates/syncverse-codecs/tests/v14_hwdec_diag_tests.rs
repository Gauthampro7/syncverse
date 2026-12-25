//! Integration tests for Syncverse v1.4.0 hardware decode capability diagnostics and
//! zero-allocation transfer telemetry (`syncverse_codecs::hwaccel`).

use std::path::PathBuf;
use syncverse_codecs::hwaccel::{
    probe_hwdec_capabilities, DecoderBackend, HwBackendStatus, HwTransferStats, HwdecDiagnostics,
};

#[test]
fn probe_hwdec_capabilities_includes_software_and_valid_report() {
    let diag = probe_hwdec_capabilities();

    assert_eq!(diag.platform, std::env::consts::OS);
    assert!(!diag.backends.is_empty(), "backends must never be empty");

    #[cfg(not(target_os = "linux"))]
    assert!(
        diag.render_nodes.is_empty(),
        "render_nodes must be empty on non-Linux platforms"
    );

    let software = diag
        .backends
        .iter()
        .find(|b| b.backend == DecoderBackend::Software)
        .expect("Software fallback backend must always be present");
    assert!(software.compiled_in);
    assert!(software.available);
    assert!(!software.zero_copy_capable);
    assert!(!software.detail.is_empty());

    for status in &diag.backends {
        assert!(!status.detail.is_empty(), "backend detail must be non-empty");
    }

    assert!(
        diag.backends
            .iter()
            .any(|b| b.backend == diag.recommended_backend && b.available),
        "recommended_backend must refer to an available backend"
    );

    let report = diag.format_report();
    assert!(report.contains("Hardware Decode Diagnostics"));
    assert!(report.contains(diag.platform));
    assert!(report.contains(&diag.recommended_backend.to_string()));
    assert!(report.contains("software: available"));
    for status in &diag.backends {
        assert!(report.contains(&status.backend.to_string()));
    }
}

#[test]
fn format_report_renders_linux_and_windows_diagnostics_cleanly() {
    let linux_with_nodes = HwdecDiagnostics {
        platform: "linux",
        render_nodes: vec!["/dev/dri/renderD128".to_string()],
        backends: vec![
            HwBackendStatus {
                backend: DecoderBackend::Vaapi {
                    device: PathBuf::from("/dev/dri/renderD128"),
                },
                compiled_in: true,
                available: true,
                zero_copy_capable: true,
                detail: "/dev/dri/renderD128 available".to_string(),
            },
            HwBackendStatus {
                backend: DecoderBackend::Software,
                compiled_in: true,
                available: true,
                zero_copy_capable: false,
                detail: "CPU software decoder".to_string(),
            },
        ],
        recommended_backend: DecoderBackend::Vaapi {
            device: PathBuf::from("/dev/dri/renderD128"),
        },
    };
    let report = linux_with_nodes.format_report();
    assert!(report.contains("Platform: linux"));
    assert!(report.contains("DRM Render Nodes: /dev/dri/renderD128"));
    assert!(report.contains("zero-copy=yes"));
    assert!(report.contains("/dev/dri/renderD128 available"));

    let linux_headless = HwdecDiagnostics {
        platform: "linux",
        render_nodes: Vec::new(),
        backends: vec![HwBackendStatus {
            backend: DecoderBackend::Software,
            compiled_in: true,
            available: true,
            zero_copy_capable: false,
            detail: "CPU software decoder".to_string(),
        }],
        recommended_backend: DecoderBackend::Software,
    };
    assert!(linux_headless
        .format_report()
        .contains("DRM Render Nodes: none"));

    let windows_diag = HwdecDiagnostics {
        platform: "windows",
        render_nodes: Vec::new(),
        backends: vec![HwBackendStatus {
            backend: DecoderBackend::D3d11va {
                device: PathBuf::from("default"),
            },
            compiled_in: true,
            available: true,
            zero_copy_capable: true,
            detail: "Windows D3D11VA".to_string(),
        }],
        recommended_backend: DecoderBackend::D3d11va {
            device: PathBuf::from("default"),
        },
    };
    let win_report = windows_diag.format_report();
    assert!(win_report.contains("Platform: windows"));
    assert!(!win_report.contains("DRM Render Nodes:"));
    assert!(win_report.contains("D3D11VA (default): available"));
}

#[test]
fn hw_transfer_stats_ema_peak_zero_copy_bandwidth_and_reset() {
    let mut stats = HwTransferStats::new();
    assert_eq!(stats, HwTransferStats::default());
    assert_eq!(stats.average_transfer_us(), 0);
    assert_eq!(stats.estimated_bandwidth_mbps(), 0.0);

    // First sample seeds EMA and peak directly.
    stats.record_download(1_000, 1_000_000);
    assert_eq!(stats.frames_transferred, 1);
    assert_eq!(stats.zero_copy_frames, 0);
    assert_eq!(stats.last_transfer_us, 1_000);
    assert_eq!(stats.peak_transfer_us, 1_000);
    assert_eq!(stats.average_transfer_us(), 1_000);
    assert_eq!(stats.total_bytes_transferred, 1_000_000);
    // 1_000_000 bytes * 8 / 1_000 us = 8_000 Mbps.
    assert!((stats.estimated_bandwidth_mbps() - 8_000.0).abs() < 0.1);

    // Higher sample updates peak and nudges EMA upward.
    stats.record_download(3_000, 1_000_000);
    assert_eq!(stats.frames_transferred, 2);
    assert_eq!(stats.last_transfer_us, 3_000);
    assert_eq!(stats.peak_transfer_us, 3_000);
    assert_eq!(stats.average_transfer_us(), 1_400); // 0.8 * 1000 + 0.2 * 3000

    // Zero-copy counter is independent of download stats.
    stats.record_zero_copy();
    stats.record_zero_copy();
    assert_eq!(stats.zero_copy_frames, 2);
    assert_eq!(stats.frames_transferred, 2);
    assert_eq!(stats.peak_transfer_us, 3_000);

    // Repeated steady-state samples converge EMA while preserving peak.
    for _ in 0..64 {
        stats.record_download(500, 500_000);
    }
    assert_eq!(stats.peak_transfer_us, 3_000);
    assert_eq!(stats.last_transfer_us, 500);
    assert!((stats.ema_transfer_us - 500.0).abs() < 1.0);
    assert_eq!(stats.average_transfer_us(), 500);

    // Reset restores exact zero state.
    stats.reset();
    assert_eq!(stats, HwTransferStats::new());
    assert_eq!(stats.average_transfer_us(), 0);
    assert_eq!(stats.estimated_bandwidth_mbps(), 0.0);
}

#[test]
fn hw_transfer_stats_handles_zero_elapsed_and_overflow_safely() {
    let mut zero_stats = HwTransferStats::new();
    zero_stats.record_download(0, 1024);
    assert_eq!(zero_stats.frames_transferred, 1);
    assert_eq!(zero_stats.average_transfer_us(), 0);
    assert_eq!(zero_stats.estimated_bandwidth_mbps(), 0.0);
    assert!(zero_stats.estimated_bandwidth_mbps().is_finite());

    let mut sat_stats = HwTransferStats::new();
    sat_stats.record_download(u32::MAX, u64::MAX);
    sat_stats.record_download(u32::MAX, u64::MAX);
    assert_eq!(sat_stats.total_bytes_transferred, u64::MAX);
    assert_eq!(sat_stats.peak_transfer_us, u32::MAX);
    assert!(sat_stats.ema_transfer_us.is_finite());
    assert!(sat_stats.estimated_bandwidth_mbps().is_finite());

    sat_stats.zero_copy_frames = u64::MAX;
    sat_stats.record_zero_copy();
    assert_eq!(sat_stats.zero_copy_frames, u64::MAX);
}
