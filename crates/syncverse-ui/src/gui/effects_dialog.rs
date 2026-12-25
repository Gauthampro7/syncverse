//! Unified Audio & Video Effects and Adjustments dialog (Ctrl+E) conforming to VLC extended settings.

use std::time::{Duration, Instant};
use egui::{Color32, ComboBox, Context, CornerRadius, RichText, Slider, Stroke, Vec2, Window};
use syncverse_codecs::audio::{AudioEqualizerConfig, EqualizerPreset, BAND_FREQUENCIES};
use crate::gui::video_effects::VideoColorAdjustments;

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
    /// Late-night dialogue boost + dynamic range control DSP preset toggled.
    NightModeChanged(bool),
    /// Video picture color adjustments updated.
    VideoAdjustmentsChanged(VideoColorAdjustments),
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
    /// Active video picture adjustments.
    pub video_adjustments: VideoColorAdjustments,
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
            video_adjustments: VideoColorAdjustments::default(),
            is_custom_preset: false,
            eq_auto_enabled_until: None,
            compressor_auto_enabled_until: None,
            video_auto_enabled_until: None,
        }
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

    /// Returns `true` if any audio effect (non-flat EQ, Night Mode DSP, compressor, or stereo pan) is active.
    pub fn has_active_audio_effects(&self) -> bool {
        let eq_active = self.equalizer_config.enabled
            && (self.equalizer_config.pre_amp_db.abs() > 0.05
                || self.equalizer_config.bands.iter().any(|g| g.abs() > 0.05));
        eq_active
            || self.night_mode_enabled
            || self.compressor_enabled
            || self.stereo_pan.abs() > 0.02
    }

    /// Returns `true` if any audio or video effect is currently active and non-neutral.
    pub fn has_active_effects(&self) -> bool {
        self.has_active_audio_effects() || !self.video_adjustments.is_identity()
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

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close_dialog = true;
        }

        let screen = ctx.content_rect();
        let max_size = (screen.size() - Vec2::new(24.0, 24.0))
            .max(Vec2::splat(64.0))
            .min(screen.size());
        let default_size = Vec2::new(560.0, 420.0).min(max_size);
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
                                    if ui.checkbox(&mut self.compressor_enabled, "Night Mode (Compressor)").changed() {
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
                                RichText::new("GPU Post-Processing (CAS & Deband)")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(156, 163, 175)),
                            );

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
