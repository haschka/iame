//! Colour palette.
//!
//! The interface is styled against a small set of named tokens, shared
//! with hoopoe and qe: one cool accent (#66ccff) for everything
//! interactive and the current focus, its warm complement (#ffcc66) for
//! things that want attention, green/red for state, and a ramp of
//! blue-greys for secondary text, frames and selections. Normal text and
//! the background are the terminal's own.
//!
//! Tokens render in 24-bit colour where the terminal has it, as the
//! nearest entry of the xterm 256 colour palette otherwise, and with
//! `colors = "terminal"` only through the sixteen ANSI colours, so that
//! the terminal's palette decides.

use std::sync::atomic::{AtomicU8, Ordering};

use ratatui::style::{Color, Modifier, Style};

const DEPTH_ANSI: u8 = 0;
const DEPTH_256: u8 = 1;
const DEPTH_DIRECT: u8 = 2;

static DEPTH: AtomicU8 = AtomicU8::new(DEPTH_256);

/// Pick the colour depth from the `colors` setting ("auto", "truecolor",
/// "256" or "terminal").
pub fn init(setting: &str) {
    let d = match setting {
        "truecolor" | "24bit" | "direct" => DEPTH_DIRECT,
        "256" => DEPTH_256,
        "terminal" | "16" | "ansi" => DEPTH_ANSI,
        _ => {
            let ct = std::env::var("COLORTERM").unwrap_or_default().to_ascii_lowercase();
            if ct.contains("truecolor") || ct.contains("24bit") { DEPTH_DIRECT } else { DEPTH_256 }
        }
    };
    DEPTH.store(d, Ordering::Relaxed);
}

#[derive(Clone, Copy)]
struct Tok {
    rgb: u32,
    c256: u8,
    ansi: u8,
}

const fn tok(rgb: u32, c256: u8, ansi: u8) -> Tok {
    Tok { rgb, c256, ansi }
}

fn color(t: Tok) -> Color {
    match DEPTH.load(Ordering::Relaxed) {
        DEPTH_DIRECT => Color::Rgb((t.rgb >> 16) as u8, (t.rgb >> 8) as u8, t.rgb as u8),
        DEPTH_256 => Color::Indexed(t.c256),
        _ => Color::Indexed(t.ansi),
    }
}

macro_rules! tokens {
    ($($(#[$m:meta])* $name:ident = $rgb:expr, $c256:expr, $ansi:expr;)*) => {
        $(
            $(#[$m])*
            pub fn $name() -> Color {
                color(tok($rgb, $c256, $ansi))
            }
        )*
    };
}

tokens! {
    /// Interactive elements, focus, the brand badge.
    accent = 0x66ccff, 81, 12;
    /// Replies, invites, secondary highlights.
    accent2 = 0xbea0ff, 147, 13;
    /// Things that want attention: mentions, warnings, edit mode.
    warm = 0xffcc66, 221, 11;
    good = 0x77dd99, 114, 10;
    bad = 0xff6e6e, 203, 9;
    /// Secondary text: times, hints, previews.
    muted = 0x7a8590, 245, 8;
    /// Labels and inactive titles, a step brighter than muted.
    subtle = 0x96a0aa, 248, 7;
    /// Pane frames and rules.
    frame = 0x56687a, 240, 8;
    /// Backgrounds of the cursor row, pills and code.
    panel = 0x22303a, 236, 8;
    /// Dark text on coloured pills.
    ink = 0x0a1824, 16, 0;
    /// Text selection (region).
    sel = 0x2b5470, 24, 4;
    /// Background of destructive pills.
    alert = 0xbe3c3c, 160, 1;
    /// Light text on alert pills.
    light = 0xfff0f0, 231, 15;
}

/// Colours used for people's names, picked by a hash of the user id.
const NAMES: [Tok; 10] = [
    tok(0x66ccff, 81, 12),
    tok(0xbea0ff, 147, 13),
    tok(0xffcc66, 221, 11),
    tok(0x77dd99, 114, 10),
    tok(0xff9a9a, 210, 9),
    tok(0xe08ad6, 176, 5),
    tok(0x5fd7d7, 80, 14),
    tok(0x86b8d8, 110, 6),
    tok(0x8cc8a0, 108, 2),
    tok(0x92bcff, 111, 4),
];

pub fn user_color(id: &str) -> Color {
    let mut h: u32 = 5381;
    for b in id.bytes() {
        h = h.wrapping_mul(33) ^ b as u32;
    }
    color(NAMES[(h % NAMES.len() as u32) as usize])
}

// ---------------------------------------------------------------------------
// Composite styles

pub fn fg(c: Color) -> Style {
    Style::default().fg(c)
}

/// Normal text in the terminal's own foreground colour.
pub fn text() -> Style {
    Style::default().fg(Color::Reset)
}

pub fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// Pane title: accent and bold when the pane has the focus.
pub fn title(focused: bool) -> Style {
    if focused { fg(accent()).add_modifier(Modifier::BOLD) } else { fg(subtle()) }
}

/// Key in a hint line.
pub fn key() -> Style {
    fg(accent())
}

/// Description in a hint line.
pub fn hint() -> Style {
    fg(muted())
}

/// The brand badge in the top left corner.
pub fn badge() -> Style {
    Style::default().fg(ink()).bg(accent()).add_modifier(Modifier::BOLD)
}

pub fn pill_info() -> Style {
    Style::default().fg(ink()).bg(accent())
}

pub fn pill_ok() -> Style {
    Style::default().fg(ink()).bg(good())
}

pub fn pill_warn() -> Style {
    Style::default().fg(ink()).bg(warm())
}

pub fn pill_bad() -> Style {
    Style::default().fg(light()).bg(alert()).add_modifier(Modifier::BOLD)
}

pub fn pill_off() -> Style {
    Style::default().fg(subtle()).bg(panel())
}

/// Search and mention match.
pub fn matched() -> Style {
    Style::default().fg(ink()).bg(warm())
}
