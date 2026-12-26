//! Asynchronous non-blocking native file dialog integration using `rfd`.
//!
//! Spawns file selection dialogs in detached threads to prevent stalling
//! the egui frame presentation loop.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};

/// Purpose for which a native file dialog was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDialogPurpose {
    /// Open and immediately play a single media file.
    OpenMedia,
    /// Add one or more files to the active playlist queue.
    AddToPlaylist,
    /// Load an M3U / M3U8 playlist file.
    LoadM3u,
    /// Save current playlist queue to an M3U file.
    SaveM3u,
}

/// Result payload emitted upon asynchronous file dialog completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogResult {
    /// Action purpose associated with this dialog invocation.
    pub purpose: FileDialogPurpose,
    /// Files selected or destination save file path.
    pub paths: Vec<PathBuf>,
}

/// Non-blocking manager for native OS file selection dialogs.
pub struct FileDialogManager {
    receiver: Option<Receiver<FileDialogResult>>,
    is_dialog_active: bool,
    last_dir: Option<PathBuf>,
}

impl Default for FileDialogManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FileDialogManager {
    /// Constructs a new `FileDialogManager`.
    pub fn new() -> Self {
        Self {
            receiver: None,
            is_dialog_active: false,
            last_dir: None,
        }
    }

    /// Returns the most recently used directory, if any.
    pub fn last_dir(&self) -> Option<&Path> {
        self.last_dir.as_deref()
    }

    /// Explicitly sets the initial directory used for subsequent file dialogs.
    pub fn set_last_dir(&mut self, dir: impl Into<PathBuf>) {
        self.last_dir = Some(dir.into());
    }

    /// Updates `last_dir` from the parent directory of the supplied file path.
    pub fn record_path_dir(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                self.last_dir = Some(parent.to_path_buf());
            }
        }
    }

    /// Opens the native system file dialog asynchronously to pick a single media file to play.
    pub fn open_file_dialog(&mut self) {
        if self.is_dialog_active {
            return;
        }

        let (tx, rx) = channel();
        self.receiver = Some(rx);
        self.is_dialog_active = true;
        let initial_dir = self.last_dir.clone();

        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Open Media File — Syncverse")
                .add_filter(
                    "All Supported Media",
                    &[
                        "mkv", "webm", "mp4", "mov", "avi", "ts", "flv", "ogg", "ogv",
                        "mp3", "flac", "wav", "aac", "opus", "mka", "m4a",
                    ],
                )
                .add_filter(
                    "Video Files (*.mkv, *.mp4, *.webm, *.avi, *.mov, *.ts, *.flv)",
                    &["mkv", "webm", "mp4", "mov", "avi", "ts", "flv"],
                )
                .add_filter(
                    "Audio Files (*.mp3, *.flac, *.wav, *.aac, *.opus, *.ogg, *.mka, *.m4a)",
                    &["mp3", "flac", "wav", "aac", "opus", "ogg", "mka", "m4a"],
                )
                .add_filter("All Files (*)", &["*"]);

            if let Some(dir) = initial_dir {
                dialog = dialog.set_directory(dir);
            }

            if let Some(path) = dialog.pick_file() {
                let _ = tx.send(FileDialogResult {
                    purpose: FileDialogPurpose::OpenMedia,
                    paths: vec![path],
                });
            }
        });
    }

    /// Opens the native system file dialog asynchronously to pick one or more files to append to the playlist.
    pub fn open_add_to_playlist_dialog(&mut self) {
        if self.is_dialog_active {
            return;
        }

        let (tx, rx) = channel();
        self.receiver = Some(rx);
        self.is_dialog_active = true;
        let initial_dir = self.last_dir.clone();

        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Add Media to Playlist — Syncverse")
                .add_filter(
                    "All Supported Media",
                    &[
                        "mkv", "webm", "mp4", "mov", "avi", "ts", "flv", "ogg", "ogv",
                        "mp3", "flac", "wav", "aac", "opus", "mka", "m4a",
                    ],
                )
                .add_filter("All Files (*)", &["*"]);

            if let Some(dir) = initial_dir {
                dialog = dialog.set_directory(dir);
            }

            if let Some(paths) = dialog.pick_files() {
                if !paths.is_empty() {
                    let _ = tx.send(FileDialogResult {
                        purpose: FileDialogPurpose::AddToPlaylist,
                        paths,
                    });
                }
            }
        });
    }

    /// Opens the native system file dialog asynchronously to pick a playlist file (`.m3u`, `.m3u8`, `.pls`, `.xspf`).
    pub fn open_load_m3u_dialog(&mut self) {
        if self.is_dialog_active {
            return;
        }

        let (tx, rx) = channel();
        self.receiver = Some(rx);
        self.is_dialog_active = true;
        let initial_dir = self.last_dir.clone();

        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Load Playlist File — Syncverse")
                .add_filter(
                    "Playlist Files (*.m3u, *.m3u8, *.pls, *.xspf)",
                    &["m3u", "m3u8", "pls", "xspf"],
                )
                .add_filter("All Files (*)", &["*"]);

            if let Some(dir) = initial_dir {
                dialog = dialog.set_directory(dir);
            }

            if let Some(path) = dialog.pick_file() {
                let _ = tx.send(FileDialogResult {
                    purpose: FileDialogPurpose::LoadM3u,
                    paths: vec![path],
                });
            }
        });
    }

    /// Opens the native system file dialog asynchronously to save the current playlist (`.m3u`, `.m3u8`, `.pls`, `.xspf`).
    pub fn open_save_m3u_dialog(&mut self) {
        if self.is_dialog_active {
            return;
        }

        let (tx, rx) = channel();
        self.receiver = Some(rx);
        self.is_dialog_active = true;
        let initial_dir = self.last_dir.clone();

        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save Playlist As — Syncverse")
                .set_file_name("playlist.m3u")
                .add_filter(
                    "Playlist Files (*.m3u, *.m3u8, *.pls, *.xspf)",
                    &["m3u", "m3u8", "pls", "xspf"],
                )
                .add_filter("M3U Playlist (*.m3u)", &["m3u"])
                .add_filter("PLS Playlist (*.pls)", &["pls"])
                .add_filter("XSPF Playlist (*.xspf)", &["xspf"])
                .add_filter("All Files (*)", &["*"]);

            if let Some(dir) = initial_dir {
                dialog = dialog.set_directory(dir);
            }

            if let Some(path) = dialog.save_file() {
                let _ = tx.send(FileDialogResult {
                    purpose: FileDialogPurpose::SaveM3u,
                    paths: vec![path],
                });
            }
        });
    }

    /// Opens the native system file dialog to pick an external audio track file and remembers the last directory.
    pub fn pick_external_audio_file(&mut self) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Load External Audio Track — Syncverse")
            .add_filter(
                "External Audio Files (*.mka, *.flac, *.aac, *.m4a, *.mp3, *.opus, *.ogg, *.wav, *.ac3, *.dts)",
                &["mka", "flac", "aac", "m4a", "mp3", "opus", "ogg", "wav", "ac3", "dts"],
            )
            .add_filter("All Files (*)", &["*"]);

        if let Some(ref dir) = self.last_dir {
            dialog = dialog.set_directory(dir);
        }

        let path = dialog.pick_file()?;
        self.record_path_dir(&path);
        Some(path)
    }

    /// Opens the native system file dialog to pick an Adobe / DaVinci `.cube` 3D LUT file
    /// and remembers the last directory.
    pub fn pick_cube_lut_file(&mut self) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Load 3D Color LUT (.cube) — Syncverse")
            .add_filter("3D Cube LUT (*.cube)", &["cube"])
            .add_filter("All Files (*)", &["*"]);

        if let Some(ref dir) = self.last_dir {
            dialog = dialog.set_directory(dir);
        }

        let path = dialog.pick_file()?;
        self.record_path_dir(&path);
        Some(path)
    }

    /// Opens the native system save file dialog to choose the output path for a PNG
    /// video contact sheet / storyboard and remembers the last directory.
    pub fn pick_save_contact_sheet_png(&mut self, default_filename: &str) -> Option<PathBuf> {
        let safe_name = if default_filename.trim().is_empty() {
            "contact_sheet.png"
        } else {
            default_filename.trim()
        };
        let mut dialog = rfd::FileDialog::new()
            .set_title("Export Video Contact Sheet (PNG) — Syncverse")
            .set_file_name(safe_name)
            .add_filter("PNG Image (*.png)", &["png"])
            .add_filter("All Files (*)", &["*"]);

        if let Some(ref dir) = self.last_dir {
            dialog = dialog.set_directory(dir);
        }

        let path = dialog.save_file()?;
        self.record_path_dir(&path);
        Some(path)
    }

    /// Opens the native system save file dialog to choose the output path for an exported
    /// subtitle file (`.srt`, `.vtt`, or `.txt` transcript) and remembers the last directory.
    pub fn pick_save_subtitle_export(&mut self, default_name: &str, ext: &str) -> Option<PathBuf> {
        let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        let ext_str = if clean_ext.is_empty() {
            "srt"
        } else {
            clean_ext.as_str()
        };
        let trimmed_name = default_name.trim();
        let file_name = if trimmed_name.is_empty() {
            format!("subtitles.{ext_str}")
        } else if trimmed_name
            .to_ascii_lowercase()
            .ends_with(&format!(".{ext_str}"))
        {
            trimmed_name.to_string()
        } else {
            format!("{trimmed_name}.{ext_str}")
        };

        let (title, filter_label) = match ext_str {
            "srt" => (
                "Export SubRip Subtitles (.srt) — Syncverse",
                "SubRip Subtitles (*.srt)",
            ),
            "vtt" => (
                "Export WebVTT Subtitles (.vtt) — Syncverse",
                "WebVTT Subtitles (*.vtt)",
            ),
            "txt" => (
                "Export Plain Transcript (.txt) — Syncverse",
                "Plain Text Transcript (*.txt)",
            ),
            _ => (
                "Export Subtitles — Syncverse",
                "Subtitle Files",
            ),
        };

        let mut dialog = rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(&file_name)
            .add_filter(filter_label, &[ext_str])
            .add_filter("All Files (*)", &["*"]);

        if let Some(ref dir) = self.last_dir {
            dialog = dialog.set_directory(dir);
        }

        let path = dialog.save_file()?;
        self.record_path_dir(&path);
        Some(path)
    }

    /// Opens the native system save file dialog to choose the output path for an exported
    /// Markdown file (`.md`) such as a media bookmarks jump sheet and remembers the last directory.
    pub fn pick_save_markdown_file(&mut self, default_filename: &str) -> Option<PathBuf> {
        let trimmed = default_filename.trim();
        let file_name = if trimmed.is_empty() {
            "bookmarks.md".to_string()
        } else if trimmed.to_ascii_lowercase().ends_with(".md") {
            trimmed.to_string()
        } else {
            format!("{trimmed}.md")
        };

        let mut dialog = rfd::FileDialog::new()
            .set_title("Export Media Bookmarks (Markdown) — Syncverse")
            .set_file_name(&file_name)
            .add_filter("Markdown (*.md)", &["md"])
            .add_filter("All Files (*)", &["*"]);

        if let Some(ref dir) = self.last_dir {
            dialog = dialog.set_directory(dir);
        }

        let path = dialog.save_file()?;
        self.record_path_dir(&path);
        Some(path)
    }

    /// Polls for completed file dialog result without blocking.
    ///
    /// Returns `Some(FileDialogResult)` when dialog completes with selection, or `None` if pending/dismissed.
    pub fn poll_result(&mut self) -> Option<FileDialogResult> {
        let rx = self.receiver.as_ref()?;
        match rx.try_recv() {
            Ok(res) => {
                self.receiver = None;
                self.is_dialog_active = false;
                if let Some(first) = res.paths.first() {
                    self.record_path_dir(first);
                }
                Some(res)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.receiver = None;
                self.is_dialog_active = false;
                None
            }
        }
    }

    /// Polls for completed file selection for opening media without blocking.
    ///
    /// Preserved for backwards compatibility with single-file open flows.
    pub fn poll_selected_file(&mut self) -> Option<PathBuf> {
        let res = self.poll_result()?;
        if res.purpose == FileDialogPurpose::OpenMedia {
            res.paths.into_iter().next()
        } else {
            None
        }
    }

    /// Returns whether a file dialog is currently open.
    pub fn is_active(&self) -> bool {
        self.is_dialog_active
    }
}
