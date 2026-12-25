//! Unified Syncverse dark desktop widget theme, tactile control button helpers,
//! transient clipboard copy feedback, and optimistic state reconciliation.

use std::time::{Duration, Instant};
use egui::{Color32, Context, CornerRadius, CursorIcon, RichText, Stroke, Ui, Vec2, Visuals, WidgetText};

/// Default duration for transient copy confirmation feedback (`"✓ Copied"`).
pub const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1800);

/// Default grace window for [`OptimisticToggle`] before reconciling against snapshots.
pub const OPTIMISTIC_GRACE_DURATION: Duration = Duration::from_millis(250);

/// Standard dark inactive widget fill (`#27272A`).
pub const SURFACE_INACTIVE: Color32 = Color32::from_rgb(39, 39, 42);
/// Crisp hover widget fill (`#3F3F46`).
pub const SURFACE_HOVERED: Color32 = Color32::from_rgb(63, 63, 70);
/// Tactile hover border stroke (`#52525B`).
pub const BORDER_HOVERED: Color32 = Color32::from_rgb(82, 82, 91);
/// Subtle inactive border stroke (`#3F3F46`).
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(63, 63, 70);
/// Pressed/active widget fill (`#1E293B`).
pub const SURFACE_PRESSED: Color32 = Color32::from_rgb(30, 41, 59);
/// Primary sky-blue accent (`#38BDF8`).
pub const ACCENT_SKY: Color32 = Color32::from_rgb(56, 189, 248);
/// Deep sky-blue primary button accent (`#0EA5E9`).
pub const ACCENT_SKY_SOLID: Color32 = Color32::from_rgb(14, 165, 233);
/// Soft translucent sky-blue active button fill.
pub const ACCENT_SKY_TINT: Color32 = Color32::from_rgba_premultiplied(3, 30, 42, 46);
/// Hovered translucent sky-blue active button fill.
pub const ACCENT_SKY_TINT_HOVER: Color32 = Color32::from_rgba_premultiplied(4, 50, 71, 78);
/// Active/pressed translucent sky-blue button fill.
pub const ACCENT_SKY_TINT_PRESSED: Color32 = Color32::from_rgba_premultiplied(6, 70, 99, 108);
/// Success confirmation green (`#4ADE80`).
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(74, 222, 128);
/// Soft translucent green tint for confirmation feedback.
pub const ACCENT_GREEN_TINT: Color32 = Color32::from_rgba_premultiplied(6, 34, 16, 44);
/// Warning / gate-blocked amber (`#F59E0B`).
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
/// Soft translucent amber tint for gate-blocked indicators.
pub const ACCENT_AMBER_TINT: Color32 = Color32::from_rgba_premultiplied(54, 35, 2, 56);
/// Hovered translucent amber tint.
pub const ACCENT_AMBER_TINT_HOVER: Color32 = Color32::from_rgba_premultiplied(86, 56, 4, 90);
/// Alert / muted crimson (`#EF4444`).
pub const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
/// Soft translucent red tint for muted / danger active toggles.
pub const ACCENT_RED_TINT: Color32 = Color32::from_rgba_premultiplied(49, 14, 14, 52);
/// Hovered translucent red tint.
pub const ACCENT_RED_TINT_HOVER: Color32 = Color32::from_rgba_premultiplied(81, 23, 23, 86);
/// Primary light foreground text (`#F4F4F5`).
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 245);
/// Secondary muted foreground text (`#A1A1AA`).
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 170);

/// Selectable application color theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Standard Syncverse slate-dark theme.
    #[default]
    Dark,
    /// Pure-black OLED theme for minimal glare and OLED power savings.
    OledBlack,
    /// Crisp light theme for bright environments.
    Light,
}

impl ThemeMode {
    /// Ordered list of all selectable theme modes.
    pub const ALL: [Self; 3] = [Self::Dark, Self::OledBlack, Self::Light];

    /// Human-readable display name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::OledBlack => "OLED Black",
            Self::Light => "Light",
        }
    }
}

/// Selectable UI accent color palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccentColor {
    /// Default sky-blue accent (`#38BDF8`).
    #[default]
    Sky,
    /// Emerald green accent (`#34D399`).
    Emerald,
    /// Soft violet accent (`#A78BFA`).
    Violet,
    /// Warm amber accent (`#FBBF24`).
    Amber,
    /// Vibrant rose accent (`#FB7185`).
    Rose,
}

impl AccentColor {
    /// Ordered list of all selectable accent colors.
    pub const ALL: [Self; 5] = [
        Self::Sky,
        Self::Emerald,
        Self::Violet,
        Self::Amber,
        Self::Rose,
    ];

    /// Human-readable display name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Sky => "Sky",
            Self::Emerald => "Emerald",
            Self::Violet => "Violet",
            Self::Amber => "Amber",
            Self::Rose => "Rose",
        }
    }

    /// Primary highlight accent color.
    pub fn primary(&self) -> Color32 {
        match self {
            Self::Sky => ACCENT_SKY,
            Self::Emerald => Color32::from_rgb(52, 211, 153),
            Self::Violet => Color32::from_rgb(167, 139, 250),
            Self::Amber => Color32::from_rgb(251, 191, 36),
            Self::Rose => Color32::from_rgb(251, 113, 133),
        }
    }

    /// Translucent selection fill derived from the accent color.
    pub fn selection_fill(&self) -> Color32 {
        let [r, g, b, _] = self.primary().to_array();
        Color32::from_rgba_unmultiplied(r, g, b, 64)
    }
}

/// Configures the Syncverse visual theme on an `egui::Context` using explicit mode and accent.
pub fn apply_syncverse_theme_with(ctx: &Context, mode: ThemeMode, accent: AccentColor) {
    let accent_color = accent.primary();
    let mut visuals = match mode {
        ThemeMode::Dark => {
            let mut v = Visuals::dark();
            v.panel_fill = Color32::from_rgb(20, 20, 23);
            v.window_fill = Color32::from_rgb(24, 24, 27);
            v.window_stroke = Stroke::new(1.0, BORDER_SUBTLE);
            v.faint_bg_color = Color32::from_rgb(30, 30, 34);
            v.extreme_bg_color = Color32::from_rgb(14, 14, 17);

            v.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 24, 27);
            v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(24, 24, 27);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(39, 39, 42));
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);

            v.widgets.inactive.bg_fill = SURFACE_INACTIVE;
            v.widgets.inactive.weak_bg_fill = SURFACE_INACTIVE;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);

            v.widgets.hovered.bg_fill = SURFACE_HOVERED;
            v.widgets.hovered.weak_bg_fill = SURFACE_HOVERED;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVERED);
            v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);

            v.widgets.active.bg_fill = SURFACE_PRESSED;
            v.widgets.active.weak_bg_fill = SURFACE_PRESSED;
            v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);

            v.widgets.open.bg_fill = SURFACE_HOVERED;
            v.widgets.open.weak_bg_fill = SURFACE_HOVERED;
            v.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
            v
        }
        ThemeMode::OledBlack => {
            let mut v = Visuals::dark();
            v.panel_fill = Color32::BLACK;
            v.window_fill = Color32::from_rgb(6, 6, 8);
            v.window_stroke = Stroke::new(1.0, Color32::from_rgb(36, 36, 40));
            v.faint_bg_color = Color32::from_rgb(12, 12, 14);
            v.extreme_bg_color = Color32::BLACK;

            v.widgets.noninteractive.bg_fill = Color32::from_rgb(6, 6, 8);
            v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(6, 6, 8);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(30, 30, 34));
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);

            v.widgets.inactive.bg_fill = Color32::from_rgb(18, 18, 20);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(18, 18, 20);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(44, 44, 48));
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);

            v.widgets.hovered.bg_fill = Color32::from_rgb(34, 34, 38);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(34, 34, 38);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(72, 72, 78));
            v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);

            v.widgets.active.bg_fill = Color32::from_rgb(20, 26, 36);
            v.widgets.active.weak_bg_fill = Color32::from_rgb(20, 26, 36);
            v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);

            v.widgets.open.bg_fill = Color32::from_rgb(30, 30, 34);
            v.widgets.open.weak_bg_fill = Color32::from_rgb(30, 30, 34);
            v.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
            v
        }
        ThemeMode::Light => {
            let mut v = Visuals::light();
            v.panel_fill = Color32::from_rgb(244, 244, 245);
            v.window_fill = Color32::from_rgb(255, 255, 255);
            v.window_stroke = Stroke::new(1.0, Color32::from_rgb(212, 212, 216));
            v.faint_bg_color = Color32::from_rgb(236, 236, 240);
            v.extreme_bg_color = Color32::from_rgb(228, 228, 231);

            v.widgets.inactive.bg_fill = Color32::from_rgb(236, 236, 240);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(236, 236, 240);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(212, 212, 216));
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, Color32::from_rgb(24, 24, 27));

            v.widgets.hovered.bg_fill = Color32::from_rgb(224, 224, 230);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(224, 224, 230);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(161, 161, 170));
            v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::from_rgb(9, 9, 11));

            v.widgets.active.bg_fill = Color32::from_rgb(212, 212, 216);
            v.widgets.active.weak_bg_fill = Color32::from_rgb(212, 212, 216);
            v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::from_rgb(9, 9, 11));
            v
        }
    };

    visuals.interact_cursor = Some(CursorIcon::PointingHand);
    visuals.disabled_alpha = 0.40;
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.selection.bg_fill = accent.selection_fill();
    visuals.selection.stroke = Stroke::new(1.0, accent_color);

    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, accent_color);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, accent_color);
    visuals.widgets.open.corner_radius = CornerRadius::same(6);

    ctx.set_visuals(visuals);
}

/// Configures the Syncverse dark desktop visual theme on an `egui::Context`.
///
/// Sets `interact_cursor = Some(CursorIcon::PointingHand)` and applies distinct
/// inactive (`#27272A`), hovered (`#3F3F46` + subtle border), pressed (`#1E293B`),
/// and dimmed disabled styling across all widgets.
pub fn apply_syncverse_theme(ctx: &Context) {
    apply_syncverse_theme_with(ctx, ThemeMode::Dark, AccentColor::Sky);
}

/// Visual and interaction state for a tactile [`control_button`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlButtonState {
    /// Default interactive idle state (reacts cleanly to hover and press).
    #[default]
    Idle,
    /// Toggled-on or currently active panel/feature (sky-blue tint + subtle bottom accent bar).
    Active,
    /// Asynchronous operation or sync transition in progress (renders inline spinner).
    Pending,
    /// Non-interactive dimmed button displaying `reason` when hovered.
    Disabled(&'static str),
}

/// Accent palette override for specialized tactile control buttons (e.g. muted crimson, gate amber).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlAccent {
    /// Standard sky-blue accent (`#38BDF8`).
    #[default]
    Sky,
    /// Crimson accent (`#EF4444`) for muted / alert active states.
    Crimson,
    /// Amber accent (`#F59E0B`) for gate-blocked / warning states.
    Amber,
    /// Solid primary sky accent (`#0EA5E9`) for prominent call-to-action buttons (e.g. Play).
    PrimarySolid,
}

/// Renders a tactile control button with unified hover/press/active/pending/disabled feedback.
///
/// - [`ControlButtonState::Idle`]: transparent/subtle idle fill with crisp hover (`#3F3F46`) and press (`#1E293B`).
/// - [`ControlButtonState::Active`]: sky-blue translucent tint + subtle 2px bottom accent bar.
/// - [`ControlButtonState::Pending`]: renders an inline `egui::Spinner` inside the button surface.
/// - [`ControlButtonState::Disabled`]: dimmed non-interactive button with `.on_disabled_hover_text(reason)`.
pub fn control_button(
    ui: &mut Ui,
    label: impl Into<WidgetText>,
    state: ControlButtonState,
    tooltip: &str,
) -> egui::Response {
    control_button_styled(
        ui,
        label,
        Vec2::new(28.0, 28.0),
        state,
        ControlAccent::Sky,
        false,
        false,
        tooltip,
    )
}

/// Renders a sized, accent-customizable tactile control button without hardcoded flat fills
/// that would suppress egui's hover and press feedback.
///
/// Parameters:
/// - `min_size`: minimum logical dimensions of the button.
/// - `state`: current [`ControlButtonState`].
/// - `accent`: color accent palette when active or primary.
/// - `surface_idle`: when `true`, idle state renders with `#27272A` fill instead of transparent.
/// - `indicator_dot`: when `true`, paints a subtle corner accent dot (e.g. active effects / folded state).
#[allow(clippy::too_many_arguments)]
pub fn control_button_styled(
    ui: &mut Ui,
    label: impl Into<WidgetText>,
    min_size: Vec2,
    state: ControlButtonState,
    accent: ControlAccent,
    surface_idle: bool,
    indicator_dot: bool,
    tooltip: &str,
) -> egui::Response {
    let label_text: WidgetText = label.into();

    let accent_color = match accent {
        ControlAccent::Sky | ControlAccent::PrimarySolid => ACCENT_SKY,
        ControlAccent::Crimson => ACCENT_RED,
        ControlAccent::Amber => ACCENT_AMBER,
    };

    match state {
        ControlButtonState::Disabled(reason) => {
            let resp = ui
                .scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.widgets.inactive.weak_bg_fill = if surface_idle {
                        SURFACE_INACTIVE
                    } else {
                        Color32::TRANSPARENT
                    };
                    visuals.widgets.inactive.bg_stroke = Stroke::NONE;
                    let btn = egui::Button::new(label_text)
                        .min_size(min_size)
                        .corner_radius(CornerRadius::same(6));
                    ui.add_enabled(false, btn)
                })
                .inner;
            resp.on_disabled_hover_text(reason)
        }
        ControlButtonState::Pending => {
            let resp = ui
                .scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.interact_cursor = Some(CursorIcon::PointingHand);
                    visuals.widgets.inactive.weak_bg_fill = ACCENT_SKY_TINT;
                    visuals.widgets.inactive.bg_stroke =
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(56, 189, 248, 120));
                    visuals.widgets.hovered.weak_bg_fill = ACCENT_SKY_TINT_HOVER;
                    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_SKY);
                    visuals.widgets.active.weak_bg_fill = ACCENT_SKY_TINT_PRESSED;
                    visuals.widgets.active.bg_stroke = Stroke::new(1.0, Color32::WHITE);

                    let btn = egui::Button::new("")
                        .min_size(min_size)
                        .corner_radius(CornerRadius::same(6));
                    let response = ui.add(btn);

                    // Paint inline egui::Spinner centered inside the button rect
                    let spinner_size = (min_size.y - 12.0).clamp(12.0, 16.0);
                    let spinner_rect =
                        egui::Rect::from_center_size(response.rect.center(), Vec2::splat(spinner_size));
                    ui.put(
                        spinner_rect,
                        egui::Spinner::new().size(spinner_size).color(accent_color),
                    );
                    response
                })
                .inner;
            resp.on_hover_text(tooltip)
        }
        ControlButtonState::Active | ControlButtonState::Idle => {
            let is_active = matches!(state, ControlButtonState::Active);
            let resp = ui
                .scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.interact_cursor = Some(CursorIcon::PointingHand);

                    if is_active {
                        let (idle_fill, hover_fill, press_fill, stroke_color) = match accent {
                            ControlAccent::Sky => (
                                ACCENT_SKY_TINT,
                                ACCENT_SKY_TINT_HOVER,
                                ACCENT_SKY_TINT_PRESSED,
                                Color32::from_rgba_unmultiplied(56, 189, 248, 128),
                            ),
                            ControlAccent::Crimson => (
                                ACCENT_RED_TINT,
                                ACCENT_RED_TINT_HOVER,
                                Color32::from_rgba_unmultiplied(239, 68, 68, 120),
                                Color32::from_rgba_unmultiplied(239, 68, 68, 160),
                            ),
                            ControlAccent::Amber => (
                                ACCENT_AMBER_TINT,
                                ACCENT_AMBER_TINT_HOVER,
                                Color32::from_rgba_unmultiplied(245, 158, 11, 130),
                                Color32::from_rgba_unmultiplied(245, 158, 11, 180),
                            ),
                            ControlAccent::PrimarySolid => (
                                ACCENT_SKY_SOLID,
                                Color32::from_rgb(56, 189, 248),
                                Color32::from_rgb(2, 132, 199),
                                Color32::from_rgba_unmultiplied(125, 211, 252, 160),
                            ),
                        };
                        visuals.widgets.inactive.weak_bg_fill = idle_fill;
                        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, stroke_color);
                        visuals.widgets.hovered.weak_bg_fill = hover_fill;
                        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent_color);
                        visuals.widgets.active.weak_bg_fill = press_fill;
                        visuals.widgets.active.bg_stroke = Stroke::new(1.0, Color32::WHITE);
                    } else if matches!(accent, ControlAccent::PrimarySolid) {
                        visuals.widgets.inactive.weak_bg_fill = ACCENT_SKY_SOLID;
                        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
                        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(56, 189, 248);
                        visuals.widgets.hovered.bg_stroke =
                            Stroke::new(1.0, Color32::from_rgb(125, 211, 252));
                        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(2, 132, 199);
                        visuals.widgets.active.bg_stroke = Stroke::new(1.0, Color32::WHITE);
                    } else {
                        visuals.widgets.inactive.weak_bg_fill = if surface_idle {
                            SURFACE_INACTIVE
                        } else {
                            Color32::TRANSPARENT
                        };
                        visuals.widgets.inactive.bg_stroke = if surface_idle {
                            Stroke::new(1.0, Color32::from_rgb(52, 52, 58))
                        } else {
                            Stroke::NONE
                        };
                        visuals.widgets.hovered.weak_bg_fill = SURFACE_HOVERED;
                        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVERED);
                        visuals.widgets.active.weak_bg_fill = SURFACE_PRESSED;
                        visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_SKY);
                    }

                    let btn = egui::Button::new(label_text)
                        .min_size(min_size)
                        .corner_radius(CornerRadius::same(6));
                    let response = ui.add(btn);

                    // Subtle 2px bottom accent bar on active toggled buttons
                    if is_active && !matches!(accent, ControlAccent::PrimarySolid) {
                        let bar_w = (response.rect.width() * 0.45).clamp(8.0, 18.0);
                        let y = response.rect.bottom() - 2.0;
                        let cx = response.rect.center().x;
                        ui.painter().line_segment(
                            [egui::pos2(cx - bar_w * 0.5, y), egui::pos2(cx + bar_w * 0.5, y)],
                            Stroke::new(2.0, accent_color),
                        );
                    }

                    // Optional top-right accent status dot (e.g. active subtitles/EQ or folded state)
                    if indicator_dot {
                        let dot_pos = egui::pos2(
                            response.rect.right() - 4.5,
                            response.rect.top() + 4.5,
                        );
                        ui.painter().circle_filled(dot_pos, 2.5, accent_color);
                    }

                    response
                })
                .inner;
            resp.on_hover_text(tooltip)
        }
    }
}

/// Lightweight transient clipboard copy feedback tracker.
///
/// Morphs copy buttons from `"📋 Copy"` into a green `"✓ Copied"` confirmation for 1.8s
/// without leaving sticky status labels behind.
#[derive(Debug, Clone, Default)]
pub struct CopyFeedback {
    active: Option<(String, Instant)>,
}

impl CopyFeedback {
    /// Creates an empty `CopyFeedback` tracker.
    pub fn new() -> Self {
        Self { active: None }
    }

    /// Triggers transient confirmation feedback for `id` for 1.8 seconds.
    pub fn trigger(&mut self, id: &str) {
        self.trigger_at(id, Instant::now());
    }

    /// Triggers transient confirmation feedback for `id` starting at `now`.
    pub fn trigger_at(&mut self, id: &str, now: Instant) {
        self.active = Some((id.to_string(), now + COPY_FEEDBACK_DURATION));
    }

    /// Returns `true` if `id` is still within its 1.8s confirmation window.
    pub fn is_copied(&self, id: &str) -> bool {
        self.is_copied_at(id, Instant::now())
    }

    /// Returns `true` if `id` is still within its confirmation window at `now`.
    pub fn is_copied_at(&self, id: &str, now: Instant) -> bool {
        match &self.active {
            Some((active_id, until)) => active_id == id && now < *until,
            None => false,
        }
    }

    /// Clears any active feedback immediately.
    pub fn clear(&mut self) {
        self.active = None;
    }

    /// Renders a button that morphs from `idle_label` to green `copied_label` (default `"✓ Copied"`)
    /// for 1.8 seconds after [`Self::trigger`] is called, requesting a repaint to auto-clear cleanly.
    pub fn button_with_labels(
        &self,
        ui: &mut Ui,
        id: &str,
        idle_label: &str,
        copied_label: &str,
    ) -> egui::Response {
        let now = Instant::now();
        if let Some((active_id, until)) = &self.active {
            if active_id == id && now < *until {
                ui.ctx()
                    .request_repaint_after(until.saturating_duration_since(now));
                return ui
                    .scope(|ui| {
                        let visuals = ui.visuals_mut();
                        visuals.interact_cursor = Some(CursorIcon::PointingHand);
                        visuals.widgets.inactive.weak_bg_fill = ACCENT_GREEN_TINT;
                        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, ACCENT_GREEN);
                        visuals.widgets.hovered.weak_bg_fill = ACCENT_GREEN_TINT;
                        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_GREEN);
                        ui.button(RichText::new(copied_label).color(ACCENT_GREEN).strong())
                    })
                    .inner;
            }
        }
        ui.button(idle_label)
    }

    /// Renders a standard copy button that morphs from `idle_label` to `"✓ Copied"` (green).
    pub fn copy_button(&self, ui: &mut Ui, id: &str, idle_label: &str) -> egui::Response {
        self.button_with_labels(ui, id, idle_label, "✓ Copied")
    }
}

/// Optimistic toggle state with a 250ms reconciliation grace window.
///
/// Prevents 1-frame snap-back flicker when the user clicks a toggle button before the
/// asynchronous core snapshot reflects the newly commanded state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptimisticToggle<T: Copy + PartialEq> {
    value: T,
    grace_until: Option<Instant>,
    grace_duration: Duration,
}

impl<T: Copy + PartialEq + Default> Default for OptimisticToggle<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Copy + PartialEq> OptimisticToggle<T> {
    /// Creates a new `OptimisticToggle` with the default 250ms grace window.
    pub fn new(initial: T) -> Self {
        Self {
            value: initial,
            grace_until: None,
            grace_duration: OPTIMISTIC_GRACE_DURATION,
        }
    }

    /// Creates a new `OptimisticToggle` with a custom grace duration.
    pub fn with_grace(initial: T, grace_duration: Duration) -> Self {
        Self {
            value: initial,
            grace_until: None,
            grace_duration,
        }
    }

    /// Returns the currently presented value.
    #[inline]
    pub fn get(&self) -> T {
        self.value
    }

    /// Records a local optimistic user change and starts the 250ms grace window.
    pub fn set_optimistic(&mut self, value: T) {
        self.set_optimistic_at(value, Instant::now());
    }

    /// Records a local optimistic user change at explicit instant `now`.
    pub fn set_optimistic_at(&mut self, value: T, now: Instant) {
        self.value = value;
        self.grace_until = Some(now + self.grace_duration);
    }

    /// Reconciles against the authoritative snapshot value at `Instant::now()`.
    pub fn reconcile(&mut self, authoritative: T) -> T {
        self.reconcile_at(authoritative, Instant::now())
    }

    /// Reconciles against the authoritative snapshot value at explicit instant `now`.
    ///
    /// - If `authoritative == self.value`, clears the grace window immediately.
    /// - If still inside the grace window, preserves the optimistic local value.
    /// - Once the grace window expires, adopts `authoritative`.
    pub fn reconcile_at(&mut self, authoritative: T, now: Instant) -> T {
        if authoritative == self.value {
            self.grace_until = None;
            return self.value;
        }
        if let Some(until) = self.grace_until {
            if now < until {
                return self.value;
            }
        }
        self.value = authoritative;
        self.grace_until = None;
        self.value
    }

    /// Returns `true` if an optimistic edit is still awaiting reconciliation at `now`.
    pub fn is_pending(&self, now: Instant) -> bool {
        self.grace_until.is_some_and(|until| now < until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_syncverse_theme_sets_pointing_hand_and_surfaces() {
        let ctx = Context::default();
        apply_syncverse_theme(&ctx);

        let visuals = ctx.global_style().visuals.clone();
        assert_eq!(visuals.interact_cursor, Some(CursorIcon::PointingHand));
        assert_eq!(visuals.widgets.inactive.bg_fill, SURFACE_INACTIVE);
        assert_eq!(visuals.widgets.hovered.bg_fill, SURFACE_HOVERED);
        assert_eq!(visuals.widgets.active.bg_fill, SURFACE_PRESSED);
        assert!(visuals.disabled_alpha < 0.5);
    }

    #[test]
    fn test_copy_feedback_lifecycle() {
        let mut fb = CopyFeedback::new();
        let t0 = Instant::now();
        assert!(!fb.is_copied_at("lan", t0));

        fb.trigger_at("lan", t0);
        assert!(fb.is_copied_at("lan", t0));
        assert!(fb.is_copied_at("lan", t0 + Duration::from_millis(1799)));
        assert!(!fb.is_copied_at("public", t0));
        assert!(!fb.is_copied_at("lan", t0 + Duration::from_millis(1801)));

        fb.trigger_at("public", t0);
        assert!(fb.is_copied_at("public", t0));
        fb.clear();
        assert!(!fb.is_copied_at("public", t0));
    }

    #[test]
    fn test_optimistic_toggle_grace_window_and_reconciliation() {
        let mut toggle = OptimisticToggle::new(false);
        let t0 = Instant::now();
        assert!(!toggle.get());

        // User toggles mute ON optimistically
        toggle.set_optimistic_at(true, t0);
        assert!(toggle.get());
        assert!(toggle.is_pending(t0));

        // 50ms later, stale snapshot still reports false -> holds optimistic true
        assert!(toggle.reconcile_at(false, t0 + Duration::from_millis(50)));
        assert!(toggle.get());

        // 249ms later, still within 250ms grace -> holds optimistic true
        assert!(toggle.reconcile_at(false, t0 + Duration::from_millis(249)));

        // 260ms later, grace window expired and core still says false -> snaps to authoritative false
        assert!(!toggle.reconcile_at(false, t0 + Duration::from_millis(260)));
        assert!(!toggle.is_pending(t0 + Duration::from_millis(260)));

        // Core catches up before expiry -> immediately clears pending state
        toggle.set_optimistic_at(true, t0 + Duration::from_millis(300));
        assert!(toggle.reconcile_at(true, t0 + Duration::from_millis(320)));
        assert!(!toggle.is_pending(t0 + Duration::from_millis(320)));
    }

    #[test]
    fn test_control_button_renders_all_states_without_panic() {
        let ctx = Context::default();
        apply_syncverse_theme(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 120.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            ui.horizontal(|ui| {
                let _ = control_button(ui, "Idle", ControlButtonState::Idle, "Idle tip");
                let _ = control_button(ui, "Active", ControlButtonState::Active, "Active tip");
                let _ = control_button(ui, "Pending", ControlButtonState::Pending, "Pending tip");
                let _ = control_button(
                    ui,
                    "Disabled",
                    ControlButtonState::Disabled("Load media first"),
                    "Disabled tip",
                );
            });
        });
        out.textures_delta.clear();
    }
}
