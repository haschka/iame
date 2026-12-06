//! Rendering.
//!
//! The screen follows the layout of hoopoe: a one-line top bar with the
//! name badge and the connection state, one frame around the two panes
//! with each pane's title set into the top border, and a line of key
//! hints underneath. Colours come from `theme`.
//!
//! ```text
//!  iame                                   @me:server  ● online  E2EE  Sun 06 Dec 14:08
//! ╭─ Rooms  3 unread ─────┬─ Bob  encrypted ────────────────────────────────╮
//! │ People  2             │      Bob  14:02                                 │
//! │▌ Bob            14:02 │      Are you still up for Saturday?             │
//! │  You: see you at …    ├─ Replying to Bob ──────────── Bob is typing… ───┤
//! │                       │ › _                                             │
//! ╰───────────────────────┴─────────────────────────────────────────────────╯
//!  RET send   M-RET newline   ↑ messages   C-x b rooms   M-x commands   F1 help
//! ```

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
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block as WBlock, BorderType, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Focus, Hit, Popup, PromptKind, sender_name};
use crate::matrix::{RoomKind, SyncStatus};
use crate::theme::{self as th, fg, user_color};

fn muted() -> Style {
    fg(th::muted())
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
        t.format("%b %d").to_string()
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

/// Highlight search matches inside styled segments.
fn highlight(segs: Vec<(String, Style)>, query: Option<&str>) -> Vec<(String, Style)> {
    let Some(q) = query.filter(|q| !q.is_empty()) else { return segs };
    let hl = th::matched().add_modifier(Modifier::BOLD);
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

/// Split a message body into styled segments: code, quotes, bold, URLs
/// and mentions of me.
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
            out.push((line.to_string(), fg(th::frame())));
            continue;
        }
        if in_code_block {
            out.push((line.to_string(), fg(th::good())));
            continue;
        }
        if line.starts_with("> ") || line == ">" {
            out.push(("│ ".into(), fg(th::frame())));
            out.push((
                line.trim_start_matches('>').trim_start().to_string(),
                base.fg(th::subtle()).add_modifier(Modifier::ITALIC),
            ));
            continue;
        }
        let mut in_code = false;
        for (pi, part) in line.split('`').enumerate() {
            if pi > 0 {
                in_code = !in_code;
            }
            if in_code {
                out.push((part.to_string(), Style::default().fg(th::warm()).bg(th::panel())));
                continue;
            }
            for (bi, bpart) in part.split("**").enumerate() {
                let base = if bi % 2 == 1 && part.matches("**").count() >= 2 {
                    base.add_modifier(Modifier::BOLD)
                } else {
                    base
                };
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
                            fg(th::accent()).add_modifier(Modifier::UNDERLINED)
                        } else {
                            fg(th::warm()).add_modifier(Modifier::BOLD)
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
        TimelineItemContent::CallInvite => format!("{who} started a call"),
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
                C::RoomEncryption(_) => format!("{who} enabled end-to-end encryption"),
                C::RoomPinnedEvents(_) => format!("{who} changed pinned messages"),
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// A full-width rule with a label in the middle: `──── label ────`.
fn centered_rule(label: &str, w: usize, rule: Style, text: Style) -> Line<'static> {
    let label = format!(" {label} ");
    let lw = label.width();
    let side = w.saturating_sub(lw) / 2;
    Line::from(vec![
        Span::styled("─".repeat(side), rule),
        Span::styled(label, text),
        Span::styled("─".repeat(w.saturating_sub(side + lw)), rule),
    ])
}

/// The two rows of a placeholder avatar: the initial on a quiet tile.
fn avatar_tile(name: &str, color: ratatui::style::Color) -> [Vec<Span<'static>>; 2] {
    let ini = initial(name);
    let tile = Style::default().bg(th::panel());
    let pad = 3usize.saturating_sub(ini.width());
    [
        vec![
            Span::raw(" "),
            Span::styled(" ", tile),
            Span::styled(ini, tile.fg(color).add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), tile),
            Span::raw(" "),
        ],
        vec![Span::raw(" "), Span::styled("    ", tile), Span::raw(" ")],
    ]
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
                        .map(|t| t.format("%A, %d %B %Y").to_string())
                        .unwrap_or_default();
                    b.lines.push(centered_rule(&label, w, fg(th::frame()), fg(th::subtle())));
                }
                VirtualTimelineItem::ReadMarker => {
                    b.lines.push(centered_rule("new", w, fg(th::bad()), fg(th::bad()).add_modifier(Modifier::BOLD)));
                }
                VirtualTimelineItem::TimelineStart => {
                    let t = "beginning of the conversation";
                    let pad = w.saturating_sub(t.width()) / 2;
                    b.lines.push(Line::from(Span::styled(format!("{}{t}", " ".repeat(pad)), muted())));
                }
            }
            return b;
        }
        TimelineItemKind::Event(_) => {}
    }
    let ev = it.as_event().unwrap();
    let avatars = app.cfg.avatars;
    let indent: usize = if avatars { 6 } else { 2 };
    // state events
    if !matches!(ev.content(), TimelineItemContent::MsgLike(_)) {
        if !app.cfg.show_state_events {
            return b;
        }
        if let Some(text) = describe_state(ev) {
            b.selectable = true;
            let line = format!("{}{}", " ".repeat(indent), text);
            b.lines.push(Line::from(Span::styled(trunc_w(&line, w), muted())));
        }
        return b;
    }
    b.selectable = true;
    let start = group_start(app, items, i);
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
        avatar_tile(&name, ncolor)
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
            _ => ("…".to_string(), "loading reply".to_string()),
        };
        let who_t = trunc_w(&who, 24);
        let snip_w = text_w.saturating_sub(who_t.width() + 4);
        body_lines.push(vec![
            Span::styled("│ ", fg(user_color(&who))),
            Span::styled(format!("{who_t}  "), fg(th::subtle())),
            Span::styled(trunc_w(&snippet, snip_w), muted().add_modifier(Modifier::ITALIC)),
        ]);
    }

    let mut preview: Option<(MediaSource, Option<(u32, u32)>, Option<(u32, u32)>)> = None;
    let mut is_media = false;
    match &ml.kind {
        MsgLikeKind::Message(m) => {
            let edited = m.is_edited();
            match m.msgtype() {
                MessageType::Emote(e) => {
                    let mut segs = vec![
                        ("* ".to_string(), fg(ncolor)),
                        (format!("{name} "), fg(ncolor).add_modifier(Modifier::ITALIC)),
                    ];
                    segs.extend(style_body(&e.body, th::text().add_modifier(Modifier::ITALIC), me_names));
                    body_lines.extend(wrap_styled(&highlight(segs, hq.as_deref()), text_w));
                }
                MessageType::Notice(n) => {
                    body_lines.extend(wrap_styled(
                        &highlight(style_body(&n.body, fg(th::subtle()), me_names), hq.as_deref()),
                        text_w,
                    ));
                }
                MessageType::Text(t) => {
                    body_lines.extend(wrap_styled(
                        &highlight(style_body(&t.body, th::text(), me_names), hq.as_deref()),
                        text_w,
                    ));
                }
                mt @ (MessageType::Image(_) | MessageType::Video(_) | MessageType::Audio(_) | MessageType::File(_)) => {
                    is_media = true;
                    let (kind, fname, size) = match mt {
                        MessageType::Image(c) => {
                            ("image", c.filename().to_string(), c.info.as_ref().and_then(|i| i.size))
                        }
                        MessageType::Video(c) => {
                            ("video", c.filename().to_string(), c.info.as_ref().and_then(|i| i.size))
                        }
                        MessageType::Audio(c) => {
                            ("audio", c.filename().to_string(), c.info.as_ref().and_then(|i| i.size))
                        }
                        MessageType::File(c) => {
                            ("file", c.filename().to_string(), c.info.as_ref().and_then(|i| i.size))
                        }
                        _ => unreachable!(),
                    };
                    let mut l = vec![
                        Span::styled(format!("{kind:<5}  "), muted()),
                        Span::styled(
                            trunc_w(&fname, text_w.saturating_sub(20).max(10)),
                            fg(th::accent()).add_modifier(Modifier::UNDERLINED),
                        ),
                    ];
                    if let Some(s) = size {
                        l.push(Span::styled(format!("  {}", human_size(u64::from(s))), muted()));
                    }
                    let media_start = body_lines.len();
                    body_lines.push(l);
                    // caption
                    let caption = m.msgtype().body();
                    if caption != fname && !caption.is_empty() {
                        body_lines.extend(wrap_styled(&style_body(caption, th::text(), me_names), text_w));
                    }
                    if app.cfg.image_previews {
                        preview = preview_source(mt);
                    }
                    b.media_rows = Some((media_start, media_start + 1));
                }
                MessageType::Location(l) => {
                    body_lines.push(vec![
                        Span::styled("location  ", muted()),
                        Span::styled(l.geo_uri.clone(), fg(th::accent())),
                    ]);
                }
                MessageType::VerificationRequest(_) => {
                    body_lines.push(vec![Span::styled("requested verification", muted())]);
                }
                other => {
                    body_lines.extend(wrap_styled(&style_body(other.body(), th::text(), me_names), text_w));
                }
            }
            if edited && let Some(last) = body_lines.last_mut() {
                last.push(Span::styled("  edited", muted()));
            }
        }
        MsgLikeKind::Sticker(s) => {
            body_lines
                .push(vec![Span::styled("sticker  ", muted()), Span::styled(s.content().body.clone(), th::text())]);
        }
        MsgLikeKind::Poll(p) => {
            let r = p.results();
            body_lines.push(vec![Span::styled("poll  ", muted()), Span::styled(r.question.clone(), th::bold())]);
            for a in r.answers {
                let votes = r.votes.get(&a.id).map(|v| v.len()).unwrap_or(0);
                body_lines.push(vec![
                    Span::styled("  ○ ", fg(th::frame())),
                    Span::styled(a.text.clone(), th::text()),
                    Span::styled(format!("  {votes}"), fg(th::accent())),
                ]);
            }
        }
        MsgLikeKind::Redacted => {
            body_lines.push(vec![Span::styled("message deleted", muted().add_modifier(Modifier::ITALIC))]);
        }
        MsgLikeKind::UnableToDecrypt(_) => {
            body_lines.push(vec![
                Span::styled("unable to decrypt yet, waiting for keys  ", muted().add_modifier(Modifier::ITALIC)),
                Span::styled("M-x verify", th::key()),
                Span::styled(" or ", muted()),
                Span::styled("M-x recover", th::key()),
            ]);
        }
        MsgLikeKind::Other(o) => {
            body_lines.push(vec![Span::styled(o.event_type().to_string(), muted())]);
        }
        MsgLikeKind::LiveLocation(_) => {
            body_lines.push(vec![Span::styled("live location", muted())]);
        }
    }
    if body_lines.is_empty() {
        body_lines.push(Vec::new());
    }

    // send state
    if let Some(state) = ev.send_state() {
        let last = body_lines.last_mut().unwrap();
        match state {
            EventSendState::NotSentYet { .. } => last.push(Span::styled("  sending…", muted())),
            EventSendState::SendingFailed { .. } => last.push(Span::styled("  not sent", fg(th::bad()))),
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
        if app.images.get(&key).is_none() {
            app.images.want(&key);
            app.image_sources.insert(key.clone(), (src, thumb));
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
                None => body_lines.push(vec![Span::styled("loading preview…", muted())]),
            }
        }
    }
    if is_media && let Some((s, _)) = b.media_rows {
        b.media_rows = Some((s, body_lines.len()));
    }

    // reactions
    let rs = ev.reactions();
    if !rs.is_empty() {
        let mut l: Vec<Span<'static>> = Vec::new();
        for (key, senders) in rs.iter() {
            let st = if senders.contains_key(&app.me) { th::pill_info() } else { th::pill_off() };
            l.push(Span::styled(format!(" {} {} ", clean(key), senders.len()), st));
            l.push(Span::raw(" "));
        }
        body_lines.push(l);
    }
    if let Some(ts) = &ml.thread_summary {
        let n = ts.num_replies;
        body_lines.push(vec![Span::styled(
            format!("{n} {} in thread", if n == 1 { "reply" } else { "replies" }),
            fg(th::accent2()),
        )]);
    }

    // header
    let body_offset = if start { 1 } else { 0 };
    if start {
        let mut h: Vec<Span<'static>> = if avatars { avatar_rows[0].clone() } else { vec![Span::raw("  ")] };
        let max_name = w.saturating_sub(indent + 12).max(6);
        h.push(Span::styled(trunc_w(&name, max_name), fg(ncolor).add_modifier(Modifier::BOLD)));
        h.push(Span::styled(format!("  {}", fmt_time(ts, &app.cfg.time_format)), muted()));
        match ev.get_shield(false) {
            TimelineEventShieldState::Red { .. } => h.push(Span::styled("  unverified", fg(th::warm()))),
            TimelineEventShieldState::Grey { .. } => h.push(Span::styled("  unverified", muted())),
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
// Frame

/// Draw the box around both panes, with the divider between them.
fn draw_frame(buf: &mut Buffer, r: Rect, split: u16, divider_hot: bool) {
    let st = fg(th::frame());
    let (x0, y0, x1, y1) = (r.x, r.y, r.x + r.width - 1, r.y + r.height - 1);
    for x in x0..=x1 {
        buf[(x, y0)].set_symbol("─").set_style(st);
        buf[(x, y1)].set_symbol("─").set_style(st);
    }
    for y in y0..=y1 {
        buf[(x0, y)].set_symbol("│").set_style(st);
        buf[(x1, y)].set_symbol("│").set_style(st);
    }
    buf[(x0, y0)].set_symbol("╭");
    buf[(x1, y0)].set_symbol("╮");
    buf[(x0, y1)].set_symbol("╰");
    buf[(x1, y1)].set_symbol("╯");
    if split > x0 && split < x1 {
        let dst = if divider_hot { fg(th::accent()) } else { st };
        for y in y0 + 1..y1 {
            buf[(split, y)].set_symbol("│").set_style(dst);
        }
        buf[(split, y0)].set_symbol("┬");
        buf[(split, y1)].set_symbol("┴");
    }
}

/// Write a pane title into a border line starting at the corner `x`:
/// `╭─ Title  meta ───`.
fn border_title(buf: &mut Buffer, x: u16, y: u16, max_w: u16, spans: Vec<Span<'static>>) {
    if max_w < 4 {
        return;
    }
    let mut line = vec![Span::styled("─ ", fg(th::frame()))];
    line.extend(spans);
    line.push(Span::raw(" "));
    sl(buf, x + 1, y, &Line::from(line), max_w.saturating_sub(2));
}

/// A text label set into a border, right aligned at `right` (exclusive).
fn border_label_right(buf: &mut Buffer, right: u16, y: u16, min_x: u16, text: &str, st: Style) {
    let t = format!(" {text} ");
    let tw = t.width() as u16;
    if right < min_x + tw + 1 {
        return;
    }
    ss(buf, right - tw - 1, y, &t, st);
}

/// A scroll thumb drawn over a vertical frame line. `top` is the number of
/// rows scrolled past at the top of `total`.
fn border_thumb(buf: &mut Buffer, x: u16, y: u16, height: u16, total: usize, top: usize) {
    let h = height as usize;
    if total <= h || h == 0 {
        return;
    }
    let th_len = (h * h / total).clamp(1, h);
    let max_top = total - h;
    let pos = ((h - th_len) as f64 * (top.min(max_top) as f64 / max_top as f64)).round() as usize;
    for i in 0..th_len {
        buf[(x, y + (pos + i) as u16)].set_symbol("┃").set_style(fg(th::accent()));
    }
}

// ---------------------------------------------------------------------------
// Main draw

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    app.image_rects.clear();
    let area = f.area();
    f.buffer_mut().set_style(area, th::text());
    if area.height < 8 || area.width < 40 {
        f.render_widget(Paragraph::new("terminal too small").style(muted()), area);
        return;
    }
    // graphics protocols are disabled while overlays are open (they would
    // draw on top of the popup)
    let overlay = app.popup.is_some() || app.prompt.as_ref().map(|p| !p.completions.is_empty()).unwrap_or(false);
    let graphics_saved = app.images.graphics;
    if overlay {
        app.images.graphics = false;
    }

    let top = Rect { x: 0, y: 0, width: area.width, height: 1 };
    let echo = Rect { x: 0, y: area.height - 1, width: area.width, height: 1 };
    let frame = Rect { x: 0, y: 1, width: area.width, height: area.height - 2 };

    let rw = app.room_list_width.clamp(12, frame.width / 2);
    draw_frame(f.buffer_mut(), frame, frame.x + rw, app.dragging_divider);
    draw_top(f, app, top);

    let inner_y = frame.y + 1;
    let inner_h = frame.height - 2;
    let rooms_area = Rect { x: frame.x + 1, y: inner_y, width: rw - 1, height: inner_h };
    let divider = Rect { x: frame.x + rw, y: inner_y, width: 1, height: inner_h };
    let right = Rect { x: frame.x + rw + 1, y: inner_y, width: frame.width.saturating_sub(rw + 2), height: inner_h };

    draw_rooms(f, app, rooms_area);
    app.hits.push((divider, Hit::Divider));
    draw_right(f, app, right);
    draw_mouse_selection(f, app);
    draw_echo(f, app, echo);
    draw_popup(f, app, area);
    app.images.graphics = graphics_saved;
}

/// Highlight the text selected with a mouse drag and, once the button is
/// released, hand it to the primary selection.
fn draw_mouse_selection(f: &mut Frame, app: &mut App) {
    let Some(sel) = app.mouse_sel.as_ref() else { return };
    if !sel.moved {
        return;
    }
    let clip = sel.clip;
    let (mut a, mut b) = (sel.anchor, sel.head);
    if (b.1, b.0) < (a.1, a.0) {
        std::mem::swap(&mut a, &mut b);
    }
    let images = app.image_rects.clone();
    let in_image =
        |x: u16, y: u16| images.iter().any(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height);
    let buf = f.buffer_mut();
    let x_end = clip.x + clip.width; // exclusive
    let mut rows: Vec<String> = Vec::new();
    for y in a.1..=b.1 {
        let from = if y == a.1 { a.0 } else { clip.x };
        let to = if y == b.1 { b.0 + 1 } else { x_end };
        let mut row = String::new();
        let mut skip = 0usize;
        let mut picture = false;
        for x in from..to.min(x_end) {
            if in_image(x, y) {
                picture = true;
                continue;
            }
            let cell = &mut buf[(x, y)];
            if skip > 0 {
                skip -= 1;
            } else {
                let sym = cell.symbol();
                skip = sym.width().saturating_sub(1);
                row.push_str(if sym.is_empty() { " " } else { sym });
            }
            cell.set_bg(th::sel());
        }
        let row = row.trim_end().to_string();
        // rows that are only picture are left out of the text
        if !(picture && row.trim().is_empty()) {
            rows.push(row);
        }
    }
    let text = rows.join("\n");
    if app.mouse_sel.as_ref().map(|s| s.copy).unwrap_or(false) {
        if let Some(s) = app.mouse_sel.as_mut() {
            s.copy = false;
        }
        let text = text.trim_matches('\n').trim_start().to_string();
        if !text.trim().is_empty() {
            crate::app::copy_to_primary(&text);
        }
    }
}

fn draw_top(f: &mut Frame, app: &App, area: Rect) {
    let buf = f.buffer_mut();
    let mut left = vec![Span::styled(" iame ", th::badge())];
    if app.verified == Some(false) {
        left.push(Span::styled("  unverified session  ", fg(th::warm())));
        left.push(Span::styled("M-x verify", th::key()));
        left.push(Span::styled(" or ", muted()));
        left.push(Span::styled("M-x recover", th::key()));
    }
    if !app.mouse_enabled {
        left.push(Span::styled("  mouse released  ", fg(th::warm())));
        left.push(Span::styled("F2", th::key()));
        left.push(Span::styled(" to capture again", muted()));
    }
    let lw: usize = left.iter().map(|s| s.content.width()).sum();
    sl(buf, area.x, area.y, &Line::from(left), area.width);

    let (dot, word) = match app.sync {
        SyncStatus::Ok => (th::good(), "online"),
        SyncStatus::Connecting => (th::warm(), "connecting"),
        SyncStatus::Error => (th::bad(), "offline"),
    };
    let mut right = vec![
        Span::styled(app.me.to_string(), muted()),
        Span::raw("   "),
        Span::styled("●", fg(dot)),
        Span::styled(format!(" {word}"), fg(th::subtle())),
        Span::raw("   "),
    ];
    match app.verified {
        Some(true) => right.push(Span::styled(" E2EE ", th::pill_ok())),
        Some(false) => right.push(Span::styled(" E2EE ", th::pill_warn())),
        None => right.push(Span::styled(" E2EE ", th::pill_off())),
    }
    right.push(Span::styled(format!("   {} ", Local::now().format("%a %d %b %H:%M")), fg(th::subtle())));
    let mut rw: usize = right.iter().map(|s| s.content.width()).sum();
    // drop the user id first, then the clock, when space runs out
    if lw + rw + 2 > area.width as usize {
        right.drain(0..2);
        rw = right.iter().map(|s| s.content.width()).sum();
    }
    if lw + rw + 2 > area.width as usize {
        right.pop();
        rw = right.iter().map(|s| s.content.width()).sum();
    }
    if lw + rw + 2 <= area.width as usize {
        sl(buf, area.x + area.width - rw as u16, area.y, &Line::from(right), rw as u16);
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
    // title in the top border
    {
        let unread: u64 = app
            .rooms
            .iter()
            .filter(|r| r.id.as_str() != app.current.as_ref().map(|c| c.as_str()).unwrap_or(""))
            .map(|r| r.unread)
            .sum();
        let mut t = vec![Span::styled("Rooms", th::title(focused))];
        if unread > 0 {
            t.push(Span::styled(format!("  {unread}"), fg(th::accent())));
            t.push(Span::styled(" unread", muted()));
        }
        border_title(f.buffer_mut(), area.x - 1, area.y - 1, area.width + 1, t);
    }
    let previews = app.cfg.room_list_previews;
    let entry_h = if previews { 2 } else { 1 };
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
        let lines = if app.sync == SyncStatus::Ok {
            vec![
                Line::from(Span::styled(" No rooms yet.", muted())),
                Line::from(""),
                Line::from(vec![Span::styled(" M-x join", th::key()), Span::styled("  #room:server", muted())]),
                Line::from(vec![Span::styled(" M-x dm", th::key()), Span::styled("    @user:server", muted())]),
            ]
        } else {
            vec![Line::from(Span::styled(" loading rooms…", muted()))]
        };
        f.render_widget(Paragraph::new(lines), Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area });
        return;
    }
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
                    Span::styled(format!("  {}", k.title()), fg(th::subtle()).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("  {n}"), muted()),
                ]);
                sl(f.buffer_mut(), area.x, sy, &line, area.width);
            }
            RoomRow::Room(i) => {
                let r = app.rooms[*i].clone();
                let rect = Rect { x: area.x, y: sy, width: area.width, height: *h };
                let is_cur = app.current.as_ref() == Some(&r.id);
                let is_cursor = focused && app.room_cursor.as_ref() == Some(&r.id);
                let on_panel = is_cursor || (is_cur && !focused);
                if on_panel {
                    f.buffer_mut().set_style(rect, Style::default().bg(th::panel()));
                }
                app.hits.push((rect, Hit::Room(r.id.clone())));
                let unread = r.unread > 0 || r.marked_unread || r.kind == RoomKind::Invite;
                let name_style = if is_cur {
                    fg(th::accent()).add_modifier(Modifier::BOLD)
                } else if unread {
                    th::bold()
                } else {
                    th::text()
                };
                // right column: badge or time
                let badge: Vec<Span<'static>> = if r.highlight > 0 {
                    vec![Span::styled(format!("@{} ", r.highlight), fg(th::warm()).add_modifier(Modifier::BOLD))]
                } else if r.unread > 0 {
                    vec![Span::styled(format!("{} ", r.unread), fg(th::accent()).add_modifier(Modifier::BOLD))]
                } else if r.marked_unread {
                    vec![Span::styled("● ", fg(th::accent()))]
                } else if r.kind == RoomKind::Invite {
                    vec![Span::styled("invite ", fg(th::accent2()))]
                } else if previews {
                    vec![Span::styled(fmt_short_ts(r.last_ts, &app.cfg.time_format) + " ", muted())]
                } else {
                    vec![]
                };
                let badge_w: usize = badge.iter().map(|s| s.content.width()).sum();
                let av_w = if previews && app.cfg.avatars { 7 } else { 2 };
                let name_w = w.saturating_sub(av_w + badge_w + 1);
                let mut l1 = vec![Span::raw(" ".repeat(av_w))];
                l1.push(Span::styled(trunc_w(&r.name, name_w), name_style));
                let used: usize = l1.iter().map(|s| s.content.width()).sum();
                l1.push(Span::raw(" ".repeat(w.saturating_sub(used + badge_w))));
                l1.extend(badge);
                sl(f.buffer_mut(), area.x, sy, &Line::from(l1), area.width);
                if previews {
                    let prev_style = if unread { fg(th::subtle()) } else { muted() };
                    let l2 = Line::from(vec![
                        Span::raw(" ".repeat(av_w)),
                        Span::styled(trunc_w(&r.preview, w.saturating_sub(av_w + 1)), prev_style),
                    ]);
                    sl(f.buffer_mut(), area.x, sy + 1, &l2, area.width);
                }
                if is_cur {
                    for yy in rect.y..rect.y + rect.height {
                        f.buffer_mut()[(rect.x, yy)].set_symbol("▌").set_fg(th::accent());
                    }
                }
                if previews && app.cfg.avatars {
                    let arect = Rect { x: area.x + 2, y: sy, width: 4, height: 2 };
                    app.image_rects.push(arect);
                    let color = user_color(r.id.as_str());
                    let tile = avatar_tile(&r.name, color);
                    sl(f.buffer_mut(), arect.x - 1, sy, &Line::from(tile[0].clone()), 6);
                    sl(f.buffer_mut(), arect.x - 1, sy + 1, &Line::from(tile[1].clone()), 6);
                    if on_panel {
                        // the tile's outer padding takes the row background
                        f.buffer_mut()[(arect.x - 1, sy)].set_bg(th::panel());
                        f.buffer_mut()[(arect.x - 1, sy + 1)].set_bg(th::panel());
                        f.buffer_mut()[(arect.x + 4, sy)].set_bg(th::panel());
                        f.buffer_mut()[(arect.x + 4, sy + 1)].set_bg(th::panel());
                    }
                    if is_cur {
                        for yy in rect.y..rect.y + rect.height {
                            f.buffer_mut()[(rect.x, yy)].set_symbol("▌").set_fg(th::accent());
                        }
                    }
                    if let Some(url) = &r.avatar {
                        let key = format!("av:{url}");
                        if app.images.image(&key).is_none() && app.images.want(&key) {
                            app.image_sources.insert(key.clone(), (MediaSource::Plain(url.clone()), Some((96, 96))));
                        }
                        if app.images.image(&key).is_some() {
                            let buf = f.buffer_mut();
                            let bg = if on_panel { th::panel() } else { ratatui::style::Color::Reset };
                            for yy in arect.y..arect.y + arect.height {
                                for xx in arect.x..arect.x + arect.width {
                                    buf[(xx, yy)].set_symbol(" ").set_bg(bg);
                                }
                            }
                            avatar_draws.push((key, arect));
                        }
                    }
                }
            }
        }
    }
    for (key, rect) in avatar_draws {
        app.images.render(&key, (4, 2), rect, 0, f.buffer_mut(), true);
    }
    border_thumb(f.buffer_mut(), area.x - 1, area.y, area.height, total, scroll);
}

fn draw_call_bar(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(call) = app.call.as_ref() else { return };
    let connected = call.state == crate::call::CallState::Connected;
    let col = if connected { th::good() } else { th::warm() };
    let buf = f.buffer_mut();
    let text = format!(" ● {} ", call.status_text());
    let tw = text.width() as u16;
    ss(buf, area.x, area.y, &text, fg(col));
    buf[(area.x + 1, area.y)].set_fg(col);
    let mute_label = if call.muted { " unmute " } else { " mute " };
    let mut x = area.x + tw + 1;
    let mute = button(buf, x, area.y, mute_label, th::pill_off());
    x += mute.width + 1;
    let hang = button(buf, x, area.y, " hang up ", th::pill_bad());
    app.hits.push((mute, Hit::CallMute));
    app.hits.push((hang, Hit::CallHangup));
    app.hits.push((Rect { x: area.x, y: area.y, width: tw, height: 1 }, Hit::CallRoom));
    let hint = vec![
        Span::raw("   "),
        Span::styled("C-c C-z", th::key()),
        Span::styled(" mute   ", th::hint()),
        Span::styled("C-c C-h", th::key()),
        Span::styled(" hang up", th::hint()),
    ];
    let hw: usize = hint.iter().map(|s| s.content.width()).sum();
    let x = x + hang.width;
    if x + (hw as u16) < area.x + area.width {
        sl(f.buffer_mut(), x, area.y, &Line::from(hint), hw as u16);
    }
}

fn draw_right(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus != Focus::Rooms;
    let border_y = area.y - 1;
    let entry = app.current.as_ref().and_then(|rid| app.rooms.iter().find(|r| &r.id == rid).cloned());
    // title in the top border
    {
        let name = entry
            .as_ref()
            .map(|e| e.name.clone())
            .or_else(|| app.current.as_ref().map(|r| r.to_string()))
            .unwrap_or_else(|| "iame".into());
        let mut t = vec![Span::styled(trunc_w(&name, (area.width as usize / 2).max(8)), th::title(focused))];
        if let Some(e) = &entry {
            let mut meta: Vec<String> = Vec::new();
            if e.encrypted {
                meta.push("encrypted".into());
            }
            if e.members > 2 {
                meta.push(format!("{} members", e.members));
            }
            if !meta.is_empty() {
                t.push(Span::styled(format!("  {}", meta.join(" · ")), muted()));
            }
            if !e.topic.is_empty() {
                let used: usize = t.iter().map(|s| s.content.width()).sum();
                let room = (area.width as usize).saturating_sub(used + 8);
                if room > 8 {
                    t.push(Span::styled("  ─ ", fg(th::frame())));
                    t.push(Span::styled(trunc_w(&e.topic.replace('\n', " "), room), muted()));
                }
            }
        }
        border_title(f.buffer_mut(), area.x - 1, border_y, area.width + 1, t);
    }
    let area = if app.call.is_some() {
        draw_call_bar(f, app, Rect { height: 1, ..area });
        Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area }
    } else {
        area
    };
    let Some(rid) = app.current.clone() else {
        draw_welcome(f, area);
        return;
    };
    let body = area;

    if entry.as_ref().map(|e| e.kind == RoomKind::Invite).unwrap_or(false) {
        draw_invite(f, app, body, entry.as_ref().unwrap());
        return;
    }

    // composer layout
    let comp_w = (body.width as usize).saturating_sub(4).max(4);
    app.composer_width = comp_w;
    let (clines, ccur) = app.composer.layout(comp_w);
    let comp_h = (clines.len() as u16).clamp(1, 8);
    let comp_area = Rect { x: body.x, y: body.y + body.height - comp_h, width: body.width, height: comp_h };
    let rule_y = comp_area.y - 1;
    let tl_area = Rect { x: body.x, y: body.y, width: body.width, height: body.height.saturating_sub(comp_h + 1) };

    draw_timeline(f, app, tl_area, &rid);

    // the rule between timeline and composer, joined to the frame
    {
        let buf = f.buffer_mut();
        let st = fg(th::frame());
        ss(buf, body.x, rule_y, "─".repeat(body.width as usize), st);
        buf[(body.x - 1, rule_y)].set_symbol("├").set_style(st);
        buf[(body.x + body.width, rule_y)].set_symbol("┤").set_style(st);
        let mut left: Vec<Span<'static>> = Vec::new();
        match &app.mode {
            crate::app::ComposeMode::Reply { who, snippet, .. } => {
                left.push(Span::styled("Replying to ", fg(th::accent2())));
                left.push(Span::styled(who.clone(), fg(th::accent2()).add_modifier(Modifier::BOLD)));
                left.push(Span::styled(
                    format!("  {}", trunc_w(snippet, (body.width as usize).saturating_sub(who.width() + 50))),
                    muted(),
                ));
                left.push(Span::styled("  C-g", th::key()));
                left.push(Span::styled(" cancel", th::hint()));
            }
            crate::app::ComposeMode::Edit { snippet, .. } => {
                left.push(Span::styled("Editing", fg(th::warm()).add_modifier(Modifier::BOLD)));
                left.push(Span::styled(
                    format!("  {}", trunc_w(snippet, (body.width as usize).saturating_sub(40))),
                    muted(),
                ));
                left.push(Span::styled("  C-g", th::key()));
                left.push(Span::styled(" cancel", th::hint()));
            }
            _ => {}
        }
        let lw: usize = left.iter().map(|s| s.content.width()).sum();
        if !left.is_empty() {
            border_title(buf, body.x - 1, rule_y, body.width, left);
        }
        let min_x = body.x + lw as u16 + 3;
        if let Some((names, _)) = app.typing.get(&rid)
            && !names.is_empty()
        {
            let t = match names.len() {
                1 => format!("{} is typing…", names[0]),
                2 => format!("{} and {} are typing…", names[0], names[1]),
                _ => "several people are typing…".to_string(),
            };
            border_label_right(
                buf,
                body.x + body.width,
                rule_y,
                min_x,
                &t,
                fg(th::subtle()).add_modifier(Modifier::ITALIC),
            );
        } else if let Some(v) = app.view()
            && v.scroll > 0
        {
            border_label_right(buf, body.x + body.width, rule_y, min_x, "more below  M->", fg(th::warm()));
        }
    }

    // composer
    app.hits.push((
        Rect { x: comp_area.x + 3, y: comp_area.y, width: comp_area.width.saturating_sub(3), height: comp_area.height },
        Hit::Composer,
    ));
    let focused = app.focus == Focus::Composer && app.prompt.is_none() && app.popup.is_none();
    let buf = f.buffer_mut();
    ss(
        buf,
        comp_area.x + 1,
        comp_area.y,
        "›",
        if focused { fg(th::accent()).add_modifier(Modifier::BOLD) } else { fg(th::frame()) },
    );
    let scroll = ccur.1.saturating_sub(comp_h as usize - 1);
    if app.composer.is_empty() {
        let name = entry.as_ref().map(|e| e.name.clone()).unwrap_or_default();
        ss(buf, comp_area.x + 3, comp_area.y, trunc_w(&format!("Message {name}"), comp_w), muted());
    } else {
        let region = app.composer.region();
        for (i, (text, (s, _e))) in clines.iter().enumerate().skip(scroll).take(comp_h as usize) {
            let y = comp_area.y + (i - scroll) as u16;
            if let Some((ra, rb)) = region {
                // render char by char with region highlight
                let mut x = comp_area.x + 3;
                let mut pos = *s;
                for ch in text.chars() {
                    let st = if pos >= ra && pos < rb { Style::default().bg(th::sel()) } else { Style::default() };
                    ss(buf, x, y, ch.to_string(), st);
                    x += ch.width().unwrap_or(0) as u16;
                    pos += ch.len_utf8();
                }
            } else {
                ss(buf, comp_area.x + 3, y, text, th::text());
            }
        }
    }
    if focused {
        let cx = comp_area.x + 3 + ccur.0 as u16;
        let cy = comp_area.y + (ccur.1 - scroll) as u16;
        f.set_cursor_position((cx.min(comp_area.x + comp_area.width - 1), cy));
    }
}

/// Key/description pairs laid out in rows: key in accent, text muted.
fn key_lines(pairs: &[(&str, &str)], key_w: usize, indent: usize) -> Vec<Line<'static>> {
    pairs
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(format!("{k:<key_w$}"), th::key()),
                Span::styled(d.to_string(), th::hint()),
            ])
        })
        .collect()
}

fn draw_welcome(f: &mut Frame, area: Rect) {
    let pairs = [
        ("C-x b", "switch room"),
        ("M-↑ M-↓", "previous / next room"),
        ("C-x o", "cycle focus"),
        ("M-x", "run a command"),
        ("F1", "all key bindings"),
        ("C-x C-c", "quit"),
    ];
    let w = 40u16.min(area.width);
    let h = pairs.len() as u16 + 4;
    let r = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + area.height.saturating_sub(h) / 3,
        width: w,
        height: h.min(area.height),
    };
    let mut lines = vec![
        Line::from(Span::styled("iame", fg(th::accent()).add_modifier(Modifier::BOLD))),
        Line::from(Span::styled("Pick a room on the left to start.", muted())),
        Line::from(""),
    ];
    lines.extend(key_lines(&pairs, 10, 0));
    f.render_widget(Paragraph::new(lines), r);
}

fn draw_invite(f: &mut Frame, app: &mut App, area: Rect, e: &crate::matrix::RoomEntry) {
    let w = 56.min(area.width.saturating_sub(4));
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + area.height / 3, width: w, height: 7 };
    let block = popup_block("Invitation");
    let inner = block.inner(r);
    f.render_widget(Clear, r);
    f.render_widget(block, r);
    let lines = vec![
        Line::from(vec![Span::styled(" You are invited to ", th::text()), Span::styled(e.name.clone(), th::bold())]),
        Line::from(Span::styled(format!(" {}", e.preview), muted())),
    ];
    f.render_widget(Paragraph::new(lines), inner);
    let by = inner.y + inner.height - 1;
    let a = button(f.buffer_mut(), inner.x + 1, by, " Accept  a ", th::pill_ok());
    let d = button(f.buffer_mut(), a.x + a.width + 2, by, " Decline  d ", th::pill_bad());
    app.hits.push((a, Hit::InviteAccept));
    app.hits.push((d, Hit::InviteDecline));
}

fn draw_timeline(f: &mut Frame, app: &mut App, area: Rect, rid: &matrix_sdk::ruma::OwnedRoomId) {
    app.hits.push((area, Hit::TimelineArea));
    if area.height == 0 {
        return;
    }
    let Some(view) = app.views.get(rid) else {
        f.render_widget(Paragraph::new("  opening room…").style(muted()), area);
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
        if total >= scroll + height + 2 && !need_sel && i > 0 {
            reached_top = false;
            break;
        }
    }
    if paginating && reached_top {
        blocks.push(TBlock {
            item: None,
            lines: vec![Line::from(Span::styled("  loading history…", muted()))],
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
            f.buffer_mut().set_style(rect, Style::default().bg(th::panel()));
        }
        if let Some(i) = b.item
            && b.selectable
        {
            app.hits.push((rect, Hit::TimelineItem(i)));
        }
        for (r, y) in &visible_rows {
            sl(f.buffer_mut(), area.x, *y, &b.lines[*r], area.width);
        }
        if selected {
            for y in rect.y..rect.y + rect.height {
                f.buffer_mut()[(area.x, y)].set_symbol("▌").set_fg(th::accent());
            }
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
        app.image_rects.push(r);
        app.images.render(&key, size, r, clip, f.buffer_mut(), crop);
    }
    // scroll thumb on the right frame line (the view is anchored at the bottom)
    if reached_top || total > height {
        let est_total = if reached_top { total } else { total.max(scroll + height * 2) };
        let top = est_total.saturating_sub(height).saturating_sub(scroll);
        border_thumb(f.buffer_mut(), area.x + area.width, area.y, area.height, est_total, top);
    }
}

/// A hint line: `key desc   key desc …` with keys in the accent colour.
fn hint_line(pairs: &[(&str, &str)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
    for (i, (k, d)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(k.to_string(), th::key()));
        spans.push(Span::styled(format!(" {d}"), th::hint()));
    }
    Line::from(spans)
}

fn draw_echo(f: &mut Frame, app: &mut App, area: Rect) {
    let buf = f.buffer_mut();
    if let Some(is) = &app.isearch {
        let label = is.label();
        let mut spans = vec![
            Span::styled(
                label.clone(),
                fg(if is.failing { th::bad() } else { th::accent() }).add_modifier(Modifier::BOLD),
            ),
            Span::styled(is.query().to_string(), th::text()),
        ];
        if is.loading {
            spans.push(Span::styled("   searching older messages…", muted()));
        } else if is.at_beginning {
            spans.push(Span::styled("   beginning of history", muted()));
        } else if is.query().is_empty() {
            let h = hint_line(&[("C-r", "older"), ("C-s", "newer"), ("RET", "select"), ("C-g", "cancel")]);
            spans.push(Span::raw("  "));
            spans.extend(h.spans);
        }
        let cx = area.x + (label.width() + is.query().width()) as u16;
        sl(buf, area.x, area.y, &Line::from(spans), area.width);
        f.set_cursor_position((cx.min(area.x + area.width - 1), area.y));
        return;
    }
    if let Some(p) = &app.prompt {
        let label = Span::styled(format!(" {}", p.label), fg(th::accent()).add_modifier(Modifier::BOLD));
        let lw = p.label.width() as u16 + 1;
        let avail = area.width.saturating_sub(lw + 1) as usize;
        let (lines, cur) = p.editor.layout(10_000);
        let text = lines.first().map(|l| l.0.clone()).unwrap_or_default();
        let skip = cur.0.saturating_sub(avail.saturating_sub(1));
        let shown: String = text.chars().skip(skip).collect();
        sl(buf, area.x, area.y, &Line::from(vec![label, Span::styled(trunc_w(&shown, avail), th::text())]), area.width);
        f.set_cursor_position((area.x + lw + (cur.0 - skip) as u16, area.y));
        // completions list above the prompt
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
                .min(area.width as usize - 6) as u16
                + 6;
            let r = Rect { x: area.x, y: area.y.saturating_sub(n as u16 + 2), width: w.max(24), height: n as u16 + 2 };
            f.render_widget(Clear, r);
            let title = match p.kind {
                PromptKind::Command => "Commands",
                PromptKind::React => "Reactions",
                PromptKind::Recover => "",
            };
            let block = popup_block(title);
            let inner = block.inner(r);
            f.render_widget(block, r);
            for (row, (i, c)) in p.completions.iter().enumerate().skip(start).take(n).enumerate() {
                let (a, b) = c.split_once('\t').unwrap_or((c.as_str(), ""));
                let selected = Some(i) == sel;
                let st = if selected { Style::default().bg(th::panel()) } else { Style::default() };
                let line = Line::from(vec![
                    Span::styled(
                        format!(" {a}"),
                        if selected { st.fg(th::accent()).add_modifier(Modifier::BOLD) } else { st },
                    ),
                    Span::styled(format!("  {b}"), st.fg(th::muted())),
                ]);
                let y = inner.y + row as u16;
                f.buffer_mut().set_style(Rect { x: inner.x, y, width: inner.width, height: 1 }, st);
                sl(f.buffer_mut(), inner.x, y, &line, inner.width);
            }
        }
        return;
    }
    if let Some(s) = &app.status {
        let st = if s.error { fg(th::bad()) } else { fg(th::good()) };
        ss(buf, area.x + 1, area.y, trunc_w(&s.text, area.width as usize - 2), st);
        return;
    }
    let pairs: &[(&str, &str)] = match app.focus {
        Focus::Composer => &[
            ("RET", "send"),
            ("M-RET", "newline"),
            ("↑", "messages"),
            ("TAB", "complete"),
            ("C-x b", "rooms"),
            ("M-x", "commands"),
            ("F1", "help"),
        ],
        Focus::Timeline => &[
            ("↑↓", "select"),
            ("r", "reply"),
            ("e", "edit"),
            ("t", "react"),
            ("RET", "open"),
            ("s", "save"),
            ("y", "copy"),
            ("d", "delete"),
            ("i", "details"),
            ("ESC", "back"),
        ],
        Focus::Rooms => &[("↑↓", "move"), ("RET", "open"), ("s", "search"), ("TAB", "next pane"), ("F1", "help")],
    };
    sl(buf, area.x, area.y, &hint_line(pairs), area.width);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn popup_block(title: &str) -> WBlock<'static> {
    let b = WBlock::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(fg(th::accent()));
    if title.is_empty() {
        b
    } else {
        b.title(Span::styled(format!(" {} ", clean(title)), fg(th::accent()).add_modifier(Modifier::BOLD)))
    }
}

fn button(buf: &mut Buffer, x: u16, y: u16, label: &str, st: Style) -> Rect {
    ss(buf, x, y, label, st);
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
  C-c C-t  t   react…            1-8          quick reactions (listed below)
  C-c C-o  ⏎   open attachment   C-c C-s  s   save attachment
  C-c C-d  d   delete            y / M-w      copy text      i  details
  C-c C-u      upload a file     C-c C-k      cancel reply/edit
  C-c C-v      verify session    C-c C-m      mark room read
  quick reactions 1-8:  {QUICK}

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
  drag → select text into the primary selection (X11 / Wayland)
  middle-click → paste the primary selection into the composer or prompt
  drag the divider to resize · F2 hands the mouse back to the terminal

COMMANDS (type /cmd in the composer or M-x cmd)
"#;

fn draw_popup(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(popup) = app.popup.as_ref() else { return };
    match popup {
        Popup::RoomSwitcher { editor, selected } => {
            let matches = app.switcher_matches(editor.text());
            let n = matches.len().min(14);
            let r = centered(area, 72, n as u16 + 4);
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
                    Span::styled(" › ", fg(th::accent()).add_modifier(Modifier::BOLD)),
                    Span::styled(editor.text().to_string(), th::text()),
                ]),
                inner.width,
            );
            f.set_cursor_position((inner.x + 3 + cur.0 as u16, inner.y));
            let rule = "─".repeat(inner.width as usize);
            ss(f.buffer_mut(), inner.x, inner.y + 1, &rule, fg(th::frame()));
            let selected = (*selected).min(matches.len().saturating_sub(1));
            let start = selected.saturating_sub(n.saturating_sub(1));
            for (row, &ri) in matches.iter().skip(start).take(n).enumerate() {
                let room = &app.rooms[ri];
                let y = inner.y + 2 + row as u16;
                let is_sel = start + row == selected;
                let st = if is_sel { Style::default().bg(th::panel()) } else { Style::default() };
                let rr = Rect { x: inner.x, y, width: inner.width, height: 1 };
                f.buffer_mut().set_style(rr, st);
                let name_st = if is_sel { st.fg(th::accent()).add_modifier(Modifier::BOLD) } else { st };
                let mut spans = vec![Span::styled(format!(" {:<30} ", trunc_w(&room.name, 30)), name_st)];
                if room.unread > 0 {
                    spans.push(Span::styled(format!("{:>3}  ", room.unread), st.fg(th::accent())));
                } else {
                    spans.push(Span::styled("     ", st));
                }
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                spans.push(Span::styled(
                    trunc_w(&room.preview, (inner.width as usize).saturating_sub(used + 1)),
                    st.fg(th::muted()),
                ));
                sl(f.buffer_mut(), inner.x, y, &Line::from(spans), inner.width);
                if is_sel {
                    f.buffer_mut()[(inner.x, y)].set_symbol("▌").set_fg(th::accent());
                }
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
            f.render_widget(popup_block(""), r);
            app.hits.push((r, Hit::PopupArea));
            for (i, it) in items.iter().enumerate() {
                let rr = Rect { x: r.x + 1, y: r.y + 1 + i as u16, width: w - 2, height: 1 };
                let st = if i == *selected {
                    Style::default().bg(th::panel()).fg(th::accent()).add_modifier(Modifier::BOLD)
                } else {
                    th::text()
                };
                f.buffer_mut().set_style(rr, st);
                ss(f.buffer_mut(), rr.x + 1, rr.y, &it.label, st);
                app.hits.push((rr, Hit::PopupItem(i)));
            }
        }
        Popup::Help { scroll } => {
            let r = centered(area, 90, area.height.saturating_sub(4));
            f.render_widget(Clear, r);
            let quick: Vec<String> = crate::app::QUICK_REACTIONS.iter().map(|r| clean(r)).collect();
            let mut text = HELP.replace("{QUICK}", &quick.join(" "));
            for (c, d) in crate::app::COMMANDS {
                text.push_str(&format!("  {c:<16} {d}\n"));
            }
            let lines: Vec<Line> = text
                .lines()
                .map(|l| {
                    if !l.starts_with(' ') && !l.is_empty() {
                        Line::from(Span::styled(clean(l), fg(th::accent()).add_modifier(Modifier::BOLD)))
                    } else {
                        Line::from(Span::styled(clean(l), th::text()))
                    }
                })
                .collect();
            app.hits.push((r, Hit::PopupArea));
            f.render_widget(
                Paragraph::new(lines)
                    .block(popup_block("Help").padding(ratatui::widgets::Padding::horizontal(1)))
                    .scroll((*scroll, 0)),
                r,
            );
            let hint = hint_line(&[("↑↓ PgUp PgDn", "scroll"), ("ESC", "close")]);
            let hw = hint.width() as u16 + 1;
            if hw + 4 < r.width {
                sl(f.buffer_mut(), r.x + r.width - hw - 2, r.y + r.height - 1, &hint, hw);
            }
        }
        Popup::Confirm { question, .. } => {
            let r = centered(area, (question.width() as u16 + 6).max(40), 6);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("Confirm"), r);
            app.hits.push((r, Hit::PopupArea));
            f.render_widget(
                Paragraph::new(question.clone()).wrap(Wrap { trim: true }),
                Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: 2 },
            );
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Yes  y ", th::pill_info());
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " No  n ", th::pill_off());
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::Info { title, text } => {
            let w = text.lines().map(|l| l.width()).max().unwrap_or(20) as u16 + 6;
            let h = text.lines().count() as u16 + 4;
            let r = centered(area, w.max(32), h);
            f.render_widget(Clear, r);
            app.hits.push((r, Hit::PopupArea));
            let mut lines: Vec<Line> = text.lines().map(|l| Line::from(format!(" {}", clean(l)))).collect();
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(" any key closes", muted())));
            f.render_widget(Paragraph::new(lines).block(popup_block(title)), r);
        }
        Popup::VerifyRequest { who, .. } => {
            let r = centered(area, 60, 7);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("Verification request"), r);
            app.hits.push((r, Hit::PopupArea));
            let t = format!("{who} wants to verify this session.\nAccept and compare the emoji?");
            f.render_widget(Paragraph::new(t), Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: 2 });
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Accept  y ", th::pill_ok());
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " Decline  n ", th::pill_off());
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::VerifyEmoji { emojis, decimals, .. } => {
            let r = centered(area, 86, 11);
            f.render_widget(Clear, r);
            f.render_widget(popup_block("Compare"), r);
            app.hits.push((r, Hit::PopupArea));
            let inner = Rect { x: r.x + 2, y: r.y + 1, width: r.width - 4, height: r.height - 2 };
            ss(
                f.buffer_mut(),
                inner.x,
                inner.y,
                "Confirm that the other device shows the same, in the same order:",
                th::text(),
            );
            if emojis.is_empty() {
                if let Some((a, b, c)) = decimals {
                    ss(f.buffer_mut(), inner.x + 2, inner.y + 2, format!("{a}  {b}  {c}"), th::bold());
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
                            muted(),
                        );
                    }
                    let d = trunc_w(desc, col_w as usize - 1);
                    let dst = if crate::icons::emoji() { muted() } else { th::bold() };
                    ss(f.buffer_mut(), x + (col_w.saturating_sub(d.width() as u16)) / 2, inner.y + 4, &d, dst);
                }
            }
            let by = inner.y + inner.height - 1;
            let a = button(f.buffer_mut(), inner.x, by, " They match  y ", th::pill_ok());
            let b = button(f.buffer_mut(), a.x + a.width + 2, by, " They differ  n ", th::pill_bad());
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((b, Hit::PopupItem(1)));
        }
        Popup::IncomingCall { who, video } => {
            let r = centered(area, 64, 7);
            f.render_widget(Clear, r);
            f.render_widget(popup_block(if *video { "Incoming video call" } else { "Incoming call" }), r);
            app.hits.push((r, Hit::PopupArea));
            let t = format!("{who} is calling you{}.", if *video { " with video" } else { "" });
            f.render_widget(
                Paragraph::new(clean(&t)).style(th::bold()),
                Rect { x: r.x + 2, y: r.y + 2, width: r.width - 4, height: 1 },
            );
            let by = r.y + r.height - 2;
            let a = button(f.buffer_mut(), r.x + 2, by, " Answer  a ", th::pill_ok());
            let v = button(f.buffer_mut(), a.x + a.width + 2, by, " With video  v ", th::pill_info());
            let d = button(f.buffer_mut(), v.x + v.width + 2, by, " Decline  d ", th::pill_bad());
            app.hits.push((a, Hit::PopupItem(0)));
            app.hits.push((v, Hit::PopupItem(1)));
            app.hits.push((d, Hit::PopupItem(2)));
        }
        Popup::VerifyWaiting { text } => {
            let r = centered(area, 70, text.lines().count() as u16 + 4);
            f.render_widget(Clear, r);
            app.hits.push((r, Hit::PopupArea));
            let mut lines: Vec<Line> = text.lines().map(|l| Line::from(format!(" {}", clean(l)))).collect();
            lines.push(Line::from(Span::styled(" ESC hides this", muted())));
            f.render_widget(Paragraph::new(lines).block(popup_block("Verification")), r);
        }
    }
}
