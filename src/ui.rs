//! Rendering.

use std::sync::Arc;

use chrono::{Datelike, Local, TimeZone};
use matrix_sdk::ruma::events::room::{MediaSource, message::MessageType};
use matrix_sdk_ui::timeline::{
    EventSendState, EventTimelineItem, MembershipChange, MsgLikeKind, TimelineDetails, TimelineEventShieldState,
    TimelineItem, TimelineItemContent, TimelineItemKind, VirtualTimelineItem,
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block as WBlock, BorderType, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Focus, Hit, MediaKind, Popup, PromptKind, item_media, sender_name};
use crate::matrix::{RoomKind, SyncStatus};

// ---------------------------------------------------------------------------
// Theme

// Colours follow the terminal palette (your ~/.Xresources): black
// background, white text, color12 (#66CCFF) as the accent like the fvwm
// active window and the Emacs mode line. Greys come from the xterm 256
// colour ramp and are kept bright enough to read on black.
const ACCENT: Color = Color::Indexed(12); // #66CCFF
const ACCENT2: Color = Color::Indexed(13); // #CC66FF
const DIM: Color = Color::Indexed(250); // #bcbcbc secondary text
const FAINT: Color = Color::Indexed(246); // #949494 borders, placeholders
const TEXT: Color = Color::Indexed(15); // white
const SEL_BG: Color = Color::Indexed(235); // #262626 (like org-block #202020)
const CUR_BG: Color = Color::Indexed(238); // #444444
const RED: Color = Color::Indexed(9); // #FF6666
const GREEN: Color = Color::Indexed(2); // #66FF66
const YELLOW: Color = Color::Indexed(11); // #FFFF66
const BAR_BG: Color = Color::Reset; // terminal background (black)
const CODE: Color = Color::Indexed(11); // inline code
const CODE_BG: Color = Color::Indexed(234);
const LINK: Color = Color::Indexed(14); // #66FFFF

const NAME_COLORS: [Color; 9] = [
    Color::Indexed(12), // #66CCFF
    Color::Indexed(11), // #FFFF66
    Color::Indexed(9),  // #FF6666
    Color::Indexed(2),  // #66FF66
    Color::Indexed(13), // #CC66FF
    Color::Indexed(14), // #66FFFF
    Color::Indexed(10), // #00FF00
    Color::Indexed(3),  // #FFFF00
    Color::Indexed(6),  // #00FFFF
];

pub fn user_color(id: &str) -> Color {
    let mut h: u32 = 5381;
    for b in id.bytes() {
        h = h.wrapping_mul(33) ^ b as u32;
    }
    NAME_COLORS[(h % NAME_COLORS.len() as u32) as usize]
}

fn dim() -> Style {
    Style::default().fg(DIM)
}

fn initial(name: &str) -> String {
    name.trim_start_matches(['@', '#', '!'])
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into())
}

fn fmt_time(ms: u64, fmt: &str) -> String {
    Local.timestamp_millis_opt(ms as i64).single().map(|t| t.format(fmt).to_string()).unwrap_or_default()
}

fn fmt_short_ts(ms: u64, fmt: &str) -> String {
    if ms == 0 {
        return String::new();
    }
    let Some(t) = Local.timestamp_millis_opt(ms as i64).single() else { return String::new() };
    let now = Local::now();
    if t.date_naive() == now.date_naive() {
        t.format(fmt).to_string()
    } else if (now - t).num_days() < 6 {
        t.format("%a").to_string()
    } else if t.year() == now.year() {
        t.format("%d %b").to_string()
    } else {
        t.format("%m/%y").to_string()
    }
}

/// Truncate a string to a display width.
pub fn trunc_w(s: &str, w: usize) -> String {
    let s = &clean(s);
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut cw = 0;
    for c in s.chars() {
        let x = c.width().unwrap_or(0);
        if cw + x + 1 > w {
            break;
        }
        out.push(c);
        cw += x;
    }
    out.push('…');
    out
}

/// Remove characters whose display width terminals disagree on
/// (variation selectors, zero-width joiners) and expand tabs.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{FE0F}' | '\u{FE0E}' | '\u{200D}' | '\u{200B}' | '\u{2060}' => {}
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    crate::icons::textify(&out)
}

fn sl(buf: &mut Buffer, x: u16, y: u16, line: &Line, w: u16) {
    let spans: Vec<Span> = line.spans.iter().map(|sp| Span::styled(clean(&sp.content), sp.style)).collect();
    let l = Line::from(spans).style(line.style);
    buf.set_line(x, y, &l, w);
}

fn ss<S: AsRef<str>>(buf: &mut Buffer, x: u16, y: u16, s: S, style: Style) {
    buf.set_string(x, y, clean(s.as_ref()), style);
}

// ---------------------------------------------------------------------------
// Text wrapping with styles

/// Word-wrap styled segments into lines of at most `width` columns.
fn wrap_styled(segs: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(4);
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut cur_w = 0usize;
    let push = |lines: &mut Vec<Vec<Span<'static>>>, s: String, st: Style| {
        let l = lines.last_mut().unwrap();
        if let Some(last) = l.last_mut()
            && last.style == st
        {
            last.content = format!("{}{}", last.content, s).into();
            return;
        }
        l.push(Span::styled(s, st));
    };
    for (text, style) in segs {
        // tokenize into words / spaces / newlines
        let mut tokens: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut in_space = false;
        for c in text.chars() {
            if c == '\n' {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                tokens.push("\n".into());
                in_space = false;
                continue;
            }
            let sp = c == ' ';
            if !cur.is_empty() && sp != in_space {
                tokens.push(std::mem::take(&mut cur));
            }
            in_space = sp;
            cur.push(c);
        }
        if !cur.is_empty() {
            tokens.push(cur);
        }
        for tok in tokens {
            if tok == "\n" {
                lines.push(Vec::new());
                cur_w = 0;
                continue;
            }
            let tw = tok.width();
            if cur_w + tw <= width {
                push(&mut lines, tok, *style);
                cur_w += tw;
                continue;
            }
            if tok.starts_with(' ') {
                // drop spaces at wrap point
                lines.push(Vec::new());
                cur_w = 0;
                continue;
            }
            if tw <= width {
                lines.push(Vec::new());
                cur_w = 0;
                push(&mut lines, tok, *style);
                cur_w += tw;
                continue;
            }
            // hard-break long word
            let mut piece = String::new();
            for c in tok.chars() {
                let cw = c.width().unwrap_or(0);
                if cur_w + cw > width {
                    if !piece.is_empty() {
                        push(&mut lines, std::mem::take(&mut piece), *style);
                    }
                    lines.push(Vec::new());
                    cur_w = 0;
                }
                piece.push(c);
                cur_w += cw;
            }
            if !piece.is_empty() {
                push(&mut lines, piece, *style);
            }
        }
    }
    lines
}

/// Split a message body into styled segments: URLs, mentions of me, code.
/// Highlight search matches inside styled segments.
fn highlight(segs: Vec<(String, Style)>, query: Option<&str>) -> Vec<(String, Style)> {
    let Some(q) = query.filter(|q| !q.is_empty()) else { return segs };
    let hl = Style::default().fg(Color::Black).bg(YELLOW).add_modifier(Modifier::BOLD);
    let mut out = Vec::new();
    for (text, st) in segs {
        let ranges = crate::search::match_ranges(&text, q);
        if ranges.is_empty() {
            out.push((text, st));
            continue;
        }
        let mut pos = 0;
        for (a, b) in ranges {
            if a > pos {
                out.push((text[pos..a].to_string(), st));
            }
            out.push((text[a..b].to_string(), hl));
            pos = b;
        }
        if pos < text.len() {
            out.push((text[pos..].to_string(), st));
        }
    }
    out
}

fn style_body(body: &str, base: Style, me_names: &[String]) -> Vec<(String, Style)> {
    let body = &clean(body);
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut in_code_block = false;
    for (li, line) in body.split('\n').enumerate() {
        if li > 0 {
            out.push(("\n".into(), base));
        }
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            out.push((line.to_string(), Style::default().fg(FAINT)));
            continue;
        }
        if in_code_block {
            out.push((line.to_string(), Style::default().fg(GREEN)));
            continue;
        }
        if line.starts_with("> ") || line == ">" {
            out.push(("┃ ".into(), Style::default().fg(FAINT)));
            out.push((
                line.trim_start_matches('>').trim_start().to_string(),
                base.fg(DIM).add_modifier(Modifier::ITALIC),
            ));
            continue;
        }
        let mut in_code = false;
        for (pi, part) in line.split('`').enumerate() {
            if pi > 0 {
                in_code = !in_code;
            }
            if in_code {
                out.push((part.to_string(), Style::default().fg(CODE).bg(CODE_BG)));
                continue;
            }
            for (bi, bpart) in part.split("**").enumerate() {
                let base = if bi % 2 == 1 && part.matches("**").count() >= 2 {
                    base.add_modifier(Modifier::BOLD)
                } else {
                    base
                };
                // words
                let mut buf = String::new();
                for word in bpart.split_inclusive(' ') {
                    let w = word.trim_end();
                    let is_url = w.starts_with("http://") || w.starts_with("https://");
                    let lw = w.to_lowercase();
                    let is_me = !w.is_empty()
                        && me_names
                            .iter()
                            .any(|n| !n.is_empty() && lw.trim_matches(|c: char| !c.is_alphanumeric()).eq(n));
                    if is_url || is_me {
                        if !buf.is_empty() {
                            out.push((std::mem::take(&mut buf), base));
                        }
                        let st = if is_url {
                            Style::default().fg(LINK).add_modifier(Modifier::UNDERLINED)
                        } else {
                            Style::default().fg(Color::Black).bg(YELLOW).add_modifier(Modifier::BOLD)
                        };
                        out.push((w.to_string(), st));
                        if word.len() > w.len() {
                            buf.push_str(&word[w.len()..]);
                        }
                    } else {
                        buf.push_str(word);
                    }
                }
                if !buf.is_empty() {
                    out.push((buf, base));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Timeline blocks

struct ImgPlace {
    row: usize,
    col: u16,
    w: u16,
    h: u16,
    key: String,
    crop: bool,
}

struct TBlock {
    item: Option<usize>,
    lines: Vec<Line<'static>>,
    imgs: Vec<ImgPlace>,
    media_rows: Option<(usize, usize)>,
    selectable: bool,
}

fn media_key(src: &MediaSource, thumb: bool) -> String {
    let u = match src {
        MediaSource::Plain(u) => u.to_string(),
        MediaSource::Encrypted(f) => f.url.to_string(),
    };
    format!("{}:{}", if thumb { "t" } else { "f" }, u)
}

/// Pick the source used for an inline preview and its natural size.
fn preview_source(msg: &MessageType) -> Option<(MediaSource, Option<(u32, u32)>, Option<(u32, u32)>)> {
    // (source, thumbnail request size, known dimensions)
    match msg {
        MessageType::Image(c) => {
            let info = c.info.as_deref();
            let dims = info.and_then(|i| Some((u64::from(i.width?) as u32, u64::from(i.height?) as u32)));
            if let Some(ts) = info.and_then(|i| i.thumbnail_source.clone()) {
                let tdims = info
                    .and_then(|i| i.thumbnail_info.as_deref())
                    .and_then(|t| Some((u64::from(t.width?) as u32, u64::from(t.height?) as u32)))
                    .or(dims);
                return Some((ts, None, tdims));
            }
            match &c.source {
                MediaSource::Plain(_) => Some((c.source.clone(), Some((800, 600)), dims)),
                MediaSource::Encrypted(_) => {
                    let size = info.and_then(|i| i.size).map(u64::from).unwrap_or(0);
                    if size < 15_000_000 { Some((c.source.clone(), None, dims)) } else { None }
                }
            }
        }
        MessageType::Video(c) => {
            let info = c.info.as_deref()?;
            let ts = info.thumbnail_source.clone()?;
            let tdims = info
                .thumbnail_info
                .as_deref()
                .and_then(|t| Some((u64::from(t.width?) as u32, u64::from(t.height?) as u32)))
                .or_else(|| Some((u64::from(info.width?) as u32, u64::from(info.height?) as u32)));
            Some((ts, None, tdims))
        }
        _ => None,
    }
}

fn human_size(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1} GB", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1} MB", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.0} kB", n as f64 / 1e3)
    } else {
        format!("{n} B")
    }
}

fn is_msglike(it: &TimelineItem) -> Option<&EventTimelineItem> {
    let ev = it.as_event()?;
    match ev.content() {
        TimelineItemContent::MsgLike(_) => Some(ev),
        _ => None,
    }
}

fn group_start(app: &App, items: &[&Arc<TimelineItem>], i: usize) -> bool {
    let Some(ev) = is_msglike(items[i]) else { return true };
    if i == 0 {
        return true;
    }
    let Some(prev) = is_msglike(items[i - 1]) else { return true };
    if prev.sender() != ev.sender() {
        return true;
    }
    let dt = u64::from(ev.timestamp().0).saturating_sub(u64::from(prev.timestamp().0));
    dt > app.cfg.group_minutes * 60_000
}

fn describe_state(ev: &EventTimelineItem) -> Option<String> {
    let who = sender_name(ev);
    Some(match ev.content() {
        TimelineItemContent::MembershipChange(m) => {
            let target = m.display_name().unwrap_or_else(|| m.user_id().localpart().to_string());
            match m.change() {
                Some(MembershipChange::Joined) => format!("{target} joined"),
                Some(MembershipChange::Left) => format!("{target} left"),
                Some(MembershipChange::Invited) => format!("{who} invited {target}"),
                Some(MembershipChange::InvitationAccepted) => format!("{target} accepted the invite"),
                Some(MembershipChange::InvitationRejected) => format!("{target} declined the invite"),
                Some(MembershipChange::InvitationRevoked) => format!("{who} revoked {target}'s invite"),
                Some(MembershipChange::Kicked) => format!("{who} removed {target}"),
                Some(MembershipChange::Banned) | Some(MembershipChange::KickedAndBanned) => {
                    format!("{who} banned {target}")
                }
                Some(MembershipChange::Unbanned) => format!("{who} unbanned {target}"),
                Some(MembershipChange::Knocked) => format!("{target} asked to join"),
                _ => return None,
            }
        }
        TimelineItemContent::CallInvite => format!("☎ {who} started a call"),
        TimelineItemContent::ProfileChange(p) => {
            if let Some(c) = p.displayname_change() {
                match (&c.old, &c.new) {
                    (Some(o), Some(n)) => format!("{o} is now known as {n}"),
                    (None, Some(n)) => format!("{} set their name to {n}", p.user_id().localpart()),
                    _ => format!("{who} removed their display name"),
                }
            } else if p.avatar_url_change().is_some() {
                format!("{who} changed their avatar")
            } else {
                return None;
            }
        }
        TimelineItemContent::OtherState(s) => {
            use matrix_sdk_ui::timeline::AnyOtherStateEventContentChange as C;
            match s.content() {
                C::RoomName(_) => format!("{who} changed the room name"),
                C::RoomTopic(_) => format!("{who} changed the topic"),
                C::RoomAvatar(_) => format!("{who} changed the room avatar"),
                C::RoomCreate(_) => format!("{who} created the room"),
                C::RoomEncryption(_) => format!("{who} enabled end-to-end encryption 🔒"),
                C::RoomPinnedEvents(_) => format!("{who} changed pinned messages"),
                _ => return None,
            }
        }
        _ => return None,
    })
}

fn build_block(app: &mut App, items: &[&Arc<TimelineItem>], i: usize, width: u16, me_names: &[String]) -> TBlock {
    let it = items[i];
    let w = width as usize;
    let mut b = TBlock { item: Some(i), lines: Vec::new(), imgs: Vec::new(), media_rows: None, selectable: false };
    match it.kind() {
        TimelineItemKind::Virtual(v) => {
            b.item = None;
            match v {
                VirtualTimelineItem::DateDivider(ts) => {
                    let ms = u64::from(ts.0);
                    let label = Local
                        .timestamp_millis_opt(ms as i64)
                        .single()
                        .map(|t| t.format(" %A, %d %B %Y ").to_string())
                        .unwrap_or_default();
                    let lw = label.width();
                    let side = w.saturating_sub(lw) / 2;
                    b.lines.push(Line::from(vec![
                        Span::styled("─".repeat(side), Style::default().fg(FAINT)),
                        Span::styled(label, dim().add_modifier(Modifier::BOLD)),
                        Span::styled("─".repeat(w.saturating_sub(side + lw)), Style::default().fg(FAINT)),
                    ]));
                }
                VirtualTimelineItem::ReadMarker => {
                    let label = " new ";
                    let side = w.saturating_sub(5) / 2;
                    b.lines.push(Line::from(vec![
                        Span::styled("─".repeat(side), Style::default().fg(RED)),
                        Span::styled(label, Style::default().fg(RED).add_modifier(Modifier::BOLD)),
                        Span::styled("─".repeat(w.saturating_sub(side + 5)), Style::default().fg(RED)),
                    ]));
                }
                VirtualTimelineItem::TimelineStart => {
                    b.lines.push(Line::from(Span::styled("  ✦ This is the beginning of the conversation", dim())));
                }
            }
            return b;
        }
        TimelineItemKind::Event(_) => {}
    }
    let ev = it.as_event().unwrap();
    // state events
    if !matches!(ev.content(), TimelineItemContent::MsgLike(_)) {
        if !app.cfg.show_state_events {
            return b;
        }
        if let Some(text) = describe_state(ev) {
            b.selectable = true;
            let indent = if app.cfg.avatars { 6 } else { 2 };
            let line = format!("{}• {}", " ".repeat(indent), text);
            b.lines.push(Line::from(Span::styled(trunc_w(&line, w), Style::default().fg(FAINT))));
        }
        return b;
    }
    b.selectable = true;
    let start = group_start(app, items, i);
    let avatars = app.cfg.avatars;
    let indent: usize = if avatars { 6 } else { 2 };
    let text_w = w.saturating_sub(indent + 1).max(8);
    let name = clean(&sender_name(ev));
    let ncolor = user_color(ev.sender().as_str());
    let ts = u64::from(ev.timestamp().0);

    // avatar placeholder rows
    let avatar_url = match ev.sender_profile() {
        TimelineDetails::Ready(p) => p.avatar_url.clone(),
        _ => None,
    };
    let avatar_loaded = avatar_url.as_ref().map(|u| app.images.image(&format!("av:{u}")).is_some()).unwrap_or(false);
    let avatar_rows: [Vec<Span<'static>>; 2] = if avatar_loaded {
        // the picture covers these cells; keep them blank underneath
        [vec![Span::raw("      ")], vec![Span::raw("      ")]]
    } else {
        let bg = ncolor;
        let ini = initial(&name);
        let pad = 4usize.saturating_sub(1 + ini.width());
        [
            vec![
                Span::raw(" "),
                Span::styled(
                    format!(" {ini}{}", " ".repeat(pad)),
                    Style::default().fg(Color::Black).bg(bg).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ],
            vec![Span::raw(" "), Span::styled("    ", Style::default().bg(bg)), Span::raw(" ")],
        ]
    };

    let mut body_lines: Vec<Vec<Span<'static>>> = Vec::new();

    let TimelineItemContent::MsgLike(ml) = ev.content() else { unreachable!() };
    let hq: Option<String> = app.isearch.as_ref().map(|s| s.query().to_string()).filter(|q| !q.is_empty());

    // reply quote
    if let Some(r) = &ml.in_reply_to {
        let (who, snippet) = match &r.event {
            TimelineDetails::Ready(e) => {
                let who = match &e.sender_profile {
                    TimelineDetails::Ready(p) => {
                        p.display_name.clone().unwrap_or_else(|| e.sender.localpart().to_string())
                    }
                    _ => e.sender.localpart().to_string(),
                };
                let snip = e.content.as_message().map(|m| m.body().replace('\n', " ")).unwrap_or_else(|| "…".into());
                (who, snip)
            }
            _ => ("…".to_string(), "(loading reply)".to_string()),
        };
        let q = trunc_w(&format!("↳ {who}: {snippet}"), text_w.saturating_sub(2));
        body_lines.push(vec![
            Span::styled("┃ ", Style::default().fg(user_color(&who))),
            Span::styled(q, dim().add_modifier(Modifier::ITALIC)),
        ]);
    }

    let mut preview: Option<(MediaSource, Option<(u32, u32)>, Option<(u32, u32)>)> = None;
    let mut is_media = false;
    match &ml.kind {
        MsgLikeKind::Message(m) => {
            let edited = m.is_edited();
            match m.msgtype() {
                MessageType::Emote(e) => {
                    let segs = vec![
                        ("* ".to_string(), Style::default().fg(ncolor)),
                        (format!("{name} "), Style::default().fg(ncolor).add_modifier(Modifier::ITALIC)),
                    ];
                    let mut segs = segs;
                    segs.extend(style_body(
                        &e.body,
                        Style::default().fg(TEXT).add_modifier(Modifier::ITALIC),
                        me_names,
                    ));
                    body_lines.extend(wrap_styled(&highlight(segs, hq.as_deref()), text_w));
                }
                MessageType::Notice(n) => {
                    body_lines.extend(wrap_styled(
                        &highlight(style_body(&n.body, Style::default().fg(DIM), me_names), hq.as_deref()),
                        text_w,
                    ));
                }
                MessageType::Text(t) => {
                    body_lines.extend(wrap_styled(
                        &highlight(style_body(&t.body, Style::default().fg(TEXT), me_names), hq.as_deref()),
                        text_w,
                    ));
                }
                mt @ (MessageType::Image(_) | MessageType::Video(_) | MessageType::Audio(_) | MessageType::File(_)) => {
                    is_media = true;
                    let (icon, fname, size, hint) = match mt {
                        MessageType::Image(c) => (
                            "📷 ",
                            c.filename().to_string(),
                            c.info.as_ref().and_then(|i| i.size),
                            "click/Enter to view",
                        ),
                        MessageType::Video(c) => (
                            "🎬 ",
                            c.filename().to_string(),
                            c.info.as_ref().and_then(|i| i.size),
                            "click/Enter to play",
                        ),
                        MessageType::Audio(c) => (
                            "🔊 ",
                            c.filename().to_string(),
                            c.info.as_ref().and_then(|i| i.size),
                            "click/Enter to play",
                        ),
                        MessageType::File(c) => (
                            "📎 ",
                            c.filename().to_string(),
                            c.info.as_ref().and_then(|i| i.size),
                            "click/Enter to open",
                        ),
                        _ => unreachable!(),
                    };
                    let mut l = vec![
                        Span::styled(icon, Style::default()),
                        Span::styled(
                            trunc_w(&fname, text_w.saturating_sub(30).max(10)),
                            Style::default().fg(ACCENT).add_modifier(Modifier::UNDERLINED),
                        ),
                    ];
                    if let Some(s) = size {
                        l.push(Span::styled(format!("  {}", human_size(u64::from(s))), dim()));
                    }
                    l.push(Span::styled(format!("  · {hint}"), Style::default().fg(FAINT)));
                    let media_start = body_lines.len();
                    body_lines.push(l);
                    // caption
                    if let Some(caption) = m.msgtype().body().strip_prefix("").filter(|b| *b != fname && !b.is_empty())
                    {
                        body_lines
                            .extend(wrap_styled(&style_body(caption, Style::default().fg(TEXT), me_names), text_w));
                    }
                    if app.cfg.image_previews {
                        preview = preview_source(mt);
                    }
                    b.media_rows = Some((media_start, media_start + 1));
                }
                MessageType::Location(l) => {
                    body_lines
                        .push(vec![Span::raw("📍 "), Span::styled(l.geo_uri.clone(), Style::default().fg(ACCENT))]);
                }
                MessageType::VerificationRequest(_) => {
                    body_lines.push(vec![Span::styled("🔐 requested verification", dim())]);
                }
                other => {
                    body_lines
                        .extend(wrap_styled(&style_body(other.body(), Style::default().fg(TEXT), me_names), text_w));
                }
            }
            if edited && let Some(last) = body_lines.last_mut() {
                last.push(Span::styled(" (edited)", Style::default().fg(FAINT)));
            }
        }
        MsgLikeKind::Sticker(s) => {
            body_lines.push(vec![Span::styled(format!("[sticker] {}", s.content().body), dim())]);
        }
        MsgLikeKind::Poll(p) => {
            let r = p.results();
            body_lines.push(vec![Span::styled(
                format!("📊 {}", r.question),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )]);
            for a in r.answers {
                let votes = r.votes.get(&a.id).map(|v| v.len()).unwrap_or(0);
                body_lines.push(vec![Span::styled(format!("   ○ {}  ({votes})", a.text), Style::default().fg(TEXT))]);
            }
        }
        MsgLikeKind::Redacted => {
            body_lines.push(vec![Span::styled(
                "✖ Message deleted",
                Style::default().fg(FAINT).add_modifier(Modifier::ITALIC),
            )]);
        }
        MsgLikeKind::UnableToDecrypt(_) => {
            body_lines.push(vec![Span::styled(
                "✗ Unable to decrypt yet — waiting for keys (M-x verify or M-x recover)",
                Style::default().fg(DIM).add_modifier(Modifier::ITALIC),
            )]);
        }
        MsgLikeKind::Other(o) => {
            body_lines.push(vec![Span::styled(format!("[{}]", o.event_type()), Style::default().fg(FAINT))]);
        }
        MsgLikeKind::LiveLocation(_) => {
            body_lines.push(vec![Span::styled("📍 live location", dim())]);
        }
    }
    if body_lines.is_empty() {
        body_lines.push(Vec::new());
    }

    // send state
    if let Some(state) = ev.send_state() {
        let last = body_lines.last_mut().unwrap();
        match state {
            EventSendState::NotSentYet { .. } => last.push(Span::styled(" ⏳", dim())),
            EventSendState::SendingFailed { .. } => last.push(Span::styled(" ⚠ not sent", Style::default().fg(RED))),
            EventSendState::Sent { .. } => {}
        }
    }

    // inline image preview
    let mut preview_place: Option<(usize, u16, u16, String)> = None;
    if let Some((src, thumb, dims)) = preview {
        let key = media_key(&src, thumb.is_some());
        let max_w = (app.cfg.max_preview_width as usize).min(text_w) as u16;
        let max_h = app.cfg.max_preview_height;
        let font = app.images.font_size();
        let size = app
            .images
            .fit_cells(&key, max_w, max_h)
            .or_else(|| dims.map(|d| crate::images::fit_cells(d, font, max_w, max_h)));
        match app.images.get(&key) {
            None => {
                app.images.want(&key);
                app.image_sources.insert(key.clone(), (src, thumb));
            }
            Some(crate::images::Entry::Failed(_)) => {}
            _ => {}
        }
        let failed = matches!(app.images.get(&key), Some(crate::images::Entry::Failed(_)));
        if !failed {
            match size {
                Some((pw, ph)) => {
                    let row = body_lines.len();
                    for _ in 0..ph {
                        body_lines.push(Vec::new());
                    }
                    preview_place = Some((row, pw, ph, key));
                }
                None => body_lines.push(vec![Span::styled("⏳ loading preview…", Style::default().fg(FAINT))]),
            }
        }
    }
    if is_media && let Some((s, _)) = b.media_rows {
        b.media_rows = Some((s, body_lines.len()));
    }

    // reactions
    let reactions = Some(ev.reactions());
    if let Some(rs) = reactions
        && !rs.is_empty()
    {
        let mut l: Vec<Span<'static>> = Vec::new();
        for (key, senders) in rs.iter() {
            let mine = senders.contains_key(&app.me);
            let st =
                if mine { Style::default().fg(Color::Black).bg(ACCENT) } else { Style::default().fg(TEXT).bg(CUR_BG) };
            l.push(Span::styled(format!(" {} {} ", clean(key), senders.len()), st));
            l.push(Span::raw(" "));
        }
        body_lines.push(l);
    }
    if let Some(ts) = &ml.thread_summary {
        body_lines
            .push(vec![Span::styled(format!("💬 {} replies in thread", ts.num_replies), Style::default().fg(ACCENT2))]);
    }

    // header
    let body_offset = if start { 1 } else { 0 };
    if start {
        let mut h: Vec<Span<'static>> = if avatars { avatar_rows[0].clone() } else { vec![Span::raw("  ")] };
        let max_name = w.saturating_sub(indent + 12).max(6);
        h.push(Span::styled(trunc_w(&name, max_name), Style::default().fg(ncolor).add_modifier(Modifier::BOLD)));
        h.push(Span::styled(format!("  {}", fmt_time(ts, &app.cfg.time_format)), Style::default().fg(FAINT)));
        match ev.get_shield(false) {
            TimelineEventShieldState::Red { .. } => h.push(Span::styled(" ⚠", Style::default().fg(RED))),
            TimelineEventShieldState::Grey { .. } => h.push(Span::styled(" ⚠", Style::default().fg(FAINT))),
            TimelineEventShieldState::None => {}
        }
        b.lines.push(Line::from(h));
        if avatars && let Some(url) = avatar_url {
            let key = format!("av:{url}");
            if app.images.image(&key).is_none() && app.images.want(&key) {
                app.image_sources.insert(key.clone(), (MediaSource::Plain(url), Some((96, 96))));
            }
            if app.images.image(&key).is_some() {
                b.imgs.push(ImgPlace { row: 0, col: 1, w: 4, h: 2, key, crop: true });
            }
        }
    }
    for (n, l) in body_lines.into_iter().enumerate() {
        let mut spans: Vec<Span<'static>> =
            if avatars && start && n == 0 { avatar_rows[1].clone() } else { vec![Span::raw(" ".repeat(indent))] };
        // continuation lines in a group: show time of the message on hover-like dim
        spans.extend(l);
        b.lines.push(Line::from(spans));
    }
    if let Some((row, pw, ph, key)) = preview_place {
        b.imgs.push(ImgPlace { row: row + body_offset, col: indent as u16, w: pw, h: ph, key, crop: false });
    }
    if let Some((s, e)) = b.media_rows {
        b.media_rows = Some((s + body_offset, e + body_offset));
    }
    b
}

// ---------------------------------------------------------------------------
// Main draw

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    let area = f.area();
    f.buffer_mut().set_style(area, Style::default().fg(TEXT));
    if area.height < 6 || area.width < 30 {
        f.render_widget(Paragraph::new("Terminal too small"), area);
        return;
    }
    // graphics protocols are disabled while overlays are open (they would
    // draw on top of the popup)
    let overlay = app.popup.is_some() || app.prompt.as_ref().map(|p| !p.completions.is_empty()).unwrap_or(false);
    let graphics_saved = app.images.graphics;
    if overlay {
        app.images.graphics = false;
    }

    let title = Rect { x: 0, y: 0, width: area.width, height: 1 };
    let echo = Rect { x: 0, y: area.height - 1, width: area.width, height: 1 };
    let main = Rect { x: 0, y: 1, width: area.width, height: area.height - 2 };

    draw_title(f, app, title);

    let rw = app.room_list_width.min(main.width / 2);
    let rooms_area = Rect { x: main.x, y: main.y, width: rw, height: main.height };
    let divider = Rect { x: main.x + rw, y: main.y, width: 1, height: main.height };
    let right = Rect { x: main.x + rw + 1, y: main.y, width: main.width - rw - 1, height: main.height };

    draw_rooms(f, app, rooms_area);
    // divider
    let dcol = if app.dragging_divider { ACCENT } else { FAINT };
    for y in divider.y..divider.y + divider.height {
        if let Some(c) = f.buffer_mut().cell_mut((divider.x, y)) {
            c.set_symbol("│").set_style(Style::default().fg(dcol));
        }
    }
    app.hits.push((divider, Hit::Divider));
    draw_right(f, app, right);
    draw_echo(f, app, echo);
    draw_popup(f, app, area);
    app.images.graphics = graphics_saved;
}

fn draw_title(f: &mut Frame, app: &App, area: Rect) {
    let buf = f.buffer_mut();
    buf.set_style(area, Style::default().bg(BAR_BG));
    let mut spans = vec![
        Span::styled(" iame ", Style::default().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {} ", app.me), Style::default().fg(TEXT).bg(BAR_BG)),
    ];
    let (sym, col, txt) = match app.sync {
        SyncStatus::Ok => ("●", GREEN, "online"),
        SyncStatus::Connecting => ("◌", YELLOW, "connecting…"),
        SyncStatus::Error => ("✗", RED, "offline — retrying"),
    };
    spans.push(Span::styled(format!(" {sym} {txt} "), Style::default().fg(col).bg(BAR_BG)));
    match app.verified {
        Some(true) => spans.push(Span::styled(" ✔ verified ", Style::default().fg(GREEN).bg(BAR_BG))),
        Some(false) => spans.push(Span::styled(
            " ⚠ unverified session: M-x verify / M-x recover ",
            Style::default().fg(Color::Black).bg(YELLOW),
        )),
        None => {}
    }
    let unread: u64 = app
        .rooms
        .iter()
        .filter(|r| r.id.as_str() != app.current.as_ref().map(|c| c.as_str()).unwrap_or(""))
        .map(|r| r.unread)
        .sum();
    let left = Line::from(spans);
    sl(buf, area.x, area.y, &left, area.width);
    let right =
        format!(" F1 help · M-x commands {}", if unread > 0 { format!("· ✉ {unread} ") } else { String::new() });
    let rw = right.width() as u16;
    if rw < area.width {
        ss(buf, area.x + area.width - rw, area.y, &right, Style::default().fg(DIM).bg(BAR_BG));
    }
}

enum RoomRow {
    Header(RoomKind),
    Room(usize),
    Gap,
}

fn draw_rooms(f: &mut Frame, app: &mut App, area: Rect) {
    app.hits.push((area, Hit::RoomListArea));
    let focused = app.focus == Focus::Rooms;
    let previews = app.cfg.room_list_previews;
    let entry_h = if previews { 2 } else { 1 };
    // build rows
    let mut rows: Vec<(RoomRow, u16)> = Vec::new();
    let mut last_kind = None;
    for (i, r) in app.rooms.iter().enumerate() {
        if Some(r.kind) != last_kind {
            if last_kind.is_some() {
                rows.push((RoomRow::Gap, 1));
            }
            rows.push((RoomRow::Header(r.kind), 1));
            last_kind = Some(r.kind);
        }
        rows.push((RoomRow::Room(i), entry_h));
    }
    if app.rooms.is_empty() {
        let msg = if app.sync == SyncStatus::Ok {
            "  No rooms yet.\n  M-x join #room:server\n  M-x dm @user:server"
        } else {
            "  Loading rooms…"
        };
        f.render_widget(Paragraph::new(msg).style(dim()), area);
        return;
    }
    // positions
    let mut ys = Vec::with_capacity(rows.len());
    let mut y = 0usize;
    for (_, h) in &rows {
        ys.push(y);
        y += *h as usize;
    }
    let total = y;
    let height = area.height as usize;
    // keep cursor visible when navigating with the keyboard
    let target = if focused { app.room_cursor.clone() } else { None };
    if let Some(t) = target
        && let Some(ri) = app.room_index(&t)
        && let Some(pos) = rows.iter().position(|(r, _)| matches!(r, RoomRow::Room(i) if *i == ri))
    {
        let top = ys[pos].saturating_sub(if pos > 0 && matches!(rows[pos - 1].0, RoomRow::Header(_)) { 1 } else { 0 });
        let bot = ys[pos] + entry_h as usize;
        if top < app.room_scroll {
            app.room_scroll = top;
        } else if bot > app.room_scroll + height {
            app.room_scroll = bot - height;
        }
    }
    app.room_scroll = app.room_scroll.min(total.saturating_sub(height));
    let scroll = app.room_scroll;
    let w = area.width as usize;

    let mut avatar_draws: Vec<(String, Rect)> = Vec::new();
    for (idx, (row, h)) in rows.iter().enumerate() {
        let ry = ys[idx];
        if ry + (*h as usize) <= scroll || ry >= scroll + height {
            continue;
        }
        // only draw entries that are fully visible (simplifies avatars)
        if ry < scroll || ry + *h as usize > scroll + height {
            continue;
        }
        let sy = area.y + (ry - scroll) as u16;
        match row {
            RoomRow::Gap => {}
            RoomRow::Header(k) => {
                let n = app.rooms.iter().filter(|r| r.kind == *k).count();
                let line = Line::from(vec![
                    Span::styled(
                        format!(" {}", k.title().to_uppercase()),
                        Style::default().fg(DIM).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {n}"), Style::default().fg(FAINT)),
                ]);
                sl(f.buffer_mut(), area.x, sy, &line, area.width);
            }
            RoomRow::Room(i) => {
                let r = app.rooms[*i].clone();
                let rect = Rect { x: area.x, y: sy, width: area.width, height: *h };
                let is_cur = app.current.as_ref() == Some(&r.id);
                let is_cursor = focused && app.room_cursor.as_ref() == Some(&r.id);
                let bg = if is_cursor {
                    CUR_BG
                } else if is_cur {
                    SEL_BG
                } else {
                    Color::Reset
                };
                if bg != Color::Reset {
                    f.buffer_mut().set_style(rect, Style::default().bg(bg));
                }
                if is_cur {
                    for yy in rect.y..rect.y + rect.height {
                        if let Some(c) = f.buffer_mut().cell_mut((rect.x, yy)) {
                            c.set_symbol("▌").set_fg(ACCENT);
                        }
                    }
                }
                app.hits.push((rect, Hit::Room(r.id.clone())));
                let unread = r.unread > 0 || r.marked_unread || r.kind == RoomKind::Invite;
                let name_style = if unread {
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(TEXT)
                };
                // badge
                let badge: Vec<Span<'static>> = if r.highlight > 0 {
                    vec![Span::styled(
                        format!(" @{} ", r.highlight),
                        Style::default().fg(Color::Black).bg(RED).add_modifier(Modifier::BOLD),
                    )]
                } else if r.unread > 0 {
                    vec![Span::styled(
                        format!(" {} ", r.unread),
                        Style::default().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD),
                    )]
                } else if r.marked_unread {
                    vec![Span::styled(" ● ", Style::default().fg(ACCENT))]
                } else if r.kind == RoomKind::Invite {
                    vec![Span::styled(" new ", Style::default().fg(Color::Black).bg(GREEN))]
                } else if previews {
                    vec![Span::styled(fmt_short_ts(r.last_ts, &app.cfg.time_format) + " ", Style::default().fg(FAINT))]
                } else {
                    vec![]
                };
                let badge_w: usize = badge.iter().map(|s| s.content.width()).sum();
                let fav = if r.kind == RoomKind::Favourite { "★ " } else { "" };
                if previews {
                    let av_w = if app.cfg.avatars { 6 } else { 2 };
                    let name_w = w.saturating_sub(av_w + badge_w + 1);
                    let mut l1 = vec![Span::raw(" ".repeat(av_w))];
                    l1.push(Span::styled(trunc_w(&format!("{fav}{}", r.name), name_w), name_style));
                    let used: usize = l1.iter().map(|s| s.content.width()).sum();
                    l1.push(Span::raw(" ".repeat(w.saturating_sub(used + badge_w))));
                    l1.extend(badge);
                    sl(f.buffer_mut(), area.x, sy, &Line::from(l1), area.width);
                    let prev_style = if unread { Style::default().fg(TEXT) } else { Style::default().fg(DIM) };
                    let l2 = Line::from(vec![
                        Span::raw(" ".repeat(av_w)),
                        Span::styled(trunc_w(&r.preview, w.saturating_sub(av_w + 1)), prev_style),
                    ]);
                    sl(f.buffer_mut(), area.x, sy + 1, &l2, area.width);
                    if app.cfg.avatars {
                        let arect = Rect { x: area.x + 1, y: sy, width: 4, height: 2 };
                        let color = user_color(r.id.as_str());
                        let buf = f.buffer_mut();
                        buf.set_style(arect, Style::default().bg(color));
                        ss(
                            buf,
                            arect.x + 1,
                            arect.y,
                            initial(&r.name),
                            Style::default().fg(Color::Black).bg(color).add_modifier(Modifier::BOLD),
                        );
                        if let Some(url) = &r.avatar {
                            let key = format!("av:{url}");
                            if app.images.image(&key).is_none() && app.images.want(&key) {
                                app.image_sources
                                    .insert(key.clone(), (MediaSource::Plain(url.clone()), Some((96, 96))));
                            }
                            if app.images.image(&key).is_some() {
                                let buf = f.buffer_mut();
                                buf.set_style(
                                    arect,
                                    Style::default().bg(if bg == Color::Reset { Color::Reset } else { bg }),
                                );
                                for yy in arect.y..arect.y + arect.height {
                                    for xx in arect.x..arect.x + arect.width {
                                        if let Some(c) = buf.cell_mut((xx, yy)) {
                                            c.set_symbol(" ");
                                        }
                                    }
                                }
                                avatar_draws.push((key, arect));
                            }
                        }
                    }
                } else {
                    let name_w = w.saturating_sub(3 + badge_w);
                    let mut l1 = vec![Span::raw("  ")];
                    l1.push(Span::styled(trunc_w(&format!("{fav}{}", r.name), name_w), name_style));
                    let used: usize = l1.iter().map(|s| s.content.width()).sum();
                    l1.push(Span::raw(" ".repeat(w.saturating_sub(used + badge_w))));
                    l1.extend(badge);
                    sl(f.buffer_mut(), area.x, sy, &Line::from(l1), area.width);
                }
            }
        }
    }
    for (key, rect) in avatar_draws {
        app.images.render(&key, (4, 2), rect, 0, f.buffer_mut(), true);
    }
    // scrollbar hint
    if total > height {
        let frac = scroll as f64 / (total - height).max(1) as f64;
        let y = area.y + ((area.height - 1) as f64 * frac).round() as u16;
        if let Some(c) = f.buffer_mut().cell_mut((area.x + area.width - 1, y)) {
            c.set_symbol("▐").set_fg(FAINT);
        }
    }
}

fn draw_call_bar(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(call) = app.call.as_ref() else { return };
    let connected = call.state == crate::call::CallState::Connected;
    let col = if connected { GREEN } else { YELLOW };
    let buf = f.buffer_mut();
    buf.set_style(area, Style::default().bg(Color::Reset));
    let text = format!(" ☎ {} ", call.status_text());
    let tw = text.width() as u16;
    ss(buf, area.x, area.y, &text, Style::default().fg(col).add_modifier(Modifier::BOLD));
    let mute_label = if call.muted { " Unmute " } else { " Mute " };
    let mut x = area.x + tw + 1;
    let mute = button(buf, x, area.y, mute_label, YELLOW);
    x += mute.width + 1;
    let hang = button(buf, x, area.y, " Hang up ", RED);
    app.hits.push((mute, Hit::CallMute));
    app.hits.push((hang, Hit::CallHangup));
    app.hits.push((Rect { x: area.x, y: area.y, width: tw, height: 1 }, Hit::CallRoom));
    let hint = "  C-c C-z mute · C-c C-h hang up";
    if x + hang.width + (hint.width() as u16) < area.x + area.width {
        ss(f.buffer_mut(), x + hang.width, area.y, hint, Style::default().fg(DIM));
    }
}

fn draw_right(f: &mut Frame, app: &mut App, area: Rect) {
    let area = if app.call.is_some() {
        draw_call_bar(f, app, Rect { height: 1, ..area });
        Rect { y: area.y + 1, height: area.height - 1, ..area }
    } else {
        area
    };
    let Some(rid) = app.current.clone() else {
        draw_welcome(f, area);
        return;
    };
    let entry = app.rooms.iter().find(|r| r.id == rid).cloned();
    // header
    let header = Rect { x: area.x, y: area.y, width: area.width, height: 1 };
    {
        let buf = f.buffer_mut();
        buf.set_style(header, Style::default().bg(BAR_BG));
        let name = entry.as_ref().map(|e| e.name.clone()).unwrap_or_else(|| rid.to_string());
        let mut spans = vec![Span::styled(
            format!(" {name} "),
            Style::default().fg(Color::White).bg(BAR_BG).add_modifier(Modifier::BOLD),
        )];
        if let Some(e) = &entry {
            if e.encrypted {
                spans.push(Span::styled("🔒 ", Style::default().bg(BAR_BG)));
            }
            if e.members > 2 {
                spans.push(Span::styled(format!("👥 {} ", e.members), Style::default().fg(DIM).bg(BAR_BG)));
            }
            if !e.topic.is_empty() {
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                spans.push(Span::styled(
                    format!(
                        "│ {}",
                        trunc_w(&e.topic.replace('\n', " "), (area.width as usize).saturating_sub(used + 3))
                    ),
                    Style::default().fg(DIM).bg(BAR_BG),
                ));
            }
        }
        sl(buf, header.x, header.y, &Line::from(spans), header.width);
    }
    let body = Rect { x: area.x, y: area.y + 1, width: area.width, height: area.height - 1 };

    if entry.as_ref().map(|e| e.kind == RoomKind::Invite).unwrap_or(false) {
        draw_invite(f, app, body, entry.as_ref().unwrap());
        return;
    }

    // composer layout
    let comp_w = (body.width as usize).saturating_sub(3).max(4);
    app.composer_width = comp_w;
    let (clines, ccur) = app.composer.layout(comp_w);
    let comp_h = (clines.len() as u16).clamp(1, 8);
    let comp_area = Rect { x: body.x, y: body.y + body.height - comp_h, width: body.width, height: comp_h };
    let border_y = comp_area.y - 1;
    let tl_area = Rect { x: body.x, y: body.y, width: body.width, height: body.height.saturating_sub(comp_h + 1) };

    draw_timeline(f, app, tl_area, &rid);

    // border line with mode / typing
    {
        let focused = app.focus == Focus::Composer && app.prompt.is_none();
        let bcol = if focused { ACCENT } else { FAINT };
        let buf = f.buffer_mut();
        let line_rect = Rect { x: body.x, y: border_y, width: body.width, height: 1 };
        ss(buf, body.x, border_y, "─".repeat(body.width as usize), Style::default().fg(bcol));
        let mut x = body.x + 1;
        match &app.mode {
            crate::app::ComposeMode::Reply { who, snippet, .. } => {
                let s = format!(
                    " ↩ Replying to {who}: {} (Esc cancels) ",
                    trunc_w(snippet, (body.width as usize).saturating_sub(who.width() + 40))
                );
                ss(buf, x, border_y, &s, Style::default().fg(Color::Black).bg(ACCENT2));
                x += s.width() as u16;
            }
            crate::app::ComposeMode::Edit { snippet, .. } => {
                let s = format!(
                    " ✎ Editing: {} (Esc cancels) ",
                    trunc_w(snippet, (body.width as usize).saturating_sub(40))
                );
                ss(buf, x, border_y, &s, Style::default().fg(Color::Black).bg(YELLOW));
                x += s.width() as u16;
            }
            _ => {}
        }
        if let Some((names, _)) = app.typing.get(&rid)
            && !names.is_empty()
        {
            let t = match names.len() {
                1 => format!(" {} is typing… ", names[0]),
                2 => format!(" {} and {} are typing… ", names[0], names[1]),
                _ => " several people are typing… ".to_string(),
            };
            let tw = t.width() as u16;
            let tx = (body.x + body.width).saturating_sub(tw + 1).max(x + 1);
            ss(buf, tx, border_y, &t, Style::default().fg(ACCENT2).add_modifier(Modifier::ITALIC));
        } else if let Some(v) = app.view()
            && v.scroll > 0
        {
            let t = " ↓ more below — M-> or C-l jumps to latest ";
            let tw = t.width() as u16;
            let tx = (body.x + body.width).saturating_sub(tw + 1).max(x + 1);
            ss(buf, tx, border_y, t, Style::default().fg(YELLOW));
        }
        let _ = line_rect;
    }

    // composer
    app.hits.push((
        Rect { x: comp_area.x + 2, y: comp_area.y, width: comp_area.width.saturating_sub(2), height: comp_area.height },
        Hit::Composer,
    ));
    let focused = app.focus == Focus::Composer && app.prompt.is_none() && app.popup.is_none();
    let buf = f.buffer_mut();
    ss(
        buf,
        comp_area.x,
        comp_area.y,
        "❯ ",
        Style::default().fg(if focused { ACCENT } else { FAINT }).add_modifier(Modifier::BOLD),
    );
    let scroll = ccur.1.saturating_sub(comp_h as usize - 1);
    if app.composer.is_empty() {
        let name = entry.as_ref().map(|e| e.name.clone()).unwrap_or_default();
        let ph = format!("Message {name}…  (Enter send · M-Enter newline · /help)");
        ss(buf, comp_area.x + 2, comp_area.y, trunc_w(&ph, comp_w), Style::default().fg(FAINT));
    } else {
        let region = app.composer.region();
        for (i, (text, (s, _e))) in clines.iter().enumerate().skip(scroll).take(comp_h as usize) {
            let y = comp_area.y + (i - scroll) as u16;
            if let Some((ra, rb)) = region {
                // render char by char with region highlight
                let mut x = comp_area.x + 2;
                let mut pos = *s;
                for ch in text.chars() {
                    let st = if pos >= ra && pos < rb { Style::default().bg(CUR_BG) } else { Style::default() };
                    ss(buf, x, y, ch.to_string(), st.fg(TEXT));
                    x += ch.width().unwrap_or(0) as u16;
                    pos += ch.len_utf8();
                }
            } else {
                ss(buf, comp_area.x + 2, y, text, Style::default().fg(TEXT));
            }
        }
    }
    if focused {
        let cx = comp_area.x + 2 + ccur.0 as u16;
        let cy = comp_area.y + (ccur.1 - scroll) as u16;
        f.set_cursor_position((cx.min(comp_area.x + comp_area.width - 1), cy));
    }
}

fn draw_welcome(f: &mut Frame, area: Rect) {
    let text = vec![
        Line::from(""),
        Line::from(Span::styled("  Welcome to iame", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))),
        Line::from(""),
        Line::from("  Pick a room on the left (click, or C-x b to search)."),
        Line::from(""),
        Line::from(Span::styled("  C-x b    switch room          M-x      run a command", dim())),
        Line::from(Span::styled("  C-x o    cycle focus          F1       all key bindings", dim())),
        Line::from(Span::styled("  M-↑/M-↓  previous/next room   C-x C-c  quit", dim())),
    ];
    f.render_widget(Paragraph::new(text), area);
}

fn draw_invite(f: &mut Frame, app: &mut App, area: Rect, e: &crate::matrix::RoomEntry) {
    let w = 56.min(area.width.saturating_sub(4));
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + area.height / 3, width: w, height: 7 };
    let block = WBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT));
    let inner = block.inner(r);
    f.render_widget(Clear, r);
    f.render_widget(block, r);
    let lines = vec![
        Line::from(Span::styled(
            format!("You've been invited to {}", e.name),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(e.preview.clone(), dim())),
        Line::from(""),
    ];
    f.render_widget(Paragraph::new(lines), inner);
    let by = inner.y + 3;
    let acc = " Accept (a) ";
    let dec = " Decline (d) ";
    let ax = inner.x + 2;
    let dx = ax + acc.width() as u16 + 3;
    ss(f.buffer_mut(), ax, by, acc, Style::default().fg(Color::Black).bg(GREEN).add_modifier(Modifier::BOLD));
    ss(f.buffer_mut(), dx, by, dec, Style::default().fg(Color::Black).bg(RED).add_modifier(Modifier::BOLD));
    app.hits.push((Rect { x: ax, y: by, width: acc.width() as u16, height: 1 }, Hit::InviteAccept));
    app.hits.push((Rect { x: dx, y: by, width: dec.width() as u16, height: 1 }, Hit::InviteDecline));
}

fn draw_timeline(f: &mut Frame, app: &mut App, area: Rect, rid: &matrix_sdk::ruma::OwnedRoomId) {
    app.hits.push((area, Hit::TimelineArea));
    if area.height == 0 {
        return;
    }
    let Some(view) = app.views.get(rid) else {
        f.render_widget(Paragraph::new("  ⏳ Opening room…").style(dim()), area);
        return;
    };
    let items: Vec<Arc<TimelineItem>> = view.items.iter().cloned().collect();
    let sel_idx = view.selected_index();
    let ensure = view.ensure_visible;
    let mut scroll = view.scroll;
    let at_start = view.at_start;
    let paginating = view.paginating;
    let height = area.height as usize;
    let width = area.width.saturating_sub(1);

    let me_names: Vec<String> = vec![app.me.localpart().to_lowercase()];
    let refs: Vec<&Arc<TimelineItem>> = items.iter().collect();

    // build blocks bottom-up
    let mut blocks: Vec<TBlock> = Vec::new();
    let mut total = 0usize;
    let mut sel_range: Option<(usize, usize)> = None; // from-bottom offsets
    let mut reached_top = true;
    for i in (0..refs.len()).rev() {
        let b = build_block(app, &refs, i, width, &me_names);
        if b.lines.is_empty() {
            continue;
        }
        let h = b.lines.len();
        if Some(i) == sel_idx {
            sel_range = Some((total, total + h));
        }
        total += h;
        blocks.push(b);
        let need_sel = ensure && sel_idx.is_some() && sel_range.is_none();
        if total >= scroll + height + 2 && !need_sel {
            reached_top = i == 0;
            if i > 0 {
                reached_top = false;
                break;
            }
        }
    }
    if paginating && reached_top {
        // loading indicator as a pseudo block
        blocks.push(TBlock {
            item: None,
            lines: vec![Line::from(Span::styled("  ⏳ Loading history…", dim()))],
            imgs: vec![],
            media_rows: None,
            selectable: false,
        });
        total += 1;
    }
    // ensure selection visible
    if ensure && let Some((lo, hi)) = sel_range {
        if lo < scroll {
            scroll = lo;
        } else if hi > scroll + height {
            scroll = hi.saturating_sub(height).min(lo);
        }
    }
    // clamp
    let max_scroll = total.saturating_sub(height);
    if scroll > max_scroll && reached_top {
        scroll = max_scroll;
    }
    if reached_top && !at_start && !paginating && total < scroll + height + height / 2 {
        app.want_paginate = Some(rid.clone());
    }
    if let Some(v) = app.views.get_mut(rid) {
        v.scroll = scroll;
        v.ensure_visible = false;
    }

    // draw
    let bottom = area.y + area.height; // exclusive
    let mut off = 0usize; // from-bottom offset of current block's bottom
    let mut img_draws: Vec<(String, (u16, u16), Rect, u16, bool)> = Vec::new();
    for b in &blocks {
        let h = b.lines.len();
        let block_bottom = off;
        off += h;
        // row r (0 = top) has from-bottom index fb = block_bottom + h-1-r
        let first_vis_fb = scroll;
        let last_vis_fb = scroll + height; // exclusive
        if block_bottom >= last_vis_fb || block_bottom + h <= first_vis_fb {
            continue;
        }
        let row_y = |r: usize| -> Option<u16> {
            let fb = block_bottom + h - 1 - r;
            if fb < first_vis_fb || fb >= last_vis_fb {
                return None;
            }
            Some(bottom - 1 - (fb - scroll) as u16)
        };
        let visible_rows: Vec<(usize, u16)> = (0..h).filter_map(|r| row_y(r).map(|y| (r, y))).collect();
        let (min_y, max_y) =
            (visible_rows.iter().map(|x| x.1).min().unwrap(), visible_rows.iter().map(|x| x.1).max().unwrap());
        let rect = Rect { x: area.x, y: min_y, width: area.width, height: max_y - min_y + 1 };
        let selected = b.item.is_some() && b.item == sel_idx;
        if selected {
            f.buffer_mut().set_style(rect, Style::default().bg(SEL_BG));
            for y in rect.y..rect.y + rect.height {
                if let Some(c) = f.buffer_mut().cell_mut((area.x, y)) {
                    c.set_symbol("▎").set_fg(ACCENT);
                }
            }
        }
        if let Some(i) = b.item
            && b.selectable
        {
            app.hits.push((rect, Hit::TimelineItem(i)));
        }
        for (r, y) in &visible_rows {
            let mut line = b.lines[*r].clone();
            if selected {
                // keep the selection marker
                if let Some(first) = line.spans.first_mut()
                    && first.content.starts_with(' ')
                {
                    let rest: String = first.content.chars().skip(1).collect();
                    first.content = rest.into();
                    sl(f.buffer_mut(), area.x + 1, *y, &line, area.width - 1);
                    continue;
                }
            }
            sl(f.buffer_mut(), area.x, *y, &line, area.width);
        }
        if let (Some(i), Some((ms, me))) = (b.item, b.media_rows) {
            let rows: Vec<u16> = visible_rows.iter().filter(|(r, _)| *r >= ms && *r < me).map(|x| x.1).collect();
            if let (Some(a), Some(z)) = (rows.iter().min(), rows.iter().max()) {
                app.hits.push((Rect { x: area.x, y: *a, width: area.width, height: z - a + 1 }, Hit::TimelineMedia(i)));
            }
        }
        for img in &b.imgs {
            let vis: Vec<u16> = (img.row..img.row + img.h as usize).filter_map(row_y).collect();
            if vis.is_empty() {
                continue;
            }
            let top_y = *vis.iter().min().unwrap();
            let bot_y = *vis.iter().max().unwrap();
            let clip_top = (img.row..img.row + img.h as usize).take_while(|r| row_y(*r).is_none()).count() as u16;
            let r = Rect {
                x: area.x + img.col,
                y: top_y,
                width: img.w.min(area.width.saturating_sub(img.col)),
                height: bot_y - top_y + 1,
            };
            img_draws.push((img.key.clone(), (img.w, img.h), r, clip_top, img.crop));
        }
    }
    for (key, size, r, clip, crop) in img_draws {
        app.images.render(&key, size, r, clip, f.buffer_mut(), crop);
    }
    // scroll position indicator
    if total > height {
        let max = total - height;
        let frac = 1.0 - (scroll.min(max) as f64 / max.max(1) as f64);
        let y = area.y + ((area.height - 1) as f64 * frac).round() as u16;
        if let Some(c) = f.buffer_mut().cell_mut((area.x + area.width - 1, y)) {
            c.set_symbol("▐").set_fg(FAINT);
        }
    }
}

fn draw_echo(f: &mut Frame, app: &mut App, area: Rect) {
    let buf = f.buffer_mut();
    buf.set_style(area, Style::default().bg(Color::Reset));
    if let Some(is) = &app.isearch {
        let label = is.label();
        let mut spans = vec![
            Span::styled(
                label.clone(),
                Style::default().fg(if is.failing { RED } else { ACCENT }).add_modifier(Modifier::BOLD),
            ),
            Span::styled(is.query().to_string(), Style::default().fg(TEXT)),
        ];
        let status = if is.loading {
            "  [searching older messages…]"
        } else if is.at_beginning {
            "  [beginning of history]"
        } else if is.query().is_empty() {
            "  (type to search · C-r older · C-s newer · Enter select · C-g cancel)"
        } else {
            ""
        };
        spans.push(Span::styled(status, Style::default().fg(DIM)));
        let cx = area.x + (label.width() + is.query().width()) as u16;
        sl(buf, area.x, area.y, &Line::from(spans), area.width);
        f.set_cursor_position((cx.min(area.x + area.width - 1), area.y));
        return;
    }
    if let Some(p) = &app.prompt {
        let label = Span::styled(p.label.clone(), Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
        let lw = p.label.width() as u16;
        let avail = area.width.saturating_sub(lw + 1) as usize;
        let (lines, cur) = p.editor.layout(10_000);
        let text = lines.first().map(|l| l.0.clone()).unwrap_or_default();
        let skip = cur.0.saturating_sub(avail.saturating_sub(1));
        let shown: String = text.chars().skip(skip).collect();
        sl(
            buf,
            area.x,
            area.y,
            &Line::from(vec![label, Span::styled(trunc_w(&shown, avail), Style::default().fg(TEXT))]),
            area.width,
        );
        f.set_cursor_position((area.x + lw + (cur.0 - skip) as u16, area.y));
        // completions popup
        if !p.completions.is_empty() {
            let n = p.completions.len().min(12);
            let sel = p.comp_index;
            let start = sel.map(|s| s.saturating_sub(n - 1)).unwrap_or(0);
            let w = p
                .completions
                .iter()
                .map(|c| c.replace('\t', "  ").width())
                .max()
                .unwrap_or(10)
                .min(area.width as usize - 4) as u16
                + 4;
            let r = Rect { x: area.x, y: area.y.saturating_sub(n as u16 + 2), width: w, height: n as u16 + 2 };
            f.render_widget(Clear, r);
            let title = match p.kind {
                PromptKind::Command => " commands · Tab complete · ↑↓ select ",
                PromptKind::React => " reactions ",
                PromptKind::Recover => "",
            };
            let block = WBlock::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(FAINT))
                .title(Span::styled(title, dim()));
            let inner = block.inner(r);
            f.render_widget(block, r);
            for (row, (i, c)) in p.completions.iter().enumerate().skip(start).take(n).enumerate() {
                let (a, b) = c.split_once('\t').unwrap_or((c.as_str(), ""));
                let st = if Some(i) == sel { Style::default().bg(CUR_BG) } else { Style::default() };
                let line = Line::from(vec![
                    Span::styled(format!(" {a}"), st.fg(TEXT).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("  {b}"), st.fg(DIM)),
                ]);
                let y = inner.y + row as u16;
                f.buffer_mut().set_style(Rect { x: inner.x, y, width: inner.width, height: 1 }, st);
                sl(f.buffer_mut(), inner.x, y, &line, inner.width);
            }
        }
        return;
    }
    if let Some(s) = &app.status {
        let st = if s.error { Style::default().fg(RED) } else { Style::default().fg(GREEN) };
        ss(buf, area.x + 1, area.y, trunc_w(&s.text, area.width as usize - 2), st);
        return;
    }
    let hint = match app.focus {
        Focus::Composer => {
            "Enter send · M-Enter newline · ↑ select messages · Tab complete · C-x b rooms · M-x commands · F1 help"
        }
        Focus::Timeline => {
            "↑↓ select · r reply · e edit · t react · 1-8 quick react · Enter open · s save · y copy · d delete · i info · Esc back"
        }
        Focus::Rooms => "↑↓ move · Enter open · s search · Tab next pane · right-click for menu",
    };
    let mut spans: Vec<Span> = vec![Span::raw(" ")];
    if !app.mouse_enabled {
        spans.push(Span::styled("[mouse off: F2] ", Style::default().fg(YELLOW)));
    }
    for (i, seg) in hint.split(" · ").enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
        }
        let (k, d) = seg.split_once(' ').unwrap_or((seg, ""));
        spans.push(Span::styled(k.to_string(), Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(format!(" {d}"), Style::default().fg(DIM)));
    }
    sl(buf, area.x, area.y, &Line::from(spans), area.width);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn popup_block(title: &str) -> WBlock<'static> {
    WBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(format!(" {} ", clean(title)), Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
}

fn button(buf: &mut Buffer, x: u16, y: u16, label: &str, bg: Color) -> Rect {
    ss(buf, x, y, label, Style::default().fg(Color::Black).bg(bg).add_modifier(Modifier::BOLD));
    Rect { x, y, width: label.width() as u16, height: 1 }
}

pub const HELP: &str = r#"GLOBAL
  C-x b             switch room (fuzzy search)      M-x      run a command
  M-↑ / M-↓         previous / next room            M-1..9   jump to room N
  C-x o / Tab       cycle focus: rooms → timeline → composer
  PgUp / M-v        scroll timeline up               PgDn / C-v  scroll down
  C-l               jump to latest, redraw          F2       toggle mouse capture
  C-x k             leave room                       C-x C-c / C-q  quit
  C-g / Esc         cancel                           F1       this help

COMPOSER (Emacs editing)
  Enter send · M-Enter / C-j newline · Tab completes names and /commands
  C-a C-e  line start/end        C-f C-b M-f M-b  move char/word
  C-d M-d  delete char/word      C-k  kill line   C-u  kill to line start
  C-w      kill region / word    M-w  copy region C-y  yank   M-y  yank-pop
  C-SPC    set mark              C-t  transpose   M-u M-l M-c  case word
  C-/ C-_  undo                  M-p M-n  history  ↑ (empty) select messages
  M-< / M->  (empty composer) oldest / newest message

MESSAGE ACTIONS (C-c prefix works anywhere; single keys in the timeline)
  C-c C-r  r   reply             C-c C-e  e   edit (your last message)
  C-c C-t  t   react…            1-8          quick reaction 👍❤️😂🎉😮😢🙏👀
  C-c C-o  ⏎   open attachment   C-c C-s  s   save attachment
  C-c C-d  d   delete            y / M-w      copy text      i  details
  C-c C-u      upload a file     C-c C-k      cancel reply/edit
  C-c C-v      verify session    C-c C-m      mark room read

CALLS (1:1 direct chats; video opens an OpenGL window)
  C-c C-p  voice call      C-c C-w  video call     C-c C-h  hang up
  C-c C-z  mute/unmute     incoming: a answer · v answer with video · d decline

SEARCH (messages in the current room; loads older history as needed)
  C-r      search backward (older)     C-s      search forward (newer)
  C-r/C-s again  next match            C-r C-r  repeat the last search
  Enter    stop at the match (then r reply, Enter open, …)   C-g  cancel

MOUSE
  click room → open · click message → select · double-click / click image → open
  right-click message or room → context menu · wheel → scroll
  drag the divider to resize · middle-click composer → yank · F2 to select text

COMMANDS (type /cmd in the composer or M-x cmd)
"#;

fn draw_popup(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(popup) = app.popup.as_ref() else { return };
    match popup {
        Popup::RoomSwitcher { editor, selected } => {
            let matches = app.switcher_matches(editor.text());
            let n = matches.len().min(14);
            let r = centered(area, 70, n as u16 + 4);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("Switch room"), r);
            app.hits.push((r, Hit::PopupArea));
            let inner = Rect { x: r.x + 1, y: r.y + 1, width: r.width - 2, height: r.height - 2 };
            let (_, cur) = editor.layout(1000);
            sl(
                f.buffer_mut(),
                inner.x,
                inner.y,
                &Line::from(vec![
                    Span::styled(" ❯ ", Style::default().fg(ACCENT)),
                    Span::styled(editor.text().to_string(), Style::default().fg(TEXT)),
                ]),
                inner.width,
            );
            f.set_cursor_position((inner.x + 3 + cur.0 as u16, inner.y));
            let selected = (*selected).min(matches.len().saturating_sub(1));
            let start = selected.saturating_sub(n.saturating_sub(1));
            for (row, &ri) in matches.iter().skip(start).take(n).enumerate() {
                let room = &app.rooms[ri];
                let y = inner.y + 2 + row as u16;
                let st = if start + row == selected { Style::default().bg(CUR_BG) } else { Style::default() };
                let rr = Rect { x: inner.x, y, width: inner.width, height: 1 };
                f.buffer_mut().set_style(rr, st);
                let mut spans = vec![Span::styled(
                    format!(" {} ", trunc_w(&room.name, 30)),
                    st.fg(TEXT).add_modifier(Modifier::BOLD),
                )];
                if room.unread > 0 {
                    spans.push(Span::styled(format!("({}) ", room.unread), st.fg(ACCENT)));
                }
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                spans.push(Span::styled(
                    trunc_w(&room.preview, (inner.width as usize).saturating_sub(used + 1)),
                    st.fg(DIM),
                ));
                sl(f.buffer_mut(), inner.x, y, &Line::from(spans), inner.width);
                app.hits.push((rr, Hit::PopupItem(start + row)));
            }
        }
        Popup::Menu { x, y, items, selected, .. } => {
            let w = items.iter().map(|i| i.label.width()).max().unwrap_or(8) as u16 + 4;
            let h = items.len() as u16 + 2;
            let x = (*x).min(area.width.saturating_sub(w));
            let y = (*y).min(area.height.saturating_sub(h));
            let r = Rect { x, y, width: w, height: h };
            f.render_widget(Clear, r);
            f.render_widget(
                WBlock::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(ACCENT)),
                r,
            );
            app.hits.push((r, Hit::PopupArea));
            for (i, it) in items.iter().enumerate() {
                let rr = Rect { x: r.x + 1, y: r.y + 1 + i as u16, width: w - 2, height: 1 };
                let st = if i == *selected {
                    Style::default().bg(CUR_BG).fg(Color::White)
                } else {
                    Style::default().fg(TEXT)
                };
                f.buffer_mut().set_style(rr, st);
                ss(f.buffer_mut(), rr.x + 1, rr.y, &it.label, st);
                app.hits.push((rr, Hit::PopupItem(i)));
            }
        }
        Popup::Help { scroll } => {
            let r = centered(area, 90, area.height.saturating_sub(4));
            f.render_widget(Clear, r);
            let mut text = HELP.to_string();
            for (c, d) in crate::app::COMMANDS {
                text.push_str(&format!("  {c:<16} {d}\n"));
            }
            text.push_str("\nPress Esc to close, ↑↓/PgUp/PgDn to scroll.");
            let lines: Vec<Line> = text
                .lines()
                .map(|l| {
                    if !l.starts_with(' ') && !l.is_empty() {
                        Line::from(Span::styled(clean(l), Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
                    } else {
                        Line::from(Span::styled(clean(l), Style::default().fg(TEXT)))
                    }
                })
                .collect();
            app.hits.push((r, Hit::PopupArea));
            f.render_widget(Paragraph::new(lines).block(popup_block("iame help")).scroll((*scroll, 0)), r);
        }
        Popup::Confirm { question, .. } => {
            let r = centered(area, (question.width() as u16 + 6).max(36), 6);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("Confirm"), r);
            app.hits.push((r, Hit::PopupArea));
            f.render_widget(
                Paragraph::new(question.clone()).wrap(Wrap { trim: true }),
                Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: 2 },
            );
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Yes (y) ", GREEN);
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " No (n) ", RED);
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::Info { title, text } => {
            let w = text.lines().map(|l| l.width()).max().unwrap_or(20) as u16 + 6;
            let h = text.lines().count() as u16 + 4;
            let r = centered(area, w.max(30), h);
            f.render_widget(Clear, r);
            app.hits.push((r, Hit::PopupArea));
            let mut lines: Vec<Line> = text.lines().map(|l| Line::from(format!(" {}", clean(l)))).collect();
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(" press any key to close", dim())));
            f.render_widget(Paragraph::new(lines).block(popup_block(title)), r);
        }
        Popup::VerifyRequest { who, .. } => {
            let r = centered(area, 60, 7);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("🔐 Verification request"), r);
            app.hits.push((r, Hit::PopupArea));
            let t = format!("{who} wants to verify this session.\nAccept and compare emojis?");
            f.render_widget(Paragraph::new(t), Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: 2 });
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Accept (y) ", GREEN);
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " Decline (n) ", RED);
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::VerifyEmoji { emojis, decimals, .. } => {
            let r = centered(area, 86, 11);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("🔐 Compare emojis"), r);
            app.hits.push((r, Hit::PopupArea));
            let inner = Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: r.height - 2 };
            ss(
                f.buffer_mut(),
                inner.x,
                inner.y,
                "Confirm the other device shows the same emojis, in the same order:",
                Style::default().fg(TEXT),
            );
            if emojis.is_empty() {
                if let Some((a, b, c)) = decimals {
                    ss(
                        f.buffer_mut(),
                        inner.x + 2,
                        inner.y + 2,
                        format!("{a}  {b}  {c}"),
                        Style::default().add_modifier(Modifier::BOLD),
                    );
                }
            } else {
                let col_w = (inner.width / 7).max(8);
                for (i, (sym, desc)) in emojis.iter().enumerate() {
                    let x = inner.x + i as u16 * col_w;
                    if crate::icons::emoji() {
                        let sw = sym.width() as u16;
                        ss(f.buffer_mut(), x + col_w.saturating_sub(sw) / 2, inner.y + 2, sym, Style::default());
                    } else {
                        ss(
                            f.buffer_mut(),
                            x + col_w.saturating_sub(3) / 2,
                            inner.y + 2,
                            format!("{}.", i + 1),
                            Style::default().fg(DIM),
                        );
                    }
                    let d = trunc_w(desc, col_w as usize - 1);
                    let dst = if crate::icons::emoji() {
                        Style::default().fg(DIM)
                    } else {
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
                    };
                    ss(f.buffer_mut(), x + (col_w.saturating_sub(d.width() as u16)) / 2, inner.y + 4, &d, dst);
                }
            }
            let by = inner.y + inner.height - 1;
            let a = button(f.buffer_mut(), inner.x, by, " They match (y) ", GREEN);
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " They don't match (n) ", RED);
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::IncomingCall { who, video } => {
            let r = centered(area, 64, 7);
            f.render_widget(Clear, r);
            f.render_widget(popup_block(if *video { "☎ Incoming video call" } else { "☎ Incoming call" }), r);
            app.hits.push((r, Hit::PopupArea));
            let t = format!("{who} is calling you{}.", if *video { " with video" } else { "" });
            f.render_widget(
                Paragraph::new(clean(&t)).style(Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
                Rect { x: r.x + 2, y: r.y + 2, width: r.width - 4, height: 1 },
            );
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Answer (a) ", GREEN);
            let v = button(f.buffer_mut(), a.x + a.width + 2, by, " With video (v) ", ACCENT);
            let d = button(f.buffer_mut(), v.x + v.width + 2, by, " Decline (d) ", RED);
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((v, Hit::PopupItem(1)));
            app.hits.push((d, Hit::PopupItem(2)));
        }
        Popup::VerifyWaiting { text } => {
            let r = centered(area, 70, text.lines().count() as u16 + 4);
            f.render_widget(Clear, r);
            app.hits.push((r, Hit::PopupArea));
            let mut lines: Vec<Line> = text.lines().map(|l| Line::from(format!(" {}", clean(l)))).collect();
            lines.push(Line::from(Span::styled(" Esc to hide", dim())));
            f.render_widget(Paragraph::new(lines).block(popup_block("🔐 Verification")), r);
        }
    }
}

#[allow(dead_code)]
fn media_kind_icon(k: MediaKind) -> &'static str {
    match k {
        MediaKind::Image => "📷",
        MediaKind::Video => "🎬",
        MediaKind::Audio => "🔊",
        MediaKind::File => "📎",
    }
}

#[allow(dead_code)]
fn unused(ev: &EventTimelineItem) -> bool {
    item_media(ev).is_some()
}
