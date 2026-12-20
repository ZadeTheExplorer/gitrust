//! "Temper" palette, shared with the desktop app (see crates/gui/src/theme.rs
//! for the reasoning). Blued-steel surfaces, temper-violet accent.

use ratatui::style::{Color, Modifier, Style};

pub const BG: Color = Color::Rgb(0x11, 0x19, 0x20);
pub const PANEL: Color = Color::Rgb(0x17, 0x21, 0x29);
pub const SURFACE: Color = Color::Rgb(0x1f, 0x2b, 0x35);
pub const SURFACE_HI: Color = Color::Rgb(0x28, 0x37, 0x43);
pub const BORDER: Color = Color::Rgb(0x33, 0x44, 0x52);
pub const TEXT: Color = Color::Rgb(0xdd, 0xe6, 0xec);
pub const TEXT_DIM: Color = Color::Rgb(0x8d, 0xa0, 0xaf);
pub const ACCENT: Color = Color::Rgb(0xa4, 0x8c, 0xff);
pub const ACCENT_DIM: Color = Color::Rgb(0x3b, 0x31, 0x66);

pub const ADDED: Color = Color::Rgb(0x5c, 0xc9, 0x8f);
pub const REMOVED: Color = Color::Rgb(0xef, 0x6f, 0x6c);
pub const MODIFIED: Color = Color::Rgb(0xd8, 0xb8, 0x66);
pub const RENAMED: Color = Color::Rgb(0x6a, 0xa8, 0xe6);
pub const CONFLICT: Color = Color::Rgb(0xe0, 0x92, 0x5a);

pub const ADDED_BG: Color = Color::Rgb(0x16, 0x2c, 0x2a);
pub const REMOVED_BG: Color = Color::Rgb(0x2c, 0x1f, 0x27);
pub const HUNK_BG: Color = Color::Rgb(0x1a, 0x25, 0x33);

pub fn base() -> Style {
    Style::default().fg(TEXT).bg(BG)
}
pub fn dim() -> Style {
    Style::default().fg(TEXT_DIM)
}
/// Pane titles, the active tab, the branch name: ink, bold. Violet
/// (`accent`) is kept for unshared work only.
pub fn title() -> Style {
    Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
}
/// Focused pane border.
pub const FOCUS: Color = Color::Rgb(0xa9, 0xb8, 0xc4);
/// Lighter violet for a hovered primary button.
pub const ACCENT_HI: Color = Color::Rgb(0xbd, 0xab, 0xff);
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
