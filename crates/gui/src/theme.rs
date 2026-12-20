//! "Ember" theme: dark slate surfaces with a warm amber accent.
//!
//! Type: Atkinson Hyperlegible Next for the interface and Atkinson
//! Hyperlegible Mono for code, one family designed for telling similar
//! glyphs apart (l/1/I, 0/O), which is most of what reading a diff is.
//! egui's bundled fonts stay behind them as fallbacks for arrows,
//! symbols and scripts the Atkinson fonts don't cover.
//!
//! Scale (px): 11.5 meta, 13.5 body, 12.5 code, 17 titles.
//!
//! Amber means one thing: your work that hasn't left this machine yet.
//! Picked changes (checkboxes, the commit rail in the diff), the commit
//! button, unpushed commits and the push/publish action. Selection and
//! hover use neutral surfaces so the accent keeps that meaning.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
    Visuals,
};

pub const BG: Color32 = Color32::from_rgb(0x12, 0x14, 0x19);
pub const PANEL: Color32 = Color32::from_rgb(0x18, 0x1b, 0x21);
pub const SURFACE: Color32 = Color32::from_rgb(0x20, 0x24, 0x2c);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x38);
pub const BORDER: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x38);
pub const TEXT: Color32 = Color32::from_rgb(0xe1, 0xe3, 0xe8);
/// Secondary text. ~6:1 on PANEL, so it stays readable at 11.5 px.
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x95, 0x9c, 0xa8);
pub const ACCENT: Color32 = Color32::from_rgb(0xf2, 0xa5, 0x3a);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(0x5e, 0x42, 0x19);

pub const ADDED: Color32 = Color32::from_rgb(0x57, 0xc9, 0x90);
pub const REMOVED: Color32 = Color32::from_rgb(0xeb, 0x73, 0x68);
pub const MODIFIED: Color32 = Color32::from_rgb(0xf2, 0xc1, 0x4e);
pub const RENAMED: Color32 = Color32::from_rgb(0x6c, 0xa8, 0xf0);
pub const CONFLICT: Color32 = Color32::from_rgb(0xd9, 0x6c, 0xd9);

/// Row tints stay quiet so code keeps its normal ink; the sign column
/// and the edge bar carry the colour.
pub const ADDED_BG: Color32 = Color32::from_rgb(0x16, 0x24, 0x1f);
pub const REMOVED_BG: Color32 = Color32::from_rgb(0x29, 0x1a, 0x1c);
pub const HUNK_BG: Color32 = Color32::from_rgb(0x1a, 0x1f, 0x29);

/// Font family for titles and emphasis (Atkinson Next SemiBold).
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
        "atkinson",
        include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-Regular.ttf"),
    );
    add(
        &mut f,
        "atkinson-semibold",
        include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-SemiBold.ttf"),
    );
    add(
        &mut f,
        "atkinson-mono",
        include_bytes!("../assets/fonts/AtkinsonHyperlegibleMono-Regular.ttf"),
    );
    add(
        &mut f,
        "atkinson-mono-semibold",
        include_bytes!("../assets/fonts/AtkinsonHyperlegibleMono-SemiBold.ttf"),
    );

    let fallback_prop = f.families[&FontFamily::Proportional].clone();
    let fallback_mono = f.families[&FontFamily::Monospace].clone();
    let chain = |first: &str, rest: &[String]| -> Vec<String> {
        std::iter::once(first.to_owned())
            .chain(rest.iter().cloned())
            .collect()
    };
    f.families
        .insert(FontFamily::Proportional, chain("atkinson", &fallback_prop));
    f.families.insert(
        FontFamily::Monospace,
        chain("atkinson-mono", &fallback_mono),
    );
    f.families.insert(
        FontFamily::Name(SEMIBOLD.into()),
        chain("atkinson-semibold", &fallback_prop),
    );
    f.families.insert(
        FontFamily::Name(MONO_SEMIBOLD.into()),
        chain("atkinson-mono-semibold", &fallback_mono),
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
