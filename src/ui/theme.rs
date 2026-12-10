//! The colours. Each one is a role (`ACCENT`, `WARN`, …) that the chosen
//! theme fills in: `everforest` (the default), the green-grey Everforest
//! dark (medium) palette, or `scarn`, warm low-saturation tones on a soft
//! charcoal background. Truecolor
//! where the terminal says it has it (`COLORTERM`), the nearest of the 256
//! colours otherwise.

use std::sync::OnceLock;

use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeName {
    /// Warm cream and peach on soft charcoal.
    Scarn,
    /// Everforest dark, medium contrast.
    #[default]
    Everforest,
}

/// What a colour is for; the theme decides what it looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The default accent, unless `ui.dashboard.accent` is set.
    Accent,
    /// What's running, tool calls, steps.
    Info,
    /// Done, passed.
    Ok,
    /// Waiting for you, warnings.
    Warn,
    /// Failures.
    Err,
    /// Links.
    Link,
    /// Secondary text, borders, hints.
    Muted,
    /// Quieter body text.
    Soft,
    /// Body text.
    Fg,
    /// The background.
    Bg,
    /// A step up from the background: dialogs and popups.
    Surface,
    /// Behind key hints and buttons.
    Chip,
    /// Text drawn on a coloured badge.
    Ink,
}

pub const ACCENT: Role = Role::Accent;
pub const INFO: Role = Role::Info;
pub const OK: Role = Role::Ok;
pub const WARN: Role = Role::Warn;
pub const ERR: Role = Role::Err;
pub const LINK: Role = Role::Link;
pub const MUTED: Role = Role::Muted;
pub const SOFT: Role = Role::Soft;
pub const FG: Role = Role::Fg;
pub const BG: Role = Role::Bg;
pub const SURFACE: Role = Role::Surface;
pub const CHIP: Role = Role::Chip;
pub const INK: Role = Role::Ink;

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

impl ThemeName {
    /// The theme's colour for `role`, before any 256-colour fallback.
    pub const fn rgb(self, role: Role) -> Color {
        match self {
            ThemeName::Scarn => rgb(match role {
                Role::Accent => 0xe8a887,  // peach
                Role::Info => 0x8fb8b4,    // muted teal
                Role::Ok => 0xa8c496,      // sage
                Role::Warn => 0xe8c48a,    // honey
                Role::Err => 0xe3928a,     // terracotta rose
                Role::Link => 0xc8a8d8,    // mauve
                Role::Muted => 0x807478,
                Role::Soft => 0xc4b8b2,
                Role::Fg => 0xece1d8,      // warm cream rather than stark white
                Role::Bg => 0x2a2527,      // soft warm charcoal, not black
                Role::Surface => 0x342e30,
                Role::Chip => 0x423a3c,
                Role::Ink => 0x262123,
            }),
            // https://github.com/sainnhe/everforest/blob/master/palette.md (dark, medium)
            ThemeName::Everforest => rgb(match role {
                Role::Accent => 0xa7c080,  // green
                Role::Info => 0x7fbbb3,    // blue
                Role::Ok => 0x83c092,      // aqua
                Role::Warn => 0xdbbc7f,    // yellow
                Role::Err => 0xe67e80,     // red
                Role::Link => 0xd699b6,    // purple
                Role::Muted => 0x859289,   // grey1
                Role::Soft => 0x9da9a0,    // grey2
                Role::Fg => 0xd3c6aa,      // fg
                Role::Bg => 0x2d353b,      // bg0
                Role::Surface => 0x343f44, // bg1
                Role::Chip => 0x475258,    // bg3
                Role::Ink => 0x232a2e,     // bg_dim
            }),
        }
    }
}

static THEME: OnceLock<ThemeName> = OnceLock::new();

/// Picks the theme for this run. The first call wins: the dashboard sets it
/// once from the config before drawing anything.
pub fn set(theme: ThemeName) {
    let _ = THEME.set(theme);
}

fn theme() -> ThemeName {
    THEME.get().copied().unwrap_or_default()
}

/// Something `c` can turn into a colour this terminal can show: a role of
/// the theme, or a colour given as is (the configured accent).
pub trait Paint {
    fn rgb(self) -> Color;
}

impl Paint for Color {
    fn rgb(self) -> Color {
        self
    }
}

impl Paint for Role {
    fn rgb(self) -> Color {
        theme().rgb(self)
    }
}

/// The base style every screen is painted with first.
pub fn base() -> Style {
    Style::new().fg(c(FG)).bg(c(BG))
}

/// The base style for a dialog drawn over the screen.
pub fn surface() -> Style {
    Style::new().fg(c(FG)).bg(c(SURFACE))
}

fn truecolor() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var("COLORTERM").map(|v| matches!(v.to_lowercase().as_str(), "truecolor" | "24bit")).unwrap_or(false)
    })
}

/// The colour as this terminal can show it.
pub fn c(color: impl Paint) -> Color {
    match color.rgb() {
        Color::Rgb(r, g, b) if !truecolor() => Color::Indexed(to_256(r, g, b)),
        other => other,
    }
}

/// The nearest xterm-256 colour: the 6×6×6 cube or the grey ramp.
pub fn to_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| LEVELS.iter().enumerate().min_by_key(|(_, l)| (**l as i32 - v as i32).abs()).map(|(i, _)| i as u8).unwrap();
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let cube = 16 + 36 * ri + 6 * gi + bi;
    let cube_rgb = (LEVELS[ri as usize], LEVELS[gi as usize], LEVELS[bi as usize]);
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let gi = (avg.saturating_sub(3) / 10).min(23) as u8;
    let grey = 8 + 10 * gi;
    let dist = |(x, y, z): (u8, u8, u8)| {
        let d = |a: u8, b: u8| (a as i32 - b as i32).pow(2);
        d(x, r) + d(y, g) + d(z, b)
    };
    if dist((grey, grey, grey)) < dist(cube_rgb) { 232 + gi } else { cube }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_to_the_nearest_256_colour() {
        assert_eq!(to_256(0x87, 0xaf, 0xd7), 110);
        assert_eq!(to_256(0x76, 0x76, 0x76), 243);
        assert_eq!(to_256(0, 0, 0), 16);
    }

    #[test]
    fn everforest_fills_the_roles_with_its_palette() {
        assert_eq!(ThemeName::Everforest.rgb(ACCENT), Color::Rgb(0xa7, 0xc0, 0x80));
        assert_eq!(ThemeName::Everforest.rgb(BG), Color::Rgb(0x2d, 0x35, 0x3b));
        assert_eq!(ThemeName::Scarn.rgb(ACCENT), Color::Rgb(0xe8, 0xa8, 0x87));
        let t: ThemeName = serde_json::from_str("\"everforest\"").unwrap();
        assert_eq!(t, ThemeName::Everforest);
    }
}
