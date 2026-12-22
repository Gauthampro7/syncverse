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

use ffmpeg_next as ffmpeg;
use std::ffi::CString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use thiserror::Error;

/// Environment variable selecting the hardware decode policy (`off|auto|vaapi`).
pub const ENV_HWDEC: &str = "SYNCVERSE_HWDEC";
/// Environment variable overriding the VA-API DRM render node path.
pub const ENV_HWDEC_DEVICE: &str = "SYNCVERSE_HWDEC_DEVICE";

/// Hardware decode policy requested by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwdecPolicy {
    /// Software decode only (default in v0.5.0).
    #[default]
    Off,
    /// Try VA-API; silently use software when unavailable.
    Auto,
    /// User explicitly asked for VA-API; fall back to software but report it loudly.
    Vaapi,
}

impl HwdecPolicy {
    /// Parses `off|auto|vaapi` (ASCII case-insensitive, surrounding whitespace ignored).
    ///
    /// # Errors
    /// [`HwdecPolicyError::Unknown`] for any other value.
    pub fn parse(value: &str) -> Result<Self, HwdecPolicyError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "no" | "0" | "false" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "vaapi" | "va-api" => Ok(Self::Vaapi),
            _ => Err(HwdecPolicyError::Unknown {
                value: value.to_string(),
            }),
        }
    }

    /// Returns `true` when hardware decode should be attempted.
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    /// Returns `true` when the user explicitly demanded VA-API (`vaapi`).
    pub fn is_explicit(self) -> bool {
        self == Self::Vaapi
    }

    /// Canonical lowercase name (`off`, `auto`, `vaapi`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
        }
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
    /// The value is not one of `off`, `auto`, `vaapi`.
    #[error("unknown hwdec policy '{value}' (expected off, auto or vaapi)")]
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
    fn ffmpeg_device_type(self) -> Option<ffmpeg::ffi::AVHWDeviceType> {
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
                let available = cfg!(target_os = "windows")
                    && backend
                        .ffmpeg_device_type()
                        .map(ffmpeg_has_hwdevice_type)
                        .unwrap_or(false);
                let detail = if available {
                    "Windows D3D11VA backend available".to_string()
                } else {
                    "D3D11VA unavailable on this platform or FFmpeg build".to_string()
                };
                HwAccelProbeResult {
                    backend,
                    available,
                    device_path: None,
                    detail,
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
    /// VA-API hardware decode with CPU readback.
    Vaapi {
        /// DRM render node the device was opened on.
        device: PathBuf,
    },
}

impl DecoderBackend {
    /// Returns `true` for [`DecoderBackend::Vaapi`].
    pub fn is_hardware(&self) -> bool {
        matches!(self, Self::Vaapi { .. })
    }

    /// Short label for UI / media info, e.g. `"VA-API"` or `"software"`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Vaapi { .. } => "VA-API",
        }
    }
}

impl fmt::Display for DecoderBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Software => f.write_str("software"),
            Self::Vaapi { device } => write!(f, "VA-API ({})", device.display()),
        }
    }
}

/// Why a requested hardware decode session ended up (or switched to) software decode.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum HwFallbackReason {
    /// The VA-API device could not be opened (missing node, no permission, no driver).
    #[error("VA-API device {} could not be opened (ffmpeg error {code})", device.display())]
    DeviceOpenFailed {
        /// Device path tried last (`"auto"` when no render node exists).
        device: PathBuf,
        /// Negative FFmpeg/`errno` style error code.
        code: i32,
    },
    /// FFmpeg's decoder for this codec has no VA-API device-context hardware configuration.
    #[error("codec {codec} has no VA-API hardware decoder")]
    CodecUnsupported {
        /// Codec name.
        codec: String,
    },
    /// The driver rejected the stream profile / level / bit depth (e.g. AV1 on older Intel).
    #[error("VA-API driver does not support this stream profile")]
    ProfileUnsupported,
    /// `get_format` was offered no VA-API surface format at all.
    #[error("decoder offered no VA-API pixel format")]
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

/// RAII owner of a VA-API `AVHWDeviceContext` reference.
///
/// Dropping unrefs the underlying `AVBufferRef`. Codec contexts take their own reference, so a
/// decoder keeps working even if this wrapper is dropped first.
pub struct HwDeviceContext {
    buf: *mut ffmpeg::ffi::AVBufferRef,
    path: PathBuf,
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
        })
    }

    /// Device path this context was opened on.
    pub fn path(&self) -> &Path {
        &self.path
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
#[derive(Debug, Default)]
pub(crate) struct HwNegotiation {
    chose_vaapi: AtomicBool,
    /// 0 = none, 1 = no hw format offered, 2 = profile unsupported.
    failure: AtomicU8,
}

impl HwNegotiation {
    /// Takes a pending negotiation failure, if any.
    pub(crate) fn take_failure(&self) -> Option<HwFallbackReason> {
        match self.failure.swap(0, Ordering::AcqRel) {
            1 => Some(HwFallbackReason::NoHwPixelFormat),
            2 => Some(HwFallbackReason::ProfileUnsupported),
            _ => None,
        }
    }
}

/// `AVCodecContext::get_format` callback selecting `AV_PIX_FMT_VAAPI` when offered.
///
/// FFmpeg calls this again without the VA-API entry when the hwaccel failed to initialise
/// (driver rejects profile), which is how `ProfileUnsupported` is detected.
///
/// # Safety
/// Must only be installed on a codec context whose `opaque` points to a live [`HwNegotiation`]
/// (or is NULL). `fmts` must be an `AV_PIX_FMT_NONE`-terminated list, as FFmpeg guarantees.
pub(crate) unsafe extern "C" fn vaapi_get_format(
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
        let mut has_vaapi = false;
        let mut first_sw = P::AV_PIX_FMT_NONE;
        let mut p = fmts;
        while *p != P::AV_PIX_FMT_NONE {
            if *p == P::AV_PIX_FMT_VAAPI {
                has_vaapi = true;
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
        if has_vaapi {
            if let Some(n) = neg.as_ref() {
                n.chose_vaapi.store(true, Ordering::Release);
            }
            return P::AV_PIX_FMT_VAAPI;
        }
        if let Some(n) = neg.as_ref() {
            // VA-API absent: either never offered, or removed after hwaccel init failed.
            let code = if n.chose_vaapi.load(Ordering::Acquire) { 2 } else { 1 };
            n.failure.store(code, Ordering::Release);
        }
        if first_sw != P::AV_PIX_FMT_NONE {
            first_sw
        } else {
            *fmts
        }
    }
}

/// Returns `true` if `codec` exposes a VA-API device-context hardware configuration.
pub(crate) fn codec_has_vaapi_config(codec: &ffmpeg::Codec) -> bool {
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
            && dev == ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
        {
            return true;
        }
        i += 1;
    }
}

/// Copies a hardware (`AV_PIX_FMT_VAAPI`) frame into system memory, preserving timestamps and
/// colour properties. Returns the FFmpeg error code on failure.
pub(crate) fn transfer_to_system(
    hw: &ffmpeg::util::frame::Video,
) -> Result<ffmpeg::util::frame::Video, i32> {
    let mut sw = ffmpeg::util::frame::Video::empty();
    // SAFETY: both pointers are valid AVFrames owned by `hw` / `sw`. The destination is empty
    // (format unset), so FFmpeg picks the first supported transfer format (NV12 / P010) and
    // allocates its buffers; `av_frame_copy_props` copies pts / best_effort_timestamp / colour
    // metadata from the source into the destination.
    unsafe {
        let ret = ffmpeg::ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), hw.as_ptr(), 0);
        if ret < 0 {
            return Err(ret);
        }
        let ret = ffmpeg::ffi::av_frame_copy_props(sw.as_mut_ptr(), hw.as_ptr());
        if ret < 0 {
            return Err(ret);
        }
    }
    Ok(sw)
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
}
