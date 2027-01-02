//! Opt-in VA-API hardware video decode with transparent software fallback.
//!
//! # What this is (and is not)
//!
//! This module implements **hardware decode with CPU readback**. The GPU decodes the bitstream
//! into VA surfaces; every decoded frame is then copied back to system memory
//! (`av_hwframe_transfer_data`, `NV12` for 8-bit and `P010` for 10-bit content) and fed into the
//! *existing* software conversion paths (`swscale` to YUV420p / RGBA). It is **not** GPU
//! zero-copy: uploading VA surfaces straight to a `wgpu` texture is explicitly out of scope.
//! The saving is the (dominant) entropy-decode / motion-compensation / loop-filter CPU work, not
//! the final colour conversion.
//!
//! # Policy
//!
//! [`HwdecPolicy`] is `off` (default), `auto` or `vaapi`. Resolution order in
//! [`HwdecConfig::resolve`]: explicit flag value, then `SYNCVERSE_HWDEC`, then `off`.
//! `SYNCVERSE_HWDEC_DEVICE` overrides the DRM render node (otherwise `/dev/dri/renderD*` are
//! probed in order). `auto` and `vaapi` decode identically; they differ only in intent:
//! [`HwdecPolicy::is_explicit`] lets the UI surface a fallback as a warning for `vaapi` and keep it
//! quiet for `auto`.
//!
//! # Fallback
//!
//! Any failure (no device, codec without a VA-API config, driver rejects the profile, `get_format`
//! offers no VA-API surface format, frame transfer error, repeated consecutive decode errors)
//! rebuilds a software decoder and records a typed [`HwFallbackReason`]. When the failure is
//! detected during format negotiation (before the first hardware frame), packets already
//! submitted are replayed into the software decoder so no leading frames are lost.
//!
//! # Ownership
//!
//! [`HwDeviceContext`] owns an `AVBufferRef` to the VA-API device and unrefs it on `Drop`.
//! `AVCodecContext` takes its own reference, so the device outlives the codec context.

use crate::frame::{PlanarPixelFormat, VideoFramePlanar};
use ffmpeg_next as ffmpeg;
use std::ffi::CString;
use std::fmt;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use thiserror::Error;

/// Environment variable selecting the hardware decode policy (`off|auto|vaapi|d3d11va|vulkan|cuda`).
pub const ENV_HWDEC: &str = "SYNCVERSE_HWDEC";
/// Environment variable overriding the VA-API DRM render node path.
pub const ENV_HWDEC_DEVICE: &str = "SYNCVERSE_HWDEC_DEVICE";

/// Hardware decode policy requested by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwdecPolicy {
    /// Software decode only (default in v0.5.0).
    #[default]
    Off,
    /// Try platform-preferred hardware backends (VA-API/Vulkan/CUDA on Linux,
    /// D3D11VA/Vulkan/CUDA on Windows); silently use software when unavailable.
    Auto,
    /// User explicitly asked for VA-API; fall back to software but report it loudly.
    Vaapi,
    /// User explicitly asked for Windows D3D11VA; fall back to software but report it loudly.
    D3d11va,
    /// User explicitly asked for Vulkan Video; fall back to platform HW/software when unavailable.
    Vulkan,
    /// User explicitly asked for NVIDIA CUDA / NVDEC; fall back to platform HW/software when unavailable.
    Cuda,
}

impl HwdecPolicy {
    /// Parses `off|auto|vaapi|d3d11va|vulkan|cuda|nvdec` (ASCII case-insensitive, surrounding whitespace ignored).
    ///
    /// # Errors
    /// [`HwdecPolicyError::Unknown`] for any other value.
    pub fn parse(value: &str) -> Result<Self, HwdecPolicyError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "no" | "0" | "false" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "vaapi" | "va-api" => Ok(Self::Vaapi),
            "d3d11va" | "d3d11" => Ok(Self::D3d11va),
            "vulkan" | "vk" => Ok(Self::Vulkan),
            "cuda" | "nvdec" => Ok(Self::Cuda),
            _ => Err(HwdecPolicyError::Unknown {
                value: value.to_string(),
            }),
        }
    }

    /// Returns `true` when hardware decode should be attempted.
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    /// Returns `true` when the user explicitly demanded a hardware backend (`vaapi`, `d3d11va`, `vulkan`, or `cuda`).
    pub fn is_explicit(self) -> bool {
        matches!(
            self,
            Self::Vaapi | Self::D3d11va | Self::Vulkan | Self::Cuda
        )
    }

    /// Canonical lowercase name (`off`, `auto`, `vaapi`, `d3d11va`, `vulkan`, `cuda`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::D3d11va => "d3d11va",
            Self::Vulkan => "vulkan",
            Self::Cuda => "cuda",
        }
    }
}

impl std::str::FromStr for HwdecPolicy {
    type Err = HwdecPolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for HwdecPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error parsing a hardware decode policy string.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum HwdecPolicyError {
    /// The value is not one of `off`, `auto`, `vaapi`, `d3d11va`, `vulkan`, `cuda`, or `nvdec`.
    #[error("unknown hwdec policy '{value}' (expected off, auto, vaapi, d3d11va, vulkan or cuda)")]
    Unknown {
        /// The rejected input.
        value: String,
    },
}

/// Hardware decode configuration: policy plus optional device override.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HwdecConfig {
    /// Requested policy.
    pub policy: HwdecPolicy,
    /// Explicit DRM render node (e.g. `/dev/dri/renderD128`); `None` probes `/dev/dri/renderD*`.
    pub device: Option<PathBuf>,
}

impl HwdecConfig {
    /// Creates a configuration with `policy` and no device override.
    pub fn new(policy: HwdecPolicy) -> Self {
        Self {
            policy,
            device: None,
        }
    }

    /// Returns a copy with an explicit device path.
    pub fn with_device(mut self, device: impl Into<PathBuf>) -> Self {
        self.device = Some(device.into());
        self
    }

    /// Pure resolution of flag / environment values.
    ///
    /// Precedence for the policy: `flag` (CLI or settings toggle) > `env_policy`
    /// (`SYNCVERSE_HWDEC`) > `off`. The device comes from `env_device` when non-empty.
    ///
    /// # Errors
    /// [`HwdecPolicyError`] when the *selected* source is not a valid policy; a garbage env value
    /// shadowed by a valid flag is ignored.
    pub fn resolve(
        flag: Option<&str>,
        env_policy: Option<&str>,
        env_device: Option<&str>,
    ) -> Result<Self, HwdecPolicyError> {
        let policy = match (flag, env_policy) {
            (Some(f), _) => HwdecPolicy::parse(f)?,
            (None, Some(e)) if !e.trim().is_empty() => HwdecPolicy::parse(e)?,
            _ => HwdecPolicy::Off,
        };
        let device = env_device
            .filter(|d| !d.trim().is_empty())
            .map(PathBuf::from);
        Ok(Self { policy, device })
    }

    /// Resolves from the process environment ([`ENV_HWDEC`], [`ENV_HWDEC_DEVICE`]) and `flag`.
    ///
    /// # Errors
    /// See [`HwdecConfig::resolve`].
    pub fn from_env(flag: Option<&str>) -> Result<Self, HwdecPolicyError> {
        let p = std::env::var(ENV_HWDEC).ok();
        let d = std::env::var(ENV_HWDEC_DEVICE).ok();
        Self::resolve(flag, p.as_deref(), d.as_deref())
    }
}

/// Hardware decode backend family across desktop platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwAccelBackend {
    /// Linux Video Acceleration API (VA-API) over DRM render nodes (`/dev/dri/renderD*`).
    VaApi,
    /// Cross-platform Vulkan Video hardware decoding.
    Vulkan,
    /// Windows Direct3D 11 Video Acceleration (D3D11VA).
    D3d11va,
    /// NVIDIA CUDA / NVDEC hardware decoding.
    Cuda,
    /// macOS Apple VideoToolbox hardware decoding.
    VideoToolbox,
    /// CPU software decoding fallback (always available).
    Software,
}

impl HwAccelBackend {
    /// Canonical lowercase identifier for this backend.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VaApi => "vaapi",
            Self::Vulkan => "vulkan",
            Self::D3d11va => "d3d11va",
            Self::Cuda => "cuda",
            Self::VideoToolbox => "videotoolbox",
            Self::Software => "software",
        }
    }

    /// Human-readable label for UI / diagnostics.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::VaApi => "VA-API",
            Self::Vulkan => "Vulkan Video",
            Self::D3d11va => "D3D11VA",
            Self::Cuda => "CUDA / NVDEC",
            Self::VideoToolbox => "VideoToolbox",
            Self::Software => "Software",
        }
    }

    /// Returns `true` for GPU hardware decode backends, `false` for [`Self::Software`].
    pub fn is_hardware(self) -> bool {
        self != Self::Software
    }

    /// Returns the preferred backend probe order for a given target OS identifier
    /// (matching `std::env::consts::OS`, e.g. `"linux"`, `"windows"`, `"macos"`).
    ///
    /// [`HwAccelBackend::Software`] is always the final fallback entry.
    pub fn preference_order_for_os(target_os: &str) -> &'static [Self] {
        match target_os {
            "linux" => &[Self::VaApi, Self::Vulkan, Self::Cuda, Self::Software],
            "windows" => &[Self::D3d11va, Self::Vulkan, Self::Cuda, Self::Software],
            "macos" => &[Self::VideoToolbox, Self::Vulkan, Self::Software],
            _ => &[Self::Vulkan, Self::Software],
        }
    }

    /// Returns the preferred backend probe order for the current host OS.
    pub fn platform_preference_order() -> &'static [Self] {
        Self::preference_order_for_os(std::env::consts::OS)
    }

    /// Maps this backend to its corresponding FFmpeg `AVHWDeviceType`, if hardware-backed.
    pub(crate) fn ffmpeg_device_type(self) -> Option<ffmpeg::ffi::AVHWDeviceType> {
        use ffmpeg::ffi::AVHWDeviceType as T;
        match self {
            Self::VaApi => Some(T::AV_HWDEVICE_TYPE_VAAPI),
            Self::Vulkan => Some(T::AV_HWDEVICE_TYPE_VULKAN),
            Self::D3d11va => Some(T::AV_HWDEVICE_TYPE_D3D11VA),
            Self::Cuda => Some(T::AV_HWDEVICE_TYPE_CUDA),
            Self::VideoToolbox => Some(T::AV_HWDEVICE_TYPE_VIDEOTOOLBOX),
            Self::Software => None,
        }
    }

    /// Maps this backend to its corresponding FFmpeg hardware surface `AVPixelFormat`, if supported
    /// by Syncverse's hardware readback pipeline.
    pub(crate) fn ffmpeg_pixel_format(self) -> Option<ffmpeg::ffi::AVPixelFormat> {
        use ffmpeg::ffi::AVPixelFormat as P;
        match self {
            Self::VaApi => Some(P::AV_PIX_FMT_VAAPI),
            Self::Vulkan => Some(P::AV_PIX_FMT_VULKAN),
            Self::D3d11va => Some(P::AV_PIX_FMT_D3D11),
            Self::Cuda => Some(P::AV_PIX_FMT_CUDA),
            _ => None,
        }
    }
}

impl fmt::Display for HwAccelBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Result of probing a single hardware decode backend on the current system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwAccelProbeResult {
    /// The backend that was probed.
    pub backend: HwAccelBackend,
    /// `true` when the backend was detected as usable on this machine.
    pub available: bool,
    /// Primary OS device path associated with the backend (e.g. `/dev/dri/renderD128`), if any.
    pub device_path: Option<PathBuf>,
    /// Human-readable probe status or diagnostic reason when unavailable.
    pub detail: String,
}

/// Discovers Linux DRM render nodes (`renderD<number>`) inside `dir`, sorted numerically by
/// render node index (e.g. `renderD128`, `renderD129`, ..., `renderD1000`).
///
/// Ignores non-`renderD` files (such as `card0` or `controlD64`), malformed suffixes, and
/// subdirectories. Returns an empty `Vec` if `dir` does not exist or cannot be read.
pub fn discover_drm_render_nodes_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            // Skip directories (DRM render nodes are character devices, or regular files in tests).
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                return None;
            }
            let name = entry.file_name();
            let name_str = name.to_str()?;
            let suffix = name_str.strip_prefix("renderD")?;
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let index: u32 = suffix.parse().ok()?;
            Some((index, entry.path()))
        })
        .collect();
    nodes.sort_by(|(idx_a, path_a), (idx_b, path_b)| {
        idx_a.cmp(idx_b).then_with(|| path_a.cmp(path_b))
    });
    nodes.into_iter().map(|(_, path)| path).collect()
}

/// Discovers Linux DRM render nodes under `/dev/dri/renderD*` in numerically sorted order.
///
/// On hybrid-GPU laptops (e.g. Intel iGPU on `renderD128` + AMD/NVIDIA dGPU on `renderD129`),
/// this enumerates every render node deterministically so callers can fall through to the first
/// working VA-API device.
pub fn discover_drm_render_nodes() -> Vec<PathBuf> {
    discover_drm_render_nodes_in(Path::new("/dev/dri"))
}

/// Returns the ordered list of candidate DRM render nodes to attempt for VA-API decoding.
///
/// When `explicit_device` is `Some`, only that user-specified render node is returned.
/// When `None`, returns all discovered `/dev/dri/renderD*` nodes sorted numerically so
/// hybrid-GPU systems can iterate remaining nodes if `renderD128` rejects a profile or context.
pub fn candidate_drm_render_nodes(explicit_device: Option<&Path>) -> Vec<PathBuf> {
    match explicit_device {
        Some(path) => vec![path.to_path_buf()],
        None => discover_drm_render_nodes(),
    }
}

/// Returns `true` if the linked FFmpeg build includes `hw_type` in its hardware device table.
fn ffmpeg_has_hwdevice_type(target: ffmpeg::ffi::AVHWDeviceType) -> bool {
    let mut cur = ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE;
    loop {
        // SAFETY: `av_hwdevice_iterate_types` iterates a static FFmpeg table and terminates by
        // returning `AV_HWDEVICE_TYPE_NONE`.
        cur = unsafe { ffmpeg::ffi::av_hwdevice_iterate_types(cur) };
        if cur == ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE {
            return false;
        }
        if cur == target {
            return true;
        }
    }
}

/// Safely probes VA-API availability against DRM render nodes discovered inside `dir`.
///
/// Never panics in headless or CI environments; returns `available: false` with a diagnostic
/// message when no render nodes exist or none can be opened as a VA-API device.
pub fn probe_vaapi_in_dir(dir: &Path) -> HwAccelProbeResult {
    let nodes = discover_drm_render_nodes_in(dir);
    if nodes.is_empty() {
        return HwAccelProbeResult {
            backend: HwAccelBackend::VaApi,
            available: false,
            device_path: None,
            detail: format!("no renderD* nodes found in {}", dir.display()),
        };
    }

    if !ffmpeg_has_hwdevice_type(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI) {
        return HwAccelProbeResult {
            backend: HwAccelBackend::VaApi,
            available: false,
            device_path: nodes.first().cloned(),
            detail: "FFmpeg build does not include VA-API support".to_string(),
        };
    }

    let mut last_err: Option<HwFallbackReason> = None;
    for node in &nodes {
        match HwDeviceContext::open_path(node) {
            Ok(ctx) => {
                let path = ctx.path().to_path_buf();
                return HwAccelProbeResult {
                    backend: HwAccelBackend::VaApi,
                    available: true,
                    device_path: Some(path.clone()),
                    detail: format!("VA-API device ready on {}", path.display()),
                };
            }
            Err(err) => last_err = Some(err),
        }
    }

    HwAccelProbeResult {
        backend: HwAccelBackend::VaApi,
        available: false,
        device_path: nodes.first().cloned(),
        detail: last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no VA-API device could be opened".to_string()),
    }
}

/// Probes available hardware and software video decode backends on this host in platform
/// preference order.
///
/// Probing is safe and non-panicking in headless, container, and CI environments.
/// [`HwAccelBackend::Software`] is always included at the end with `available: true`.
pub fn probe_available_backends() -> Vec<HwAccelProbeResult> {
    let mut results = Vec::new();
    for &backend in HwAccelBackend::platform_preference_order() {
        let probe = match backend {
            HwAccelBackend::VaApi => probe_vaapi_in_dir(Path::new("/dev/dri")),
            HwAccelBackend::Software => HwAccelProbeResult {
                backend: HwAccelBackend::Software,
                available: true,
                device_path: None,
                detail: "CPU software decoder (always available)".to_string(),
            },
            HwAccelBackend::Vulkan => {
                let compiled = backend
                    .ffmpeg_device_type()
                    .map(ffmpeg_has_hwdevice_type)
                    .unwrap_or(false);
                let has_device = if cfg!(target_os = "linux") {
                    !discover_drm_render_nodes().is_empty()
                } else {
                    true
                };
                let available = compiled && has_device;
                let device_path = if cfg!(target_os = "linux") {
                    discover_drm_render_nodes().into_iter().next()
                } else {
                    None
                };
                let detail = if available {
                    "FFmpeg Vulkan Video backend available".to_string()
                } else if !compiled {
                    "FFmpeg build does not include Vulkan Video support".to_string()
                } else {
                    "no DRM render device found for Vulkan Video".to_string()
                };
                HwAccelProbeResult {
                    backend,
                    available,
                    device_path,
                    detail,
                }
            }
            HwAccelBackend::Cuda => {
                let compiled = backend
                    .ffmpeg_device_type()
                    .map(ffmpeg_has_hwdevice_type)
                    .unwrap_or(false);
                let (has_device, device_path) = if cfg!(target_os = "linux") {
                    let ctl = Path::new("/dev/nvidiactl");
                    if ctl.exists() {
                        (true, Some(ctl.to_path_buf()))
                    } else {
                        (false, None)
                    }
                } else {
                    (compiled, None)
                };
                let available = compiled && has_device;
                let detail = if available {
                    "NVIDIA CUDA/NVDEC backend detected".to_string()
                } else if !compiled {
                    "FFmpeg build does not include CUDA support".to_string()
                } else {
                    "no NVIDIA device node (/dev/nvidiactl) detected".to_string()
                };
                HwAccelProbeResult {
                    backend,
                    available,
                    device_path,
                    detail,
                }
            }
            HwAccelBackend::D3d11va => {
                let compiled = cfg!(target_os = "windows")
                    && backend
                        .ffmpeg_device_type()
                        .map(ffmpeg_has_hwdevice_type)
                        .unwrap_or(false);
                if compiled {
                    match HwDeviceContext::open_d3d11va(None) {
                        Ok(_) => HwAccelProbeResult {
                            backend,
                            available: true,
                            device_path: None,
                            detail: "Windows D3D11VA device ready".to_string(),
                        },
                        Err(err) => HwAccelProbeResult {
                            backend,
                            available: false,
                            device_path: None,
                            detail: err.to_string(),
                        },
                    }
                } else {
                    HwAccelProbeResult {
                        backend,
                        available: false,
                        device_path: None,
                        detail: "D3D11VA unavailable on this platform or FFmpeg build".to_string(),
                    }
                }
            }
            HwAccelBackend::VideoToolbox => {
                let available = cfg!(target_os = "macos")
                    && backend
                        .ffmpeg_device_type()
                        .map(ffmpeg_has_hwdevice_type)
                        .unwrap_or(false);
                let detail = if available {
                    "macOS VideoToolbox backend available".to_string()
                } else {
                    "VideoToolbox unavailable on this platform or FFmpeg build".to_string()
                };
                HwAccelProbeResult {
                    backend,
                    available,
                    device_path: None,
                    detail,
                }
            }
        };
        results.push(probe);
    }
    results
}

/// Selects the highest-priority available backend from a probe list, falling back to
/// [`HwAccelBackend::Software`] when no hardware backend is usable.
pub fn preferred_available_backend(results: &[HwAccelProbeResult]) -> HwAccelBackend {
    results
        .iter()
        .find(|r| r.available)
        .map(|r| r.backend)
        .unwrap_or(HwAccelBackend::Software)
}

/// Decoder backend currently producing frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecoderBackend {
    /// FFmpeg software decoder (frame-threaded).
    Software,
    /// Linux VA-API hardware decode with CPU readback.
    Vaapi {
        /// DRM render node the device was opened on.
        device: PathBuf,
    },
    /// Windows Direct3D 11 Video Acceleration (D3D11VA) hardware decode with CPU readback.
    D3d11va {
        /// D3D11 adapter identifier or `"default"` when auto-selected.
        device: PathBuf,
    },
    /// Cross-platform Vulkan Video hardware decode with CPU readback.
    Vulkan {
        /// Vulkan device identifier or `"default"` when auto-selected.
        device: PathBuf,
    },
    /// NVIDIA CUDA / NVDEC hardware decode with CPU readback.
    Cuda {
        /// CUDA GPU ordinal/identifier or `"default"` when auto-selected.
        device: PathBuf,
    },
}

impl DecoderBackend {
    /// Returns `true` for hardware-accelerated backends (`Vaapi`, `D3d11va`, `Vulkan`, `Cuda`).
    pub fn is_hardware(&self) -> bool {
        matches!(
            self,
            Self::Vaapi { .. } | Self::D3d11va { .. } | Self::Vulkan { .. } | Self::Cuda { .. }
        )
    }

    /// Short label for UI / media info, e.g. `"VA-API"`, `"D3D11VA"`, `"Vulkan"`, `"CUDA"`, or `"software"`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Vaapi { .. } => "VA-API",
            Self::D3d11va { .. } => "D3D11VA",
            Self::Vulkan { .. } => "Vulkan",
            Self::Cuda { .. } => "CUDA",
        }
    }
}

impl fmt::Display for DecoderBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Software => f.write_str("software"),
            Self::Vaapi { device } => write!(f, "VA-API ({})", device.display()),
            Self::D3d11va { device } => write!(f, "D3D11VA ({})", device.display()),
            Self::Vulkan { device } => write!(f, "Vulkan ({})", device.display()),
            Self::Cuda { device } => write!(f, "CUDA ({})", device.display()),
        }
    }
}

/// Diagnostic availability status for a single [`DecoderBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwBackendStatus {
    /// The decoder backend this status describes.
    pub backend: DecoderBackend,
    /// `true` if support for this backend is compiled into the linked FFmpeg build.
    pub compiled_in: bool,
    /// `true` if this backend was detected as usable on the current host.
    pub available: bool,
    /// Readiness indicator for direct GPU zero-copy import (e.g. VA-API DMA-BUF, Vulkan Video,
    /// or D3D11VA shared handle).
    pub zero_copy_capable: bool,
    /// Concise human-readable status or reason why the backend is unavailable.
    pub detail: String,
}

/// Aggregated hardware decode capability diagnostics for the current host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwdecDiagnostics {
    /// Host operating system identifier (matches `std::env::consts::OS`).
    pub platform: &'static str,
    /// Discovered Linux DRM render nodes (`/dev/dri/renderD*`); empty on non-Linux platforms.
    pub render_nodes: Vec<String>,
    /// Per-backend capability probe results in platform preference order.
    pub backends: Vec<HwBackendStatus>,
    /// Highest-priority available backend (always falls back to [`DecoderBackend::Software`]).
    pub recommended_backend: DecoderBackend,
}

impl HwdecDiagnostics {
    /// Formats a crisp multi-line diagnostic report suitable for `syncverse --diagnose`.
    pub fn format_report(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let _ = writeln!(out, "Hardware Decode Diagnostics");
        let _ = writeln!(out, "Platform: {}", self.platform);
        if self.platform == "linux" {
            if self.render_nodes.is_empty() {
                let _ = writeln!(out, "DRM Render Nodes: none");
            } else {
                let _ = writeln!(out, "DRM Render Nodes: {}", self.render_nodes.join(", "));
            }
        }
        let _ = writeln!(out, "Recommended Backend: {}", self.recommended_backend);
        let _ = writeln!(out, "Backends:");
        for status in &self.backends {
            let avail = if status.available {
                "available"
            } else {
                "unavailable"
            };
            let compiled = if status.compiled_in { "yes" } else { "no" };
            let zero_copy = if status.zero_copy_capable {
                "yes"
            } else {
                "no"
            };
            let _ = writeln!(
                out,
                "  - {}: {} [compiled={}, zero-copy={}] - {}",
                status.backend, avail, compiled, zero_copy, status.detail
            );
        }
        out
    }
}

/// Performs a fast, non-blocking, panic-free probe of hardware decode capabilities on the current
/// host.
///
/// Inspects compiled FFmpeg hardware device types via `av_hwdevice_iterate_types`, discovers
/// `/dev/dri/renderD*` nodes on Linux, and checks platform availability safely in headless or CI
/// environments. [`DecoderBackend::Software`] is always included and marked `available: true`.
pub fn probe_hwdec_capabilities() -> HwdecDiagnostics {
    let platform = std::env::consts::OS;
    let render_nodes: Vec<String> = if cfg!(target_os = "linux") {
        discover_drm_render_nodes()
            .into_iter()
            .map(|p| p.display().to_string())
            .collect()
    } else {
        Vec::new()
    };

    let probe_results = probe_available_backends();
    let mut backends = Vec::with_capacity(probe_results.len());
    for probe in probe_results {
        let compiled_in = match probe.backend {
            HwAccelBackend::Software => true,
            other => other
                .ffmpeg_device_type()
                .map(ffmpeg_has_hwdevice_type)
                .unwrap_or(false),
        };
        let (backend, zero_copy_capable) = match probe.backend {
            HwAccelBackend::VaApi => (
                DecoderBackend::Vaapi {
                    device: probe
                        .device_path
                        .unwrap_or_else(|| PathBuf::from("auto")),
                },
                probe.available && cfg!(target_os = "linux"),
            ),
            HwAccelBackend::Vulkan => (
                DecoderBackend::Vulkan {
                    device: probe
                        .device_path
                        .unwrap_or_else(|| PathBuf::from("default")),
                },
                probe.available,
            ),
            HwAccelBackend::D3d11va => (
                DecoderBackend::D3d11va {
                    device: probe
                        .device_path
                        .unwrap_or_else(|| PathBuf::from("default")),
                },
                probe.available && cfg!(target_os = "windows"),
            ),
            HwAccelBackend::Cuda => (
                DecoderBackend::Cuda {
                    device: probe
                        .device_path
                        .unwrap_or_else(|| PathBuf::from("default")),
                },
                false,
            ),
            HwAccelBackend::Software => (DecoderBackend::Software, false),
            // `DecoderBackend` has no VideoToolbox variant yet.
            HwAccelBackend::VideoToolbox => continue,
        };
        backends.push(HwBackendStatus {
            backend,
            compiled_in,
            available: probe.available,
            zero_copy_capable,
            detail: probe.detail,
        });
    }

    if !backends
        .iter()
        .any(|status| status.backend == DecoderBackend::Software)
    {
        backends.push(HwBackendStatus {
            backend: DecoderBackend::Software,
            compiled_in: true,
            available: true,
            zero_copy_capable: false,
            detail: "CPU software decoder (always available)".to_string(),
        });
    }

    let recommended_backend = backends
        .iter()
        .find(|status| status.available)
        .map(|status| status.backend.clone())
        .unwrap_or(DecoderBackend::Software);

    HwdecDiagnostics {
        platform,
        render_nodes,
        backends,
        recommended_backend,
    }
}

/// Exponential moving average smoothing factor for [`HwTransferStats`].
const HW_TRANSFER_EMA_ALPHA: f32 = 0.2;

/// Zero-allocation inline telemetry tracker for hardware-to-system frame transfers.
///
/// Tracks CPU readback latency (last, EMA, peak), transferred byte volume, and zero-copy frame
/// counts without performing any heap allocations on the hot recording path.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HwTransferStats {
    /// Total number of frames downloaded from GPU surfaces to system memory.
    pub frames_transferred: u64,
    /// Total number of frames delivered via a zero-copy GPU import path.
    pub zero_copy_frames: u64,
    /// Latency of the most recent download transfer in microseconds.
    pub last_transfer_us: u32,
    /// Exponential moving average of download transfer latency in microseconds.
    pub ema_transfer_us: f32,
    /// Peak observed download transfer latency in microseconds.
    pub peak_transfer_us: u32,
    /// Cumulative bytes transferred from hardware surfaces to system memory.
    pub total_bytes_transferred: u64,
}

impl HwTransferStats {
    /// Creates a zero-initialized transfer statistics tracker.
    pub const fn new() -> Self {
        Self {
            frames_transferred: 0,
            zero_copy_frames: 0,
            last_transfer_us: 0,
            ema_transfer_us: 0.0,
            peak_transfer_us: 0,
            total_bytes_transferred: 0,
        }
    }

    /// Records a hardware-to-system memory download taking `elapsed_us` microseconds and copying
    /// `bytes` bytes.
    #[inline]
    pub fn record_download(&mut self, elapsed_us: u32, bytes: u64) {
        self.frames_transferred = self.frames_transferred.saturating_add(1);
        self.last_transfer_us = elapsed_us;
        let sample = elapsed_us as f32;
        if self.frames_transferred == 1 {
            self.ema_transfer_us = sample;
        } else {
            self.ema_transfer_us =
                self.ema_transfer_us * (1.0 - HW_TRANSFER_EMA_ALPHA) + sample * HW_TRANSFER_EMA_ALPHA;
        }
        if elapsed_us > self.peak_transfer_us {
            self.peak_transfer_us = elapsed_us;
        }
        self.total_bytes_transferred = self.total_bytes_transferred.saturating_add(bytes);
    }

    /// Records a single frame delivered via a zero-copy GPU path (no CPU readback).
    #[inline]
    pub fn record_zero_copy(&mut self) {
        self.zero_copy_frames = self.zero_copy_frames.saturating_add(1);
    }

    /// Returns the rounded EMA transfer latency in microseconds (`0` if no downloads recorded).
    #[inline]
    pub fn average_transfer_us(&self) -> u32 {
        if self.frames_transferred == 0 || !self.ema_transfer_us.is_finite() {
            return 0;
        }
        self.ema_transfer_us.round().clamp(0.0, u32::MAX as f32) as u32
    }

    /// Returns the estimated download bandwidth in megabits per second (Mbps), derived from
    /// average frame size and EMA transfer latency. Returns `0.0` when no downloads or only
    /// zero-microsecond samples have been recorded.
    #[inline]
    pub fn estimated_bandwidth_mbps(&self) -> f32 {
        if self.frames_transferred == 0
            || !self.ema_transfer_us.is_finite()
            || self.ema_transfer_us <= 0.0
        {
            return 0.0;
        }
        let avg_bytes_per_frame = self.total_bytes_transferred as f64 / self.frames_transferred as f64;
        // (bytes * 8 bits/byte) / (elapsed_us * 1e-6 s) / 1e6 bits/Mbit = (bytes * 8) / elapsed_us
        let mbps = (avg_bytes_per_frame * 8.0) / self.ema_transfer_us as f64;
        if mbps.is_finite() && mbps >= 0.0 {
            mbps as f32
        } else {
            0.0
        }
    }

    /// Resets all counters and latency statistics back to zero.
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// Why a requested hardware decode session ended up (or switched to) software decode.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum HwFallbackReason {
    /// The hardware device could not be opened (missing node/adapter, no permission, no driver).
    #[error("hardware decode device {} could not be opened (ffmpeg error {code})", device.display())]
    DeviceOpenFailed {
        /// Device path or adapter tried last (`"auto"` / `"default"` when auto-probed).
        device: PathBuf,
        /// Negative FFmpeg/`errno` style error code.
        code: i32,
    },
    /// FFmpeg's decoder for this codec has no compatible device-context hardware configuration.
    #[error("codec {codec} has no hardware decoder for the selected backend")]
    CodecUnsupported {
        /// Codec name.
        codec: String,
    },
    /// The driver rejected the stream profile / level / bit depth (e.g. AV1 on older GPUs).
    #[error("hardware driver does not support this stream profile")]
    ProfileUnsupported,
    /// `get_format` was offered no compatible hardware surface format at all.
    #[error("decoder offered no compatible hardware pixel format")]
    NoHwPixelFormat,
    /// Opening the codec context with the hardware device attached failed.
    #[error("opening the hardware codec context failed (ffmpeg error {code})")]
    ContextOpenFailed {
        /// FFmpeg error code (0 when unavailable).
        code: i32,
    },
    /// `av_hwframe_transfer_data` failed for a decoded surface.
    #[error("hardware frame transfer to system memory failed (ffmpeg error {code})")]
    TransferFailed {
        /// FFmpeg error code.
        code: i32,
    },
    /// Too many consecutive decode errors while on the hardware path.
    #[error("{count} consecutive hardware decode errors")]
    ConsecutiveDecodeErrors {
        /// Number of consecutive errors seen.
        count: u32,
    },
}

/// Consecutive decode errors tolerated on the hardware path before falling back.
pub const MAX_CONSECUTIVE_HW_ERRORS: u32 = 8;

/// RAII owner of a hardware `AVHWDeviceContext` reference (VA-API on Linux, D3D11VA on Windows).
///
/// Dropping unrefs the underlying `AVBufferRef`. Codec contexts take their own reference, so a
/// decoder keeps working even if this wrapper is dropped first.
pub struct HwDeviceContext {
    buf: *mut ffmpeg::ffi::AVBufferRef,
    path: PathBuf,
    backend: HwAccelBackend,
}

// SAFETY: `AVBufferRef` reference counting is atomic and this wrapper never mutates the
// referenced `AVHWDeviceContext`; the raw pointer is only passed to `av_buffer_ref` /
// `av_buffer_unref`, which are thread-safe on a buffer whose refcount we own.
unsafe impl Send for HwDeviceContext {}
// SAFETY: see `Send`; `&HwDeviceContext` only permits `av_buffer_ref`, which is atomic.
unsafe impl Sync for HwDeviceContext {}

impl fmt::Debug for HwDeviceContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HwDeviceContext")
            .field("backend", &self.backend)
            .field("path", &self.path)
            .finish()
    }
}

impl HwDeviceContext {
    /// Opens a VA-API device. With `device == None`, `/dev/dri/renderD*` nodes are tried in
    /// sorted order and the first that opens wins.
    ///
    /// # Errors
    /// [`HwFallbackReason::DeviceOpenFailed`] if no node could be opened.
    pub fn open(device: Option<&Path>) -> Result<Self, HwFallbackReason> {
        if let Some(p) = device {
            return Self::open_path(p);
        }
        let nodes = discover_drm_render_nodes();
        let mut last = HwFallbackReason::DeviceOpenFailed {
            device: PathBuf::from("auto"),
            code: -19, // -ENODEV: no render node present
        };
        for node in nodes {
            match Self::open_path(&node) {
                Ok(ctx) => return Ok(ctx),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Opens a VA-API device on the specific DRM render node `path`.
    ///
    /// # Errors
    /// [`HwFallbackReason::DeviceOpenFailed`] if the render node could not be opened.
    pub fn open_path(path: &Path) -> Result<Self, HwFallbackReason> {
        let fail = |code: i32| HwFallbackReason::DeviceOpenFailed {
            device: path.to_path_buf(),
            code,
        };
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| fail(-22))?;
        let mut buf: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
        // SAFETY: `buf` is a valid out-pointer; `c_path` is a NUL-terminated string that outlives
        // the call; the options dictionary is NULL (allowed); flags are 0.
        let ret = unsafe {
            ffmpeg::ffi::av_hwdevice_ctx_create(
                &mut buf,
                ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                c_path.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ret < 0 || buf.is_null() {
            return Err(fail(if ret < 0 { ret } else { -12 }));
        }
        Ok(Self {
            buf,
            path: path.to_path_buf(),
            backend: HwAccelBackend::VaApi,
        })
    }

    /// Opens a generic FFmpeg hardware device context (`D3D11VA`, `Vulkan`, `CUDA`) via
    /// `av_hwdevice_ctx_create`.
    fn open_device_type(
        backend: HwAccelBackend,
        device_type: ffmpeg::ffi::AVHWDeviceType,
        device: Option<&Path>,
    ) -> Result<Self, HwFallbackReason> {
        let display_path = device
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("default"));
        let fail = |code: i32| HwFallbackReason::DeviceOpenFailed {
            device: display_path.clone(),
            code,
        };
        if !ffmpeg_has_hwdevice_type(device_type) {
            return Err(fail(-38)); // -ENOSYS: backend not compiled into FFmpeg
        }
        // Guard against nonexistent filesystem paths (e.g. `/nonexistent` or missing DRM nodes)
        // being silently coerced to device index 0 by FFmpeg backends that parse integers with strtol.
        if let Some(p) = device {
            let s = p.to_string_lossy();
            if (s.starts_with('/') || s.contains('/')) && !p.exists() {
                return Err(fail(-19)); // -ENODEV
            }
        }
        let c_device = match device {
            Some(p) => {
                Some(CString::new(p.as_os_str().as_encoded_bytes()).map_err(|_| fail(-22))?)
            }
            None => None,
        };
        let dev_ptr = c_device.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let mut buf: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
        // SAFETY: `buf` is a valid out-pointer; `dev_ptr` is either NULL (selects default
        // adapter/GPU) or a valid NUL-terminated CString living for the duration of this call;
        // options dictionary is NULL and flags are 0.
        let ret = unsafe {
            ffmpeg::ffi::av_hwdevice_ctx_create(
                &mut buf,
                device_type,
                dev_ptr,
                std::ptr::null_mut(),
                0,
            )
        };
        if ret < 0 || buf.is_null() {
            return Err(fail(if ret < 0 { ret } else { -12 }));
        }
        Ok(Self {
            buf,
            path: display_path,
            backend,
        })
    }

    /// Opens a Windows D3D11VA hardware device context (`AV_HWDEVICE_TYPE_D3D11VA`).
    ///
    /// When `adapter` is `None`, FFmpeg selects the system default Direct3D 11 adapter (`NULL`).
    /// When `Some(adapter)` is supplied, its UTF-8/OS string representation (e.g. `"0"`) is passed
    /// to `av_hwdevice_ctx_create`.
    ///
    /// # Errors
    /// [`HwFallbackReason::DeviceOpenFailed`] if D3D11VA is unavailable or device creation fails.
    pub fn open_d3d11va(adapter: Option<&Path>) -> Result<Self, HwFallbackReason> {
        Self::open_device_type(
            HwAccelBackend::D3d11va,
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            adapter,
        )
    }

    /// Opens a cross-platform Vulkan Video hardware device context (`AV_HWDEVICE_TYPE_VULKAN`).
    ///
    /// When `device` is `None`, FFmpeg selects the default Vulkan physical device (`NULL`).
    ///
    /// # Errors
    /// [`HwFallbackReason::DeviceOpenFailed`] if Vulkan Video is unavailable or device creation fails.
    pub fn open_vulkan(device: Option<&Path>) -> Result<Self, HwFallbackReason> {
        Self::open_device_type(
            HwAccelBackend::Vulkan,
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            device,
        )
    }

    /// Opens an NVIDIA CUDA / NVDEC hardware device context (`AV_HWDEVICE_TYPE_CUDA`).
    ///
    /// When `device` is `None`, FFmpeg selects GPU ordinal `"0"` / default CUDA device (`NULL`).
    ///
    /// # Errors
    /// [`HwFallbackReason::DeviceOpenFailed`] if CUDA/NVDEC is unavailable or device creation fails.
    pub fn open_cuda(device: Option<&Path>) -> Result<Self, HwFallbackReason> {
        Self::open_device_type(
            HwAccelBackend::Cuda,
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            device,
        )
    }

    /// Device path or adapter label this context was opened on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hardware backend family backing this device context (`VaApi`, `D3d11va`, `Vulkan`, or `Cuda`).
    pub fn backend(&self) -> HwAccelBackend {
        self.backend
    }

    /// FFmpeg hardware surface pixel format produced by decoders attached to this device.
    pub(crate) fn hw_pix_fmt(&self) -> ffmpeg::ffi::AVPixelFormat {
        self.backend
            .ffmpeg_pixel_format()
            .unwrap_or(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI)
    }

    /// Converts this device context into its corresponding [`DecoderBackend`] descriptor.
    pub(crate) fn to_decoder_backend(&self) -> DecoderBackend {
        match self.backend {
            HwAccelBackend::VaApi => DecoderBackend::Vaapi {
                device: self.path.clone(),
            },
            HwAccelBackend::D3d11va => DecoderBackend::D3d11va {
                device: self.path.clone(),
            },
            HwAccelBackend::Vulkan => DecoderBackend::Vulkan {
                device: self.path.clone(),
            },
            HwAccelBackend::Cuda => DecoderBackend::Cuda {
                device: self.path.clone(),
            },
            _ => DecoderBackend::Software,
        }
    }

    /// Returns a new `AVBufferRef` reference owned by the caller (handed to FFmpeg).
    pub(crate) fn new_ref(&self) -> *mut ffmpeg::ffi::AVBufferRef {
        // SAFETY: `self.buf` is a valid buffer reference for the lifetime of `self`.
        unsafe { ffmpeg::ffi::av_buffer_ref(self.buf) }
    }
}

impl Drop for HwDeviceContext {
    fn drop(&mut self) {
        // SAFETY: `self.buf` is the reference created by `av_hwdevice_ctx_create` and is unref'd
        // exactly once here; `av_buffer_unref` nulls the pointer.
        unsafe { ffmpeg::ffi::av_buffer_unref(&mut self.buf) };
    }
}

/// `get_format` negotiation outcome shared between the C callback and the decoder.
#[derive(Debug)]
pub(crate) struct HwNegotiation {
    /// Target hardware pixel format requested during `get_format` (e.g. `AV_PIX_FMT_VAAPI` or `AV_PIX_FMT_D3D11`).
    target_pix_fmt: ffmpeg::ffi::AVPixelFormat,
    chose_hw: AtomicBool,
    /// 0 = none, 1 = no hw format offered, 2 = profile unsupported.
    failure: AtomicU8,
}

impl Default for HwNegotiation {
    fn default() -> Self {
        Self::new(ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI)
    }
}

impl HwNegotiation {
    /// Creates a new negotiation tracker for `target_pix_fmt`.
    pub(crate) fn new(target_pix_fmt: ffmpeg::ffi::AVPixelFormat) -> Self {
        Self {
            target_pix_fmt,
            chose_hw: AtomicBool::new(false),
            failure: AtomicU8::new(0),
        }
    }

    /// Takes a pending negotiation failure, if any.
    pub(crate) fn take_failure(&self) -> Option<HwFallbackReason> {
        match self.failure.swap(0, Ordering::AcqRel) {
            1 => Some(HwFallbackReason::NoHwPixelFormat),
            2 => Some(HwFallbackReason::ProfileUnsupported),
            _ => None,
        }
    }
}

/// Generalized `AVCodecContext::get_format` callback selecting the hardware surface pixel format
/// configured in `(*ctx).opaque` (`AV_PIX_FMT_VAAPI` on Linux, `AV_PIX_FMT_D3D11` on Windows)
/// when offered by FFmpeg.
///
/// FFmpeg calls this again without the hardware surface format when the hwaccel fails to
/// initialise (driver rejects profile/bit-depth), which is how `ProfileUnsupported` is detected.
///
/// # Safety
/// Must only be installed on a codec context whose `opaque` points to a live [`HwNegotiation`]
/// (or is NULL). `fmts` must be an `AV_PIX_FMT_NONE`-terminated list, as FFmpeg guarantees.
// SAFETY: Installed only on contexts owning an `Arc<HwNegotiation>` that outlives the codec context.
pub(crate) unsafe extern "C" fn hw_get_format(
    ctx: *mut ffmpeg::ffi::AVCodecContext,
    fmts: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    use ffmpeg::ffi::AVPixelFormat as P;
    if fmts.is_null() {
        return P::AV_PIX_FMT_NONE;
    }
    // SAFETY: FFmpeg guarantees `fmts` is a valid NONE-terminated array; we stop at NONE.
    // `ctx` is the live context invoking us; `opaque` is either NULL or the `HwNegotiation`
    // kept alive by the owning decoder for the codec context's whole lifetime.
    unsafe {
        let neg = if ctx.is_null() {
            std::ptr::null()
        } else {
            (*ctx).opaque as *const HwNegotiation
        };
        let target_fmt = neg
            .as_ref()
            .map_or(P::AV_PIX_FMT_VAAPI, |n| n.target_pix_fmt);
        let mut has_hw = false;
        let mut first_sw = P::AV_PIX_FMT_NONE;
        let mut p = fmts;
        while *p != P::AV_PIX_FMT_NONE {
            if *p == target_fmt {
                has_hw = true;
            } else if first_sw == P::AV_PIX_FMT_NONE {
                let desc = ffmpeg::ffi::av_pix_fmt_desc_get(*p);
                let is_hw = !desc.is_null()
                    && ((*desc).flags & ffmpeg::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0;
                if !is_hw {
                    first_sw = *p;
                }
            }
            p = p.add(1);
        }
        if has_hw {
            if let Some(n) = neg.as_ref() {
                n.chose_hw.store(true, Ordering::Release);
            }
            return target_fmt;
        }
        if let Some(n) = neg.as_ref() {
            // Target hardware format absent: either never offered, or removed after hwaccel init failed.
            let code = if n.chose_hw.load(Ordering::Acquire) { 2 } else { 1 };
            n.failure.store(code, Ordering::Release);
        }
        if first_sw != P::AV_PIX_FMT_NONE {
            first_sw
        } else {
            *fmts
        }
    }
}

/// Returns `true` if `codec` exposes a device-context hardware configuration for `device_type`.
pub(crate) fn codec_has_hw_config(
    codec: &ffmpeg::Codec,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> bool {
    let mut i = 0;
    loop {
        // SAFETY: `codec.as_ptr()` is a valid `AVCodec`; `avcodec_get_hw_config` returns NULL
        // past the last configuration and otherwise a pointer to static data.
        let cfg = unsafe { ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), i) };
        if cfg.is_null() {
            return false;
        }
        // SAFETY: `cfg` is non-null static configuration data.
        let (methods, dev) = unsafe { ((*cfg).methods, (*cfg).device_type) };
        if methods & (ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) != 0
            && dev == device_type
        {
            return true;
        }
        i += 1;
    }
}

/// Returns `true` if `pix_fmt` is a hardware surface format handled by Syncverse
/// (`VAAPI`, `D3D11`, `VULKAN`, or `CUDA`).
#[inline]
pub(crate) fn is_hw_surface_pixel_format(pix_fmt: ffmpeg::format::Pixel) -> bool {
    use ffmpeg::ffi::AVPixelFormat as P;
    let raw: P = pix_fmt.into();
    matches!(
        raw,
        P::AV_PIX_FMT_VAAPI | P::AV_PIX_FMT_D3D11 | P::AV_PIX_FMT_VULKAN | P::AV_PIX_FMT_CUDA
    )
}

/// Queries whether a hardware `AVFrame`'s `AVHWFramesContext::sw_format` maps directly to a
/// bi-planar [`PlanarPixelFormat`] (`NV12` or `P010LE`) supported by [`VideoFramePlanar`].
///
/// Performs a single zero-allocation pointer read on `hw_frames_ctx` so callers can attempt
/// direct GPU-to-pool readback without heap overhead on the hot path.
#[inline]
pub fn query_hw_transfer_planar_format(
    hw: &ffmpeg::util::frame::Video,
) -> Option<(PlanarPixelFormat, ffmpeg::ffi::AVPixelFormat)> {
    use ffmpeg::ffi::AVPixelFormat as P;
    // SAFETY: `hw.as_ptr()` points to a valid `AVFrame` owned by `hw`. When `hw_frames_ctx` is
    // non-null, FFmpeg guarantees its `data` pointer points to a live `AVHWFramesContext` for at
    // least the lifetime of `hw`.
    let sw_fmt = unsafe {
        let raw = hw.as_ptr();
        if raw.is_null() {
            return None;
        }
        let frames_ref = (*raw).hw_frames_ctx;
        if frames_ref.is_null() || (*frames_ref).data.is_null() {
            return None;
        }
        let frames_ctx = (*frames_ref).data as *const ffmpeg::ffi::AVHWFramesContext;
        (*frames_ctx).sw_format
    };
    match sw_fmt {
        P::AV_PIX_FMT_NV12 => Some((PlanarPixelFormat::Nv12, P::AV_PIX_FMT_NV12)),
        P::AV_PIX_FMT_P010LE => Some((PlanarPixelFormat::P010Le, P::AV_PIX_FMT_P010LE)),
        _ => None,
    }
}

/// Removes all side-data entries currently attached to `frame` without freeing its pixel plane
/// buffers, preventing unbounded side-data accumulation when reusing a persistent `AVFrame`
/// across repeated `av_frame_copy_props` calls.
pub fn clear_frame_side_data(frame: &mut ffmpeg::util::frame::Video) {
    // SAFETY: `frame.as_mut_ptr()` points to a valid exclusively borrowed `AVFrame`. Each
    // iteration removes the last valid side-data entry (`nb_side_data - 1`) via
    // `av_frame_remove_side_data`, which strictly decrements `nb_side_data` until zero.
    unsafe {
        let raw = frame.as_mut_ptr();
        if raw.is_null() {
            return;
        }
        while (*raw).nb_side_data > 0 && !(*raw).side_data.is_null() {
            let last_idx = ((*raw).nb_side_data - 1) as usize;
            let entry = *(*raw).side_data.add(last_idx);
            if entry.is_null() {
                break;
            }
            let sd_type = (*entry).type_;
            let prev = (*raw).nb_side_data;
            ffmpeg::ffi::av_frame_remove_side_data(raw, sd_type);
            if (*raw).nb_side_data >= prev {
                break;
            }
        }
    }
}

/// Returns `true` if a persistent staging `sw` frame already owns writable system-memory plane
/// buffers matching `hw`'s dimensions and expected software transfer format.
pub fn is_reusable_sw_frame_compatible(
    hw: &ffmpeg::util::frame::Video,
    sw: &ffmpeg::util::frame::Video,
) -> bool {
    // SAFETY: Both `hw.as_ptr()` and `sw.as_ptr()` are valid `AVFrame` pointers owned by their
    // Rust wrappers. `av_frame_is_writable` performs a read-only refcount check on `sw->buf[]`.
    unsafe {
        let hw_raw = hw.as_ptr();
        let sw_raw = sw.as_ptr();
        if hw_raw.is_null() || sw_raw.is_null() {
            return false;
        }
        if (*sw_raw).buf[0].is_null() || (*sw_raw).data[0].is_null() {
            return false;
        }
        if (*sw_raw).width <= 0
            || (*sw_raw).height <= 0
            || (*sw_raw).width != (*hw_raw).width
            || (*sw_raw).height != (*hw_raw).height
        {
            return false;
        }
        if ffmpeg::ffi::av_frame_is_writable(sw_raw as *mut ffmpeg::ffi::AVFrame) == 0 {
            return false;
        }
        let frames_ref = (*hw_raw).hw_frames_ctx;
        if frames_ref.is_null() || (*frames_ref).data.is_null() {
            return false;
        }
        let frames_ctx = (*frames_ref).data as *const ffmpeg::ffi::AVHWFramesContext;
        let expected_sw_fmt = (*frames_ctx).sw_format as std::os::raw::c_int;
        expected_sw_fmt >= 0 && (*sw_raw).format == expected_sw_fmt
    }
}

/// No-op `AVBufferRef` deallocator for non-owning wrappers backed by Rust [`VideoFramePlanar`]
/// `AlignedBuffer` planes.
///
/// # Safety
/// Must only be paired with [`NonOwningPlanarAvFrame`], whose `Drop` implementation invokes
/// `av_frame_unref` strictly before the mutable borrow of [`VideoFramePlanar`] ends.
// SAFETY: No-op free callback used exclusively by `NonOwningPlanarAvFrame` whose Drop unrefs first.
unsafe extern "C" fn noop_av_buffer_free(_opaque: *mut std::os::raw::c_void, _data: *mut u8) {}

/// RAII non-owning `AVFrame` whose `data[0..2]` and `buf[0..2]` point directly into a borrowed
/// [`VideoFramePlanar`]'s 64-byte aligned `y_plane` and `uv_plane` buffers (`NV12` / `P010LE`).
///
/// Calling `Drop` guarantees `av_frame_unref` runs before the `&'a mut VideoFramePlanar` borrow
/// expires, releasing the non-owning `AVBufferRef` headers with zero dangling pointers or leaks.
struct NonOwningPlanarAvFrame<'a> {
    frame: ffmpeg::util::frame::Video,
    _borrow: PhantomData<&'a mut VideoFramePlanar>,
}

impl<'a> NonOwningPlanarAvFrame<'a> {
    /// Wraps `dst_planar`'s bi-planar `y_plane` and `uv_plane` into a non-owning `AVFrame`
    /// matching `av_pix_fmt` (`AV_PIX_FMT_NV12` or `AV_PIX_FMT_P010LE`).
    ///
    /// Returns `Err(-22)` (`-EINVAL`) if format, dimensions, alignment, strides, or plane byte
    /// capacities do not satisfy FFmpeg's buffer invariants, or `Err(-12)` (`-ENOMEM`) if
    /// `av_buffer_create` fails.
    fn wrap_biplanar(
        dst_planar: &'a mut VideoFramePlanar,
        av_pix_fmt: ffmpeg::ffi::AVPixelFormat,
    ) -> Result<Self, i32> {
        use ffmpeg::ffi::AVPixelFormat as P;
        let format_matches = matches!(
            (dst_planar.format, av_pix_fmt),
            (PlanarPixelFormat::Nv12, P::AV_PIX_FMT_NV12)
                | (PlanarPixelFormat::P010Le, P::AV_PIX_FMT_P010LE)
        );
        if !format_matches || dst_planar.width == 0 || dst_planar.height == 0 {
            return Err(-22);
        }
        if !dst_planar.y_plane.is_64_aligned() || !dst_planar.uv_plane.is_64_aligned() {
            return Err(-22);
        }

        let width_i32 = std::os::raw::c_int::try_from(dst_planar.width).map_err(|_| -22)?;
        let height_i32 = std::os::raw::c_int::try_from(dst_planar.height).map_err(|_| -22)?;
        let stride_y_i32 = std::os::raw::c_int::try_from(dst_planar.stride_y).map_err(|_| -22)?;
        let stride_uv_i32 = std::os::raw::c_int::try_from(dst_planar.stride_uv).map_err(|_| -22)?;
        if stride_y_i32 <= 0 || stride_uv_i32 <= 0 {
            return Err(-22);
        }

        let h = dst_planar.height as usize;
        let chroma_h = h.div_ceil(2);
        let needed_y = dst_planar.stride_y.checked_mul(h).ok_or(-22)?;
        let needed_uv = dst_planar.stride_uv.checked_mul(chroma_h).ok_or(-22)?;
        let y_len = dst_planar.y_plane.len();
        let uv_len = dst_planar.uv_plane.len();
        if y_len < needed_y || uv_len < needed_uv {
            return Err(-22);
        }

        let mut guard = Self {
            frame: ffmpeg::util::frame::Video::empty(),
            _borrow: PhantomData,
        };
        let y_ptr = dst_planar.y_plane.as_mut_slice().as_mut_ptr();
        let uv_ptr = dst_planar.uv_plane.as_mut_slice().as_mut_ptr();

        // SAFETY:
        // 1. `guard.frame.as_mut_ptr()` is a freshly allocated, empty `AVFrame` owned by `guard`.
        // 2. `y_ptr` and `uv_ptr` point to 64-byte aligned, exclusively borrowed writable buffers
        //    valid for `y_len >= stride_y * height` and `uv_len >= stride_uv * ceil(height / 2)`
        //    bytes respectively, backed by `dst_planar` for the entire lifetime `'a`.
        // 3. `av_buffer_create` with `noop_av_buffer_free` and `flags = 0` creates writable
        //    non-owning `AVBufferRef`s so FFmpeg writes directly into `dst_planar` without
        //    reallocating or freeing the underlying Rust `AlignedBuffer`s.
        // 4. `NonOwningPlanarAvFrame::drop` unconditionally calls `av_frame_unref` before `'a`
        //    ends (including on early `Err` return here), so no `AVBufferRef` or pointer can ever
        //    outlive `dst_planar`.
        unsafe {
            let raw = guard.frame.as_mut_ptr();
            if raw.is_null() {
                return Err(-12);
            }
            let buf_y = ffmpeg::ffi::av_buffer_create(
                y_ptr,
                y_len,
                Some(noop_av_buffer_free),
                std::ptr::null_mut(),
                0,
            );
            if buf_y.is_null() {
                return Err(-12);
            }
            (*raw).buf[0] = buf_y;

            let buf_uv = ffmpeg::ffi::av_buffer_create(
                uv_ptr,
                uv_len,
                Some(noop_av_buffer_free),
                std::ptr::null_mut(),
                0,
            );
            if buf_uv.is_null() {
                // `guard`'s Drop calls `av_frame_unref` which cleans up `buf_y`.
                return Err(-12);
            }
            (*raw).buf[1] = buf_uv;

            (*raw).data[0] = y_ptr;
            (*raw).data[1] = uv_ptr;
            (*raw).linesize[0] = stride_y_i32;
            (*raw).linesize[1] = stride_uv_i32;
            (*raw).width = width_i32;
            (*raw).height = height_i32;
            (*raw).format = av_pix_fmt as std::os::raw::c_int;
        }

        Ok(guard)
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut ffmpeg::ffi::AVFrame {
        // SAFETY: `self.frame` owns a valid allocated `AVFrame` exclusively borrowed by `&mut self`.
        unsafe { self.frame.as_mut_ptr() }
    }
}

impl Drop for NonOwningPlanarAvFrame<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.frame.as_mut_ptr()` is a valid `AVFrame` owned by `self`. Calling
        // `av_frame_unref` releases all non-owning `AVBufferRef` wrappers (calling
        // `noop_av_buffer_free`) strictly before the `&'a mut VideoFramePlanar` borrow ends.
        unsafe {
            let raw = self.frame.as_mut_ptr();
            if !raw.is_null() {
                ffmpeg::ffi::av_frame_unref(raw);
            }
        }
    }
}

/// Attempts direct GPU-to-pool hardware surface readback via `av_hwframe_transfer_data` directly
/// into `dst_planar`'s 64-byte aligned `y_plane` and `uv_plane` (`NV12` or `P010LE`), eliminating
/// both intermediate staging allocation and CPU plane memcpy.
///
/// Returns `Ok(())` on success, or `Err(code)` if the driver rejects custom buffer strides or
/// transfer fails (in which case callers fall back cleanly to [`transfer_to_system_reusable`]).
pub fn transfer_hw_to_planar_direct(
    hw: &ffmpeg::util::frame::Video,
    target_pix_fmt: ffmpeg::ffi::AVPixelFormat,
    dst_planar: &mut VideoFramePlanar,
) -> Result<(), i32> {
    if hw.width() != dst_planar.width || hw.height() != dst_planar.height {
        return Err(-22);
    }
    let mut wrapped = NonOwningPlanarAvFrame::wrap_biplanar(dst_planar, target_pix_fmt)?;
    // SAFETY:
    // - `hw.as_ptr()` is a valid hardware `AVFrame` owned by `hw`.
    // - `wrapped.as_mut_ptr()` is a valid pre-populated non-owning `AVFrame` backed by
    //   `dst_planar`'s 64B-aligned writable plane buffers with validated strides and sizes.
    // - `av_hwframe_transfer_data` is synchronous and does not retain `dst->buf[]` beyond return.
    // - `wrapped` is dropped (invoking `av_frame_unref`) before returning to the caller.
    let ret = unsafe {
        ffmpeg::ffi::av_hwframe_transfer_data(wrapped.as_mut_ptr(), hw.as_ptr(), 0)
    };
    drop(wrapped);
    if ret < 0 {
        return Err(ret);
    }
    Ok(())
}

/// Copies a software bi-planar `NV12` or `P010LE` `AVFrame` directly into `dst_planar` through
/// the exact same [`NonOwningPlanarAvFrame`] wrapper used by [`transfer_hw_to_planar_direct`],
/// allowing deterministic bit-exact parity and leak verification on hosts without a hardware GPU.
pub fn copy_sw_frame_into_planar_direct(
    src: &ffmpeg::util::frame::Video,
    dst_planar: &mut VideoFramePlanar,
) -> Result<(), i32> {
    if src.width() != dst_planar.width || src.height() != dst_planar.height {
        return Err(-22);
    }
    let av_pix_fmt: ffmpeg::ffi::AVPixelFormat = src.format().into();
    let mut wrapped = NonOwningPlanarAvFrame::wrap_biplanar(dst_planar, av_pix_fmt)?;
    // SAFETY:
    // - `src.as_ptr()` is a valid allocated software `AVFrame` with matching dimensions and format.
    // - `wrapped.as_mut_ptr()` is a valid non-owning `AVFrame` backed by `dst_planar`'s 64B-aligned
    //   plane buffers, which is unref'd strictly before this function returns.
    let ret = unsafe { ffmpeg::ffi::av_frame_copy(wrapped.as_mut_ptr(), src.as_ptr()) };
    drop(wrapped);
    if ret < 0 {
        return Err(ret);
    }
    Ok(())
}

/// Copies a hardware surface frame into a persistent reusable system-memory `dst` frame,
/// preserving timestamps and colour properties while avoiding per-frame `mmap`/`munmap` churn.
///
/// When `dst` already holds writable buffers matching `hw`'s dimensions and transfer format,
/// its allocations are reused in place (clearing stale side-data before `av_frame_copy_props`).
/// If dimensions/format changed or the driver rejects buffer reuse, `dst` is cleanly unref'd and
/// reallocated once for subsequent frames.
pub fn transfer_to_system_reusable(
    hw: &ffmpeg::util::frame::Video,
    dst: &mut ffmpeg::util::frame::Video,
) -> Result<(), i32> {
    let reusable = is_reusable_sw_frame_compatible(hw, dst);
    if reusable {
        clear_frame_side_data(dst);
        // SAFETY: Both pointers are valid `AVFrame`s. `dst` was verified writable with matching
        // dimensions and software transfer format; `av_hwframe_transfer_data` writes directly into
        // `dst`'s existing plane buffers without reallocating.
        let ret = unsafe { ffmpeg::ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), hw.as_ptr(), 0) };
        if ret == 0 {
            // SAFETY: Both pointers are valid `AVFrame`s and stale side data on `dst` was cleared
            // above so `av_frame_copy_props` copies fresh timestamps/colorimetry without leaking.
            let prop_ret =
                unsafe { ffmpeg::ffi::av_frame_copy_props(dst.as_mut_ptr(), hw.as_ptr()) };
            if prop_ret < 0 {
                return Err(prop_ret);
            }
            return Ok(());
        }
    }

    // Either first transfer, format/dimension change, or driver rejected custom/reused buffers:
    // unref `dst` so FFmpeg allocates fresh compatible plane buffers retained for future frames.
    // SAFETY: Both pointers are valid `AVFrame`s owned by `hw` and `dst`. Unreferencing `dst`
    // leaves it empty so `av_hwframe_transfer_data` selects the driver's preferred software format
    // and allocates buffers; `av_frame_copy_props` then copies timestamps and colour properties.
    unsafe {
        ffmpeg::ffi::av_frame_unref(dst.as_mut_ptr());
        let ret = ffmpeg::ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), hw.as_ptr(), 0);
        if ret < 0 {
            return Err(ret);
        }
        let ret = ffmpeg::ffi::av_frame_copy_props(dst.as_mut_ptr(), hw.as_ptr());
        if ret < 0 {
            return Err(ret);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};

    fn make_temp_dri_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_dri_test_{}_{}",
            label,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dri dir");
        dir
    }

    #[test]
    fn test_drm_render_node_discovery_numeric_sorting_and_filtering() {
        let dir = make_temp_dri_dir("sorting");
        // Create out-of-order render nodes plus non-renderD files and a directory.
        for name in [
            "renderD130",
            "renderD128",
            "renderD1000",
            "renderD129",
            "card0",
            "card1",
            "controlD64",
            "renderD",
            "renderDfoo",
            "renderD128a",
        ] {
            File::create(dir.join(name)).expect("create synthetic node");
        }
        fs::create_dir_all(dir.join("renderD127")).expect("create dir named renderD127");

        let nodes = discover_drm_render_nodes_in(&dir);
        let names: Vec<String> = nodes
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            names,
            vec!["renderD128", "renderD129", "renderD130", "renderD1000"]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_drm_render_node_discovery_missing_or_empty_dir() {
        let missing = PathBuf::from("/nonexistent_syncverse_dri_dir_99999");
        assert!(discover_drm_render_nodes_in(&missing).is_empty());

        let empty = make_temp_dri_dir("empty");
        assert!(discover_drm_render_nodes_in(&empty).is_empty());
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn test_backend_preference_ordering_per_os() {
        let linux = HwAccelBackend::preference_order_for_os("linux");
        assert_eq!(
            linux,
            &[
                HwAccelBackend::VaApi,
                HwAccelBackend::Vulkan,
                HwAccelBackend::Cuda,
                HwAccelBackend::Software,
            ]
        );
        assert_eq!(linux.last(), Some(&HwAccelBackend::Software));

        let windows = HwAccelBackend::preference_order_for_os("windows");
        assert_eq!(
            windows,
            &[
                HwAccelBackend::D3d11va,
                HwAccelBackend::Vulkan,
                HwAccelBackend::Cuda,
                HwAccelBackend::Software,
            ]
        );
        assert_eq!(windows.last(), Some(&HwAccelBackend::Software));

        let macos = HwAccelBackend::preference_order_for_os("macos");
        assert_eq!(
            macos,
            &[
                HwAccelBackend::VideoToolbox,
                HwAccelBackend::Vulkan,
                HwAccelBackend::Software,
            ]
        );
        assert_eq!(macos.last(), Some(&HwAccelBackend::Software));

        let other = HwAccelBackend::preference_order_for_os("freebsd");
        assert_eq!(other, &[HwAccelBackend::Vulkan, HwAccelBackend::Software]);

        assert!(HwAccelBackend::VaApi.is_hardware());
        assert!(HwAccelBackend::Vulkan.is_hardware());
        assert!(HwAccelBackend::D3d11va.is_hardware());
        assert!(HwAccelBackend::Cuda.is_hardware());
        assert!(HwAccelBackend::VideoToolbox.is_hardware());
        assert!(!HwAccelBackend::Software.is_hardware());
    }

    #[test]
    fn test_graceful_fallback_when_no_hardware_device_present() {
        let empty = make_temp_dri_dir("no_hw");
        let probe = probe_vaapi_in_dir(&empty);
        assert_eq!(probe.backend, HwAccelBackend::VaApi);
        assert!(!probe.available);
        assert!(probe.device_path.is_none());
        assert!(probe.detail.contains("no renderD*"));
        let _ = fs::remove_dir_all(&empty);

        // Non-functional dummy render node must fail cleanly without panicking.
        let dummy = make_temp_dri_dir("dummy_node");
        File::create(dummy.join("renderD128")).expect("create dummy node");
        let dummy_probe = probe_vaapi_in_dir(&dummy);
        assert_eq!(dummy_probe.backend, HwAccelBackend::VaApi);
        assert!(!dummy_probe.available);
        assert_eq!(
            dummy_probe.device_path.as_deref(),
            Some(dummy.join("renderD128").as_path())
        );
        let _ = fs::remove_dir_all(&dummy);

        // Selecting preferred backend when all hardware probes fail falls back to Software.
        let simulated = vec![
            HwAccelProbeResult {
                backend: HwAccelBackend::VaApi,
                available: false,
                device_path: None,
                detail: "unavailable".to_string(),
            },
            HwAccelProbeResult {
                backend: HwAccelBackend::Vulkan,
                available: false,
                device_path: None,
                detail: "unavailable".to_string(),
            },
            HwAccelProbeResult {
                backend: HwAccelBackend::Software,
                available: true,
                device_path: None,
                detail: "always available".to_string(),
            },
        ];
        assert_eq!(
            preferred_available_backend(&simulated),
            HwAccelBackend::Software
        );
        assert_eq!(preferred_available_backend(&[]), HwAccelBackend::Software);
    }

    #[test]
    fn test_probe_available_backends_safe_and_includes_software() {
        let results = probe_available_backends();
        let expected_order = HwAccelBackend::platform_preference_order();
        assert_eq!(results.len(), expected_order.len());
        for (res, &expected) in results.iter().zip(expected_order.iter()) {
            assert_eq!(res.backend, expected);
            assert!(!res.detail.is_empty());
        }
        let sw = results
            .iter()
            .find(|r| r.backend == HwAccelBackend::Software)
            .expect("Software backend must always be present");
        assert!(sw.available);
    }

    #[test]
    fn test_d3d11va_policy_backend_and_get_format_negotiation() {
        assert_eq!(HwdecPolicy::parse("d3d11va").unwrap(), HwdecPolicy::D3d11va);
        assert_eq!(HwdecPolicy::parse(" D3D11 ").unwrap(), HwdecPolicy::D3d11va);
        assert!(HwdecPolicy::D3d11va.is_enabled());
        assert!(HwdecPolicy::D3d11va.is_explicit());
        assert_eq!(HwdecPolicy::D3d11va.as_str(), "d3d11va");

        let backend = DecoderBackend::D3d11va {
            device: PathBuf::from("default"),
        };
        assert!(backend.is_hardware());
        assert_eq!(backend.label(), "D3D11VA");
        assert_eq!(backend.to_string(), "D3D11VA (default)");

        // Verify generalized `hw_get_format` negotiates `AV_PIX_FMT_D3D11` and detects profile fallback.
        use ffmpeg::ffi::AVPixelFormat as P;
        let neg = HwNegotiation::new(P::AV_PIX_FMT_D3D11);
        // SAFETY: Zeroed `AVCodecContext` with only `opaque` inspected by `hw_get_format`.
        let mut fake_ctx: ffmpeg::ffi::AVCodecContext = unsafe { std::mem::zeroed() };
        fake_ctx.opaque = (&neg as *const HwNegotiation) as *mut std::os::raw::c_void;

        let offered_with_d3d11 = [P::AV_PIX_FMT_D3D11, P::AV_PIX_FMT_NV12, P::AV_PIX_FMT_NONE];
        // SAFETY: `fake_ctx` has valid `opaque` pointing to `neg`, and `offered_with_d3d11` is NONE-terminated.
        let picked = unsafe { hw_get_format(&mut fake_ctx, offered_with_d3d11.as_ptr()) };
        assert_eq!(picked, P::AV_PIX_FMT_D3D11);
        assert!(neg.take_failure().is_none());

        // Second call without D3D11 simulates driver profile rejection -> falls back to NV12 and records ProfileUnsupported.
        let offered_sw_only = [P::AV_PIX_FMT_NV12, P::AV_PIX_FMT_YUV420P, P::AV_PIX_FMT_NONE];
        // SAFETY: `fake_ctx` has valid `opaque` pointing to `neg`, and `offered_sw_only` is NONE-terminated.
        let fallback = unsafe { hw_get_format(&mut fake_ctx, offered_sw_only.as_ptr()) };
        assert_eq!(fallback, P::AV_PIX_FMT_NV12);
        assert_eq!(neg.take_failure(), Some(HwFallbackReason::ProfileUnsupported));
    }

    #[test]
    fn test_vulkan_and_cuda_policy_from_str_backend_and_negotiation() {
        use std::str::FromStr;

        // FromStr and parse support vulkan, vk, cuda, nvdec (case-insensitive)
        assert_eq!(HwdecPolicy::from_str("vulkan").unwrap(), HwdecPolicy::Vulkan);
        assert_eq!(HwdecPolicy::from_str(" VK ").unwrap(), HwdecPolicy::Vulkan);
        assert_eq!(HwdecPolicy::from_str("cuda").unwrap(), HwdecPolicy::Cuda);
        assert_eq!(HwdecPolicy::from_str(" NVDEC ").unwrap(), HwdecPolicy::Cuda);
        assert_eq!(HwdecPolicy::parse("CUDA").unwrap(), HwdecPolicy::Cuda);
        assert!(HwdecPolicy::from_str("invalid_backend").is_err());

        assert!(HwdecPolicy::Vulkan.is_enabled());
        assert!(HwdecPolicy::Vulkan.is_explicit());
        assert_eq!(HwdecPolicy::Vulkan.as_str(), "vulkan");
        assert_eq!(HwdecPolicy::Vulkan.to_string(), "vulkan");

        assert!(HwdecPolicy::Cuda.is_enabled());
        assert!(HwdecPolicy::Cuda.is_explicit());
        assert_eq!(HwdecPolicy::Cuda.as_str(), "cuda");
        assert_eq!(HwdecPolicy::Cuda.to_string(), "cuda");

        // DecoderBackend descriptors
        let vk_backend = DecoderBackend::Vulkan {
            device: PathBuf::from("default"),
        };
        assert!(vk_backend.is_hardware());
        assert_eq!(vk_backend.label(), "Vulkan");
        assert_eq!(vk_backend.to_string(), "Vulkan (default)");

        let cuda_backend = DecoderBackend::Cuda {
            device: PathBuf::from("0"),
        };
        assert!(cuda_backend.is_hardware());
        assert_eq!(cuda_backend.label(), "CUDA");
        assert_eq!(cuda_backend.to_string(), "CUDA (0)");

        // Pixel format mapping and hw surface recognition
        use ffmpeg::ffi::AVPixelFormat as P;
        assert_eq!(HwAccelBackend::Vulkan.ffmpeg_pixel_format(), Some(P::AV_PIX_FMT_VULKAN));
        assert_eq!(HwAccelBackend::Cuda.ffmpeg_pixel_format(), Some(P::AV_PIX_FMT_CUDA));
        assert!(is_hw_surface_pixel_format(ffmpeg::format::Pixel::from(P::AV_PIX_FMT_VULKAN)));
        assert!(is_hw_surface_pixel_format(ffmpeg::format::Pixel::from(P::AV_PIX_FMT_CUDA)));
        assert!(!is_hw_surface_pixel_format(ffmpeg::format::Pixel::NV12));

        // Verify generalized `hw_get_format` negotiates Vulkan and CUDA surfaces cleanly
        for target in [P::AV_PIX_FMT_VULKAN, P::AV_PIX_FMT_CUDA] {
            let neg = HwNegotiation::new(target);
            // SAFETY: Zeroed AVCodecContext with only `opaque` read by `hw_get_format`.
            let mut fake_ctx: ffmpeg::ffi::AVCodecContext = unsafe { std::mem::zeroed() };
            fake_ctx.opaque = (&neg as *const HwNegotiation) as *mut std::os::raw::c_void;

            let offered = [target, P::AV_PIX_FMT_P010LE, P::AV_PIX_FMT_NONE];
            // SAFETY: `fake_ctx.opaque` points to live `neg` and `offered` is NONE-terminated.
            let picked = unsafe { hw_get_format(&mut fake_ctx, offered.as_ptr()) };
            assert_eq!(picked, target);
            assert!(neg.take_failure().is_none());

            let sw_only = [P::AV_PIX_FMT_P010LE, P::AV_PIX_FMT_NONE];
            // SAFETY: `fake_ctx.opaque` points to live `neg` and `sw_only` is NONE-terminated.
            let fallback = unsafe { hw_get_format(&mut fake_ctx, sw_only.as_ptr()) };
            assert_eq!(fallback, P::AV_PIX_FMT_P010LE);
            assert_eq!(neg.take_failure(), Some(HwFallbackReason::ProfileUnsupported));
        }

        // Nonexistent explicit path must fail cleanly without panicking
        assert!(HwDeviceContext::open_vulkan(Some(Path::new("/nonexistent_vk_dev"))).is_err());
        assert!(HwDeviceContext::open_cuda(Some(Path::new("/nonexistent_cuda_dev"))).is_err());
    }
}
