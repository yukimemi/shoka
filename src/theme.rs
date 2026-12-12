//! Catppuccin Mocha palette, kept as `Color::Rgb` so every ratatui
//! surface (the dashboard, the `cd` / `rm` picker) reads the same on
//! every true-color terminal — falling back to indexed colors would
//! lose the soft pastel feel that's the whole point of the theme.
//! The roles below match the upstream palette names so a future
//! refresh can swap in Frappé / Macchiato / Latte by retargeting
//! these constants only.

use kiri_tui::Theme;
use ratatui::style::{Color, Modifier, Style};

// Background ramp (deepest → lightest).
pub const MANTLE: Color = Color::Rgb(0x18, 0x18, 0x25);
pub const BASE: Color = Color::Rgb(0x1e, 0x1e, 0x2e);
pub const SURFACE0: Color = Color::Rgb(0x31, 0x32, 0x44);
pub const SURFACE1: Color = Color::Rgb(0x45, 0x47, 0x5a);
pub const OVERLAY: Color = Color::Rgb(0x6c, 0x70, 0x86);

// Text ramp.
pub const SUBTEXT: Color = Color::Rgb(0xba, 0xc2, 0xde);
pub const TEXT: Color = Color::Rgb(0xcd, 0xd6, 0xf4);

// Accents. Picked from Catppuccin's named roles so the meaning
// (success / warning / etc.) is portable across the crate.
pub const LAVENDER: Color = Color::Rgb(0xb4, 0xbe, 0xfe);
pub const SKY: Color = Color::Rgb(0x89, 0xdc, 0xeb);
pub const TEAL: Color = Color::Rgb(0x94, 0xe2, 0xd5);
pub const GREEN: Color = Color::Rgb(0xa6, 0xe3, 0xa1);
pub const YELLOW: Color = Color::Rgb(0xf9, 0xe2, 0xaf);
pub const PEACH: Color = Color::Rgb(0xfa, 0xb3, 0x87);
pub const RED: Color = Color::Rgb(0xf3, 0x8b, 0xa8);
pub const MAUVE: Color = Color::Rgb(0xcb, 0xa6, 0xf7);
pub const PINK: Color = Color::Rgb(0xf5, 0xc2, 0xe7);

/// The `shoka cd` / `shoka rm` picker in the same Catppuccin palette as the
/// dashboard. Row and query text keep the terminal's own foreground; only
/// accents are colored. Catppuccin Mocha is a dark palette, so its pastel
/// accents (mode tags, titles) have low contrast on a light terminal.
pub fn picker_theme() -> Theme {
    let fg = |color| Style::default().fg(color);
    let bold = |color| fg(color).add_modifier(Modifier::BOLD);
    Theme {
        border: fg(SURFACE1),
        title: bold(LAVENDER),
        mode_insert: bold(GREEN),
        mode_normal: bold(PEACH),
        selected: bold(PINK).bg(SURFACE0),
        cursor: bold(PINK),
        matched: bold(YELLOW),
        marked: bold(GREEN),
        unmarked: fg(OVERLAY),
        status: fg(OVERLAY),
        preview_number: fg(OVERLAY),
        preview_focus: bold(PINK).bg(SURFACE0),
        preview_note: fg(OVERLAY),
        ..Theme::default()
    }
}
