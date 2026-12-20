//! "Ember" theme: dark slate surfaces with a warm amber accent.

use egui::{Color32, CornerRadius, Stroke, Visuals};

pub const BG: Color32 = Color32::from_rgb(0x14, 0x16, 0x1b);
pub const PANEL: Color32 = Color32::from_rgb(0x1a, 0x1d, 0x23);
pub const SURFACE: Color32 = Color32::from_rgb(0x22, 0x26, 0x2e);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x2c, 0x31, 0x3b);
pub const BORDER: Color32 = Color32::from_rgb(0x2f, 0x34, 0x3e);
pub const TEXT: Color32 = Color32::from_rgb(0xd8, 0xdb, 0xe0);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x8a, 0x90, 0x9b);
pub const ACCENT: Color32 = Color32::from_rgb(0xf2, 0xa5, 0x3a);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(0x6b, 0x4a, 0x1c);

pub const ADDED: Color32 = Color32::from_rgb(0x4c, 0xc3, 0x8a);
pub const REMOVED: Color32 = Color32::from_rgb(0xe8, 0x6a, 0x5f);
pub const MODIFIED: Color32 = Color32::from_rgb(0xf2, 0xc1, 0x4e);
pub const RENAMED: Color32 = Color32::from_rgb(0x6c, 0xa8, 0xf0);
pub const CONFLICT: Color32 = Color32::from_rgb(0xd9, 0x6c, 0xd9);

pub const ADDED_BG: Color32 = Color32::from_rgb(0x1a, 0x2e, 0x25);
pub const REMOVED_BG: Color32 = Color32::from_rgb(0x33, 0x1f, 0x1f);
pub const HUNK_BG: Color32 = Color32::from_rgb(0x1f, 0x24, 0x30);

pub fn apply(ctx: &egui::Context) {
    let mut v = Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.extreme_bg_color = BG;
    v.faint_bg_color = SURFACE;
    v.hyperlink_color = ACCENT;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = ACCENT_DIM;
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(6);

    let r = CornerRadius::same(5);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.bg_fill = SURFACE;
    v.widgets.inactive.weak_bg_fill = SURFACE;
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = SURFACE_HI;
    v.widgets.hovered.weak_bg_fill = SURFACE_HI;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_DIM);
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = ACCENT_DIM;
    v.widgets.active.weak_bg_fill = ACCENT_DIM;
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;

    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}
