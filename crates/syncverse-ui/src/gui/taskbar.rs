//! Cross-platform native taskbar and dock playback progress indicator.
//!
//! Displays playback progress directly on the operating system's application icon:
//! - On Linux (GNOME Dash-to-Dock, KDE Plasma, Cinnamon, XFCE, Plank), emits
//!   `com.canonical.Unity.LauncherEntry.Update` D-Bus signals over the session bus
//!   using the existing `zbus` blocking API on a background thread.
//! - On Windows, drives `ITaskbarList3` via pure-Rust zero-dependency COM FFI
//!   (`ole32.dll`, `user32.dll`, `kernel32.dll`) on a dedicated STA background thread.
//! - On other platforms, provides a zero-cost no-op backend.
//!
//! All UI-facing methods ([`TaskbarProgressController::update`] and
//! [`TaskbarProgressController::clear`]) are strictly non-blocking and designed to
//! be called every UI frame with near-zero overhead:
//! - Progress is quantized to integer permille (`0..=1000`) for jitter-free deduplication.
//! - Redundant `(state, permille)` updates are dropped immediately.
//! - Continuous [`TaskbarProgressState::Playing`] updates are throttled to at most once
//!   per [`TASKBAR_THROTTLE_INTERVAL`] (100 ms), while state transitions bypass the
//!   throttle immediately.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Desktop entry URI used in Linux `com.canonical.Unity.LauncherEntry.Update` signals.
pub const TASKBAR_DESKTOP_ENTRY: &str = "application://syncverse.desktop";

/// D-Bus object path used when emitting Linux LauncherEntry progress signals.
pub const TASKBAR_PROGRESS_OBJECT_PATH: &str = "/com/syncverse/Syncverse";

/// D-Bus interface name for Canonical Unity / FreeDesktop dock progress indicators.
pub const TASKBAR_PROGRESS_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";

/// Scale denominator for quantized integer permille progress (`0..=1000`).
pub const TASKBAR_PROGRESS_SCALE: u16 = 1000;

/// Minimum interval between consecutive `Playing` progress emissions (100 ms).
pub const TASKBAR_THROTTLE_INTERVAL: Duration = Duration::from_millis(100);

/// Visual state of the native taskbar or dock playback progress bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskbarProgressState {
    /// Progress bar hidden (stopped, idle, or no active media).
    #[default]
    Hidden,
    /// Normal active playback progress bar (green on Windows, visible on Linux docks).
    Playing,
    /// Paused playback progress bar (amber/yellow on Windows, visible on Linux docks).
    Paused,
    /// Indeterminate / pulsing progress bar (buffering or seeking).
    Buffering,
    /// Error progress bar (red on Windows, visible on Linux docks).
    Error,
}

impl TaskbarProgressState {
    /// Returns `true` when the progress indicator should be visible on the taskbar/dock.
    #[inline]
    pub const fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }
}

/// Sanitized, quantized playback progress snapshot published to OS taskbar backends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskbarProgressSnapshot {
    /// Playback state represented on the taskbar/dock icon.
    pub state: TaskbarProgressState,
    /// Clamped normalized playback progress in `[0.0, 1.0]`.
    pub progress: f32,
}

impl Default for TaskbarProgressSnapshot {
    fn default() -> Self {
        Self {
            state: TaskbarProgressState::Hidden,
            progress: 0.0,
        }
    }
}

impl TaskbarProgressSnapshot {
    /// Creates a new sanitized snapshot, clamping `progress` to `[0.0, 1.0]`.
    ///
    /// For [`TaskbarProgressState::Hidden`] and [`TaskbarProgressState::Buffering`],
    /// the stored progress is normalized to `0.0` so repeated updates deduplicate cleanly.
    pub fn new(state: TaskbarProgressState, progress: f32) -> Self {
        let sanitized = match state {
            TaskbarProgressState::Hidden | TaskbarProgressState::Buffering => 0.0,
            TaskbarProgressState::Playing
            | TaskbarProgressState::Paused
            | TaskbarProgressState::Error => sanitize_progress(progress),
        };
        Self {
            state,
            progress: sanitized,
        }
    }

    /// Returns the progress quantized to integer permille units (`0..=1000`).
    #[inline]
    pub fn permille(&self) -> u16 {
        match self.state {
            TaskbarProgressState::Hidden | TaskbarProgressState::Buffering => 0,
            TaskbarProgressState::Playing
            | TaskbarProgressState::Paused
            | TaskbarProgressState::Error => quantize_progress(self.progress),
        }
    }

    /// Returns `true` if this snapshot should display a progress bar.
    #[inline]
    pub const fn is_visible(&self) -> bool {
        self.state.is_visible()
    }
}

/// Sanitizes an arbitrary floating-point progress ratio into `[0.0, 1.0]`.
///
/// `NaN` and `-inf` map to `0.0`, `+inf` maps to `1.0`, and finite values are clamped.
#[inline]
pub fn sanitize_progress(progress: f32) -> f32 {
    if !progress.is_finite() {
        return if progress.is_sign_positive() && progress.is_infinite() {
            1.0
        } else {
            0.0
        };
    }
    progress.clamp(0.0, 1.0)
}

/// Quantizes a normalized progress ratio into integer permille units (`0..=1000`).
///
/// Non-finite values are sanitized via [`sanitize_progress`] prior to rounding.
#[inline]
pub fn quantize_progress(progress: f32) -> u16 {
    (sanitize_progress(progress) * f32::from(TASKBAR_PROGRESS_SCALE)).round() as u16
}

struct WorkerState {
    pending: Option<TaskbarProgressSnapshot>,
    shutdown: bool,
}

/// Shared latest-slot mailbox between the UI thread and the OS taskbar worker thread.
struct WorkerMailbox {
    state: Mutex<WorkerState>,
    condvar: Condvar,
}

impl WorkerMailbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WorkerState {
                pending: None,
                shutdown: false,
            }),
            condvar: Condvar::new(),
        })
    }

    fn publish(&self, snapshot: TaskbarProgressSnapshot) {
        if let Ok(mut guard) = self.state.lock() {
            guard.pending = Some(snapshot);
            self.condvar.notify_one();
        }
    }

    fn shutdown(&self, clear_progress: bool) {
        if let Ok(mut guard) = self.state.lock() {
            if clear_progress {
                guard.pending = Some(TaskbarProgressSnapshot::default());
            }
            guard.shutdown = true;
            self.condvar.notify_one();
        }
    }

    fn recv(&self) -> Option<TaskbarProgressSnapshot> {
        let mut guard = self.state.lock().ok()?;
        loop {
            if let Some(snapshot) = guard.pending.take() {
                return Some(snapshot);
            }
            if guard.shutdown {
                return None;
            }
            guard = match self.condvar.wait(guard) {
                Ok(g) => g,
                Err(_) => return None,
            };
        }
    }
}

/// Non-blocking controller managing cross-platform taskbar/dock progress updates.
///
/// Deduplicates unchanged `(state, permille)` updates and throttles continuous
/// [`TaskbarProgressState::Playing`] updates to at most one emission per
/// [`TASKBAR_THROTTLE_INTERVAL`] (100 ms). State transitions bypass the throttle
/// immediately.
pub struct TaskbarProgressController {
    mailbox: Option<Arc<WorkerMailbox>>,
    worker: Option<JoinHandle<()>>,
    last_emitted: Option<(TaskbarProgressState, u16)>,
    last_emit_at: Option<Instant>,
    emitted_count: u64,
}

impl Default for TaskbarProgressController {
    fn default() -> Self {
        Self::noop()
    }
}

impl TaskbarProgressController {
    /// Creates a live controller backed by the current platform's native taskbar worker thread.
    ///
    /// On Linux and Windows, spawns a lightweight background thread (`"syncverse-taskbar"`)
    /// so UI frames never block on D-Bus or COM I/O. Fails silently if no session bus or
    /// shell taskbar interface is available.
    pub fn new() -> Self {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            let mailbox = WorkerMailbox::new();
            let worker_mailbox = Arc::clone(&mailbox);
            let worker = std::thread::Builder::new()
                .name("syncverse-taskbar".to_string())
                .spawn(move || {
                    #[cfg(target_os = "linux")]
                    linux_taskbar::run_worker(&worker_mailbox);
                    #[cfg(target_os = "windows")]
                    windows_taskbar::run_worker(&worker_mailbox);
                })
                .ok();
            let mailbox = if worker.is_some() {
                Some(mailbox)
            } else {
                None
            };
            Self {
                mailbox,
                worker,
                last_emitted: None,
                last_emit_at: None,
                emitted_count: 0,
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            Self::noop()
        }
    }

    /// Creates a no-op controller that performs deduplication and throttling in memory
    /// without spawning a background thread or contacting D-Bus/COM.
    ///
    /// Useful for headless mode and deterministic unit/integration tests.
    pub fn noop() -> Self {
        Self {
            mailbox: None,
            worker: None,
            last_emitted: None,
            last_emit_at: None,
            emitted_count: 0,
        }
    }

    /// Submits a taskbar progress update using the current monotonic clock.
    ///
    /// Safe and non-blocking to call on every UI frame.
    #[inline]
    pub fn update(&mut self, state: TaskbarProgressState, progress: f32) {
        let _ = self.update_at(state, progress, Instant::now());
    }

    /// Submits a taskbar progress update evaluated against an explicit timestamp `now`.
    ///
    /// Returns `true` if the update passed deduplication/throttling and was dispatched
    /// (or recorded in [`Self::noop`] mode), or `false` if it was skipped.
    pub fn update_at(
        &mut self,
        state: TaskbarProgressState,
        progress: f32,
        now: Instant,
    ) -> bool {
        let snapshot = TaskbarProgressSnapshot::new(state, progress);
        let key = (snapshot.state, snapshot.permille());

        if self.last_emitted == Some(key) {
            return false;
        }

        let is_continuous_playing = matches!(
            (self.last_emitted, state),
            (Some((TaskbarProgressState::Playing, _)), TaskbarProgressState::Playing)
        );
        if is_continuous_playing {
            if let Some(prev_at) = self.last_emit_at {
                if now.saturating_duration_since(prev_at) < TASKBAR_THROTTLE_INTERVAL {
                    return false;
                }
            }
        }

        self.last_emitted = Some(key);
        self.last_emit_at = Some(now);
        self.emitted_count = self.emitted_count.saturating_add(1);

        if let Some(ref mailbox) = self.mailbox {
            mailbox.publish(snapshot);
        }
        true
    }

    /// Clears the taskbar/dock progress indicator immediately (transitions to `Hidden`).
    #[inline]
    pub fn clear(&mut self) {
        self.update(TaskbarProgressState::Hidden, 0.0);
    }

    /// Clears the taskbar/dock progress indicator at an explicit timestamp `now`.
    ///
    /// Returns `true` if a clear update was emitted, or `false` if already hidden.
    #[inline]
    pub fn clear_at(&mut self, now: Instant) -> bool {
        self.update_at(TaskbarProgressState::Hidden, 0.0, now)
    }

    /// Returns the most recently emitted `(state, permille)` pair, if any.
    #[inline]
    pub fn last_emitted(&self) -> Option<(TaskbarProgressState, u16)> {
        self.last_emitted
    }

    /// Returns the total number of updates that passed deduplication and throttling.
    #[inline]
    pub fn emitted_count(&self) -> u64 {
        self.emitted_count
    }

    /// Returns `true` if a background OS integration thread is active.
    #[inline]
    pub fn has_worker(&self) -> bool {
        self.worker.is_some()
    }
}

impl Drop for TaskbarProgressController {
    fn drop(&mut self) {
        if let Some(ref mailbox) = self.mailbox {
            let needs_clear = matches!(self.last_emitted, Some((s, _)) if s.is_visible());
            mailbox.shutdown(needs_clear);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_taskbar {
    use super::*;
    use std::collections::HashMap;
    use zbus::zvariant::Value;

    /// Builds the `a{sv}` properties dictionary for `com.canonical.Unity.LauncherEntry.Update`.
    pub(super) fn build_properties(snapshot: TaskbarProgressSnapshot) -> HashMap<&'static str, Value<'static>> {
        let mut props: HashMap<&'static str, Value<'static>> = HashMap::with_capacity(2);
        let progress = f64::from(snapshot.permille()) / f64::from(TASKBAR_PROGRESS_SCALE);
        props.insert("progress", Value::from(progress));
        props.insert("progress-visible", Value::from(snapshot.is_visible()));
        props
    }

    pub(super) fn run_worker(mailbox: &WorkerMailbox) {
        let Ok(conn) = zbus::blocking::Connection::session() else {
            return;
        };

        while let Some(snapshot) = mailbox.recv() {
            let props = build_properties(snapshot);
            let _ = conn.emit_signal(
                None::<zbus::names::BusName<'_>>,
                TASKBAR_PROGRESS_OBJECT_PATH,
                TASKBAR_PROGRESS_INTERFACE,
                "Update",
                &(TASKBAR_DESKTOP_ENTRY, props),
            );
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_taskbar {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: i32 = -2_147_417_850; // 0x8001_0106

    const TBPF_NOPROGRESS: u32 = 0x0;
    const TBPF_INDETERMINATE: u32 = 0x1;
    const TBPF_NORMAL: u32 = 0x2;
    const TBPF_ERROR: u32 = 0x4;
    const TBPF_PAUSED: u32 = 0x8;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // {56FDF344-FD6D-11D0-958A-006097C9A090}
    const CLSID_TASKBAR_LIST: Guid = Guid {
        data1: 0x56FD_F344,
        data2: 0xFD6D,
        data3: 0x11D0,
        data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
    };

    // {EA1AFB91-9E28-4B86-90E9-9E9F8A5EEFAF}
    const IID_ITASKBAR_LIST3: Guid = Guid {
        data1: 0xEA1A_FB91,
        data2: 0x9E28,
        data3: 0x4B86,
        data4: [0x90, 0xE9, 0x9E, 0x9F, 0x8A, 0x5E, 0xEF, 0xAF],
    };

    #[repr(C)]
    #[allow(dead_code)]
    struct ITaskbarList3Vtbl {
        // IUnknown
        _query_interface:
            unsafe extern "system" fn(this: *mut ITaskbarList3, riid: *const Guid, ppv: *mut *mut c_void) -> i32,
        _add_ref: unsafe extern "system" fn(this: *mut ITaskbarList3) -> u32,
        release: unsafe extern "system" fn(this: *mut ITaskbarList3) -> u32,
        // ITaskbarList
        hr_init: unsafe extern "system" fn(this: *mut ITaskbarList3) -> i32,
        _add_tab: unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void) -> i32,
        _delete_tab: unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void) -> i32,
        _activate_tab: unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void) -> i32,
        _set_active_alt: unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void) -> i32,
        // ITaskbarList2
        _mark_fullscreen_window:
            unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void, f_fullscreen: i32) -> i32,
        // ITaskbarList3
        set_progress_value: unsafe extern "system" fn(
            this: *mut ITaskbarList3,
            hwnd: *mut c_void,
            ull_completed: u64,
            ull_total: u64,
        ) -> i32,
        set_progress_state:
            unsafe extern "system" fn(this: *mut ITaskbarList3, hwnd: *mut c_void, tbp_flags: u32) -> i32,
    }

    #[repr(C)]
    struct ITaskbarList3 {
        lp_vtbl: *const ITaskbarList3Vtbl,
    }

    #[allow(unsafe_code)]
    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoUninitialize();
    }

    const GW_OWNER: u32 = 4;

    #[allow(unsafe_code)]
    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            lp_enum_func: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn IsWindow(hwnd: *mut c_void) -> i32;
        fn GetWindow(hwnd: *mut c_void, u_cmd: u32) -> *mut c_void;
    }

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcessId() -> u32;
    }

    struct EnumWindowData {
        target_pid: u32,
        found_hwnd: *mut c_void,
    }

    // SAFETY: Callback invoked synchronously by `EnumWindows`; `l_param` must point to a valid `EnumWindowData`.
    #[allow(unsafe_code)]
    unsafe extern "system" fn enum_windows_proc(hwnd: *mut c_void, l_param: isize) -> i32 {
        // SAFETY: `l_param` is a valid pointer to a stack-allocated `EnumWindowData`
        // passed synchronously to `EnumWindows` for the duration of this callback.
        let data = &mut *(l_param as *mut EnumWindowData);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == data.target_pid
            && IsWindowVisible(hwnd) != 0
            && GetWindow(hwnd, GW_OWNER).is_null()
        {
            data.found_hwnd = hwnd;
            0
        } else {
            1
        }
    }

    fn find_process_window() -> *mut c_void {
        // SAFETY: `GetCurrentProcessId` has no preconditions. `EnumWindows` invokes
        // `enum_windows_proc` synchronously on this thread with a valid mutable pointer
        // to `data`, which outlives the `EnumWindows` call.
        #[allow(unsafe_code)]
        unsafe {
            let mut data = EnumWindowData {
                target_pid: GetCurrentProcessId(),
                found_hwnd: ptr::null_mut(),
            };
            EnumWindows(enum_windows_proc, (&mut data as *mut EnumWindowData) as isize);
            data.found_hwnd
        }
    }

    const fn state_to_tbp_flag(state: TaskbarProgressState) -> u32 {
        match state {
            TaskbarProgressState::Hidden => TBPF_NOPROGRESS,
            TaskbarProgressState::Buffering => TBPF_INDETERMINATE,
            TaskbarProgressState::Playing => TBPF_NORMAL,
            TaskbarProgressState::Error => TBPF_ERROR,
            TaskbarProgressState::Paused => TBPF_PAUSED,
        }
    }

    struct TaskbarListClient {
        ptr: *mut ITaskbarList3,
        hwnd: *mut c_void,
        co_initialized: bool,
    }

    impl TaskbarListClient {
        fn new() -> Option<Self> {
            // SAFETY: Initializes COM in STA mode on this dedicated worker thread,
            // instantiates `CLSID_TaskbarList` requesting `IID_ITaskbarList3`, and
            // calls `HrInit` on the validated non-null interface pointer. If creation
            // or initialization fails, any acquired interface/COM state is released.
            #[allow(unsafe_code)]
            unsafe {
                let init_hr = CoInitializeEx(ptr::null_mut(), COINIT_APARTMENTTHREADED);
                let co_initialized = init_hr == S_OK || init_hr == S_FALSE;
                if !co_initialized && init_hr != RPC_E_CHANGED_MODE {
                    return None;
                }

                let mut raw: *mut c_void = ptr::null_mut();
                let create_hr = CoCreateInstance(
                    &CLSID_TASKBAR_LIST,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ITASKBAR_LIST3,
                    &mut raw,
                );
                if create_hr < 0 || raw.is_null() {
                    if co_initialized {
                        CoUninitialize();
                    }
                    return None;
                }

                let client = raw as *mut ITaskbarList3;
                let hr_init = ((*(*client).lp_vtbl).hr_init)(client);
                if hr_init < 0 {
                    ((*(*client).lp_vtbl).release)(client);
                    if co_initialized {
                        CoUninitialize();
                    }
                    return None;
                }

                Some(Self {
                    ptr: client,
                    hwnd: find_process_window(),
                    co_initialized,
                })
            }
        }

        fn apply(&mut self, snapshot: TaskbarProgressSnapshot) {
            if !self.hwnd.is_null() {
                // SAFETY: `IsWindow` accepts any HWND handle (including stale handles after
                // window recreation on fullscreen toggle) and returns 0 if invalid.
                #[allow(unsafe_code)]
                let still_valid = unsafe { IsWindow(self.hwnd) != 0 };
                if !still_valid {
                    self.hwnd = ptr::null_mut();
                }
            }
            if self.hwnd.is_null() {
                self.hwnd = find_process_window();
                if self.hwnd.is_null() {
                    return;
                }
            }

            let flag = state_to_tbp_flag(snapshot.state);
            let permille = u64::from(snapshot.permille());
            let total = u64::from(TASKBAR_PROGRESS_SCALE);

            // SAFETY: `self.ptr` is a valid initialized `ITaskbarList3` interface owned
            // exclusively by this worker thread, and `self.hwnd` is a non-null HWND
            // discovered for this process. `SetProgressValue` is invoked before
            // `SetProgressState` so `Paused`/`Error` colors are never overwritten by
            // `SetProgressValue`'s implicit transition to `TBPF_NORMAL`.
            #[allow(unsafe_code)]
            unsafe {
                let vtbl = &*(*self.ptr).lp_vtbl;
                match snapshot.state {
                    TaskbarProgressState::Playing
                    | TaskbarProgressState::Paused
                    | TaskbarProgressState::Error => {
                        let _ = (vtbl.set_progress_value)(self.ptr, self.hwnd, permille, total);
                        let _ = (vtbl.set_progress_state)(self.ptr, self.hwnd, flag);
                    }
                    TaskbarProgressState::Hidden | TaskbarProgressState::Buffering => {
                        let _ = (vtbl.set_progress_state)(self.ptr, self.hwnd, flag);
                    }
                }
            }
        }
    }

    impl Drop for TaskbarListClient {
        fn drop(&mut self) {
            // SAFETY: Releases the exclusively owned COM interface pointer and balances
            // `CoInitializeEx` if and only if this client succeeded in initializing COM.
            #[allow(unsafe_code)]
            unsafe {
                if !self.ptr.is_null() {
                    ((*(*self.ptr).lp_vtbl).release)(self.ptr);
                    self.ptr = ptr::null_mut();
                }
                if self.co_initialized {
                    CoUninitialize();
                    self.co_initialized = false;
                }
            }
        }
    }

    pub(super) fn run_worker(mailbox: &WorkerMailbox) {
        let Some(mut client) = TaskbarListClient::new() else {
            return;
        };

        while let Some(snapshot) = mailbox.recv() {
            client.apply(snapshot);
        }
    }
}
