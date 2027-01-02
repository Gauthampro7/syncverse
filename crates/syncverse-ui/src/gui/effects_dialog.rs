//! Unified Audio & Video Effects and Adjustments dialog (Ctrl+E) conforming to VLC extended settings.

use std::sync::Arc;
use std::time::{Duration, Instant};
use egui::{Color32, ComboBox, Context, CornerRadius, RichText, Slider, Stroke, Vec2, Window};
use syncverse_codecs::audio::{
    AudioEqualizerConfig, AudioOutputMode, EqualizerPreset, LoudnessTarget, BAND_FREQUENCIES,
};
use crate::gui::cube_lut::{CubeLut3D, CubeLutPreset};
use crate::gui::video_effects::{
    VideoColorAdjustments, VideoDeinterlaceMode, VideoScalingFilter,
};

/// Duration for displaying the subtle `"✓ Auto-enabled"` inline badge after dragging a slider.
const AUTO_ENABLE_HINT_DURATION: Duration = Duration::from_secs(2);

/// Active tab within the Effects & Filters dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EffectsTab {
    /// Audio equalizer, dynamic compressor (night mode), and stereo pan.
    #[default]
    Audio,
    /// Video picture adjustments (brightness, contrast, saturation, gamma).
    Video,
}

/// One-click combined audio/video/speed viewing presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewingPreset {
    /// Warm movie balance with subtle contrast boost and normal speed.
    Cinema,
    /// Crisp bright colors and vocal clarity tailored for animation.
    Anime,
    /// Night Mode dialogue boost + dynamic range compression for quiet viewing.
    LateNight,
    /// Speech-focused EQ + gentle 1.25x speed for podcasts and talks.
    Podcast,
}

impl ViewingPreset {
    /// Ordered list of all built-in viewing presets.
    pub const ALL: [Self; 4] = [
        Self::Cinema,
        Self::Anime,
        Self::LateNight,
        Self::Podcast,
    ];

    /// Human-readable display label.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Cinema => "🎬 Cinema",
            Self::Anime => "✨ Anime",
            Self::LateNight => "🌙 Late Night",
            Self::Podcast => "🎙 Podcast",
        }
    }

    /// Short description shown in tooltips.
    pub fn description(&self) -> &'static str {
        match self {
            Self::Cinema => "Warm movie EQ, subtle contrast & saturation boost, 1.0x speed",
            Self::Anime => "Vivid color punch, crisp treble EQ, 1.0x speed",
            Self::LateNight => "Dialogue boost, 4:1 Night Mode DRC & gentle compression, 1.0x speed",
            Self::Podcast => "Vocal clarity EQ, mild compression, 1.25x playback speed",
        }
    }
}

/// Action emitted when a user modifies settings in the Effects & Filters dialog.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectsAction {
    /// Equalizer configuration updated.
    AudioEqualizerChanged(AudioEqualizerConfig),
    /// Audio compressor / night mode settings updated.
    AudioCompressorChanged {
        /// Whether compression is enabled.
        enabled: bool,
        /// Threshold in dBFS.
        threshold_db: f32,
        /// Compression ratio.
        ratio: f32,
        /// Makeup gain in dBFS.
        makeup_gain_db: f32,
    },
    /// Audio stereo panning updated [-1.0, 1.0].
    AudioStereoPanChanged(f32),
    /// Mid/Side stereo spatializer width multiplier updated [0.0, 2.0].
    StereoWidthChanged(f32),
    /// Audio output channel layout mode updated (Stereo, Dialogue Boost, Surround Passthrough, Mono).
    AudioOutputModeChanged(AudioOutputMode),
    /// Native Hi-Res sample-rate preservation toggled.
    PreserveNativeSampleRateChanged(bool),
    /// Late-night dialogue boost + dynamic range control DSP preset toggled.
    NightModeChanged(bool),
    /// ITU-R BS.1770 dynamic loudness leveler (AGC) target preset updated.
    LoudnessTargetChanged(LoudnessTarget),
    /// Video picture color adjustments updated.
    VideoAdjustmentsChanged(VideoColorAdjustments),
    /// 3D Cube LUT or LUT blend intensity updated (`lut = None` disables LUT grading).
    CubeLutChanged {
        /// Active parsed or preset 3D LUT, or `None` when disabled.
        lut: Option<Arc<CubeLut3D>>,
        /// Blend intensity in `[0.0, 1.0]`.
        intensity: f32,
        /// Human-readable display label of the active LUT, or `None` when cleared.
        label: Option<String>,
    },
    /// User clicked "📂 Load .cube..." to pick an external `.cube` 3D LUT file from disk.
    RequestLoadCubeLutFile,
    /// Playback speed requested by a viewing preset.
    SpeedPresetChanged(f64),
}

/// Modal dialog for Audio Equalizer and Video Picture Adjustments.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectsDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// Currently active tab (Audio vs Video).
    pub active_tab: EffectsTab,
    /// Active equalizer configuration.
    pub equalizer_config: AudioEqualizerConfig,
    /// Currently selected equalizer preset.
    pub selected_preset: EqualizerPreset,
    /// Whether the dedicated Night Mode (Dialogue Boost + 4:1 DRC + ceiling limiter) DSP is enabled.
    pub night_mode_enabled: bool,
    /// Whether dynamic range compressor (custom dynamics) is enabled.
    pub compressor_enabled: bool,
    /// Compressor threshold in dBFS [-40.0, 0.0].
    pub compressor_threshold_db: f32,
    /// Compressor ratio [1.0, 8.0].
    pub compressor_ratio: f32,
    /// Compressor makeup gain in dBFS [0.0, 12.0].
    pub compressor_makeup_gain_db: f32,
    /// Stereo pan position [-1.0, 1.0].
    pub stereo_pan: f32,
    /// Mid/Side stereo spatializer width multiplier `[0.0, 2.0]` (`1.0` = normal).
    pub stereo_width: f32,
    /// Active audio decoder output mode (Stereo, Dialogue Boost, Surround Passthrough, Mono).
    pub audio_output_mode: AudioOutputMode,
    /// Whether Hi-Res native sample-rate preservation is enabled (`true` = preserve native rate).
    pub preserve_native_sample_rate: bool,
    /// Selected ITU-R BS.1770 dynamic loudness leveler (AGC) target preset.
    pub loudness_target: LoudnessTarget,
    /// Live AGC applied gain adjustment in decibels (`-12.0..=+15.0`).
    pub agc_gain_db: f32,
    /// Live momentary loudness readout in LUFS (`-70.0..=0.0`).
    pub momentary_lufs: f32,
    /// Live sample peak readout in dBFS (`-120.0..=0.0`).
    pub sample_peak_dbfs: f32,
    /// Active audio output sample rate in Hz (e.g. `48_000`, `96_000`).
    pub active_sample_rate: u32,
    /// Active audio output channel count (e.g. `1`, `2`, `6`, `8`).
    pub active_channels: u16,
    /// Active video picture adjustments.
    pub video_adjustments: VideoColorAdjustments,
    /// Selected built-in 3D Cube LUT preset (`CubeLutPreset::None` when disabled or custom file loaded).
    pub cube_lut_preset: CubeLutPreset,
    /// Active parsed or preset 3D Cube LUT applied to the video viewport.
    pub active_cube_lut: Option<Arc<CubeLut3D>>,
    /// Display label of the active 3D Cube LUT (preset name or `.cube` title/filename).
    pub cube_lut_label: Option<String>,
    /// 3D Cube LUT blend intensity in `[0.0, 1.0]` (`1.0` = 100%).
    pub cube_lut_intensity: f32,
    /// Selected HDR tone-mapping operator ID (`"bt2390"`, `"aces"`, `"hable"`, `"reinhard"`, `"none"`).
    pub tonemap_operator: String,
    /// Target SDR white luminance in nits (`80.0..=400.0`, default `203.0`).
    pub sdr_white_nits: f32,
    /// Dirty flag set when HDR tone-mapping operator or SDR white nits changed in the UI.
    hdr_tonemap_dirty: bool,
    /// Whether any EQ band slider has been manually edited since the last preset selection.
    pub is_custom_preset: bool,
    /// Transient deadline for displaying `"✓ Auto-enabled"` next to the EQ toggle.
    eq_auto_enabled_until: Option<Instant>,
    /// Transient deadline for displaying `"✓ Auto-enabled"` next to the Compressor toggle.
    compressor_auto_enabled_until: Option<Instant>,
    /// Transient deadline for displaying `"✓ Auto-enabled"` next to the Video Adjustments toggle.
    video_auto_enabled_until: Option<Instant>,
}

impl Default for EffectsDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            active_tab: EffectsTab::Audio,
            equalizer_config: AudioEqualizerConfig::flat(),
            selected_preset: EqualizerPreset::Flat,
            night_mode_enabled: false,
            compressor_enabled: false,
            compressor_threshold_db: -16.0,
            compressor_ratio: 3.5,
            compressor_makeup_gain_db: 2.0,
            stereo_pan: 0.0,
            stereo_width: 1.0,
            audio_output_mode: AudioOutputMode::Stereo,
            preserve_native_sample_rate: false,
            loudness_target: LoudnessTarget::Off,
            agc_gain_db: 0.0,
            momentary_lufs: -70.0,
            sample_peak_dbfs: -120.0,
            active_sample_rate: 48_000,
            active_channels: 2,
            video_adjustments: VideoColorAdjustments::default(),
            cube_lut_preset: CubeLutPreset::None,
            active_cube_lut: None,
            cube_lut_label: None,
            cube_lut_intensity: 1.0,
            tonemap_operator: "bt2390".to_string(),
            sdr_white_nits: 203.0,
            hdr_tonemap_dirty: false,
            is_custom_preset: false,
            eq_auto_enabled_until: None,
            compressor_auto_enabled_until: None,
            video_auto_enabled_until: None,
        }
    }
}

/// Formats an audio `(sample_rate, channels)` pair into a compact badge string
/// (e.g., `"96 kHz • 5.1"`, `"48 kHz • Stereo"`, `"44.1 kHz • Mono"`).
pub fn format_audio_format_badge(sample_rate: u32, channels: u16) -> String {
    let sr_label = if sample_rate >= 1000 {
        if sample_rate.is_multiple_of(1000) {
            format!("{} kHz", sample_rate / 1000)
        } else {
            format!("{:.1} kHz", sample_rate as f32 / 1000.0)
        }
    } else {
        format!("{sample_rate} Hz")
    };
    let ch_label = match channels {
        1 => "Mono".to_string(),
        2 => "Stereo".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        n => format!("{n}ch"),
    };
    format!("{sr_label} • {ch_label}")
}

/// Ordered list of supported HDR tone-mapping operators as `(id, display_label)`.
pub const TONEMAP_OPERATORS: [(&str, &str); 5] = [
    ("bt2390", "BT.2390 (Broadcast)"),
    ("aces", "ACES Filmic"),
    ("hable", "Hable (Uncharted 2)"),
    ("reinhard", "Reinhard"),
    ("none", "None (Clip)"),
];

/// Normalizes an HDR tone-mapping operator identifier, falling back to `"bt2390"`.
pub fn normalize_tonemap_operator(op: &str) -> &'static str {
    match op.trim().to_ascii_lowercase().as_str() {
        "aces" => "aces",
        "hable" => "hable",
        "reinhard" => "reinhard",
        "none" => "none",
        _ => "bt2390",
    }
}

/// Returns the user-facing display label for an HDR tone-mapping operator ID.
pub fn tonemap_operator_label(op: &str) -> &'static str {
    match normalize_tonemap_operator(op) {
        "aces" => "ACES Filmic",
        "hable" => "Hable (Uncharted 2)",
        "reinhard" => "Reinhard",
        "none" => "None (Clip)",
        _ => "BT.2390 (Broadcast)",
    }
}

/// Human-readable display label for an [`AudioOutputMode`].
pub fn audio_output_mode_label(mode: AudioOutputMode) -> &'static str {
    match mode {
        AudioOutputMode::Stereo => "Stereo",
        AudioOutputMode::StereoDialogueBoost => "Dialogue Boost (+3 dB)",
        AudioOutputMode::SurroundPassthrough => "Surround Passthrough",
        AudioOutputMode::Mono => "Mono",
    }
}

impl EffectsDialog {
    /// Constructs a new `EffectsDialog`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the dialog to the specified tab.
    pub fn open(&mut self, tab: EffectsTab) {
        self.is_open = true;
        self.active_tab = tab;
    }

    /// Closes the dialog.
    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Returns `true` if any audio effect (non-flat EQ, Night Mode DSP, compressor, stereo pan,
    /// stereo spatializer, non-default output mode, or Hi-Res preservation) is active.
    pub fn has_active_audio_effects(&self) -> bool {
        let eq_active = self.equalizer_config.enabled
            && (self.equalizer_config.pre_amp_db.abs() > 0.05
                || self.equalizer_config.bands.iter().any(|g| g.abs() > 0.05));
        eq_active
            || self.night_mode_enabled
            || self.compressor_enabled
            || self.stereo_pan.abs() > 0.02
            || (self.stereo_width - 1.0).abs() > 0.02
            || self.audio_output_mode != AudioOutputMode::Stereo
            || self.preserve_native_sample_rate
            || self.loudness_target != LoudnessTarget::Off
    }

    /// Updates live loudness and active audio format telemetry delivered from the audio worker.
    pub fn update_audio_telemetry(
        &mut self,
        momentary_lufs: f32,
        sample_peak_dbfs: f32,
        sample_rate: u32,
        channels: u16,
    ) {
        self.momentary_lufs = momentary_lufs.clamp(-70.0, 0.0);
        self.sample_peak_dbfs = sample_peak_dbfs.clamp(-120.0, 0.0);
        if sample_rate > 0 {
            self.active_sample_rate = sample_rate;
        }
        if channels > 0 {
            self.active_channels = channels;
        }
    }

    /// Updates the live ITU-R BS.1770 dynamic loudness leveler (AGC) gain readout in dB.
    pub fn update_agc_gain_db(&mut self, agc_gain_db: f32) {
        self.agc_gain_db = if agc_gain_db.is_finite() {
            agc_gain_db.clamp(-12.0, 15.0)
        } else {
            0.0
        };
    }

    /// Selects a [`LoudnessTarget`] preset and returns the corresponding [`EffectsAction::LoudnessTargetChanged`].
    pub fn set_loudness_target(&mut self, target: LoudnessTarget) -> EffectsAction {
        self.loudness_target = target;
        if target == LoudnessTarget::Off {
            self.agc_gain_db = 0.0;
        }
        EffectsAction::LoudnessTargetChanged(target)
    }

    /// Returns `true` if any audio or video effect (including an active 3D Cube LUT) is active.
    pub fn has_active_effects(&self) -> bool {
        let lut_active = self.active_cube_lut.is_some() && self.cube_lut_intensity > 0.005;
        self.has_active_audio_effects() || !self.video_adjustments.is_identity() || lut_active
    }

    /// Selects a built-in [`CubeLutPreset`] and returns the corresponding [`EffectsAction::CubeLutChanged`].
    pub fn set_cube_lut_preset(&mut self, preset: CubeLutPreset) -> EffectsAction {
        self.cube_lut_preset = preset;
        match preset.generate_lut() {
            Some(lut) => {
                let arc = Arc::new(lut);
                let label = preset.label().to_string();
                self.active_cube_lut = Some(Arc::clone(&arc));
                self.cube_lut_label = Some(label.clone());
                if self.cube_lut_intensity <= 0.005 {
                    self.cube_lut_intensity = 1.0;
                }
                EffectsAction::CubeLutChanged {
                    lut: Some(arc),
                    intensity: self.cube_lut_intensity,
                    label: Some(label),
                }
            }
            None => {
                self.active_cube_lut = None;
                self.cube_lut_label = None;
                EffectsAction::CubeLutChanged {
                    lut: None,
                    intensity: 0.0,
                    label: None,
                }
            }
        }
    }

    /// Installs a custom `.cube` 3D LUT loaded from disk and returns [`EffectsAction::CubeLutChanged`].
    pub fn set_custom_cube_lut(&mut self, lut: Arc<CubeLut3D>, label: String) -> EffectsAction {
        self.cube_lut_preset = CubeLutPreset::None;
        self.active_cube_lut = Some(Arc::clone(&lut));
        self.cube_lut_label = Some(label.clone());
        if self.cube_lut_intensity <= 0.005 {
            self.cube_lut_intensity = 1.0;
        }
        EffectsAction::CubeLutChanged {
            lut: Some(lut),
            intensity: self.cube_lut_intensity,
            label: Some(label),
        }
    }

    /// Clears the active 3D Cube LUT and returns [`EffectsAction::CubeLutChanged`].
    pub fn clear_cube_lut(&mut self) -> EffectsAction {
        self.cube_lut_preset = CubeLutPreset::None;
        self.active_cube_lut = None;
        self.cube_lut_label = None;
        EffectsAction::CubeLutChanged {
            lut: None,
            intensity: 0.0,
            label: None,
        }
    }

    /// Sets the HDR tone-mapping operator (`"bt2390"`, `"aces"`, `"hable"`, `"reinhard"`, `"none"`).
    /// Marks the HDR tone-mapping state dirty for downstream wiring to `VideoViewport` and `Settings`.
    pub fn set_tonemap_operator(&mut self, operator: &str) {
        let normalized = normalize_tonemap_operator(operator);
        if self.tonemap_operator != normalized {
            self.tonemap_operator = normalized.to_string();
            self.hdr_tonemap_dirty = true;
        }
    }

    /// Sets the target SDR white luminance in nits (clamped to `80.0..=400.0`, default `203.0`).
    /// Marks the HDR tone-mapping state dirty when changed.
    pub fn set_sdr_white_nits(&mut self, nits: f32) {
        let clamped = if nits.is_finite() {
            nits.clamp(80.0, 400.0)
        } else {
            203.0
        };
        if (self.sdr_white_nits - clamped).abs() > f32::EPSILON {
            self.sdr_white_nits = clamped;
            self.hdr_tonemap_dirty = true;
        }
    }

    /// Consumes and returns the pending `(tonemap_operator, sdr_white_nits)` update if modified
    /// since the last poll. Designed for non-breaking wiring by the UI shell.
    pub fn take_hdr_tonemap_change(&mut self) -> Option<(String, f32)> {
        if self.hdr_tonemap_dirty {
            self.hdr_tonemap_dirty = false;
            Some((self.tonemap_operator.clone(), self.sdr_white_nits))
        } else {
            None
        }
    }

    /// Returns the display label for the equalizer preset selector (`"Custom"` when manually edited).
    pub fn preset_display_label(&self) -> &'static str {
        if self.is_custom_preset {
            "Custom"
        } else {
            self.selected_preset.name()
        }
    }

    /// Applies one of the 4 combined viewing presets and returns all resulting [`EffectsAction`] items.
    pub fn apply_viewing_preset(&mut self, preset: ViewingPreset) -> Vec<EffectsAction> {
        let speed = match preset {
            ViewingPreset::Cinema => {
                self.selected_preset = EqualizerPreset::FullBassTreble;
                self.equalizer_config = AudioEqualizerConfig::from_preset(EqualizerPreset::FullBassTreble);
                self.equalizer_config.pre_amp_db = 0.0;
                self.is_custom_preset = false;
                self.night_mode_enabled = false;
                self.compressor_enabled = false;
                self.video_adjustments = VideoColorAdjustments {
                    enabled: true,
                    brightness: 0.0,
                    contrast: 1.08,
                    saturation: 1.06,
                    gamma: 1.02,
                    ..Default::default()
                };
                1.0
            }
            ViewingPreset::Anime => {
                self.selected_preset = EqualizerPreset::FullTreble;
                self.equalizer_config = AudioEqualizerConfig::from_preset(EqualizerPreset::FullTreble);
                self.equalizer_config.pre_amp_db = 0.0;
                self.is_custom_preset = false;
                self.night_mode_enabled = false;
                self.compressor_enabled = false;
                self.video_adjustments = VideoColorAdjustments {
                    enabled: true,
                    brightness: 0.02,
                    contrast: 1.06,
                    saturation: 1.18,
                    gamma: 1.0,
                    ..Default::default()
                };
                1.0
            }
            ViewingPreset::LateNight => {
                self.selected_preset = EqualizerPreset::Flat;
                self.equalizer_config = AudioEqualizerConfig::flat();
                self.is_custom_preset = false;
                self.night_mode_enabled = true;
                self.compressor_enabled = true;
                self.compressor_threshold_db = -20.0;
                self.compressor_ratio = 4.0;
                self.compressor_makeup_gain_db = 3.0;
                self.video_adjustments.reset();
                1.0
            }
            ViewingPreset::Podcast => {
                self.selected_preset = EqualizerPreset::Headphone;
                self.equalizer_config = AudioEqualizerConfig::from_preset(EqualizerPreset::Headphone);
                self.equalizer_config.pre_amp_db = 0.0;
                self.is_custom_preset = false;
                self.night_mode_enabled = true;
                self.compressor_enabled = true;
                self.compressor_threshold_db = -18.0;
                self.compressor_ratio = 3.0;
                self.compressor_makeup_gain_db = 2.0;
                self.video_adjustments.reset();
                1.25
            }
        };

        vec![
            EffectsAction::AudioEqualizerChanged(self.equalizer_config),
            EffectsAction::NightModeChanged(self.night_mode_enabled),
            EffectsAction::AudioCompressorChanged {
                enabled: self.compressor_enabled,
                threshold_db: self.compressor_threshold_db,
                ratio: self.compressor_ratio,
                makeup_gain_db: self.compressor_makeup_gain_db,
            },
            EffectsAction::VideoAdjustmentsChanged(self.video_adjustments),
            EffectsAction::SpeedPresetChanged(speed),
        ]
    }

    /// Renders the Effects & Filters window dialog and collects emitted actions.
    pub fn show(&mut self, ctx: &Context) -> Vec<EffectsAction> {
        if !self.is_open {
            return Vec::new();
        }

        let now = Instant::now();
        let mut actions = Vec::new();
        let mut close_dialog = false;
        let mut is_open = self.is_open;

        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            close_dialog = true;
        }

        let screen = ctx.content_rect();
        let max_size = (screen.size() - Vec2::new(24.0, 24.0))
            .max(Vec2::splat(64.0))
            .min(screen.size());
        let default_size = Vec2::new(560.0, 640.0).min(max_size);
        let default_pos = screen.center() - default_size * 0.5;

        Window::new("🎛 Effects and Adjustments")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .movable(true)
            .vscroll(true)
            .default_pos(default_pos)
            .default_size(default_size)
            .max_size(max_size)
            .constrain_to(screen)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);

                // Tab Header
                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(self.active_tab == EffectsTab::Audio, "🎵 Audio Effects").clicked() {
                        self.active_tab = EffectsTab::Audio;
                    }
                    if ui.selectable_label(self.active_tab == EffectsTab::Video, "🎬 Video Adjustments").clicked() {
                        self.active_tab = EffectsTab::Video;
                    }
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Viewing Presets:").small().strong().color(Color32::from_rgb(156, 163, 175)));
                    for preset in ViewingPreset::ALL {
                        if ui.button(preset.name()).on_hover_text(preset.description()).clicked() {
                            actions.extend(self.apply_viewing_preset(preset));
                        }
                    }
                });

                ui.separator();

                match self.active_tab {
                    EffectsTab::Audio => {
                        // 1. Equalizer Section
                        let mut eq_changed = false;
                        ui.horizontal_wrapped(|ui| {
                            if ui.checkbox(&mut self.equalizer_config.enabled, "Enable 10-Band Equalizer").changed() {
                                eq_changed = true;
                                if !self.equalizer_config.enabled {
                                    self.eq_auto_enabled_until = None;
                                }
                            }
                            if let Some(until) = self.eq_auto_enabled_until {
                                if now < until {
                                    ctx.request_repaint_after(until.saturating_duration_since(now));
                                    ui.label(
                                        RichText::new("✓ Auto-enabled")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(74, 222, 128)),
                                    );
                                } else {
                                    self.eq_auto_enabled_until = None;
                                }
                            } else if !self.equalizer_config.enabled {
                                ui.label(
                                    RichText::new("(adjust any slider to enable)")
                                        .small()
                                        .italics()
                                        .color(Color32::from_rgb(130, 130, 145)),
                                );
                            }

                            ui.label("Preset:");
                            // Presets Dropdown (displays "Custom" once any band is manually edited)
                            ComboBox::from_id_salt("eq_presets_dropdown")
                                .selected_text(self.preset_display_label())
                                .show_ui(ui, |ui| {
                                    for preset in EqualizerPreset::ALL {
                                        let is_selected =
                                            !self.is_custom_preset && self.selected_preset == *preset;
                                        if ui.selectable_label(is_selected, preset.name()).clicked() {
                                            self.selected_preset = *preset;
                                            self.equalizer_config = AudioEqualizerConfig::from_preset(*preset);
                                            self.is_custom_preset = false;
                                            eq_changed = true;
                                        }
                                    }
                                });

                            if ui.button("↺ Reset to Flat").clicked() {
                                self.equalizer_config = AudioEqualizerConfig::flat();
                                self.selected_preset = EqualizerPreset::Flat;
                                self.is_custom_preset = false;
                                self.eq_auto_enabled_until = None;
                                eq_changed = true;
                            }
                        });

                        ui.add_space(4.0);

                        // Pre-amp slider (auto-enables EQ on drag so adjustments apply immediately)
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Pre-amp:").small().color(Color32::from_rgb(180, 180, 195)));
                            let pre_resp = ui.add(
                                Slider::new(&mut self.equalizer_config.pre_amp_db, -20.0..=20.0)
                                    .suffix(" dB")
                                    .text_color(Color32::WHITE),
                            );
                            if pre_resp.changed() {
                                if !self.equalizer_config.enabled {
                                    self.equalizer_config.enabled = true;
                                    self.eq_auto_enabled_until = Some(now + AUTO_ENABLE_HINT_DURATION);
                                }
                                eq_changed = true;
                            }
                        });

                        ui.add_space(6.0);

                        // 10 Vertical Band Sliders (horizontal scroll when viewport < 560px)
                        ui.group(|ui| {
                            egui::ScrollArea::horizontal()
                                .id_salt("effects_eq_bands_hscroll")
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        for (i, &freq) in BAND_FREQUENCIES.iter().enumerate() {
                                            ui.vertical(|ui| {
                                                let label = if freq >= 1000.0 {
                                                    format!("{:.0}k", freq / 1000.0)
                                                } else {
                                                    format!("{:.0}", freq)
                                                };
                                                ui.label(RichText::new(label).small().color(Color32::from_rgb(150, 150, 165)));

                                                let slider = ui.add_sized(
                                                    [36.0, 130.0],
                                                    Slider::new(&mut self.equalizer_config.bands[i], -20.0..=20.0)
                                                        .vertical()
                                                        .show_value(false),
                                                );
                                                if slider.changed() {
                                                    if !self.equalizer_config.enabled {
                                                        self.equalizer_config.enabled = true;
                                                        self.eq_auto_enabled_until =
                                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                                    }
                                                    self.is_custom_preset = true;
                                                    eq_changed = true;
                                                }

                                                let gain_val = self.equalizer_config.bands[i];
                                                let gain_text = format!("{:+.0}", gain_val);
                                                let text_color = if gain_val.abs() > 0.05 {
                                                    Color32::from_rgb(56, 189, 248)
                                                } else {
                                                    Color32::from_rgb(120, 120, 135)
                                                };
                                                ui.label(RichText::new(gain_text).size(9.0).color(text_color));
                                            });
                                        }
                                    });
                                });
                        });

                        if eq_changed {
                            actions.push(EffectsAction::AudioEqualizerChanged(self.equalizer_config));
                        }

                        ui.add_space(8.0);
                        ui.separator();

                        // 2. One-click Night Mode (Dialogue Boost + 4:1 DRC + True-Peak Limiter)
                        egui::Frame::new()
                            .fill(if self.night_mode_enabled {
                                Color32::from_rgba_unmultiplied(99, 102, 241, 36)
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 6)
                            })
                            .stroke(Stroke::new(
                                1.0,
                                if self.night_mode_enabled {
                                    Color32::from_rgb(129, 140, 248)
                                } else {
                                    Color32::from_rgb(55, 65, 81)
                                },
                            ))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let label_color = if self.night_mode_enabled {
                                        Color32::from_rgb(199, 210, 254)
                                    } else {
                                        Color32::WHITE
                                    };
                                    let toggle_resp = ui
                                        .checkbox(
                                            &mut self.night_mode_enabled,
                                            RichText::new("🌙 Night Mode (Dialogue Boost)")
                                                .strong()
                                                .color(label_color),
                                        )
                                        .on_hover_text(
                                            "Boosts 300 Hz–3 kHz speech (+3.5 dB), applies 4:1 dynamic compression, and limits loud transients to -0.2 dBFS.",
                                        );
                                    if toggle_resp.changed() {
                                        actions.push(EffectsAction::NightModeChanged(
                                            self.night_mode_enabled,
                                        ));
                                    }
                                    if self.night_mode_enabled {
                                        ui.label(
                                            RichText::new("● Active · Speech +3.5 dB · 4:1 DRC")
                                                .small()
                                                .strong()
                                                .color(Color32::from_rgb(74, 222, 128)),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("Off")
                                                .small()
                                                .color(Color32::from_rgb(130, 130, 145)),
                                        );
                                    }
                                });
                            });

                        ui.add_space(6.0);

                        // 3. Dynamics Compressor & Stereo Pan
                        ui.horizontal_wrapped(|ui| {
                            // Compressor (auto-enables on Threshold/Ratio drag)
                            ui.vertical(|ui| {
                                let mut comp_changed = false;
                                ui.horizontal(|ui| {
                                    if ui.checkbox(&mut self.compressor_enabled, "Dynamic Range Compressor").changed() {
                                        comp_changed = true;
                                        if !self.compressor_enabled {
                                            self.compressor_auto_enabled_until = None;
                                        }
                                    }
                                    if let Some(until) = self.compressor_auto_enabled_until {
                                        if now < until {
                                            ctx.request_repaint_after(until.saturating_duration_since(now));
                                            ui.label(
                                                RichText::new("✓ Auto-enabled")
                                                    .small()
                                                    .strong()
                                                    .color(Color32::from_rgb(74, 222, 128)),
                                            );
                                        } else {
                                            self.compressor_auto_enabled_until = None;
                                        }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Threshold:").small());
                                    if ui.add(Slider::new(&mut self.compressor_threshold_db, -40.0..=0.0).suffix(" dB")).changed() {
                                        if !self.compressor_enabled {
                                            self.compressor_enabled = true;
                                            self.compressor_auto_enabled_until =
                                                Some(now + AUTO_ENABLE_HINT_DURATION);
                                        }
                                        comp_changed = true;
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Ratio:").small());
                                    if ui.add(Slider::new(&mut self.compressor_ratio, 1.0..=8.0).suffix(":1")).changed() {
                                        if !self.compressor_enabled {
                                            self.compressor_enabled = true;
                                            self.compressor_auto_enabled_until =
                                                Some(now + AUTO_ENABLE_HINT_DURATION);
                                        }
                                        comp_changed = true;
                                    }
                                });
                                if comp_changed {
                                    actions.push(EffectsAction::AudioCompressorChanged {
                                        enabled: self.compressor_enabled,
                                        threshold_db: self.compressor_threshold_db,
                                        ratio: self.compressor_ratio,
                                        makeup_gain_db: self.compressor_makeup_gain_db,
                                    });
                                }
                            });

                            ui.separator();

                            // Stereo Balance Pan with Center reset button
                            ui.vertical(|ui| {
                                ui.label(RichText::new("Stereo Balance").strong());
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("L").small().color(Color32::from_rgb(150, 150, 165)));
                                    if ui.add(Slider::new(&mut self.stereo_pan, -1.0..=1.0).show_value(false)).changed() {
                                        actions.push(EffectsAction::AudioStereoPanChanged(self.stereo_pan));
                                    }
                                    ui.label(RichText::new("R").small().color(Color32::from_rgb(150, 150, 165)));
                                });
                                ui.horizontal(|ui| {
                                    let pan_label = if self.stereo_pan < -0.05 {
                                        format!("Left {:.0}%", -self.stereo_pan * 100.0)
                                    } else if self.stereo_pan > 0.05 {
                                        format!("Right {:.0}%", self.stereo_pan * 100.0)
                                    } else {
                                        "Center".to_string()
                                    };
                                    ui.label(RichText::new(pan_label).small().color(Color32::from_rgb(180, 180, 195)));
                                    let is_off_center = self.stereo_pan.abs() > 0.005;
                                    if ui
                                        .add_enabled(is_off_center, egui::Button::new("Center").small())
                                        .on_hover_text("Reset stereo balance to Center (0%)")
                                        .on_disabled_hover_text("Stereo balance is already centered")
                                        .clicked()
                                    {
                                        self.stereo_pan = 0.0;
                                        actions.push(EffectsAction::AudioStereoPanChanged(0.0));
                                    }
                                });
                            });
                        });

                        ui.add_space(8.0);
                        ui.separator();

                        // 4. Spatializer, Output Channel Mode, and Hi-Res Sample-Rate Preservation
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 6))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(55, 65, 81)))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("Spatializer & Hi-Res Output")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                ui.add_space(4.0);

                                // Stereo Width slider (0% Mono -> 100% Normal -> 200% Wide)
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Stereo Width:")
                                            .small()
                                            .color(Color32::from_rgb(180, 180, 195)),
                                    );
                                    let width_resp = ui
                                        .add(
                                            Slider::new(&mut self.stereo_width, 0.0..=2.0)
                                                .step_by(0.05)
                                                .custom_formatter(|v, _| {
                                                    let pct = (v * 100.0).round() as i32;
                                                    if pct <= 0 {
                                                        "0% Mono".to_string()
                                                    } else if pct == 100 {
                                                        "100% Normal".to_string()
                                                    } else if pct >= 200 {
                                                        "200% Wide".to_string()
                                                    } else {
                                                        format!("{pct}%")
                                                    }
                                                })
                                                .custom_parser(|s| {
                                                    s.split_whitespace()
                                                        .next()
                                                        .unwrap_or("")
                                                        .trim_end_matches('%')
                                                        .parse::<f64>()
                                                        .ok()
                                                        .map(|p| (p / 100.0).clamp(0.0, 2.0))
                                                })
                                                .text_color(Color32::WHITE),
                                        )
                                        .on_hover_text(
                                            "Mid/Side stereo width: 0% collapses to Mono, 100% is bit-exact bypass, 200% widens stereo side energy.",
                                        );
                                    if width_resp.changed() {
                                        actions.push(EffectsAction::StereoWidthChanged(
                                            self.stereo_width,
                                        ));
                                    }
                                    let is_custom_width = (self.stereo_width - 1.0).abs() > 0.005;
                                    if ui
                                        .add_enabled(
                                            is_custom_width,
                                            egui::Button::new("100%").small(),
                                        )
                                        .on_hover_text("Reset stereo width to 100% Normal")
                                        .clicked()
                                    {
                                        self.stereo_width = 1.0;
                                        actions.push(EffectsAction::StereoWidthChanged(1.0));
                                    }
                                });

                                ui.add_space(4.0);

                                // Output Mode ComboBox + Preserve Native Sample Rate (Hi-Res) checkbox
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Output Mode:")
                                            .small()
                                            .color(Color32::from_rgb(180, 180, 195)),
                                    );
                                    let all_modes = [
                                        AudioOutputMode::Stereo,
                                        AudioOutputMode::StereoDialogueBoost,
                                        AudioOutputMode::SurroundPassthrough,
                                        AudioOutputMode::Mono,
                                    ];
                                    ComboBox::from_id_salt("effects_audio_output_mode")
                                        .selected_text(audio_output_mode_label(
                                            self.audio_output_mode,
                                        ))
                                        .show_ui(ui, |ui| {
                                            for mode in all_modes {
                                                let selected = self.audio_output_mode == mode;
                                                if ui
                                                    .selectable_label(
                                                        selected,
                                                        audio_output_mode_label(mode),
                                                    )
                                                    .clicked()
                                                {
                                                    self.audio_output_mode = mode;
                                                    actions.push(
                                                        EffectsAction::AudioOutputModeChanged(mode),
                                                    );
                                                }
                                            }
                                        });

                                    let hires_resp = ui
                                        .checkbox(
                                            &mut self.preserve_native_sample_rate,
                                            "Preserve Native Sample Rate (Hi-Res)",
                                        )
                                        .on_hover_text(
                                            "Bypass 48 kHz resampling to preserve native 44.1 / 88.2 / 96 / 192 kHz Hi-Res audio streams.",
                                        );
                                    if hires_resp.changed() {
                                        actions.push(
                                            EffectsAction::PreserveNativeSampleRateChanged(
                                                self.preserve_native_sample_rate,
                                            ),
                                        );
                                    }
                                });

                                ui.add_space(4.0);

                                // ITU-R BS.1770 Dynamic Loudness Leveler (AGC) selector + live gain readout
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Auto-Leveler (AGC):")
                                            .small()
                                            .color(Color32::from_rgb(180, 180, 195)),
                                    );
                                    ComboBox::from_id_salt("effects_audio_loudness_target")
                                        .selected_text(self.loudness_target.label())
                                        .show_ui(ui, |ui| {
                                            for target in LoudnessTarget::ALL {
                                                let selected = self.loudness_target == target;
                                                if ui
                                                    .selectable_label(selected, target.label())
                                                    .clicked()
                                                    && !selected
                                                {
                                                    actions.push(self.set_loudness_target(target));
                                                }
                                            }
                                        })
                                        .response
                                        .on_hover_text(
                                            "Real-time ITU-R BS.1770 loudness leveling with 150ms attack, 1200ms release, -55 LUFS noise gate, and brickwall true-peak limiter.",
                                        );

                                    let (agc_text, agc_color) =
                                        if self.loudness_target == LoudnessTarget::Off {
                                            (
                                                "0.0 dB".to_string(),
                                                Color32::from_rgb(130, 130, 145),
                                            )
                                        } else {
                                            let g = self.agc_gain_db;
                                            let color = if g > 0.25 {
                                                Color32::from_rgb(74, 222, 128)
                                            } else if g < -0.25 {
                                                Color32::from_rgb(250, 204, 21)
                                            } else {
                                                Color32::from_rgb(186, 230, 253)
                                            };
                                            (format!("{g:+.1} dB"), color)
                                        };
                                    ui.label(
                                        RichText::new(agc_text)
                                            .small()
                                            .monospace()
                                            .strong()
                                            .color(agc_color),
                                    )
                                    .on_hover_text("Live dynamic loudness leveler gain adjustment");
                                });

                                ui.add_space(6.0);

                                // 5. Compact Live Loudness & Format HUD
                                let format_badge = format_audio_format_badge(
                                    self.active_sample_rate,
                                    self.active_channels,
                                );
                                let lufs_clamped = self.momentary_lufs.clamp(-60.0, 0.0);
                                let lufs_frac = ((lufs_clamped + 60.0) / 60.0).clamp(0.0, 1.0);
                                let lufs_color = if self.momentary_lufs >= -6.0 {
                                    Color32::from_rgb(248, 113, 113)
                                } else if self.momentary_lufs >= -14.0 {
                                    Color32::from_rgb(250, 204, 21)
                                } else {
                                    Color32::from_rgb(74, 222, 128)
                                };
                                let lufs_text = if self.momentary_lufs <= -69.5 {
                                    "-∞ LUFS".to_string()
                                } else {
                                    format!("{:.1} LUFS", self.momentary_lufs)
                                };
                                let peak_text = if self.sample_peak_dbfs <= -119.5 {
                                    "-∞ dBFS".to_string()
                                } else {
                                    format!("{:.1} dBFS", self.sample_peak_dbfs)
                                };

                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Loudness:")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(156, 163, 175)),
                                    );
                                    let bar_w = ui.available_width().clamp(64.0, 130.0);
                                    let (bar_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(bar_w, 10.0),
                                        egui::Sense::hover(),
                                    );
                                    let painter = ui.painter();
                                    painter.rect_filled(
                                        bar_rect,
                                        CornerRadius::same(3),
                                        Color32::from_rgb(30, 41, 59),
                                    );
                                    if lufs_frac > 0.0 {
                                        let fill_rect = egui::Rect::from_min_size(
                                            bar_rect.min,
                                            Vec2::new(bar_rect.width() * lufs_frac, bar_rect.height()),
                                        );
                                        painter.rect_filled(
                                            fill_rect,
                                            CornerRadius::same(3),
                                            lufs_color,
                                        );
                                    }
                                    ui.label(
                                        RichText::new(lufs_text)
                                            .small()
                                            .monospace()
                                            .color(lufs_color),
                                    );
                                    ui.label(
                                        RichText::new(format!("Peak {peak_text}"))
                                            .small()
                                            .monospace()
                                            .color(Color32::from_rgb(180, 180, 195)),
                                    );
                                    egui::Frame::new()
                                        .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 28))
                                        .stroke(Stroke::new(
                                            1.0,
                                            Color32::from_rgb(56, 189, 248),
                                        ))
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format_badge)
                                                    .small()
                                                    .strong()
                                                    .color(Color32::from_rgb(186, 230, 253)),
                                            );
                                        });
                                });
                            });
                    }

                    EffectsTab::Video => {
                        let mut vid_changed = false;
                        ui.horizontal_wrapped(|ui| {
                            if ui.checkbox(&mut self.video_adjustments.enabled, "Enable Video Adjustments").changed() {
                                vid_changed = true;
                                if !self.video_adjustments.enabled {
                                    self.video_auto_enabled_until = None;
                                }
                            }
                            if let Some(until) = self.video_auto_enabled_until {
                                if now < until {
                                    ctx.request_repaint_after(until.saturating_duration_since(now));
                                    ui.label(
                                        RichText::new("✓ Auto-enabled")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(74, 222, 128)),
                                    );
                                } else {
                                    self.video_auto_enabled_until = None;
                                }
                            } else if !self.video_adjustments.enabled {
                                ui.label(
                                    RichText::new("(adjust any slider to enable)")
                                        .small()
                                        .italics()
                                        .color(Color32::from_rgb(130, 130, 145)),
                                );
                            }
                            if ui.button("↺ Reset to Defaults").clicked() {
                                self.video_adjustments.reset();
                                self.video_auto_enabled_until = None;
                                vid_changed = true;
                                if self.active_cube_lut.is_some() {
                                    actions.push(self.clear_cube_lut());
                                }
                            }
                        });

                        ui.add_space(8.0);

                        ui.group(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 12.0);

                            // Brightness slider (auto-enables video adjustments on drag)
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Brightness:").strong().color(Color32::WHITE));
                                let resp = ui.add(
                                    Slider::new(&mut self.video_adjustments.brightness, -1.0..=1.0)
                                        .step_by(0.01)
                                        .text_color(Color32::WHITE),
                                );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            // Contrast slider
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Contrast:").strong().color(Color32::WHITE));
                                let resp = ui.add(
                                    Slider::new(&mut self.video_adjustments.contrast, 0.0..=2.0)
                                        .step_by(0.01)
                                        .text_color(Color32::WHITE),
                                );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            // Saturation slider
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Saturation:").strong().color(Color32::WHITE));
                                let resp = ui.add(
                                    Slider::new(&mut self.video_adjustments.saturation, 0.0..=3.0)
                                        .step_by(0.01)
                                        .text_color(Color32::WHITE),
                                );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            // Gamma slider
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Gamma:").strong().color(Color32::WHITE));
                                let resp = ui.add(
                                    Slider::new(&mut self.video_adjustments.gamma, 0.2..=2.5)
                                        .step_by(0.01)
                                        .text_color(Color32::WHITE),
                                );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            ui.separator();
                            ui.label(
                                RichText::new("GPU Post-Processing (Upscaler, CAS & Deband)")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(156, 163, 175)),
                            );

                            // GPU Upscaling Filter selector (Bilinear / Catmull-Rom Bicubic)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Upscaling Filter:")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let current_filter = self.video_adjustments.scaling_filter;
                                ComboBox::from_id_salt("effects_video_scaling_filter")
                                    .selected_text(current_filter.label())
                                    .show_ui(ui, |ui| {
                                        for filter in VideoScalingFilter::ALL {
                                            let selected =
                                                self.video_adjustments.scaling_filter == filter;
                                            if ui
                                                .selectable_label(selected, filter.label())
                                                .clicked()
                                                && !selected
                                            {
                                                self.video_adjustments.scaling_filter = filter;
                                                if filter != VideoScalingFilter::Bilinear
                                                    && !self.video_adjustments.enabled
                                                {
                                                    self.video_adjustments.enabled = true;
                                                    self.video_auto_enabled_until =
                                                        Some(now + AUTO_ENABLE_HINT_DURATION);
                                                }
                                                vid_changed = true;
                                            }
                                        }
                                    });
                            });

                            // CAS Sharpness slider (0–100%)
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("CAS Sharpness:").strong().color(Color32::WHITE));
                                let resp = ui
                                    .add(
                                        Slider::new(&mut self.video_adjustments.sharpness, 0.0..=1.0)
                                            .step_by(0.01)
                                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                            .custom_parser(|s| {
                                                s.trim()
                                                    .trim_end_matches('%')
                                                    .trim()
                                                    .parse::<f64>()
                                                    .ok()
                                                    .map(|p| (p / 100.0).clamp(0.0, 1.0))
                                            })
                                            .text_color(Color32::WHITE),
                                    )
                                    .on_hover_text(
                                        "FidelityFX Contrast Adaptive Sharpening (0–100%) applied on the GPU shader.",
                                    );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            // Deband Threshold slider (0–100%)
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Deband Threshold:").strong().color(Color32::WHITE));
                                let resp = ui
                                    .add(
                                        Slider::new(&mut self.video_adjustments.deband_threshold, 0.0..=1.0)
                                            .step_by(0.01)
                                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                            .custom_parser(|s| {
                                                s.trim()
                                                    .trim_end_matches('%')
                                                    .trim()
                                                    .parse::<f64>()
                                                    .ok()
                                                    .map(|p| (p / 100.0).clamp(0.0, 1.0))
                                            })
                                            .text_color(Color32::WHITE),
                                    )
                                    .on_hover_text(
                                        "Stochastic debanding threshold (0–100%) to smooth 8-bit color banding.",
                                    );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            // Deband Grain slider (0–100%)
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Deband Grain:").strong().color(Color32::WHITE));
                                let resp = ui
                                    .add(
                                        Slider::new(&mut self.video_adjustments.deband_grain, 0.0..=1.0)
                                            .step_by(0.01)
                                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                            .custom_parser(|s| {
                                                s.trim()
                                                    .trim_end_matches('%')
                                                    .trim()
                                                    .parse::<f64>()
                                                    .ok()
                                                    .map(|p| (p / 100.0).clamp(0.0, 1.0))
                                            })
                                            .text_color(Color32::WHITE),
                                    )
                                    .on_hover_text(
                                        "Triangular dither grain strength (0–100%) paired with GPU debanding.",
                                    );
                                if resp.changed() {
                                    if !self.video_adjustments.enabled {
                                        self.video_adjustments.enabled = true;
                                        self.video_auto_enabled_until =
                                            Some(now + AUTO_ENABLE_HINT_DURATION);
                                    }
                                    vid_changed = true;
                                }
                            });

                            ui.separator();
                            ui.label(
                                RichText::new("Geometry & Deinterlace")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(156, 163, 175)),
                            );

                            // Geometry transforms: Rotate 90° CW with live angle badge + Flip H / Flip V
                            ui.horizontal_wrapped(|ui| {
                                let rot_deg = self.video_adjustments.normalized_rotation();
                                if ui
                                    .button(format!("⟳ Rotate 90° CW ({rot_deg}°)"))
                                    .on_hover_text(
                                        "Rotate video 90° clockwise on the GPU (additive with container rotation)",
                                    )
                                    .clicked()
                                {
                                    self.video_adjustments.rotate_cw_90();
                                    vid_changed = true;
                                }

                                if ui
                                    .checkbox(&mut self.video_adjustments.flip_horizontal, "Flip H")
                                    .on_hover_text("Mirror video horizontally across the vertical center axis")
                                    .changed()
                                {
                                    vid_changed = true;
                                }

                                if ui
                                    .checkbox(&mut self.video_adjustments.flip_vertical, "Flip V")
                                    .on_hover_text("Mirror video vertically across the horizontal center axis")
                                    .changed()
                                {
                                    vid_changed = true;
                                }
                            });

                            // GPU Deinterlacing selector (Off / Bob Spatial)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Deinterlace:")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let current_deint = self.video_adjustments.deinterlace;
                                ComboBox::from_id_salt("effects_video_deinterlace_mode")
                                    .selected_text(current_deint.label())
                                    .show_ui(ui, |ui| {
                                        for mode in VideoDeinterlaceMode::ALL {
                                            let selected =
                                                self.video_adjustments.deinterlace == mode;
                                            if ui
                                                .selectable_label(selected, mode.label())
                                                .clicked()
                                                && !selected
                                            {
                                                self.video_adjustments.deinterlace = mode;
                                                vid_changed = true;
                                            }
                                        }
                                    });
                            });

                            ui.separator();
                            ui.label(
                                RichText::new("HDR Tone Mapping")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(156, 163, 175)),
                            );

                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("Operator:")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let current_label = tonemap_operator_label(&self.tonemap_operator);
                                ComboBox::from_id_salt("effects_video_tonemap_operator")
                                    .selected_text(current_label)
                                    .show_ui(ui, |ui| {
                                        for (id, label) in TONEMAP_OPERATORS {
                                            let selected =
                                                normalize_tonemap_operator(&self.tonemap_operator)
                                                    == id;
                                            if ui.selectable_label(selected, label).clicked()
                                                && !selected
                                            {
                                                self.set_tonemap_operator(id);
                                            }
                                        }
                                    });
                            });

                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Target SDR White (nits):")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let resp = ui
                                    .add(
                                        Slider::new(&mut self.sdr_white_nits, 80.0..=400.0)
                                            .step_by(1.0)
                                            .suffix(" nits")
                                            .text_color(Color32::WHITE),
                                    )
                                    .on_hover_text(
                                        "Target diffuse white luminance for HDR-to-SDR tone mapping (ITU-R BT.2408 default: 203 nits).",
                                    );
                                if resp.changed() {
                                    self.sdr_white_nits = self.sdr_white_nits.clamp(80.0, 400.0);
                                    self.hdr_tonemap_dirty = true;
                                }
                            });

                            ui.separator();
                            ui.label(
                                RichText::new("Color LUT (.cube)")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(156, 163, 175)),
                            );

                            // Preset selector + Load .cube... + Clear button
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("Preset:")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let combo_text = if self.cube_lut_preset == CubeLutPreset::None
                                    && self.active_cube_lut.is_some()
                                {
                                    "Custom (.cube)"
                                } else {
                                    self.cube_lut_preset.label()
                                };
                                ComboBox::from_id_salt("effects_video_cube_lut_preset")
                                    .selected_text(combo_text)
                                    .show_ui(ui, |ui| {
                                        for preset in CubeLutPreset::ALL {
                                            let selected = self.cube_lut_preset == preset
                                                && (preset != CubeLutPreset::None
                                                    || self.active_cube_lut.is_none());
                                            if ui
                                                .selectable_label(selected, preset.label())
                                                .clicked()
                                                && !selected
                                            {
                                                actions.push(self.set_cube_lut_preset(preset));
                                            }
                                        }
                                    });

                                if ui
                                    .button("📂 Load .cube...")
                                    .on_hover_text(
                                        "Load an Adobe / DaVinci Resolve .cube 3D color grading LUT",
                                    )
                                    .clicked()
                                {
                                    actions.push(EffectsAction::RequestLoadCubeLutFile);
                                }

                                let has_lut = self.active_cube_lut.is_some();
                                if ui
                                    .add_enabled(has_lut, egui::Button::new("Clear").small())
                                    .on_hover_text("Disable active 3D Cube LUT")
                                    .clicked()
                                {
                                    actions.push(self.clear_cube_lut());
                                }
                            });

                            if let Some(ref label) = self.cube_lut_label {
                                ui.horizontal_wrapped(|ui| {
                                    let dims_info = self
                                        .active_cube_lut
                                        .as_ref()
                                        .map(|l| format!(" ({}³)", l.size))
                                        .unwrap_or_default();
                                    ui.label(
                                        RichText::new(format!("● Active LUT: {label}{dims_info}"))
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(56, 189, 248)),
                                    );
                                });
                            }

                            // LUT Intensity slider (0–100%)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("LUT Intensity:")
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                let resp = ui
                                    .add_enabled(
                                        self.active_cube_lut.is_some(),
                                        Slider::new(&mut self.cube_lut_intensity, 0.0..=1.0)
                                            .step_by(0.01)
                                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                            .custom_parser(|s| {
                                                s.trim()
                                                    .trim_end_matches('%')
                                                    .trim()
                                                    .parse::<f64>()
                                                    .ok()
                                                    .map(|p| (p / 100.0).clamp(0.0, 1.0))
                                            })
                                            .text_color(Color32::WHITE),
                                    )
                                    .on_hover_text(
                                        "Blend intensity between original video (0%) and 3D Cube LUT output (100%)",
                                    );
                                if resp.changed() {
                                    actions.push(EffectsAction::CubeLutChanged {
                                        lut: self.active_cube_lut.clone(),
                                        intensity: self.cube_lut_intensity,
                                        label: self.cube_lut_label.clone(),
                                    });
                                }
                            });
                        });

                        if vid_changed {
                            actions.push(EffectsAction::VideoAdjustmentsChanged(self.video_adjustments));
                        }
                    }
                }

                ui.add_space(8.0);
                ui.separator();

                // Close Button
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(
                        egui::Button::new(RichText::new("Close").color(Color32::WHITE))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(75, 85, 99)))
                            .corner_radius(CornerRadius::same(6)),
                    ).clicked() {
                        close_dialog = true;
                    }
                });
            });

        if close_dialog || !is_open {
            self.close();
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_effects_dialog_lifecycle_and_reset() {
        let mut dlg = EffectsDialog::new();
        assert!(!dlg.is_open);
        assert_eq!(dlg.active_tab, EffectsTab::Audio);

        dlg.open(EffectsTab::Video);
        assert!(dlg.is_open);
        assert_eq!(dlg.active_tab, EffectsTab::Video);

        dlg.video_adjustments.enabled = true;
        dlg.video_adjustments.brightness = 0.5;
        assert!(!dlg.video_adjustments.is_identity());

        dlg.video_adjustments.reset();
        assert!(dlg.video_adjustments.is_identity());

        dlg.close();
        assert!(!dlg.is_open);
    }

    #[test]
    fn test_effects_dialog_equalizer_presets() {
        let mut dlg = EffectsDialog::new();
        dlg.selected_preset = EqualizerPreset::Rock;
        dlg.equalizer_config = AudioEqualizerConfig::from_preset(EqualizerPreset::Rock);

        assert!(dlg.equalizer_config.enabled);
        assert_eq!(dlg.equalizer_config.bands, EqualizerPreset::Rock.band_gains());
    }

    #[test]
    fn test_effects_dialog_has_active_effects_and_custom_preset_label() {
        let mut dlg = EffectsDialog::new();
        assert!(!dlg.has_active_effects());
        assert!(!dlg.has_active_audio_effects());
        assert_eq!(dlg.preset_display_label(), "Flat");

        // Manual band tweak switches label to "Custom" and marks audio effects active when enabled
        dlg.equalizer_config.enabled = true;
        dlg.equalizer_config.bands[0] = 4.0;
        dlg.is_custom_preset = true;
        assert_eq!(dlg.preset_display_label(), "Custom");
        assert!(dlg.has_active_audio_effects());
        assert!(dlg.has_active_effects());

        // Resetting EQ back to flat clears active audio effects
        dlg.equalizer_config = AudioEqualizerConfig::flat();
        dlg.is_custom_preset = false;
        assert!(!dlg.has_active_effects());

        // Stereo pan off-center marks audio effects active
        dlg.stereo_pan = -0.35;
        assert!(dlg.has_active_audio_effects());
        assert!(dlg.has_active_effects());
        dlg.stereo_pan = 0.0;
        assert!(!dlg.has_active_effects());

        // Video adjustment alone marks has_active_effects (but not has_active_audio_effects)
        dlg.video_adjustments.enabled = true;
        dlg.video_adjustments.contrast = 1.25;
        assert!(!dlg.has_active_audio_effects());
        assert!(dlg.has_active_effects());
    }

    #[test]
    fn test_effects_dialog_viewport_bounded_and_draggable() {
        for (w, h) in [(480.0, 320.0), (1280.0, 720.0)] {
            let ctx = Context::default();
            let mut dlg = EffectsDialog::new();
            dlg.open(EffectsTab::Audio);

            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, h))),
                ..Default::default()
            };

            // Run 2 frames so egui commits window layout rect into memory
            for _ in 0..2 {
                let mut out = ctx.run_ui(raw.clone(), |ctx| {
                    let _ = dlg.show(ctx);
                });
                out.textures_delta.clear();
            }

            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, h));
            let win_rect =
                ctx.memory(|m| m.area_rect(egui::Id::unique(Some("🎛 Effects and Adjustments"))));
            let rect = win_rect.expect("EffectsDialog window rect must be recorded");
            assert!(
                screen.contains_rect(rect),
                "EffectsDialog {:?} escaped viewport {:?}",
                rect,
                screen
            );
            assert!(dlg.is_open);

            // Pressing Escape closes the dialog
            let esc_raw = egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let mut out = ctx.run_ui(esc_raw, |ctx| {
                let _ = dlg.show(ctx);
            });
            out.textures_delta.clear();
            assert!(!dlg.is_open);
        }
    }
}
