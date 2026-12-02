//! The colours: soft, low-saturation tones that are easy on the eye on a
//! dark terminal. Truecolor where the terminal says it has it (`COLORTERM`),
//! the nearest of the 256 colours otherwise.

use std::sync::OnceLock;

use ratatui::style::Color;

/// Lavender: the default accent.
pub const ACCENT: Color = Color::Rgb(0xb4, 0xa4, 0xe6);
/// Soft sky blue: what's running, tool calls, steps.
pub const INFO: Color = Color::Rgb(0x8c, 0xb8, 0xd8);
/// Sage: done, passed.
pub const OK: Color = Color::Rgb(0x9c, 0xc4, 0x9a);
/// Sand: waiting for you, warnings.
pub const WARN: Color = Color::Rgb(0xe2, 0xc0, 0x8d);
/// Dusty rose: failures.
pub const ERR: Color = Color::Rgb(0xe0, 0x94, 0x94);
/// Periwinkle: links.
pub const LINK: Color = Color::Rgb(0x9f, 0xa8, 0xe0);
/// Secondary text, borders, hints.
pub const MUTED: Color = Color::Rgb(0x6f, 0x74, 0x86);
/// Quieter body text.
pub const SOFT: Color = Color::Rgb(0xae, 0xb3, 0xc0);
/// Behind key hints and buttons.
pub const CHIP: Color = Color::Rgb(0x34, 0x36, 0x45);
/// Text drawn on a coloured badge.
pub const INK: Color = Color::Rgb(0x1f, 0x20, 0x29);

pub const DEFAULT_ACCENT: &str = "#b4a4e6";

fn truecolor() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var("COLORTERM").map(|v| matches!(v.to_lowercase().as_str(), "truecolor" | "24bit")).unwrap_or(false)
    })
}

/// The colour as this terminal can show it.
pub fn c(color: Color) -> Color {
    match color {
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
}
