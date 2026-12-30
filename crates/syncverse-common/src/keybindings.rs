//! Zero-allocation table-driven keyboard shortcut registry and built-in presets.
//!
//! Provides platform- and UI-framework-agnostic key representations ([`LogicalKey`],
//! [`KeyCombo`]), daily-driver player actions ([`KeyAction`]), built-in keybinding
//! presets ([`KeybindPreset`]), and a fixed-size table registry ([`KeyBindings`])
//! supporting zero-allocation per-frame lookups and conflict-free rebinding.

use std::fmt;

/// Daily-driver player actions that can be bound to keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum KeyAction {
    /// Toggle between playing and paused states.
    TogglePlayPause = 0,
    /// Stop playback and reset position.
    Stop = 1,
    /// Seek backward by a small increment (e.g., 5 seconds).
    SeekBackSmall = 2,
    /// Seek forward by a small increment (e.g., 5 seconds).
    SeekForwardSmall = 3,
    /// Seek backward by a large increment (e.g., 30 seconds).
    SeekBackLarge = 4,
    /// Seek forward by a large increment (e.g., 30 seconds).
    SeekForwardLarge = 5,
    /// Increase playback volume.
    VolumeUp = 6,
    /// Decrease playback volume.
    VolumeDown = 7,
    /// Toggle audio mute.
    ToggleMute = 8,
    /// Toggle fullscreen window mode.
    ToggleFullscreen = 9,
    /// Toggle the watch-party / chat sidebar.
    ToggleSidebar = 10,
    /// Toggle the pipeline statistics HUD overlay.
    ToggleStatsHud = 11,
    /// Open the local media file picker.
    OpenFile = 12,
    /// Open the network stream URL dialog.
    OpenUrl = 13,
    /// Cycle through available subtitle tracks.
    CycleSubtitle = 14,
    /// Cycle through available audio tracks.
    CycleAudio = 15,
    /// Step forward by a single video frame.
    FrameStepForward = 16,
    /// Step backward by a single video frame.
    FrameStepBackward = 17,
    /// Rotate video output by 90 degrees clockwise.
    RotateVideo = 18,
    /// Flip video output horizontally.
    FlipHorizontal = 19,
    /// Increase playback speed.
    SpeedUp = 20,
    /// Decrease playback speed.
    SpeedDown = 21,
    /// Reset playback speed to 1.0x.
    SpeedReset = 22,
    /// Cycle or toggle A-B loop points.
    AbLoopToggle = 23,
    /// Capture a screenshot of the current video frame.
    Screenshot = 24,
}

impl KeyAction {
    /// Total number of [`KeyAction`] variants.
    pub const COUNT: usize = 25;

    /// Complete ordered list of all [`KeyAction`] variants.
    pub const ALL: &'static [KeyAction] = &[
        Self::TogglePlayPause,
        Self::Stop,
        Self::SeekBackSmall,
        Self::SeekForwardSmall,
        Self::SeekBackLarge,
        Self::SeekForwardLarge,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::ToggleMute,
        Self::ToggleFullscreen,
        Self::ToggleSidebar,
        Self::ToggleStatsHud,
        Self::OpenFile,
        Self::OpenUrl,
        Self::CycleSubtitle,
        Self::CycleAudio,
        Self::FrameStepForward,
        Self::FrameStepBackward,
        Self::RotateVideo,
        Self::FlipHorizontal,
        Self::SpeedUp,
        Self::SpeedDown,
        Self::SpeedReset,
        Self::AbLoopToggle,
        Self::Screenshot,
    ];

    /// Dense array index in `0..Self::COUNT`.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Stable configuration key suffix used in `settings.conf` (`keybind.<config_key>`).
    pub const fn config_key(&self) -> &'static str {
        match self {
            Self::TogglePlayPause => "toggle_play_pause",
            Self::Stop => "stop",
            Self::SeekBackSmall => "seek_back_small",
            Self::SeekForwardSmall => "seek_forward_small",
            Self::SeekBackLarge => "seek_back_large",
            Self::SeekForwardLarge => "seek_forward_large",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::ToggleMute => "toggle_mute",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::ToggleSidebar => "toggle_sidebar",
            Self::ToggleStatsHud => "toggle_stats_hud",
            Self::OpenFile => "open_file",
            Self::OpenUrl => "open_url",
            Self::CycleSubtitle => "cycle_subtitle",
            Self::CycleAudio => "cycle_audio",
            Self::FrameStepForward => "frame_step_forward",
            Self::FrameStepBackward => "frame_step_backward",
            Self::RotateVideo => "rotate_video",
            Self::FlipHorizontal => "flip_horizontal",
            Self::SpeedUp => "speed_up",
            Self::SpeedDown => "speed_down",
            Self::SpeedReset => "speed_reset",
            Self::AbLoopToggle => "ab_loop_toggle",
            Self::Screenshot => "screenshot",
        }
    }

    /// Looks up a [`KeyAction`] from its stable [`config_key`](Self::config_key) (case-insensitive).
    pub fn from_config_key(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|a| a.config_key().eq_ignore_ascii_case(trimmed))
    }

    /// Human-readable display label for UI shortcut tables.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::TogglePlayPause => "Play / Pause",
            Self::Stop => "Stop",
            Self::SeekBackSmall => "Seek Backward (Small)",
            Self::SeekForwardSmall => "Seek Forward (Small)",
            Self::SeekBackLarge => "Seek Backward (Large)",
            Self::SeekForwardLarge => "Seek Forward (Large)",
            Self::VolumeUp => "Volume Up",
            Self::VolumeDown => "Volume Down",
            Self::ToggleMute => "Mute / Unmute",
            Self::ToggleFullscreen => "Toggle Fullscreen",
            Self::ToggleSidebar => "Toggle Sidebar",
            Self::ToggleStatsHud => "Toggle Stats HUD",
            Self::OpenFile => "Open File",
            Self::OpenUrl => "Open Network URL",
            Self::CycleSubtitle => "Cycle Subtitles",
            Self::CycleAudio => "Cycle Audio Track",
            Self::FrameStepForward => "Frame Step Forward",
            Self::FrameStepBackward => "Frame Step Backward",
            Self::RotateVideo => "Rotate Video 90°",
            Self::FlipHorizontal => "Flip Video Horizontally",
            Self::SpeedUp => "Increase Speed",
            Self::SpeedDown => "Decrease Speed",
            Self::SpeedReset => "Reset Speed (1.0x)",
            Self::AbLoopToggle => "Toggle A-B Loop",
            Self::Screenshot => "Take Screenshot",
        }
    }

    /// UI grouping category for organizing shortcut settings.
    pub const fn category(&self) -> &'static str {
        match self {
            Self::TogglePlayPause
            | Self::Stop
            | Self::FrameStepForward
            | Self::FrameStepBackward
            | Self::SpeedUp
            | Self::SpeedDown
            | Self::SpeedReset
            | Self::AbLoopToggle => "Playback",
            Self::SeekBackSmall
            | Self::SeekForwardSmall
            | Self::SeekBackLarge
            | Self::SeekForwardLarge => "Navigation",
            Self::VolumeUp | Self::VolumeDown | Self::ToggleMute => "Audio",
            Self::ToggleFullscreen | Self::ToggleSidebar | Self::ToggleStatsHud => "View",
            Self::OpenFile | Self::OpenUrl => "File",
            Self::CycleSubtitle | Self::CycleAudio => "Tracks",
            Self::RotateVideo | Self::FlipHorizontal | Self::Screenshot => "Video",
        }
    }
}

/// Platform- and UI-framework-agnostic logical keyboard key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicalKey {
    /// Spacebar.
    Space,
    /// Enter / Return.
    Enter,
    /// Escape.
    Escape,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Left arrow.
    ArrowLeft,
    /// Right arrow.
    ArrowRight,
    /// Up arrow.
    ArrowUp,
    /// Down arrow.
    ArrowDown,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Plus (`+`).
    Plus,
    /// Equals (`=`).
    Equals,
    /// Minus (`-`).
    Minus,
    /// Left square bracket (`[`).
    BracketLeft,
    /// Right square bracket (`]`).
    BracketRight,
    /// Comma (`,`).
    Comma,
    /// Period (`.`).
    Period,
    /// Forward slash (`/`).
    Slash,
    /// Semicolon (`;`).
    Semicolon,
    /// Single quote (`'`).
    Quote,
    /// Backslash (`\`).
    Backslash,
    /// Function key F1.
    F1,
    /// Function key F2.
    F2,
    /// Function key F3.
    F3,
    /// Function key F4.
    F4,
    /// Function key F5.
    F5,
    /// Function key F6.
    F6,
    /// Function key F7.
    F7,
    /// Function key F8.
    F8,
    /// Function key F9.
    F9,
    /// Function key F10.
    F10,
    /// Function key F11.
    F11,
    /// Function key F12.
    F12,
    /// Digit `0`.
    Digit0,
    /// Digit `1`.
    Digit1,
    /// Digit `2`.
    Digit2,
    /// Digit `3`.
    Digit3,
    /// Digit `4`.
    Digit4,
    /// Digit `5`.
    Digit5,
    /// Digit `6`.
    Digit6,
    /// Digit `7`.
    Digit7,
    /// Digit `8`.
    Digit8,
    /// Digit `9`.
    Digit9,
    /// Letter `A`.
    A,
    /// Letter `B`.
    B,
    /// Letter `C`.
    C,
    /// Letter `D`.
    D,
    /// Letter `E`.
    E,
    /// Letter `F`.
    F,
    /// Letter `G`.
    G,
    /// Letter `H`.
    H,
    /// Letter `I`.
    I,
    /// Letter `J`.
    J,
    /// Letter `K`.
    K,
    /// Letter `L`.
    L,
    /// Letter `M`.
    M,
    /// Letter `N`.
    N,
    /// Letter `O`.
    O,
    /// Letter `P`.
    P,
    /// Letter `Q`.
    Q,
    /// Letter `R`.
    R,
    /// Letter `S`.
    S,
    /// Letter `T`.
    T,
    /// Letter `U`.
    U,
    /// Letter `V`.
    V,
    /// Letter `W`.
    W,
    /// Letter `X`.
    X,
    /// Letter `Y`.
    Y,
    /// Letter `Z`.
    Z,
}

impl LogicalKey {
    /// Parses a key name case-insensitively (accepting canonical names and common symbols/aliases).
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Single-byte ASCII fast path (zero allocation).
        if trimmed.len() == 1 {
            let b = trimmed.as_bytes()[0];
            return match b {
                b'a'..=b'z' | b'A'..=b'Z' => match b.to_ascii_uppercase() {
                    b'A' => Some(Self::A),
                    b'B' => Some(Self::B),
                    b'C' => Some(Self::C),
                    b'D' => Some(Self::D),
                    b'E' => Some(Self::E),
                    b'F' => Some(Self::F),
                    b'G' => Some(Self::G),
                    b'H' => Some(Self::H),
                    b'I' => Some(Self::I),
                    b'J' => Some(Self::J),
                    b'K' => Some(Self::K),
                    b'L' => Some(Self::L),
                    b'M' => Some(Self::M),
                    b'N' => Some(Self::N),
                    b'O' => Some(Self::O),
                    b'P' => Some(Self::P),
                    b'Q' => Some(Self::Q),
                    b'R' => Some(Self::R),
                    b'S' => Some(Self::S),
                    b'T' => Some(Self::T),
                    b'U' => Some(Self::U),
                    b'V' => Some(Self::V),
                    b'W' => Some(Self::W),
                    b'X' => Some(Self::X),
                    b'Y' => Some(Self::Y),
                    b'Z' => Some(Self::Z),
                    _ => None,
                },
                b'0' => Some(Self::Digit0),
                b'1' => Some(Self::Digit1),
                b'2' => Some(Self::Digit2),
                b'3' => Some(Self::Digit3),
                b'4' => Some(Self::Digit4),
                b'5' => Some(Self::Digit5),
                b'6' => Some(Self::Digit6),
                b'7' => Some(Self::Digit7),
                b'8' => Some(Self::Digit8),
                b'9' => Some(Self::Digit9),
                b'+' => Some(Self::Plus),
                b'=' => Some(Self::Equals),
                b'-' => Some(Self::Minus),
                b'[' => Some(Self::BracketLeft),
                b']' => Some(Self::BracketRight),
                b',' => Some(Self::Comma),
                b'.' => Some(Self::Period),
                b'/' => Some(Self::Slash),
                b';' => Some(Self::Semicolon),
                b'\'' => Some(Self::Quote),
                b'\\' => Some(Self::Backslash),
                _ => None,
            };
        }

        // Multi-character names (case-insensitive via eq_ignore_ascii_case, zero allocation).
        if trimmed.eq_ignore_ascii_case("space") {
            Some(Self::Space)
        } else if trimmed.eq_ignore_ascii_case("enter") || trimmed.eq_ignore_ascii_case("return") {
            Some(Self::Enter)
        } else if trimmed.eq_ignore_ascii_case("escape") || trimmed.eq_ignore_ascii_case("esc") {
            Some(Self::Escape)
        } else if trimmed.eq_ignore_ascii_case("tab") {
            Some(Self::Tab)
        } else if trimmed.eq_ignore_ascii_case("backspace") {
            Some(Self::Backspace)
        } else if trimmed.eq_ignore_ascii_case("arrowleft") || trimmed.eq_ignore_ascii_case("left") {
            Some(Self::ArrowLeft)
        } else if trimmed.eq_ignore_ascii_case("arrowright") || trimmed.eq_ignore_ascii_case("right") {
            Some(Self::ArrowRight)
        } else if trimmed.eq_ignore_ascii_case("arrowup") || trimmed.eq_ignore_ascii_case("up") {
            Some(Self::ArrowUp)
        } else if trimmed.eq_ignore_ascii_case("arrowdown") || trimmed.eq_ignore_ascii_case("down") {
            Some(Self::ArrowDown)
        } else if trimmed.eq_ignore_ascii_case("home") {
            Some(Self::Home)
        } else if trimmed.eq_ignore_ascii_case("end") {
            Some(Self::End)
        } else if trimmed.eq_ignore_ascii_case("pageup") || trimmed.eq_ignore_ascii_case("pgup") {
            Some(Self::PageUp)
        } else if trimmed.eq_ignore_ascii_case("pagedown") || trimmed.eq_ignore_ascii_case("pgdn") {
            Some(Self::PageDown)
        } else if trimmed.eq_ignore_ascii_case("plus") {
            Some(Self::Plus)
        } else if trimmed.eq_ignore_ascii_case("equals") || trimmed.eq_ignore_ascii_case("equal") {
            Some(Self::Equals)
        } else if trimmed.eq_ignore_ascii_case("minus") {
            Some(Self::Minus)
        } else if trimmed.eq_ignore_ascii_case("bracketleft")
            || trimmed.eq_ignore_ascii_case("openbracket")
        {
            Some(Self::BracketLeft)
        } else if trimmed.eq_ignore_ascii_case("bracketright")
            || trimmed.eq_ignore_ascii_case("closebracket")
        {
            Some(Self::BracketRight)
        } else if trimmed.eq_ignore_ascii_case("comma") {
            Some(Self::Comma)
        } else if trimmed.eq_ignore_ascii_case("period") {
            Some(Self::Period)
        } else if trimmed.eq_ignore_ascii_case("slash") {
            Some(Self::Slash)
        } else if trimmed.eq_ignore_ascii_case("semicolon") {
            Some(Self::Semicolon)
        } else if trimmed.eq_ignore_ascii_case("quote") {
            Some(Self::Quote)
        } else if trimmed.eq_ignore_ascii_case("backslash") {
            Some(Self::Backslash)
        } else if trimmed.eq_ignore_ascii_case("f1") {
            Some(Self::F1)
        } else if trimmed.eq_ignore_ascii_case("f2") {
            Some(Self::F2)
        } else if trimmed.eq_ignore_ascii_case("f3") {
            Some(Self::F3)
        } else if trimmed.eq_ignore_ascii_case("f4") {
            Some(Self::F4)
        } else if trimmed.eq_ignore_ascii_case("f5") {
            Some(Self::F5)
        } else if trimmed.eq_ignore_ascii_case("f6") {
            Some(Self::F6)
        } else if trimmed.eq_ignore_ascii_case("f7") {
            Some(Self::F7)
        } else if trimmed.eq_ignore_ascii_case("f8") {
            Some(Self::F8)
        } else if trimmed.eq_ignore_ascii_case("f9") {
            Some(Self::F9)
        } else if trimmed.eq_ignore_ascii_case("f10") {
            Some(Self::F10)
        } else if trimmed.eq_ignore_ascii_case("f11") {
            Some(Self::F11)
        } else if trimmed.eq_ignore_ascii_case("f12") {
            Some(Self::F12)
        } else if trimmed.eq_ignore_ascii_case("digit0") || trimmed.eq_ignore_ascii_case("num0") {
            Some(Self::Digit0)
        } else if trimmed.eq_ignore_ascii_case("digit1") || trimmed.eq_ignore_ascii_case("num1") {
            Some(Self::Digit1)
        } else if trimmed.eq_ignore_ascii_case("digit2") || trimmed.eq_ignore_ascii_case("num2") {
            Some(Self::Digit2)
        } else if trimmed.eq_ignore_ascii_case("digit3") || trimmed.eq_ignore_ascii_case("num3") {
            Some(Self::Digit3)
        } else if trimmed.eq_ignore_ascii_case("digit4") || trimmed.eq_ignore_ascii_case("num4") {
            Some(Self::Digit4)
        } else if trimmed.eq_ignore_ascii_case("digit5") || trimmed.eq_ignore_ascii_case("num5") {
            Some(Self::Digit5)
        } else if trimmed.eq_ignore_ascii_case("digit6") || trimmed.eq_ignore_ascii_case("num6") {
            Some(Self::Digit6)
        } else if trimmed.eq_ignore_ascii_case("digit7") || trimmed.eq_ignore_ascii_case("num7") {
            Some(Self::Digit7)
        } else if trimmed.eq_ignore_ascii_case("digit8") || trimmed.eq_ignore_ascii_case("num8") {
            Some(Self::Digit8)
        } else if trimmed.eq_ignore_ascii_case("digit9") || trimmed.eq_ignore_ascii_case("num9") {
            Some(Self::Digit9)
        } else {
            None
        }
    }

    /// Canonical string representation of this key (guaranteed to round-trip via [`Self::parse`]).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Space => "Space",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
            Self::Tab => "Tab",
            Self::Backspace => "Backspace",
            Self::ArrowLeft => "ArrowLeft",
            Self::ArrowRight => "ArrowRight",
            Self::ArrowUp => "ArrowUp",
            Self::ArrowDown => "ArrowDown",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Plus => "Plus",
            Self::Equals => "Equals",
            Self::Minus => "Minus",
            Self::BracketLeft => "BracketLeft",
            Self::BracketRight => "BracketRight",
            Self::Comma => "Comma",
            Self::Period => "Period",
            Self::Slash => "Slash",
            Self::Semicolon => "Semicolon",
            Self::Quote => "Quote",
            Self::Backslash => "Backslash",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::E => "E",
            Self::F => "F",
            Self::G => "G",
            Self::H => "H",
            Self::I => "I",
            Self::J => "J",
            Self::K => "K",
            Self::L => "L",
            Self::M => "M",
            Self::N => "N",
            Self::O => "O",
            Self::P => "P",
            Self::Q => "Q",
            Self::R => "R",
            Self::S => "S",
            Self::T => "T",
            Self::U => "U",
            Self::V => "V",
            Self::W => "W",
            Self::X => "X",
            Self::Y => "Y",
            Self::Z => "Z",
        }
    }
}

impl fmt::Display for LogicalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Key combination consisting of modifier flags and a primary [`LogicalKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCombo {
    /// Whether Control is pressed.
    pub ctrl: bool,
    /// Whether Alt is pressed.
    pub alt: bool,
    /// Whether Shift is pressed.
    pub shift: bool,
    /// Primary logical key.
    pub key: LogicalKey,
}

impl KeyCombo {
    /// Creates a new [`KeyCombo`] with explicit modifier flags.
    #[inline]
    pub const fn new(ctrl: bool, alt: bool, shift: bool, key: LogicalKey) -> Self {
        Self {
            ctrl,
            alt,
            shift,
            key,
        }
    }

    /// Creates a plain key combination with no modifiers.
    #[inline]
    pub const fn plain(key: LogicalKey) -> Self {
        Self::new(false, false, false, key)
    }

    /// Creates a `Ctrl+<key>` combination.
    #[inline]
    pub const fn ctrl(key: LogicalKey) -> Self {
        Self::new(true, false, false, key)
    }

    /// Creates an `Alt+<key>` combination.
    #[inline]
    pub const fn alt(key: LogicalKey) -> Self {
        Self::new(false, true, false, key)
    }

    /// Creates a `Shift+<key>` combination.
    #[inline]
    pub const fn shift(key: LogicalKey) -> Self {
        Self::new(false, false, true, key)
    }

    /// Parses a shortcut string such as `"Ctrl+Shift+I"`, `"Space"`, or `"Shift+R"`.
    ///
    /// Modifiers (`Ctrl`/`Control`, `Alt`, `Shift`) are matched case-insensitively in any order,
    /// followed by a single [`LogicalKey`]. Duplicate modifiers, empty segments, unknown
    /// modifiers, or modifier-only strings are rejected (`None`).
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Single-character `+` is a valid plain Plus key.
        if trimmed == "+" {
            return Some(Self::plain(LogicalKey::Plus));
        }

        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut key: Option<LogicalKey> = None;

        let mut parts = trimmed.split('+').peekable();
        while let Some(raw_part) = parts.next() {
            let part = raw_part.trim();
            if part.is_empty() {
                return None;
            }
            let is_last = parts.peek().is_none();
            if !is_last {
                if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control") {
                    if ctrl {
                        return None;
                    }
                    ctrl = true;
                } else if part.eq_ignore_ascii_case("alt") {
                    if alt {
                        return None;
                    }
                    alt = true;
                } else if part.eq_ignore_ascii_case("shift") {
                    if shift {
                        return None;
                    }
                    shift = true;
                } else {
                    return None;
                }
            } else {
                key = Some(LogicalKey::parse(part)?);
            }
        }

        Some(Self {
            ctrl,
            alt,
            shift,
            key: key?,
        })
    }
}

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        f.write_str(self.key.as_str())
    }
}

/// Built-in keyboard shortcut presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeybindPreset {
    /// Syncverse native default shortcuts.
    SyncverseDefault,
    /// mpv-inspired keyboard shortcuts.
    Mpv,
    /// VLC-inspired keyboard shortcuts.
    Vlc,
    /// YouTube web player keyboard shortcuts.
    YouTube,
}

impl KeybindPreset {
    /// All built-in presets in display order.
    pub const ALL: &'static [KeybindPreset] = &[
        Self::SyncverseDefault,
        Self::Mpv,
        Self::Vlc,
        Self::YouTube,
    ];

    /// Stable identifier persisted in `settings.conf` (`keybind.preset=<id>`).
    pub const fn id(&self) -> &'static str {
        match self {
            Self::SyncverseDefault => "syncverse",
            Self::Mpv => "mpv",
            Self::Vlc => "vlc",
            Self::YouTube => "youtube",
        }
    }

    /// Parses a preset identifier case-insensitively.
    pub fn from_id(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("syncverse")
            || trimmed.eq_ignore_ascii_case("syncverse_default")
            || trimmed.eq_ignore_ascii_case("default")
        {
            Some(Self::SyncverseDefault)
        } else if trimmed.eq_ignore_ascii_case("mpv") {
            Some(Self::Mpv)
        } else if trimmed.eq_ignore_ascii_case("vlc") {
            Some(Self::Vlc)
        } else if trimmed.eq_ignore_ascii_case("youtube") {
            Some(Self::YouTube)
        } else {
            None
        }
    }

    /// Human-readable preset name for UI dropdowns.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::SyncverseDefault => "Syncverse Default",
            Self::Mpv => "mpv",
            Self::Vlc => "VLC",
            Self::YouTube => "YouTube",
        }
    }
}

/// Table-driven keyboard shortcut registry with zero-allocation hot lookups.
///
/// Stores one optional [`KeyCombo`] per [`KeyAction`] in a fixed-size inline array,
/// guaranteeing O(1) bounded, zero-allocation [`lookup`](Self::lookup) and
/// [`binding_for`](Self::binding_for) queries on every UI frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBindings {
    bindings: [Option<KeyCombo>; KeyAction::COUNT],
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self::from_preset(KeybindPreset::SyncverseDefault)
    }
}

impl KeyBindings {
    /// Constructs a [`KeyBindings`] table populated with the given built-in preset.
    pub const fn from_preset(preset: KeybindPreset) -> Self {
        use LogicalKey as K;
        let mut table: [Option<KeyCombo>; KeyAction::COUNT] = [None; KeyAction::COUNT];

        match preset {
            KeybindPreset::SyncverseDefault => {
                table[KeyAction::TogglePlayPause.index()] = Some(KeyCombo::plain(K::Space));
                table[KeyAction::Stop.index()] = Some(KeyCombo::plain(K::S));
                table[KeyAction::SeekBackSmall.index()] = Some(KeyCombo::plain(K::ArrowLeft));
                table[KeyAction::SeekForwardSmall.index()] = Some(KeyCombo::plain(K::ArrowRight));
                table[KeyAction::SeekBackLarge.index()] = Some(KeyCombo::shift(K::ArrowLeft));
                table[KeyAction::SeekForwardLarge.index()] = Some(KeyCombo::shift(K::ArrowRight));
                table[KeyAction::VolumeUp.index()] = Some(KeyCombo::plain(K::ArrowUp));
                table[KeyAction::VolumeDown.index()] = Some(KeyCombo::plain(K::ArrowDown));
                table[KeyAction::ToggleMute.index()] = Some(KeyCombo::plain(K::M));
                table[KeyAction::ToggleFullscreen.index()] = Some(KeyCombo::plain(K::F));
                table[KeyAction::ToggleSidebar.index()] = Some(KeyCombo::ctrl(K::B));
                table[KeyAction::ToggleStatsHud.index()] = Some(KeyCombo::shift(K::I));
                table[KeyAction::OpenFile.index()] = Some(KeyCombo::ctrl(K::O));
                table[KeyAction::OpenUrl.index()] = Some(KeyCombo::ctrl(K::U));
                table[KeyAction::CycleSubtitle.index()] = Some(KeyCombo::plain(K::V));
                table[KeyAction::CycleAudio.index()] = Some(KeyCombo::plain(K::B));
                table[KeyAction::FrameStepForward.index()] = Some(KeyCombo::plain(K::Period));
                table[KeyAction::FrameStepBackward.index()] = Some(KeyCombo::plain(K::Comma));
                table[KeyAction::RotateVideo.index()] = Some(KeyCombo::ctrl(K::R));
                table[KeyAction::FlipHorizontal.index()] = Some(KeyCombo::shift(K::H));
                table[KeyAction::SpeedUp.index()] = Some(KeyCombo::plain(K::BracketRight));
                table[KeyAction::SpeedDown.index()] = Some(KeyCombo::plain(K::BracketLeft));
                table[KeyAction::SpeedReset.index()] = Some(KeyCombo::plain(K::Backspace));
                table[KeyAction::AbLoopToggle.index()] = Some(KeyCombo::plain(K::R));
                table[KeyAction::Screenshot.index()] = Some(KeyCombo::plain(K::F8));
            }
            KeybindPreset::Mpv => {
                table[KeyAction::TogglePlayPause.index()] = Some(KeyCombo::plain(K::Space));
                table[KeyAction::Stop.index()] = Some(KeyCombo::plain(K::Q));
                table[KeyAction::SeekBackSmall.index()] = Some(KeyCombo::plain(K::ArrowLeft));
                table[KeyAction::SeekForwardSmall.index()] = Some(KeyCombo::plain(K::ArrowRight));
                table[KeyAction::SeekBackLarge.index()] = Some(KeyCombo::plain(K::ArrowDown));
                table[KeyAction::SeekForwardLarge.index()] = Some(KeyCombo::plain(K::ArrowUp));
                table[KeyAction::VolumeUp.index()] = Some(KeyCombo::plain(K::Digit0));
                table[KeyAction::VolumeDown.index()] = Some(KeyCombo::plain(K::Digit9));
                table[KeyAction::ToggleMute.index()] = Some(KeyCombo::plain(K::M));
                table[KeyAction::ToggleFullscreen.index()] = Some(KeyCombo::plain(K::F));
                table[KeyAction::ToggleSidebar.index()] = Some(KeyCombo::ctrl(K::B));
                table[KeyAction::ToggleStatsHud.index()] = Some(KeyCombo::shift(K::I));
                table[KeyAction::OpenFile.index()] = Some(KeyCombo::ctrl(K::O));
                table[KeyAction::OpenUrl.index()] = Some(KeyCombo::ctrl(K::U));
                table[KeyAction::CycleSubtitle.index()] = Some(KeyCombo::plain(K::J));
                table[KeyAction::CycleAudio.index()] = Some(KeyCombo::shift(K::A));
                table[KeyAction::FrameStepForward.index()] = Some(KeyCombo::plain(K::Period));
                table[KeyAction::FrameStepBackward.index()] = Some(KeyCombo::plain(K::Comma));
                table[KeyAction::RotateVideo.index()] = Some(KeyCombo::ctrl(K::R));
                table[KeyAction::FlipHorizontal.index()] = Some(KeyCombo::shift(K::H));
                table[KeyAction::SpeedUp.index()] = Some(KeyCombo::plain(K::BracketRight));
                table[KeyAction::SpeedDown.index()] = Some(KeyCombo::plain(K::BracketLeft));
                table[KeyAction::SpeedReset.index()] = Some(KeyCombo::plain(K::Backspace));
                table[KeyAction::AbLoopToggle.index()] = Some(KeyCombo::plain(K::L));
                table[KeyAction::Screenshot.index()] = Some(KeyCombo::plain(K::S));
            }
            KeybindPreset::Vlc => {
                table[KeyAction::TogglePlayPause.index()] = Some(KeyCombo::plain(K::Space));
                table[KeyAction::Stop.index()] = Some(KeyCombo::plain(K::S));
                table[KeyAction::SeekBackSmall.index()] = Some(KeyCombo::plain(K::ArrowLeft));
                table[KeyAction::SeekForwardSmall.index()] = Some(KeyCombo::plain(K::ArrowRight));
                table[KeyAction::SeekBackLarge.index()] = Some(KeyCombo::ctrl(K::ArrowLeft));
                table[KeyAction::SeekForwardLarge.index()] = Some(KeyCombo::ctrl(K::ArrowRight));
                table[KeyAction::VolumeUp.index()] = Some(KeyCombo::ctrl(K::ArrowUp));
                table[KeyAction::VolumeDown.index()] = Some(KeyCombo::ctrl(K::ArrowDown));
                table[KeyAction::ToggleMute.index()] = Some(KeyCombo::plain(K::M));
                table[KeyAction::ToggleFullscreen.index()] = Some(KeyCombo::plain(K::F));
                table[KeyAction::ToggleSidebar.index()] = Some(KeyCombo::ctrl(K::L));
                table[KeyAction::ToggleStatsHud.index()] = Some(KeyCombo::ctrl(K::I));
                table[KeyAction::OpenFile.index()] = Some(KeyCombo::ctrl(K::O));
                table[KeyAction::OpenUrl.index()] = Some(KeyCombo::ctrl(K::N));
                table[KeyAction::CycleSubtitle.index()] = Some(KeyCombo::plain(K::V));
                table[KeyAction::CycleAudio.index()] = Some(KeyCombo::plain(K::B));
                table[KeyAction::FrameStepForward.index()] = Some(KeyCombo::plain(K::E));
                table[KeyAction::FrameStepBackward.index()] = Some(KeyCombo::shift(K::E));
                table[KeyAction::RotateVideo.index()] = Some(KeyCombo::ctrl(K::R));
                table[KeyAction::FlipHorizontal.index()] = Some(KeyCombo::shift(K::H));
                table[KeyAction::SpeedUp.index()] = Some(KeyCombo::plain(K::BracketRight));
                table[KeyAction::SpeedDown.index()] = Some(KeyCombo::plain(K::BracketLeft));
                table[KeyAction::SpeedReset.index()] = Some(KeyCombo::plain(K::Backspace));
                table[KeyAction::AbLoopToggle.index()] = Some(KeyCombo::shift(K::L));
                table[KeyAction::Screenshot.index()] = Some(KeyCombo::shift(K::S));
            }
            KeybindPreset::YouTube => {
                table[KeyAction::TogglePlayPause.index()] = Some(KeyCombo::plain(K::K));
                table[KeyAction::Stop.index()] = Some(KeyCombo::plain(K::S));
                table[KeyAction::SeekBackSmall.index()] = Some(KeyCombo::plain(K::ArrowLeft));
                table[KeyAction::SeekForwardSmall.index()] = Some(KeyCombo::plain(K::ArrowRight));
                table[KeyAction::SeekBackLarge.index()] = Some(KeyCombo::plain(K::J));
                table[KeyAction::SeekForwardLarge.index()] = Some(KeyCombo::plain(K::L));
                table[KeyAction::VolumeUp.index()] = Some(KeyCombo::plain(K::ArrowUp));
                table[KeyAction::VolumeDown.index()] = Some(KeyCombo::plain(K::ArrowDown));
                table[KeyAction::ToggleMute.index()] = Some(KeyCombo::plain(K::M));
                table[KeyAction::ToggleFullscreen.index()] = Some(KeyCombo::plain(K::F));
                table[KeyAction::ToggleSidebar.index()] = Some(KeyCombo::ctrl(K::B));
                table[KeyAction::ToggleStatsHud.index()] = Some(KeyCombo::shift(K::I));
                table[KeyAction::OpenFile.index()] = Some(KeyCombo::ctrl(K::O));
                table[KeyAction::OpenUrl.index()] = Some(KeyCombo::ctrl(K::U));
                table[KeyAction::CycleSubtitle.index()] = Some(KeyCombo::plain(K::C));
                table[KeyAction::CycleAudio.index()] = Some(KeyCombo::plain(K::B));
                table[KeyAction::FrameStepForward.index()] = Some(KeyCombo::plain(K::Period));
                table[KeyAction::FrameStepBackward.index()] = Some(KeyCombo::plain(K::Comma));
                table[KeyAction::RotateVideo.index()] = Some(KeyCombo::ctrl(K::R));
                table[KeyAction::FlipHorizontal.index()] = Some(KeyCombo::shift(K::H));
                table[KeyAction::SpeedUp.index()] = Some(KeyCombo::shift(K::Period));
                table[KeyAction::SpeedDown.index()] = Some(KeyCombo::shift(K::Comma));
                table[KeyAction::SpeedReset.index()] = Some(KeyCombo::plain(K::Backspace));
                table[KeyAction::AbLoopToggle.index()] = Some(KeyCombo::plain(K::R));
                table[KeyAction::Screenshot.index()] = Some(KeyCombo::plain(K::F8));
            }
        }

        Self { bindings: table }
    }

    /// Looks up the [`KeyAction`] bound to `combo` with zero heap allocations.
    #[inline]
    pub fn lookup(&self, combo: KeyCombo) -> Option<KeyAction> {
        let mut i = 0;
        while i < KeyAction::COUNT {
            if let Some(bound) = self.bindings[i] {
                if bound == combo {
                    return Some(KeyAction::ALL[i]);
                }
            }
            i += 1;
        }
        None
    }

    /// Returns the [`KeyCombo`] currently bound to `action`, or `None` if unbound.
    #[inline]
    pub const fn binding_for(&self, action: KeyAction) -> Option<KeyCombo> {
        self.bindings[action.index()]
    }

    /// Rebinds `action` to `combo`, clearing any conflicting binding on another action.
    ///
    /// Returns the displaced [`KeyAction`] if another action previously owned `combo`,
    /// or `None` if `combo` was unused (or already bound to `action`).
    pub fn rebind(&mut self, action: KeyAction, combo: KeyCombo) -> Option<KeyAction> {
        let target_idx = action.index();
        let mut displaced = None;
        for (idx, slot) in self.bindings.iter_mut().enumerate() {
            if idx != target_idx && *slot == Some(combo) {
                *slot = None;
                displaced = Some(KeyAction::ALL[idx]);
            }
        }
        self.bindings[target_idx] = Some(combo);
        displaced
    }

    /// Clears the binding for `action`.
    #[inline]
    pub fn unbind(&mut self, action: KeyAction) {
        self.bindings[action.index()] = None;
    }

    /// Detects any [`KeyCombo`] bound to two or more distinct [`KeyAction`]s.
    pub fn detect_conflicts(&self) -> Vec<(KeyCombo, Vec<KeyAction>)> {
        let mut conflicts: Vec<(KeyCombo, Vec<KeyAction>)> = Vec::new();
        for (i, slot_i) in self.bindings.iter().enumerate() {
            let Some(combo) = *slot_i else {
                continue;
            };
            if conflicts.iter().any(|(c, _)| *c == combo) {
                continue;
            }
            let mut actions = vec![KeyAction::ALL[i]];
            for (j, slot_j) in self.bindings.iter().enumerate().skip(i + 1) {
                if *slot_j == Some(combo) {
                    actions.push(KeyAction::ALL[j]);
                }
            }
            if actions.len() > 1 {
                conflicts.push((combo, actions));
            }
        }
        conflicts
    }

    /// Returns the matching built-in [`KeybindPreset`] if this table is unmodified
    /// relative to one of the presets, or `None` if customized.
    pub fn preset(&self) -> Option<KeybindPreset> {
        KeybindPreset::ALL
            .iter()
            .copied()
            .find(|&p| self.bindings == Self::from_preset(p).bindings)
    }

    /// Iterates over all `(KeyAction, Option<KeyCombo>)` entries in [`KeyAction::ALL`] order.
    pub fn iter(&self) -> impl Iterator<Item = (KeyAction, Option<KeyCombo>)> + '_ {
        KeyAction::ALL
            .iter()
            .copied()
            .map(|action| (action, self.bindings[action.index()]))
    }
}
