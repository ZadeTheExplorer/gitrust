//! "Ember" palette, shared look with the desktop app.

use ratatui::style::{Color, Modifier, Style};

pub const BG: Color = Color::Rgb(0x14, 0x16, 0x1b);
pub const PANEL: Color = Color::Rgb(0x1a, 0x1d, 0x23);
pub const SURFACE: Color = Color::Rgb(0x22, 0x26, 0x2e);
pub const SURFACE_HI: Color = Color::Rgb(0x2c, 0x31, 0x3b);
pub const BORDER: Color = Color::Rgb(0x3a, 0x40, 0x4c);
pub const TEXT: Color = Color::Rgb(0xd8, 0xdb, 0xe0);
pub const TEXT_DIM: Color = Color::Rgb(0x8a, 0x90, 0x9b);
pub const ACCENT: Color = Color::Rgb(0xf2, 0xa5, 0x3a);
pub const ACCENT_DIM: Color = Color::Rgb(0x6b, 0x4a, 0x1c);

pub const ADDED: Color = Color::Rgb(0x4c, 0xc3, 0x8a);
pub const REMOVED: Color = Color::Rgb(0xe8, 0x6a, 0x5f);
pub const MODIFIED: Color = Color::Rgb(0xf2, 0xc1, 0x4e);
pub const RENAMED: Color = Color::Rgb(0x6c, 0xa8, 0xf0);
pub const CONFLICT: Color = Color::Rgb(0xd9, 0x6c, 0xd9);

pub const ADDED_BG: Color = Color::Rgb(0x1a, 0x2e, 0x25);
pub const REMOVED_BG: Color = Color::Rgb(0x33, 0x1f, 0x1f);
pub const HUNK_BG: Color = Color::Rgb(0x1f, 0x24, 0x30);

pub fn base() -> Style {
    Style::default().fg(TEXT).bg(BG)
}
pub fn dim() -> Style {
    Style::default().fg(TEXT_DIM)
}
pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}
pub fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}
pub fn error() -> Style {
    Style::default().fg(REMOVED)
}

pub fn kind_color(kind: gitrust_core::git_ops::ChangeKind) -> Color {
    use gitrust_core::git_ops::ChangeKind::*;
    match kind {
        Added => ADDED,
        Modified | TypeChange => MODIFIED,
        Deleted => REMOVED,
        Renamed => RENAMED,
        Conflicted => CONFLICT,
    }
}
