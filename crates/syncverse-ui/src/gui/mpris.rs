//! MPRIS v2 D-Bus interface integration (`org.mpris.MediaPlayer2`).
//!
//! Enables native desktop integration on Linux (Fedora Wayland/X11), allowing GNOME Shell
//! quick-settings media controls, lock screen widgets, and multimedia keyboard keys
//! to natively display and control Syncverse playback.

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use crate::command::PlayerCommand;

/// All 22 video, audio, and playlist MIME types supported by Syncverse,
/// matching `assets/syncverse.desktop` plus PLS and XSPF playlists.
pub const SUPPORTED_MIME_TYPES: &[&str] = &[
    "video/x-matroska",
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-msvideo",
    "video/mp2t",
    "video/x-flv",
    "video/ogg",
    "audio/ogg",
    "audio/mpeg",
    "audio/mp4",
    "audio/x-matroska",
    "audio/flac",
    "audio/x-flac",
    "audio/wav",
    "audio/x-wav",
    "audio/aac",
    "audio/opus",
    "audio/x-mpegurl",
    "application/vnd.apple.mpegurl",
    "audio/x-scpls",
    "application/xspf+xml",
];

/// MPRIS2 property-change commands emitted by external D-Bus clients (e.g. `playerctl`, GNOME Shell).
#[derive(Debug, Clone, PartialEq)]
pub enum MprisCommand {
    /// Request to change playback speed ratio (clamped to `[0.25, 3.0]`).
    SetRate(f64),
    /// Request to change MPRIS2 loop status (`"None"`, `"Track"`, or `"Playlist"`).
    SetLoopStatus(String),
    /// Request to toggle playlist shuffle mode.
    SetShuffle(bool),
}

/// Shared playback metadata and state tracked by the MPRIS D-Bus service.
#[derive(Debug, Clone)]
pub struct MprisPlaybackState {
    /// Active media title.
    pub title: String,
    /// Playback status: "Playing", "Paused", or "Stopped".
    pub status: String,
    /// Current playback position in microseconds.
    pub position_us: i64,
    /// Media total duration in microseconds.
    pub duration_us: i64,
    /// Volume ratio [0.0, 1.0].
    pub volume: f64,
    /// Optional `file://` or HTTP URL to cover art (`mpris:artUrl`).
    pub art_url: Option<String>,
    /// Optional media artist / creator (`xesam:artist`).
    pub artist: Option<String>,
    /// Playback speed multiplier (default `1.0`).
    pub rate: f64,
    /// MPRIS2 loop status: `"None"`, `"Track"`, or `"Playlist"` (default `"None"`).
    pub loop_status: String,
    /// Whether playlist shuffle is enabled (default `false`).
    pub shuffle: bool,
}

impl Default for MprisPlaybackState {
    fn default() -> Self {
        Self {
            title: String::new(),
            status: String::new(),
            position_us: 0,
            duration_us: 0,
            volume: 0.0,
            art_url: None,
            artist: None,
            rate: 1.0,
            loop_status: "None".to_string(),
            shuffle: false,
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_mpris {
    use super::*;
    use std::collections::HashMap;
    use zbus::zvariant::{ObjectPath, Value};

    pub const PRIMARY_BUS_NAME: &str = "org.mpris.MediaPlayer2.syncverse";
    pub const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
    pub const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
    pub const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

    /// Signal payload sent from `MprisManager` to the background D-Bus thread.
    pub enum MprisSignal {
        /// Emits `org.freedesktop.DBus.Properties.PropertiesChanged`.
        Properties(MprisPropertyUpdate),
        /// Emits `org.mpris.MediaPlayer2.Player.Seeked(position_us)`.
        Seeked(i64),
    }

    /// Property delta payload for `PropertiesChanged`.
    pub struct MprisPropertyUpdate {
        pub status: Option<String>,
        pub metadata: Option<HashMap<String, Value<'static>>>,
        pub volume: Option<f64>,
        pub rate: Option<f64>,
        pub loop_status: Option<String>,
        pub shuffle: Option<bool>,
    }

    /// Builds the MPRIS v2 metadata dictionary with a spec-compliant `ObjectPath` track ID.
    pub fn build_metadata(st: &MprisPlaybackState) -> HashMap<String, Value<'static>> {
        let mut map = HashMap::new();
        map.insert("xesam:title".to_string(), Value::from(st.title.clone()));
        map.insert("mpris:length".to_string(), Value::from(st.duration_us));
        if let Ok(track_id) = ObjectPath::try_from("/org/syncverse/current_track") {
            map.insert("mpris:trackid".to_string(), Value::from(track_id));
        }
        if let Some(ref art_url) = st.art_url {
            if !art_url.is_empty() {
                map.insert("mpris:artUrl".to_string(), Value::from(art_url.clone()));
            }
        }
        if let Some(ref artist) = st.artist {
            if !artist.is_empty() {
                map.insert(
                    "xesam:artist".to_string(),
                    Value::from(vec![artist.clone()]),
                );
            }
        }
        map
    }

    pub struct MediaPlayer2Root;

    #[zbus::interface(name = "org.mpris.MediaPlayer2")]
    impl MediaPlayer2Root {
        fn raise(&self) {}
        fn quit(&self) {}

        #[zbus(property)]
        fn can_quit(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn can_raise(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn has_track_list(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn identity(&self) -> &str {
            "Syncverse"
        }

        #[zbus(property)]
        fn desktop_entry(&self) -> &str {
            "syncverse"
        }

        #[zbus(property)]
        fn supported_uri_schemes(&self) -> Vec<&str> {
            vec!["file"]
        }

        #[zbus(property)]
        fn supported_mime_types(&self) -> Vec<&str> {
            SUPPORTED_MIME_TYPES.to_vec()
        }
    }

    pub struct MediaPlayer2Player {
        command_tx: Sender<PlayerCommand>,
        mpris_cmd_tx: Sender<MprisCommand>,
        state: Arc<Mutex<MprisPlaybackState>>,
    }

    impl MediaPlayer2Player {
        pub fn new(
            command_tx: Sender<PlayerCommand>,
            mpris_cmd_tx: Sender<MprisCommand>,
            state: Arc<Mutex<MprisPlaybackState>>,
        ) -> Self {
            Self {
                command_tx,
                mpris_cmd_tx,
                state,
            }
        }
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl MediaPlayer2Player {
        fn next(&self) {
            let _ = self.command_tx.send(PlayerCommand::NextChapter);
        }

        fn previous(&self) {
            let _ = self.command_tx.send(PlayerCommand::PreviousChapter);
        }

        fn pause(&self) {
            let is_playing = self.state.lock().map(|s| s.status == "Playing").unwrap_or(false);
            if is_playing {
                let _ = self.command_tx.send(PlayerCommand::TogglePause);
            }
        }

        fn play_pause(&self) {
            let _ = self.command_tx.send(PlayerCommand::TogglePause);
        }

        fn stop(&self) {
            let _ = self.command_tx.send(PlayerCommand::Stop);
        }

        fn play(&self) {
            let is_paused = self.state.lock().map(|s| s.status != "Playing").unwrap_or(true);
            if is_paused {
                let _ = self.command_tx.send(PlayerCommand::TogglePause);
            }
        }

        fn seek(&self, offset_us: i64) {
            let current_ms = self.state.lock().map(|s| s.position_us / 1000).unwrap_or(0);
            let offset_ms = offset_us / 1000;
            let target_ms = (current_ms + offset_ms).max(0) as u64;
            let _ = self.command_tx.send(PlayerCommand::Seek(target_ms));
        }

        fn set_position(&self, _track_id: zbus::zvariant::ObjectPath<'_>, position_us: i64) {
            let target_ms = (position_us / 1000).max(0) as u64;
            let _ = self.command_tx.send(PlayerCommand::Seek(target_ms));
        }

        #[zbus(property)]
        fn playback_status(&self) -> String {
            self.state.lock().map(|s| s.status.clone()).unwrap_or_else(|_| "Stopped".to_string())
        }

        #[zbus(property)]
        fn loop_status(&self) -> String {
            self.state
                .lock()
                .map(|s| s.loop_status.clone())
                .unwrap_or_else(|_| "None".to_string())
        }

        #[zbus(property)]
        fn set_loop_status(&self, status: String) {
            let normalized = match status.as_str() {
                "None" | "Track" | "Playlist" => status,
                _ => return,
            };
            if let Ok(mut st) = self.state.lock() {
                st.loop_status = normalized.clone();
            }
            let _ = self.command_tx.send(PlayerCommand::SetLoop(normalized != "None"));
            let _ = self
                .mpris_cmd_tx
                .send(MprisCommand::SetLoopStatus(normalized));
        }

        #[zbus(property)]
        fn rate(&self) -> f64 {
            self.state.lock().map(|s| s.rate).unwrap_or(1.0)
        }

        #[zbus(property)]
        fn set_rate(&self, rate: f64) {
            if !rate.is_finite() || rate <= 0.0 {
                return;
            }
            let clamped = rate.clamp(0.25, 3.0);
            if let Ok(mut st) = self.state.lock() {
                st.rate = clamped;
            }
            let _ = self.command_tx.send(PlayerCommand::SetSpeed(clamped));
            let _ = self.mpris_cmd_tx.send(MprisCommand::SetRate(clamped));
        }

        #[zbus(property)]
        fn shuffle(&self) -> bool {
            self.state.lock().map(|s| s.shuffle).unwrap_or(false)
        }

        #[zbus(property)]
        fn set_shuffle(&self, shuffle: bool) {
            if let Ok(mut st) = self.state.lock() {
                st.shuffle = shuffle;
            }
            let _ = self.mpris_cmd_tx.send(MprisCommand::SetShuffle(shuffle));
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, Value<'static>> {
            if let Ok(st) = self.state.lock() {
                build_metadata(&st)
            } else {
                HashMap::new()
            }
        }

        #[zbus(property)]
        fn volume(&self) -> f64 {
            self.state.lock().map(|s| s.volume).unwrap_or(1.0)
        }

        #[zbus(property)]
        fn set_volume(&self, volume: f64) {
            let _ = self.command_tx.send(PlayerCommand::SetVolume(volume as f32));
        }

        #[zbus(property)]
        fn position(&self) -> i64 {
            self.state.lock().map(|s| s.position_us).unwrap_or(0)
        }

        #[zbus(property)]
        fn minimum_rate(&self) -> f64 {
            0.25
        }

        #[zbus(property)]
        fn maximum_rate(&self) -> f64 {
            3.0
        }

        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_pause(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_seek(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_control(&self) -> bool {
            true
        }
    }
}

/// Manages the MPRIS v2 D-Bus background connection and telemetry updates.
pub struct MprisManager {
    state: Arc<Mutex<MprisPlaybackState>>,
    #[cfg(target_os = "linux")]
    notify_tx: Option<Sender<linux_mpris::MprisSignal>>,
    mpris_cmd_rx: Mutex<std::sync::mpsc::Receiver<MprisCommand>>,
    art_temp_path: Mutex<Option<PathBuf>>,
    _handle: Option<std::thread::JoinHandle<()>>,
    last_title: String,
    last_playing: Option<bool>,
    last_pos_sec: u64,
    last_dur_ms: u64,
    last_vol_milli: u32,
    last_rate_milli: u32,
    last_loop_status: String,
    last_shuffle: bool,
}

impl MprisManager {
    /// Attempts to register and start the MPRIS v2 D-Bus service on the session bus.
    pub fn start(command_tx: Sender<PlayerCommand>) -> Self {
        let state = Arc::new(Mutex::new(MprisPlaybackState {
            title: "Syncverse".to_string(),
            status: "Stopped".to_string(),
            position_us: 0,
            duration_us: 0,
            volume: 1.0,
            art_url: None,
            artist: None,
            rate: 1.0,
            loop_status: "None".to_string(),
            shuffle: false,
        }));
        let (mpris_cmd_tx, mpris_cmd_rx) = std::sync::mpsc::channel::<MprisCommand>();

        #[cfg(target_os = "linux")]
        {
            let s_clone = state.clone();
            let (notify_tx, notify_rx) =
                std::sync::mpsc::channel::<linux_mpris::MprisSignal>();
            let handle = std::thread::Builder::new()
                .name("syncverse-mpris".to_string())
                .spawn(move || {
                    let root = linux_mpris::MediaPlayer2Root;
                    let player =
                        linux_mpris::MediaPlayer2Player::new(command_tx, mpris_cmd_tx, s_clone);

                    let conn_res = zbus::blocking::connection::Builder::session()
                        .and_then(|b| b.serve_at(linux_mpris::MPRIS_OBJECT_PATH, root))
                        .and_then(|b| b.serve_at(linux_mpris::MPRIS_OBJECT_PATH, player))
                        .and_then(|b| b.build());

                    if let Ok(conn) = conn_res {
                        let primary_taken = !matches!(
                            conn.request_name_with_flags(
                                linux_mpris::PRIMARY_BUS_NAME,
                                zbus::fdo::RequestNameFlags::DoNotQueue.into(),
                            ),
                            Ok(zbus::fdo::RequestNameReply::PrimaryOwner)
                                | Ok(zbus::fdo::RequestNameReply::AlreadyOwner)
                        );
                        if primary_taken {
                            let fallback_name = format!(
                                "{}.instance{}",
                                linux_mpris::PRIMARY_BUS_NAME,
                                std::process::id()
                            );
                            let _ = conn.request_name(fallback_name.as_str());
                        }

                        while let Ok(signal) = notify_rx.recv() {
                            match signal {
                                linux_mpris::MprisSignal::Properties(update) => {
                                    let mut changed: std::collections::HashMap<
                                        &str,
                                        zbus::zvariant::Value<'static>,
                                    > = std::collections::HashMap::new();
                                    if let Some(status) = update.status {
                                        changed.insert(
                                            "PlaybackStatus",
                                            zbus::zvariant::Value::from(status),
                                        );
                                    }
                                    if let Some(metadata) = update.metadata {
                                        changed.insert(
                                            "Metadata",
                                            zbus::zvariant::Value::from(metadata),
                                        );
                                    }
                                    if let Some(volume) = update.volume {
                                        changed
                                            .insert("Volume", zbus::zvariant::Value::from(volume));
                                    }
                                    if let Some(rate) = update.rate {
                                        changed.insert("Rate", zbus::zvariant::Value::from(rate));
                                    }
                                    if let Some(loop_status) = update.loop_status {
                                        changed.insert(
                                            "LoopStatus",
                                            zbus::zvariant::Value::from(loop_status),
                                        );
                                    }
                                    if let Some(shuffle) = update.shuffle {
                                        changed
                                            .insert("Shuffle", zbus::zvariant::Value::from(shuffle));
                                    }
                                    if !changed.is_empty() {
                                        let invalidated: Vec<&str> = Vec::new();
                                        let _ = conn.emit_signal(
                                            None::<zbus::names::BusName<'_>>,
                                            linux_mpris::MPRIS_OBJECT_PATH,
                                            linux_mpris::DBUS_PROPERTIES_INTERFACE,
                                            "PropertiesChanged",
                                            &(
                                                linux_mpris::MPRIS_PLAYER_INTERFACE,
                                                changed,
                                                invalidated,
                                            ),
                                        );
                                    }
                                }
                                linux_mpris::MprisSignal::Seeked(position_us) => {
                                    let _ = conn.emit_signal(
                                        None::<zbus::names::BusName<'_>>,
                                        linux_mpris::MPRIS_OBJECT_PATH,
                                        linux_mpris::MPRIS_PLAYER_INTERFACE,
                                        "Seeked",
                                        &(position_us,),
                                    );
                                }
                            }
                        }
                    }
                })
                .ok();

            Self {
                state,
                notify_tx: Some(notify_tx),
                mpris_cmd_rx: Mutex::new(mpris_cmd_rx),
                art_temp_path: Mutex::new(None),
                _handle: handle,
                last_title: String::new(),
                last_playing: None,
                last_pos_sec: 0,
                last_dur_ms: 0,
                last_vol_milli: 0,
                last_rate_milli: 1000,
                last_loop_status: "None".to_string(),
                last_shuffle: false,
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (command_tx, mpris_cmd_tx);
            Self {
                state,
                mpris_cmd_rx: Mutex::new(mpris_cmd_rx),
                art_temp_path: Mutex::new(None),
                _handle: None,
                last_title: String::new(),
                last_playing: None,
                last_pos_sec: 0,
                last_dur_ms: 0,
                last_vol_milli: 0,
                last_rate_milli: 1000,
                last_loop_status: "None".to_string(),
                last_shuffle: false,
            }
        }
    }

    /// Updates current media and playback telemetry exposed on D-Bus.
    ///
    /// Caches the last published quantized state (`position_ms / 1000`, `volume` in milli-units)
    /// so redundant per-frame UI updates return immediately without locking the shared mutex
    /// or allocating strings. Emits `PropertiesChanged` signals on D-Bus when playback status,
    /// metadata, or volume changes.
    pub fn update(
        &mut self,
        title: &str,
        is_playing: bool,
        position_ms: u64,
        duration_ms: u64,
        volume: f32,
    ) {
        let pos_sec = position_ms / 1000;
        let vol_milli = (volume.clamp(0.0, 2.0) * 1000.0).round() as u32;

        if self.last_playing == Some(is_playing)
            && self.last_title == title
            && self.last_pos_sec == pos_sec
            && self.last_dur_ms == duration_ms
            && self.last_vol_milli == vol_milli
        {
            return;
        }

        let volume_changed = self.last_vol_milli != vol_milli;

        self.last_title.clear();
        self.last_title.push_str(title);
        self.last_playing = Some(is_playing);
        self.last_pos_sec = pos_sec;
        self.last_dur_ms = duration_ms;
        self.last_vol_milli = vol_milli;

        let mut status_changed: Option<String> = None;
        let mut metadata_changed = false;
        #[cfg(target_os = "linux")]
        let mut metadata_snapshot = None;

        if let Ok(mut st) = self.state.lock() {
            if st.title != title {
                st.title.clear();
                st.title.push_str(title);
                metadata_changed = true;
            }
            let target_status = if is_playing {
                "Playing"
            } else if position_ms > 0 {
                "Paused"
            } else {
                "Stopped"
            };
            if st.status != target_status {
                st.status.clear();
                st.status.push_str(target_status);
                status_changed = Some(target_status.to_string());
            }
            let duration_us = (duration_ms as i64) * 1000;
            if st.duration_us != duration_us {
                st.duration_us = duration_us;
                metadata_changed = true;
            }
            st.position_us = (position_ms as i64) * 1000;
            st.volume = volume as f64;

            #[cfg(target_os = "linux")]
            if metadata_changed {
                metadata_snapshot = Some(linux_mpris::build_metadata(&st));
            }
        }

        #[cfg(target_os = "linux")]
        if let Some(ref tx) = self.notify_tx {
            let vol_opt = if volume_changed {
                Some(volume as f64)
            } else {
                None
            };
            if status_changed.is_some() || metadata_snapshot.is_some() || vol_opt.is_some() {
                let _ = tx.send(linux_mpris::MprisSignal::Properties(
                    linux_mpris::MprisPropertyUpdate {
                        status: status_changed,
                        metadata: metadata_snapshot,
                        volume: vol_opt,
                        rate: None,
                        loop_status: None,
                        shuffle: None,
                    },
                ));
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (status_changed, metadata_changed, volume_changed);
        }
    }

    /// Writes optional cover-art image bytes to `$XDG_RUNTIME_DIR/syncverse-mpris-art.img`
    /// (falling back to the system temp directory) so GNOME/KDE lock-screen widgets can
    /// render `mpris:artUrl`. Passing `None` clears the artwork and removes the temp file.
    pub fn set_cover_art_bytes(&self, bytes: Option<&[u8]>) {
        let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let art_path = base_dir.join("syncverse-mpris-art.img");

        let new_art_url = match bytes {
            Some(data) if !data.is_empty() => {
                if std::fs::write(&art_path, data).is_ok() {
                    if let Ok(mut guard) = self.art_temp_path.lock() {
                        *guard = Some(art_path.clone());
                    }
                    Some(format!("file://{}", art_path.display()))
                } else {
                    None
                }
            }
            _ => {
                if let Ok(mut guard) = self.art_temp_path.lock() {
                    if let Some(prev) = guard.take() {
                        let _ = std::fs::remove_file(prev);
                    }
                }
                None
            }
        };

        #[cfg(target_os = "linux")]
        let mut metadata_snapshot = None;

        if let Ok(mut st) = self.state.lock() {
            if st.art_url != new_art_url {
                st.art_url = new_art_url;
                #[cfg(target_os = "linux")]
                {
                    metadata_snapshot = Some(linux_mpris::build_metadata(&st));
                }
            }
        }

        #[cfg(target_os = "linux")]
        if let (Some(ref tx), Some(metadata)) = (&self.notify_tx, metadata_snapshot) {
            let _ = tx.send(linux_mpris::MprisSignal::Properties(
                linux_mpris::MprisPropertyUpdate {
                    status: None,
                    metadata: Some(metadata),
                    volume: None,
                    rate: None,
                    loop_status: None,
                    shuffle: None,
                },
            ));
        }
    }

    /// Updates MPRIS2 `Rate`, `LoopStatus` (`"None" | "Track" | "Playlist"`), and `Shuffle`
    /// state and emits a `PropertiesChanged` D-Bus signal whenever any of the 3 fields changes.
    pub fn update_state(&mut self, rate: f64, loop_status: &str, shuffle: bool) {
        let clamped_rate = if rate.is_finite() {
            rate.clamp(0.25, 3.0)
        } else {
            1.0
        };
        let normalized_loop = match loop_status {
            "None" | "Track" | "Playlist" => loop_status,
            _ => "None",
        };
        let rate_milli = (clamped_rate * 1000.0).round() as u32;

        let rate_changed = self.last_rate_milli != rate_milli;
        let loop_changed = self.last_loop_status != normalized_loop;
        let shuffle_changed = self.last_shuffle != shuffle;

        if !rate_changed && !loop_changed && !shuffle_changed {
            return;
        }

        self.last_rate_milli = rate_milli;
        self.last_loop_status.clear();
        self.last_loop_status.push_str(normalized_loop);
        self.last_shuffle = shuffle;

        if let Ok(mut st) = self.state.lock() {
            st.rate = clamped_rate;
            st.loop_status.clear();
            st.loop_status.push_str(normalized_loop);
            st.shuffle = shuffle;
        }

        #[cfg(target_os = "linux")]
        if let Some(ref tx) = self.notify_tx {
            let _ = tx.send(linux_mpris::MprisSignal::Properties(
                linux_mpris::MprisPropertyUpdate {
                    status: None,
                    metadata: None,
                    volume: None,
                    rate: rate_changed.then_some(clamped_rate),
                    loop_status: loop_changed.then(|| normalized_loop.to_string()),
                    shuffle: shuffle_changed.then_some(shuffle),
                },
            ));
        }
    }

    /// Drains any pending [`MprisCommand`] property-setter requests sent by external D-Bus clients.
    pub fn poll_mpris_commands(&self) -> Vec<MprisCommand> {
        let mut out = Vec::new();
        if let Ok(rx) = self.mpris_cmd_rx.lock() {
            while let Ok(cmd) = rx.try_recv() {
                out.push(cmd);
            }
        }
        out
    }

    /// Returns a cloned snapshot of the current [`MprisPlaybackState`].
    pub fn snapshot_state(&self) -> MprisPlaybackState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Emits the MPRIS2 `Seeked` D-Bus signal after a seek operation completes.
    pub fn emit_seeked(&self, position_us: i64) {
        if let Ok(mut st) = self.state.lock() {
            st.position_us = position_us;
        }
        #[cfg(target_os = "linux")]
        if let Some(ref tx) = self.notify_tx {
            let _ = tx.send(linux_mpris::MprisSignal::Seeked(position_us));
        }
    }
}

impl Drop for MprisManager {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.art_temp_path.lock() {
            if let Some(path) = guard.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_mime_types_matches_desktop_entry() {
        assert_eq!(SUPPORTED_MIME_TYPES.len(), 22);
        for expected in [
            "video/x-matroska",
            "video/mp4",
            "video/webm",
            "video/quicktime",
            "video/x-msvideo",
            "video/mp2t",
            "video/x-flv",
            "video/ogg",
            "audio/ogg",
            "audio/mpeg",
            "audio/mp4",
            "audio/x-matroska",
            "audio/flac",
            "audio/x-flac",
            "audio/wav",
            "audio/x-wav",
            "audio/aac",
            "audio/opus",
            "audio/x-mpegurl",
            "application/vnd.apple.mpegurl",
            "audio/x-scpls",
            "application/xspf+xml",
        ] {
            assert!(
                SUPPORTED_MIME_TYPES.contains(&expected),
                "missing MIME type: {expected}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_metadata_uses_object_path_trackid() {
        let state = MprisPlaybackState {
            title: "Big Buck Bunny".to_string(),
            status: "Playing".to_string(),
            position_us: 10_000_000,
            duration_us: 600_000_000,
            volume: 0.75,
            art_url: None,
            artist: None,
            ..Default::default()
        };
        let meta = linux_mpris::build_metadata(&state);
        match meta.get("mpris:trackid") {
            Some(zbus::zvariant::Value::ObjectPath(path)) => {
                assert_eq!(path.as_str(), "/org/syncverse/current_track");
            }
            other => panic!("expected ObjectPath for mpris:trackid, got {other:?}"),
        }
        assert!(!meta.contains_key("mpris:artUrl"));
        assert!(!meta.contains_key("xesam:artist"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_metadata_includes_art_url_and_artist() {
        let state = MprisPlaybackState {
            title: "Interstellar".to_string(),
            status: "Playing".to_string(),
            position_us: 5_000_000,
            duration_us: 10_140_000_000,
            volume: 0.9,
            art_url: Some("file:///run/user/1000/syncverse-mpris-art.img".to_string()),
            artist: Some("Hans Zimmer".to_string()),
            ..Default::default()
        };
        let meta = linux_mpris::build_metadata(&state);
        match meta.get("mpris:artUrl") {
            Some(zbus::zvariant::Value::Str(url)) => {
                assert_eq!(url.as_str(), "file:///run/user/1000/syncverse-mpris-art.img");
            }
            other => panic!("expected Str for mpris:artUrl, got {other:?}"),
        }
        assert!(meta.contains_key("xesam:artist"));
    }

    #[test]
    fn test_mpris_playback_state_updates_and_cover_art() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut mgr = MprisManager::start(tx);
        mgr.update("Sintel", true, 42_000, 888_000, 0.8);
        {
            let st = mgr.state.lock().expect("state lock");
            assert_eq!(st.title, "Sintel");
            assert_eq!(st.status, "Playing");
            assert_eq!(st.position_us, 42_000_000);
            assert_eq!(st.duration_us, 888_000_000);
        }

        mgr.emit_seeked(120_000_000);
        {
            let st = mgr.state.lock().expect("state lock");
            assert_eq!(st.position_us, 120_000_000);
        }

        mgr.set_cover_art_bytes(Some(b"\x89PNG\r\n\x1a\n"));
        let art_path = mgr
            .art_temp_path
            .lock()
            .expect("art_temp_path lock")
            .clone()
            .expect("temp art file created");
        assert!(art_path.exists());
        {
            let st = mgr.state.lock().expect("state lock");
            assert!(st
                .art_url
                .as_deref()
                .unwrap_or("")
                .starts_with("file://"));
        }

        drop(mgr);
        assert!(!art_path.exists(), "cover art temp file must be cleaned up on Drop");
    }
}
