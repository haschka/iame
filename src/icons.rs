//! Icon set selection. In "text" mode (the default) every emoji the UI
//! uses is replaced by a symbol that plain monospace fonts such as
//! DejaVu Sans Mono contain, and common emoji in messages/reactions are
//! shown as text emoticons instead of empty boxes.

use std::sync::atomic::{AtomicBool, Ordering};

static EMOJI: AtomicBool = AtomicBool::new(false);

pub fn set_emoji(on: bool) {
    EMOJI.store(on, Ordering::Relaxed);
}

pub fn emoji() -> bool {
    EMOJI.load(Ordering::Relaxed)
}

/// Replacements used in text mode. Every replacement only uses glyphs
/// available in DejaVu Sans Mono.
const MAP: &[(&str, &str)] = &[
    // interface icons
    ("📷", "▣"),
    ("🎬", "▶"),
    ("🔊", "♫"),
    ("📎", "⊞"),
    ("📂", "⊞"),
    ("📍", "⌂"),
    ("🔒", "◆"),
    ("🔐", "⚑"),
    ("📊", "≡"),
    ("💬", "↪"),
    ("👥", "☺"),
    ("⏳", "…"),
    ("ⓘ", "◎"),
    ("⎘", "✂"),
    ("💾", "⬇"),
    // common emoji in messages and reactions
    ("👍", "+1"),
    ("👎", "-1"),
    ("😂", "xD"),
    ("🤣", "xD"),
    ("😆", "xD"),
    ("😄", ":D"),
    ("😀", ":D"),
    ("😁", ":D"),
    ("😃", ":D"),
    ("🙂", ":)"),
    ("😊", ":)"),
    ("☺", ":)"),
    ("😉", ";)"),
    ("😅", "^^;"),
    ("😛", ":P"),
    ("😜", ";P"),
    ("😮", ":O"),
    ("😲", ":O"),
    ("😢", ":'("),
    ("😭", ":'("),
    ("😞", ":("),
    ("🙁", ":("),
    ("😡", ">:("),
    ("😠", ">:("),
    ("😘", ":*"),
    ("😍", "♥"),
    ("🥰", "♥"),
    ("😎", "B)"),
    ("🤔", "(hmm)"),
    ("🙄", "(eyeroll)"),
    ("🤷", "¯\\_(o)_/¯"),
    ("🎉", "\\o/"),
    ("🙏", "(thanks)"),
    ("👀", "o_o"),
    ("🔥", "(fire)"),
    ("✅", "✔"),
    ("❌", "✘"),
    ("👏", "(clap)"),
    ("🚀", "(rocket)"),
    ("💯", "100"),
    ("🙈", "(monkey)"),
    ("👋", "(wave)"),
    ("💪", "(strong)"),
    ("👌", "(ok)"),
    ("🤗", "(hug)"),
    ("😴", "(zzz)"),
    ("🎂", "(cake)"),
    ("✨", "✧"),
    ("💩", "(poo)"),
];

/// Apply the text-mode replacements (no-op in emoji mode).
pub fn textify(s: &str) -> String {
    if emoji() || s.is_ascii() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    'outer: while !rest.is_empty() {
        for (from, to) in MAP {
            if let Some(r) = rest.strip_prefix(from) {
                out.push_str(to);
                rest = r;
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_in_text_mode() {
        set_emoji(false);
        assert_eq!(textify("📷 cat.png 👍"), "▣ cat.png +1");
        assert_eq!(textify("plain"), "plain");
    }
}
