//! System display sleep and screen saver idle inhibitor.
//!
//! Prevents desktop screen dimming, lockouts, and DPMS sleep during video playback.
//! - On Linux (Wayland/X11), communicates with `org.freedesktop.ScreenSaver` on the session bus,
//!   falling back to `org.freedesktop.portal.Inhibit` when unavailable (e.g. sandboxed Wayland).
//! - On Windows, calls Win32 `SetThreadExecutionState` to prevent display and system sleep.
//! - On other platforms, provides a safe zero-cost fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;

#[cfg(target_os = "linux")]
enum LinuxInhibitHandle {
    ScreenSaver {
        cookie: u32,
        conn: zbus::blocking::Connection,
    },
    Portal {
        request_path: zbus::zvariant::OwnedObjectPath,
        conn: zbus::blocking::Connection,
    },
}

#[cfg(target_os = "windows")]
mod windows_inhibit {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    pub fn inhibit_display() {
        // SAFETY: `SetThreadExecutionState` is a standard Win32 kernel32 API taking
        // a plain bitmask of `EXECUTION_STATE` flags with no pointer arguments or
        // memory safety preconditions.
        #[allow(unsafe_code)]
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        }
    }

    pub fn uninhibit_display() {
        // SAFETY: `SetThreadExecutionState` is a standard Win32 kernel32 API taking
        // `ES_CONTINUOUS` to clear previous system/display execution requirements.
        #[allow(unsafe_code)]
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Cross-platform system idle inhibitor managing screen-saver suspension during playback.
pub struct IdleInhibitor {
    is_active: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    handle: Arc<Mutex<Option<LinuxInhibitHandle>>>,
}

impl Default for IdleInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleInhibitor {
    /// Creates a new uninhibited `IdleInhibitor`.
    pub fn new() -> Self {
        Self {
            is_active: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            handle: Arc::new(Mutex::new(None)),
        }
    }

    /// Requests idle inhibition if playback is active.
    pub fn inhibit(&self) {
        if self.is_active.swap(true, Ordering::SeqCst) {
            return;
        }

        #[cfg(target_os = "linux")]
        {
            let handle_arc = self.handle.clone();
            let active_arc = self.is_active.clone();
            let _ = std::thread::Builder::new()
                .name("syncverse-idle-inhibit".to_string())
                .spawn(move || {
                    if let Ok(mut lock) = handle_arc.lock() {
                        if !active_arc.load(Ordering::Acquire) {
                            return;
                        }
                        if lock.is_none() {
                            if let Ok(conn) = zbus::blocking::Connection::session() {
                                let ss_res: Result<u32, _> = conn
                                    .call_method(
                                        Some("org.freedesktop.ScreenSaver"),
                                        "/org/freedesktop/ScreenSaver",
                                        Some("org.freedesktop.ScreenSaver"),
                                        "Inhibit",
                                        &("Syncverse", "Video Playback"),
                                    )
                                    .and_then(|reply| reply.body().deserialize());

                                if let Ok(cookie) = ss_res {
                                    if !active_arc.load(Ordering::Acquire) {
                                        let _ = conn.call_method(
                                            Some("org.freedesktop.ScreenSaver"),
                                            "/org/freedesktop/ScreenSaver",
                                            Some("org.freedesktop.ScreenSaver"),
                                            "UnInhibit",
                                            &(cookie,),
                                        );
                                    } else {
                                        *lock =
                                            Some(LinuxInhibitHandle::ScreenSaver { cookie, conn });
                                    }
                                } else {
                                    // Fallback to XDG Desktop Portal Inhibit (flag 8 = Idle)
                                    let mut options: std::collections::HashMap<
                                        &str,
                                        zbus::zvariant::Value<'_>,
                                    > = std::collections::HashMap::new();
                                    options.insert(
                                        "reason",
                                        zbus::zvariant::Value::from("Video Playback"),
                                    );
                                    let portal_res: Result<zbus::zvariant::OwnedObjectPath, _> =
                                        conn.call_method(
                                            Some("org.freedesktop.portal.Desktop"),
                                            "/org/freedesktop/portal/desktop",
                                            Some("org.freedesktop.portal.Inhibit"),
                                            "Inhibit",
                                            &("", 8u32, options),
                                        )
                                        .and_then(|reply| reply.body().deserialize());

                                    if let Ok(request_path) = portal_res {
                                        if !active_arc.load(Ordering::Acquire) {
                                            let _ = conn.call_method(
                                                Some("org.freedesktop.portal.Desktop"),
                                                request_path.as_str(),
                                                Some("org.freedesktop.portal.Request"),
                                                "Close",
                                                &(),
                                            );
                                        } else {
                                            *lock = Some(LinuxInhibitHandle::Portal {
                                                request_path,
                                                conn,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
        }

        #[cfg(target_os = "windows")]
        {
            windows_inhibit::inhibit_display();
        }
    }

    /// Releases idle inhibition when playback is paused or stopped.
    pub fn uninhibit(&self) {
        if !self.is_active.swap(false, Ordering::SeqCst) {
            return;
        }

        #[cfg(target_os = "linux")]
        {
            let handle_arc = self.handle.clone();
            let _ = std::thread::Builder::new()
                .name("syncverse-idle-uninhibit".to_string())
                .spawn(move || {
                    if let Ok(mut lock) = handle_arc.lock() {
                        match lock.take() {
                            Some(LinuxInhibitHandle::ScreenSaver { cookie, conn }) => {
                                let _ = conn.call_method(
                                    Some("org.freedesktop.ScreenSaver"),
                                    "/org/freedesktop/ScreenSaver",
                                    Some("org.freedesktop.ScreenSaver"),
                                    "UnInhibit",
                                    &(cookie,),
                                );
                            }
                            Some(LinuxInhibitHandle::Portal { request_path, conn }) => {
                                let _ = conn.call_method(
                                    Some("org.freedesktop.portal.Desktop"),
                                    request_path.as_str(),
                                    Some("org.freedesktop.portal.Request"),
                                    "Close",
                                    &(),
                                );
                            }
                            None => {}
                        }
                    }
                });
        }

        #[cfg(target_os = "windows")]
        {
            windows_inhibit::uninhibit_display();
        }
    }

    /// Returns whether idle inhibition is currently active.
    pub fn is_inhibited(&self) -> bool {
        self.is_active.load(Ordering::SeqCst)
    }
}

impl Drop for IdleInhibitor {
    fn drop(&mut self) {
        self.uninhibit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_inhibitor_lifecycle() {
        let inhibitor = IdleInhibitor::new();
        assert!(!inhibitor.is_inhibited());

        inhibitor.inhibit();
        assert!(inhibitor.is_inhibited());

        // Idempotent inhibit
        inhibitor.inhibit();
        assert!(inhibitor.is_inhibited());

        inhibitor.uninhibit();
        assert!(!inhibitor.is_inhibited());

        // Idempotent uninhibit
        inhibitor.uninhibit();
        assert!(!inhibitor.is_inhibited());
    }
}
