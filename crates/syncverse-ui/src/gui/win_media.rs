//! Zero-dependency Windows native global media keys and playback controls bridge.
//!
//! Provides a lightweight, crate-free bridge for hardware media keys and multimedia
//! app commands:
//! - On Windows, spawns a dedicated `"syncverse-win-media"` thread hosting a Win32
//!   message-only window (`HWND_MESSAGE`) via direct `user32.dll` / `kernel32.dll` FFI.
//!   Global media virtual keys (`VK_MEDIA_*`) are registered with `RegisterHotKey`
//!   (failing gracefully if another application owns a key), and `WM_HOTKEY` /
//!   `WM_APPCOMMAND` messages are dispatched straight into the UI command channel.
//! - On non-Windows platforms (Linux already uses [`crate::gui::mpris::MprisManager`]
//!   over D-Bus), provides a zero-thread, state-diffed metadata tracker with zero
//!   runtime overhead.
//!
//! Pure-Rust mapping helpers ([`map_media_vk_to_command`] and
//! [`map_appcommand_to_command`]) are compiled and tested on all platforms.

use std::sync::mpsc::Sender;
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(target_os = "windows")]
use std::sync::mpsc::Receiver;
#[cfg(target_os = "windows")]
use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::thread::JoinHandle;

use crate::command::PlayerCommand;

/// Win32 virtual-key code for Next Track (`VK_MEDIA_NEXT_TRACK`).
pub const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;

/// Win32 virtual-key code for Previous Track (`VK_MEDIA_PREV_TRACK`).
pub const VK_MEDIA_PREV_TRACK: u32 = 0xB1;

/// Win32 virtual-key code for Stop (`VK_MEDIA_STOP`).
pub const VK_MEDIA_STOP: u32 = 0xB2;

/// Win32 virtual-key code for Play/Pause (`VK_MEDIA_PLAY_PAUSE`).
pub const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

/// Win32 `WM_APPCOMMAND` code for Next Track (`APPCOMMAND_MEDIA_NEXTTRACK`).
pub const APPCOMMAND_MEDIA_NEXTTRACK: u32 = 11;

/// Win32 `WM_APPCOMMAND` code for Previous Track (`APPCOMMAND_MEDIA_PREVIOUSTRACK`).
pub const APPCOMMAND_MEDIA_PREVIOUSTRACK: u32 = 12;

/// Win32 `WM_APPCOMMAND` code for Stop (`APPCOMMAND_MEDIA_STOP`).
pub const APPCOMMAND_MEDIA_STOP: u32 = 13;

/// Win32 `WM_APPCOMMAND` code for Play/Pause (`APPCOMMAND_MEDIA_PLAY_PAUSE`).
pub const APPCOMMAND_MEDIA_PLAY_PAUSE: u32 = 14;

/// Win32 `WM_APPCOMMAND` code for Play (`APPCOMMAND_MEDIA_PLAY`).
pub const APPCOMMAND_MEDIA_PLAY: u32 = 46;

/// Win32 `WM_APPCOMMAND` code for Pause (`APPCOMMAND_MEDIA_PAUSE`).
pub const APPCOMMAND_MEDIA_PAUSE: u32 = 47;

/// Snapshot of active media metadata tracked by [`WindowsMediaController`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowsMediaMetadata {
    /// Active media title.
    pub title: String,
    /// Optional media artist or creator name.
    pub artist: String,
    /// Whether playback is currently active.
    pub is_playing: bool,
    /// Total media duration in milliseconds.
    pub duration_ms: u64,
    /// Current playback position in milliseconds.
    pub position_ms: u64,
}

/// Maps a Win32 `VK_MEDIA_*` virtual-key code to the corresponding [`PlayerCommand`].
///
/// Returns `None` for any unrecognised virtual-key code.
#[inline]
pub fn map_media_vk_to_command(vk: u32) -> Option<PlayerCommand> {
    match vk {
        VK_MEDIA_PLAY_PAUSE => Some(PlayerCommand::TogglePause),
        VK_MEDIA_STOP => Some(PlayerCommand::Stop),
        VK_MEDIA_NEXT_TRACK => Some(PlayerCommand::NextChapter),
        VK_MEDIA_PREV_TRACK => Some(PlayerCommand::PreviousChapter),
        _ => None,
    }
}

/// Maps a Win32 `APPCOMMAND_MEDIA_*` command code to the corresponding [`PlayerCommand`].
///
/// Returns `None` for any unrecognised application command code.
#[inline]
pub fn map_appcommand_to_command(appcommand: u32) -> Option<PlayerCommand> {
    match appcommand {
        APPCOMMAND_MEDIA_NEXTTRACK => Some(PlayerCommand::NextChapter),
        APPCOMMAND_MEDIA_PREVIOUSTRACK => Some(PlayerCommand::PreviousChapter),
        APPCOMMAND_MEDIA_STOP => Some(PlayerCommand::Stop),
        APPCOMMAND_MEDIA_PLAY_PAUSE | APPCOMMAND_MEDIA_PLAY | APPCOMMAND_MEDIA_PAUSE => {
            Some(PlayerCommand::TogglePause)
        }
        _ => None,
    }
}

/// Extracts the `APPCOMMAND_*` identifier from a `WM_APPCOMMAND` `lParam` value.
///
/// Matches Win32 `GET_APPCOMMAND_LPARAM(lParam)` by isolating bits `16..28`
/// (`HIWORD(lParam) & ~FAPPCOMMAND_MASK`, where `FAPPCOMMAND_MASK == 0xF000`).
#[cfg(any(target_os = "windows", test))]
#[inline]
const fn extract_appcommand_code(l_param: isize) -> u32 {
    (((l_param as usize) >> 16) & 0x0FFF) as u32
}

/// Cross-platform native Windows media-key and `WM_APPCOMMAND` controller.
///
/// On Windows, hosts a dedicated message-only window thread listening for global
/// `VK_MEDIA_*` hotkeys and `WM_APPCOMMAND` messages. On non-Windows platforms,
/// performs zero-thread, state-diffed metadata tracking.
pub struct WindowsMediaController {
    last_metadata: WindowsMediaMetadata,
    is_active: bool,
    #[cfg(target_os = "windows")]
    desired_active: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    thread_id: Arc<AtomicU32>,
    #[cfg(target_os = "windows")]
    shutdown: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    ready_rx: Option<Receiver<u32>>,
    #[cfg(target_os = "windows")]
    worker: Option<JoinHandle<()>>,
}

impl Default for WindowsMediaController {
    fn default() -> Self {
        Self::noop()
    }
}

impl WindowsMediaController {
    /// Starts the native Windows global media-key bridge forwarding commands into `command_tx`.
    ///
    /// On Windows, spawns a dedicated `"syncverse-win-media"` thread with a message-only
    /// window (`HWND_MESSAGE`). Global `VK_MEDIA_*` hotkeys are NOT held while idle; call
    /// [`Self::set_active`] with `true` when media is loaded/active and `false` when idle
    /// so Syncverse never steals media keys from other applications.
    /// On non-Windows platforms, returns a lightweight state-tracking controller with no
    /// spawned OS threads.
    pub fn start(command_tx: Sender<PlayerCommand>) -> Self {
        #[cfg(target_os = "windows")]
        {
            let desired_active = Arc::new(AtomicBool::new(false));
            let thread_id = Arc::new(AtomicU32::new(0));
            let shutdown = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<u32>(1);

            let desired_clone = Arc::clone(&desired_active);
            let tid_clone = Arc::clone(&thread_id);
            let shutdown_clone = Arc::clone(&shutdown);
            let worker = std::thread::Builder::new()
                .name("syncverse-win-media".to_string())
                .spawn(move || {
                    windows_media::run_worker(
                        command_tx,
                        desired_clone,
                        tid_clone,
                        shutdown_clone,
                        ready_tx,
                    );
                })
                .ok();
            let ready_rx = if worker.is_some() {
                Some(ready_rx)
            } else {
                None
            };

            Self {
                last_metadata: WindowsMediaMetadata::default(),
                is_active: false,
                desired_active,
                thread_id,
                shutdown,
                ready_rx,
                worker,
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            let _ = command_tx;
            Self::noop()
        }
    }

    /// Creates a no-op controller that tracks metadata in memory without spawning any
    /// OS threads or registering hotkeys on any platform.
    ///
    /// Intended for headless runs and deterministic tests.
    pub fn noop() -> Self {
        Self {
            last_metadata: WindowsMediaMetadata::default(),
            is_active: false,
            #[cfg(target_os = "windows")]
            desired_active: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "windows")]
            thread_id: Arc::new(AtomicU32::new(0)),
            #[cfg(target_os = "windows")]
            shutdown: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "windows")]
            ready_rx: None,
            #[cfg(target_os = "windows")]
            worker: None,
        }
    }

    /// Enables or disables global `VK_MEDIA_*` hotkey registration.
    ///
    /// Deduplicated: calling with the current state is a zero-cost no-op.
    /// On Windows, posts `WM_APP + 1` to the message-only window thread so hotkeys are
    /// registered only while media is active and released immediately when idle.
    pub fn set_active(&mut self, active: bool) {
        if self.is_active == active {
            return;
        }
        self.is_active = active;
        #[cfg(target_os = "windows")]
        {
            self.desired_active.store(active, Ordering::Release);
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                windows_media::post_set_active(tid, active);
            }
        }
    }

    /// Returns whether global media-key capture is currently marked active.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.is_active
    }

    /// Updates tracked media metadata using equality diffing so unchanged snapshots
    /// incur zero overhead.
    #[inline]
    pub fn update_metadata(&mut self, metadata: WindowsMediaMetadata) {
        if self.last_metadata == metadata {
            return;
        }
        self.last_metadata = metadata;
    }

    /// Returns a reference to the most recently recorded [`WindowsMediaMetadata`].
    #[inline]
    pub fn last_metadata(&self) -> &WindowsMediaMetadata {
        &self.last_metadata
    }
}

impl Drop for WindowsMediaController {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self.shutdown.store(true, Ordering::Release);
            let mut tid = self.thread_id.load(Ordering::Acquire);
            if tid == 0 {
                if let Some(rx) = self.ready_rx.take() {
                    if let Ok(ready_tid) = rx.recv() {
                        tid = ready_tid;
                    }
                }
            }
            if tid != 0 {
                windows_media::post_quit(tid);
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_media {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::mpsc::SyncSender;

    const HWND_MESSAGE: *mut c_void = (-3isize) as *mut c_void;
    const WM_DESTROY: u32 = 0x0002;
    const WM_QUIT: u32 = 0x0012;
    const WM_HOTKEY: u32 = 0x0312;
    const WM_APPCOMMAND: u32 = 0x0319;
    const WM_APP_SET_ACTIVE: u32 = 0x8001; // WM_APP + 1
    const PM_NOREMOVE: u32 = 0x0000;

    const HOTKEY_ID_NEXT: i32 = 1;
    const HOTKEY_ID_PREV: i32 = 2;
    const HOTKEY_ID_STOP: i32 = 3;
    const HOTKEY_ID_PLAY_PAUSE: i32 = 4;

    const HOTKEYS: &[(i32, u32)] = &[
        (HOTKEY_ID_NEXT, VK_MEDIA_NEXT_TRACK),
        (HOTKEY_ID_PREV, VK_MEDIA_PREV_TRACK),
        (HOTKEY_ID_STOP, VK_MEDIA_STOP),
        (HOTKEY_ID_PLAY_PAUSE, VK_MEDIA_PLAY_PAUSE),
    ];

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[allow(unsafe_code)]
    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn UnregisterClassW(lp_class_name: *const u16, h_instance: *mut c_void) -> i32;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(h_wnd: *mut c_void) -> i32;
        fn DefWindowProcW(
            h_wnd: *mut c_void,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> isize;
        fn PeekMessageW(
            lp_msg: *mut Msg,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
        ) -> i32;
        fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn PostThreadMessageW(
            id_thread: u32,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> i32;
        fn RegisterHotKey(
            h_wnd: *mut c_void,
            id: i32,
            fs_modifiers: u32,
            vk: u32,
        ) -> i32;
        fn UnregisterHotKey(h_wnd: *mut c_void, id: i32) -> i32;
    }

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn GetCurrentThreadId() -> u32;
    }

    thread_local! {
        static THREAD_CMD_TX: RefCell<Option<Sender<PlayerCommand>>> = const { RefCell::new(None) };
    }

    // SAFETY: Win32 window procedure invoked on the owning message-loop thread for our registered class.
    #[allow(unsafe_code)]
    unsafe extern "system" fn wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match msg {
            WM_APPCOMMAND => {
                let appcmd = extract_appcommand_code(l_param);
                if let Some(cmd) = map_appcommand_to_command(appcmd) {
                    THREAD_CMD_TX.with(|cell| {
                        if let Ok(guard) = cell.try_borrow() {
                            if let Some(ref tx) = *guard {
                                let _ = tx.send(cmd);
                            }
                        }
                    });
                    return 1;
                }
                DefWindowProcW(hwnd, msg, w_param, l_param)
            }
            WM_DESTROY => 0,
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    fn encode_utf16_nul(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn post_quit(thread_id: u32) {
        // SAFETY: `PostThreadMessageW` posts `WM_QUIT` with integer parameters only and
        // has no pointer preconditions. Returning `0` if the target thread already exited
        // is harmless and handled safely.
        #[allow(unsafe_code)]
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
        }
    }

    pub(super) fn post_set_active(thread_id: u32, active: bool) {
        // SAFETY: `PostThreadMessageW` posts `WM_APP_SET_ACTIVE` with integer parameters
        // only and has no pointer preconditions. Returning `0` if the target thread already
        // exited is harmless and handled safely.
        #[allow(unsafe_code)]
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_APP_SET_ACTIVE, usize::from(active), 0);
        }
    }

    // SAFETY: Caller must pass a valid message-only `hwnd` owned by the current thread.
    #[allow(unsafe_code)]
    unsafe fn sync_hotkeys(
        hwnd: *mut c_void,
        registered_ids: &mut [bool; HOTKEYS.len()],
        active: bool,
    ) {
        for (idx, &(id, vk)) in HOTKEYS.iter().enumerate() {
            if active && !registered_ids[idx] {
                // Gracefully ignore keys already owned by another application.
                if RegisterHotKey(hwnd, id, 0, vk) != 0 {
                    registered_ids[idx] = true;
                }
            } else if !active && registered_ids[idx] {
                let _ = UnregisterHotKey(hwnd, id);
                registered_ids[idx] = false;
            }
        }
    }

    pub(super) fn run_worker(
        command_tx: Sender<PlayerCommand>,
        desired_active: Arc<AtomicBool>,
        thread_id: Arc<AtomicU32>,
        shutdown: Arc<AtomicBool>,
        ready_tx: SyncSender<u32>,
    ) {
        // SAFETY: Calls standard Win32 message-queue creation, window class registration,
        // message-only window creation (`HWND_MESSAGE`), hotkey registration, and the
        // blocking message pump strictly on this dedicated worker thread. All UTF-16
        // buffers outlive every Win32 call that borrows them, `THREAD_CMD_TX` is set
        // before any window exists and cleared after `DestroyWindow`, and all acquired
        // hotkeys, window handle, and class registration are released prior to return.
        #[allow(unsafe_code)]
        unsafe {
            let mut msg = Msg {
                hwnd: ptr::null_mut(),
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt: Point { x: 0, y: 0 },
            };

            // Force Win32 to allocate this thread's message queue before publishing `tid`
            // so `Drop`'s `PostThreadMessageW(tid, WM_QUIT, 0, 0)` cannot race queue setup.
            let _ = PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);

            if shutdown.load(Ordering::Acquire) {
                let _ = ready_tx.send(0);
                return;
            }

            let tid = GetCurrentThreadId();
            let h_instance = GetModuleHandleW(ptr::null());
            let class_name = encode_utf16_nul(&format!("SyncverseWinMedia_{tid}"));
            let window_name = encode_utf16_nul("Syncverse Media Keys");

            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance,
                h_icon: ptr::null_mut(),
                h_cursor: ptr::null_mut(),
                hbr_background: ptr::null_mut(),
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
            };

            if RegisterClassW(&wc) == 0 {
                let _ = ready_tx.send(0);
                return;
            }

            THREAD_CMD_TX.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    *guard = Some(command_tx.clone());
                }
            });

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                h_instance,
                ptr::null_mut(),
            );

            if hwnd.is_null() {
                THREAD_CMD_TX.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        *guard = None;
                    }
                });
                let _ = UnregisterClassW(class_name.as_ptr(), h_instance);
                let _ = ready_tx.send(0);
                return;
            }

            let mut registered_ids = [false; HOTKEYS.len()];

            thread_id.store(tid, Ordering::Release);
            let _ = ready_tx.send(tid);

            // Apply any activation request that arrived before `thread_id` was published.
            if desired_active.load(Ordering::Acquire) {
                sync_hotkeys(hwnd, &mut registered_ids, true);
            }

            if !shutdown.load(Ordering::Acquire) {
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_APP_SET_ACTIVE {
                        let active = msg.w_param != 0;
                        sync_hotkeys(hwnd, &mut registered_ids, active);
                        continue;
                    }
                    if msg.message == WM_HOTKEY {
                        let vk = (((msg.l_param as usize) >> 16) & 0xFFFF) as u32;
                        if let Some(cmd) = map_media_vk_to_command(vk) {
                            let _ = command_tx.send(cmd);
                        }
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    let _ = DispatchMessageW(&msg);
                }
            }

            sync_hotkeys(hwnd, &mut registered_ids, false);
            let _ = DestroyWindow(hwnd);
            THREAD_CMD_TX.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    *guard = None;
                }
            });
            let _ = UnregisterClassW(class_name.as_ptr(), h_instance);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_appcommand_strips_device_flags() {
        let l_param = ((APPCOMMAND_MEDIA_PLAY_PAUSE | 0x8000) << 16) as isize;
        assert_eq!(extract_appcommand_code(l_param), APPCOMMAND_MEDIA_PLAY_PAUSE);

        let l_param_oem = ((APPCOMMAND_MEDIA_STOP | 0x1000) << 16) as isize;
        assert_eq!(extract_appcommand_code(l_param_oem), APPCOMMAND_MEDIA_STOP);
    }
}
