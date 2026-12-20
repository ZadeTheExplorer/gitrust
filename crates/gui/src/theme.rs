//! "Temper" theme.
//!
//! gitrust is named for metal, so the identity comes from steel: when steel
//! is tempered it takes on heat colours in order (straw, bronze, violet,
//! blue). Surfaces are cold blued steel; the accent is temper violet, the
//! colour steel reaches at ~290 °C. Straw marks modified files and bronze
//! marks conflicts, so the whole status vocabulary comes from the same
//! sequence, while green/red stay for added/removed because diffs need
//! that convention.
//!
//! Violet means one thing: your work that hasn't left this machine yet.
//! Picked changes (checkboxes, the commit rail in the diff), the commit
//! button, unpushed commits and the push/publish action. Selection and
//! hover use neutral steel so the accent keeps that meaning.
//!
//! Type: Recursive. Its Sans Linear cut sets the interface and its Mono
//! Linear cut sets code, so UI and diff share one skeleton and differ only
//! in width. Static instances (CASL 0, CRSV 0), subset to Latin + symbols;
//! egui's bundled fonts stay behind them as fallbacks.
//!
//! Scale (px): 11.5 meta, 13.5 body, 12.5 code, 17 titles.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
    Visuals,
};

pub const BG: Color32 = Color32::from_rgb(0x11, 0x19, 0x20);
pub const PANEL: Color32 = Color32::from_rgb(0x17, 0x21, 0x29);
pub const SURFACE: Color32 = Color32::from_rgb(0x1f, 0x2b, 0x35);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x28, 0x37, 0x43);
pub const BORDER: Color32 = Color32::from_rgb(0x26, 0x34, 0x40);
pub const TEXT: Color32 = Color32::from_rgb(0xdd, 0xe6, 0xec);
/// Secondary text. ~6:1 on PANEL, so it stays readable at 11.5 px.
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x8d, 0xa0, 0xaf);
pub const ACCENT: Color32 = Color32::from_rgb(0xa4, 0x8c, 0xff);
/// Text on a violet fill.
pub const ON_ACCENT: Color32 = Color32::from_rgb(0x15, 0x11, 0x2a);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(0x3b, 0x31, 0x66);

pub const ADDED: Color32 = Color32::from_rgb(0x5c, 0xc9, 0x8f);
pub const REMOVED: Color32 = Color32::from_rgb(0xef, 0x6f, 0x6c);
pub const MODIFIED: Color32 = Color32::from_rgb(0xd8, 0xb8, 0x66);
pub const RENAMED: Color32 = Color32::from_rgb(0x6a, 0xa8, 0xe6);
pub const CONFLICT: Color32 = Color32::from_rgb(0xe0, 0x92, 0x5a);

/// Row tints stay quiet so code keeps its normal ink; the sign column
/// and the edge bar carry the colour.
pub const ADDED_BG: Color32 = Color32::from_rgb(0x16, 0x2c, 0x2a);
pub const REMOVED_BG: Color32 = Color32::from_rgb(0x2c, 0x1f, 0x27);
pub const HUNK_BG: Color32 = Color32::from_rgb(0x1a, 0x25, 0x33);

/// Font family for titles and emphasis (Recursive Sans SemiBold).
const SEMIBOLD: &str = "semibold";
const MONO_SEMIBOLD: &str = "mono-semibold";

/// Title / emphasis font at `size`.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

/// Emphasised monospace (SHAs, hunk headers).
pub fn mono_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(MONO_SEMIBOLD.into()))
}

pub const SIZE_META: f32 = 11.5;
pub const SIZE_BODY: f32 = 13.5;
pub const SIZE_CODE: f32 = 12.5;
pub const SIZE_TITLE: f32 = 17.0;

fn fonts() -> FontDefinitions {
    let mut f = FontDefinitions::default();
    let add = |f: &mut FontDefinitions, name: &str, bytes: &'static [u8]| {
        f.font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    };
    add(
        &mut f,
        "rec-sans",
        include_bytes!("../assets/fonts/RecursiveSans-Regular.ttf"),
    );
    add(
        &mut f,
        "rec-sans-semibold",
        include_bytes!("../assets/fonts/RecursiveSans-SemiBold.ttf"),
    );
    add(
        &mut f,
        "rec-mono",
        include_bytes!("../assets/fonts/RecursiveMono-Regular.ttf"),
    );
    add(
        &mut f,
        "rec-mono-semibold",
        include_bytes!("../assets/fonts/RecursiveMono-SemiBold.ttf"),
    );

    let fallback_prop = f.families[&FontFamily::Proportional].clone();
    let fallback_mono = f.families[&FontFamily::Monospace].clone();
    let chain = |first: &str, rest: &[String]| -> Vec<String> {
        std::iter::once(first.to_owned())
            .chain(rest.iter().cloned())
            .collect()
    };
    f.families
        .insert(FontFamily::Proportional, chain("rec-sans", &fallback_prop));
    f.families
        .insert(FontFamily::Monospace, chain("rec-mono", &fallback_mono));
    f.families.insert(
        FontFamily::Name(SEMIBOLD.into()),
        chain("rec-sans-semibold", &fallback_prop),
    );
    f.families.insert(
        FontFamily::Name(MONO_SEMIBOLD.into()),
        chain("rec-mono-semibold", &fallback_mono),
    );
    f
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_fonts(fonts());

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
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = ACCENT_DIM;
    v.widgets.active.weak_bg_fill = ACCENT_DIM;
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;

    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        // egui's default Small is 9 px, too small to read; every
        // `.small()` label in the app picks up this size.
        s.text_styles = [
            (TextStyle::Small, FontId::proportional(SIZE_META)),
            (TextStyle::Body, FontId::proportional(SIZE_BODY)),
            (TextStyle::Button, FontId::proportional(SIZE_BODY)),
            (TextStyle::Heading, semibold(SIZE_TITLE)),
            (TextStyle::Monospace, FontId::monospace(SIZE_CODE)),
        ]
        .into();
    });
}
