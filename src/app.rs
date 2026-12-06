//! Application state and input handling.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use matrix_sdk::{
    Client,
    encryption::verification::{SasVerification, VerificationRequest},
    ruma::{
        OwnedEventId, OwnedRoomId, OwnedUserId, RoomOrAliasId, UserId,
        api::client::receipt::create_receipt::v3::ReceiptType,
        events::room::{
            MediaSource,
            message::{MessageType, RoomMessageEventContent, RoomMessageEventContentWithoutRelation},
        },
    },
};
use matrix_sdk_ui::{
    Timeline,
    eyeball_im::Vector,
    timeline::{EventTimelineItem, TimelineEventItemId, TimelineItem, TimelineUniqueId},
};
use ratatui::layout::Rect;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{Config, Paths};
use crate::editor::{EditResult, Editor, KillRing};
use crate::images::ImageCache;
use crate::matrix::{
    self, AppEvent, MemberInfo, RoomEntry, RoomKind, SpaceChild, SpaceEntry, SyncStatus, UserHit, ViewKey,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Rooms,
    Timeline,
    Composer,
}

#[derive(Clone, Debug)]
pub enum ComposeMode {
    Normal,
    Reply { event_id: OwnedEventId, who: String, snippet: String },
    Edit { id: TimelineEventItemId, snippet: String },
}

pub struct RoomView {
    pub timeline: Arc<Timeline>,
    pub task: futures_util::future::AbortHandle,
    pub items: Vector<Arc<TimelineItem>>,
    /// Lines scrolled up from the bottom.
    pub scroll: usize,
    pub selected: Option<TimelineUniqueId>,
    pub ensure_visible: bool,
    pub paginating: bool,
    pub at_start: bool,
    pub last_read_sent: Option<OwnedEventId>,
}

impl Drop for RoomView {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RoomView {
    pub fn selected_index(&self) -> Option<usize> {
        let sel = self.selected.as_ref()?;
        self.items.iter().position(|i| i.unique_id() == sel)
    }
    pub fn event_indices(&self) -> Vec<usize> {
        self.items.iter().enumerate().filter(|(_, i)| i.as_event().is_some()).map(|(n, _)| n).collect()
    }
}

/// Text being selected with a mouse drag (screen cells, clipped to the
/// pane the drag started in).
#[derive(Clone, Debug)]
pub struct MouseSel {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
    pub clip: Rect,
    /// The pointer has moved since the button went down.
    pub moved: bool,
    /// Copy the selection to PRIMARY at the next draw.
    pub copy: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    Room(OwnedRoomId),
    RoomListArea,
    TimelineItem(usize),
    TimelineMedia(usize),
    TimelineArea,
    Composer,
    Divider,
    PopupItem(usize),
    PopupArea,
    InviteAccept,
    InviteDecline,
    CallMute,
    CallHangup,
    CallRoom,
    /// The conversation pane's title: opens the member list.
    Members,
    /// Our user ID in the top bar: opens the profile.
    Profile,
    /// The room list's title: opens the spaces.
    Spaces,
    /// "N pinned" in the conversation's title.
    Pinned,
    /// The title of the pinned messages: back to the room.
    PinnedBack,
    /// The title of an open thread: back to the room.
    ThreadBack,
}

#[derive(Clone, Debug)]
pub enum Action {
    Pin,
    EndPoll(OwnedEventId),
    Reply,
    Thread,
    Mention(OwnedUserId, String),
    CopyText(String, &'static str),
    Edit,
    React,
    QuickReact(String),
    Delete,
    Open,
    Save,
    Copy,
    Details,
    RoomOpen(OwnedRoomId),
    RoomRead(OwnedRoomId),
    RoomFavourite(OwnedRoomId),
    RoomLowPriority(OwnedRoomId),
    RoomLeave(OwnedRoomId),
    Command(String),
}

pub struct MenuItem {
    pub label: String,
    pub action: Action,
}

pub enum Popup {
    RoomSwitcher {
        editor: Editor,
        selected: usize,
    },
    /// The member list; row 0 is "Invite someone…", the members follow.
    Members {
        editor: Editor,
        selected: usize,
    },
    /// Find people in the user directory by name and invite them.
    Invite {
        editor: Editor,
        results: Vec<UserHit>,
        selected: usize,
        searching: bool,
        error: Option<String>,
    },
    /// Our profile: name and picture, to change.
    Profile {
        selected: usize,
    },
    /// Vote in a poll: its answers, then "End the poll" for its author.
    Poll {
        id: OwnedEventId,
        selected: usize,
        chosen: Vec<String>,
    },
    /// Choose the space whose rooms the room list shows; row 0 is "All rooms".
    Spaces {
        selected: usize,
    },
    /// The directory of a space: its rooms, joined or not.
    SpaceRooms {
        space: OwnedRoomId,
        name: String,
        rooms: Option<Vec<SpaceChild>>,
        selected: usize,
        error: Option<String>,
    },
    Menu {
        x: u16,
        y: u16,
        items: Vec<MenuItem>,
        selected: usize,
        target: Option<TimelineUniqueId>,
    },
    Help {
        scroll: u16,
    },
    Confirm {
        question: String,
        action: Action,
    },
    Info {
        title: String,
        text: String,
    },
    VerifyRequest {
        req: VerificationRequest,
        who: String,
    },
    VerifyEmoji {
        sas: SasVerification,
        emojis: Vec<(String, String)>,
        decimals: Option<(u16, u16, u16)>,
    },
    VerifyWaiting {
        text: String,
    },
    IncomingCall {
        who: String,
        video: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Command,
    React,
    Recover,
    /// A new display name.
    DisplayName,
    /// The file of a new profile picture (paths complete).
    Avatar,
}

/// The rows of the invite dialog: the directory's answer, led by what was
/// typed when it is a complete Matrix ID the directory did not list.
pub fn invite_candidates(text: &str, results: &[UserHit]) -> Vec<UserHit> {
    let mut v = Vec::new();
    if let Ok(uid) = UserId::parse(text.trim())
        && !results.iter().any(|r| r.user_id == uid)
    {
        v.push(UserHit { user_id: uid, name: None });
    }
    v.extend(results.iter().cloned());
    v
}

/// The media of a voice message (audio sent as voice), if `ev` is one.
pub fn voice_source(ev: &EventTimelineItem) -> Option<MediaSource> {
    match ev.content().as_message()?.msgtype() {
        MessageType::Audio(a) if a.voice.is_some() => Some(a.source.clone()),
        _ => None,
    }
}

/// Latitude and longitude of a `geo:` URI (`geo:48.2,16.37;u=35`).
pub fn parse_geo_uri(uri: &str) -> Option<(f64, f64)> {
    let rest = uri.strip_prefix("geo:")?;
    let coords = rest.split(';').next()?;
    let mut it = coords.split(',');
    let lat: f64 = it.next()?.trim().parse().ok()?;
    let lon: f64 = it.next()?.trim().parse().ok()?;
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then_some((lat, lon))
}

/// `48.2082, 16.3738 Stephansplatz`, `48.2082 16.3738` or
/// `geo:48.2082,16.3738 Stephansplatz`: latitude, longitude, description.
pub fn parse_location_arg(arg: &str) -> Option<(f64, f64, String)> {
    let arg = arg.trim();
    if arg.starts_with("geo:") {
        let (uri, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let (lat, lon) = parse_geo_uri(uri)?;
        return Some((lat, lon, rest.trim().to_string()));
    }
    let mut words = arg.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty());
    let lat: f64 = words.next()?.parse().ok()?;
    let lon: f64 = words.next()?.parse().ok()?;
    let desc = words.collect::<Vec<_>>().join(" ");
    parse_geo_uri(&format!("geo:{lat},{lon}")).map(|(a, b)| (a, b, desc))
}

/// The web map of a place.
pub fn map_url(lat: f64, lon: f64) -> String {
    format!("https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=17/{lat}/{lon}")
}

/// A user named in the composer by completing their name.
#[derive(Clone, Debug)]
pub struct Mention {
    pub name: String,
    pub user_id: OwnedUserId,
}

/// The message to send for `text`: Markdown, with each mention that is
/// still in the text turned into a link to the user (which clients show
/// as a pill) and listed in `m.mentions` (which notifies them). `@room`
/// mentions the whole room. `m.mentions` is always set, as the spec asks
/// of clients that support it, so a name typed by hand notifies no one.
pub fn message_content(text: &str, mentions: &[Mention]) -> RoomMessageEventContentWithoutRelation {
    use matrix_sdk::ruma::events::{Mentions, room::message::FormattedBody};
    let mut used: Vec<&Mention> = Vec::new();
    for m in mentions {
        if text.contains(&m.name) && !used.iter().any(|u| u.user_id == m.user_id) {
            used.push(m);
        }
    }
    // longest names first, so "Ann Lee" is linked before "Ann"
    used.sort_by_key(|m| std::cmp::Reverse(m.name.len()));
    let mut content = if used.is_empty() {
        RoomMessageEventContentWithoutRelation::text_markdown(text)
    } else {
        // link each name through placeholders, so a name inside another
        // name's link is not linked twice
        let mut linked = text.to_string();
        for (i, m) in used.iter().enumerate() {
            linked = linked.replace(&m.name, &format!("\u{1}{i}\u{2}"));
        }
        for (i, m) in used.iter().enumerate() {
            let escaped: String =
                m.name.chars().flat_map(|c| if c.is_ascii_punctuation() { vec!['\\', c] } else { vec![c] }).collect();
            linked =
                linked.replace(&format!("\u{1}{i}\u{2}"), &format!("[{escaped}](https://matrix.to/#/{})", m.user_id));
        }
        match FormattedBody::markdown(&linked) {
            Some(html) => RoomMessageEventContentWithoutRelation::text_html(text, html.body),
            None => RoomMessageEventContentWithoutRelation::text_markdown(text),
        }
    };
    let mut m = Mentions::with_user_ids(used.iter().map(|m| m.user_id.clone()));
    m.room = text.split(|c: char| !(c.is_alphanumeric() || c == '@')).any(|w| w == "@room");
    content.mentions = Some(m);
    content
}

pub struct Prompt {
    pub kind: PromptKind,
    pub label: String,
    pub editor: Editor,
    pub completions: Vec<String>,
    pub comp_index: Option<usize>,
}

pub struct Status {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub const COMMANDS: &[(&str, &str)] = &[
    ("help", "show key bindings and commands"),
    ("join", "<#alias:server|!id> — join a room"),
    ("leave", "leave the current room"),
    ("invite", "[name or @user:server] — find people by name and invite them"),
    ("dm", "<@user:server> — open or create a direct chat"),
    ("create", "<name> — create a new encrypted room"),
    ("topic", "<text> — set the room topic"),
    ("name", "<text> — rename the room"),
    ("upload", "<path> — send a file or image"),
    ("me", "<text> — send an emote"),
    ("plain", "<text> — send without markdown"),
    ("react", "<emoji> — react to the selected message"),
    ("reply", "reply to the selected message"),
    ("thread", "open the thread of the selected message, or start one"),
    ("members", "list the members of this room (C-c C-l)"),
    ("pin", "pin the selected message, or unpin it (P)"),
    ("poll", "<question> | <answer> | <answer> … — start a poll"),
    ("location", "<latitude>, <longitude> [description] — send a place"),
    ("pinned", "show the pinned messages of this room"),
    ("voice", "record a voice message (C-c C-a)"),
    ("profile", "your display name and picture"),
    ("nick", "<name> — change your display name"),
    ("avatar", "<path> — change your profile picture"),
    ("avatar-remove", "remove your profile picture"),
    ("spaces", "choose the space whose rooms are listed, or browse one (C-x s)"),
    ("edit", "edit the selected (or your last) message"),
    ("delete", "delete the selected message"),
    ("open", "open the selected attachment externally"),
    ("save", "download the selected attachment"),
    ("accept", "accept the invite for this room"),
    ("decline", "decline the invite for this room"),
    ("search", "search messages in this room (C-s / C-r)"),
    ("call", "start a voice call in this direct chat"),
    ("videocall", "start a video call in this direct chat"),
    ("hangup", "end / decline the current call"),
    ("answer", "accept the incoming call (answer video for video)"),
    ("mute", "mute / unmute the microphone during a call"),
    ("verify", "[@user] — verify this session (or a user) with emoji"),
    ("recover", "[recovery key] — unlock message history with your recovery key"),
    ("setup-recovery", "create a recovery key / key backup"),
    ("e2ee", "show encryption status of this session"),
    ("read", "mark the current room as read"),
    ("favourite", "toggle favourite for this room"),
    ("lowpriority", "toggle low priority for this room"),
    ("mouse", "toggle mouse support (F2)"),
    ("images", "toggle inline image previews"),
    ("avatars", "toggle avatars"),
    ("icons", "switch between text and emoji icons"),
    ("logout", "log out and delete local data"),
    ("quit", "exit iame (C-x C-c)"),
];

pub const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "🎉", "😮", "😢", "🙏", "👀"];

pub const REACTION_CHOICES: &[(&str, &str)] = &[
    ("👍", "thumbsup +1 yes"),
    ("👎", "thumbsdown -1 no"),
    ("❤️", "heart love"),
    ("😂", "joy laugh lol"),
    ("😄", "smile happy"),
    ("🎉", "tada party celebrate"),
    ("😮", "wow surprised"),
    ("😢", "cry sad"),
    ("🙏", "pray thanks please"),
    ("👀", "eyes look"),
    ("🔥", "fire lit"),
    ("✅", "check done ok"),
    ("❌", "x cross no"),
    ("🤔", "thinking hmm"),
    ("👏", "clap applause"),
    ("🚀", "rocket ship launch"),
    ("💯", "100 hundred"),
    ("😅", "sweat smile"),
    ("🙈", "see no evil monkey"),
    ("☕", "coffee"),
];

pub struct App {
    pub client: Client,
    pub cfg: Config,
    pub paths: Paths,
    pub tx: UnboundedSender<AppEvent>,
    pub me: OwnedUserId,
    /// The rooms shown in the room list: those of the selected space.
    pub rooms: Vec<RoomEntry>,
    /// Every joined and invited room.
    pub all_rooms: Vec<RoomEntry>,
    pub spaces: Vec<SpaceEntry>,
    /// The space whose rooms the room list shows; `None` shows all.
    pub space: Option<OwnedRoomId>,
    pub room_cursor: Option<OwnedRoomId>,
    pub room_scroll: usize,
    pub current: Option<OwnedRoomId>,
    pub views: HashMap<ViewKey, RoomView>,
    /// The thread of the current room shown in the conversation pane, if
    /// one is open (its root event).
    pub thread: Option<OwnedEventId>,
    /// The conversation pane shows the current room's pinned messages.
    pub pinned_view: bool,
    pub focus: Focus,
    pub composer: Editor,
    pub mode: ComposeMode,
    pub drafts: HashMap<ViewKey, (String, ComposeMode, Vec<Mention>)>,
    /// Joined members per room, for completion and the member list.
    pub members: HashMap<OwnedRoomId, Vec<MemberInfo>>,
    /// Names completed into the composer; each one still in the text when
    /// it is sent becomes a mention of that user.
    pub mentions: Vec<Mention>,
    /// Text of the replies of threads, by root (with the number of replies
    /// when fetched), so a search of the room finds what is in its threads.
    pub thread_texts: HashMap<OwnedEventId, (u32, Vec<(OwnedEventId, String)>)>,
    pub thread_texts_pending: std::collections::HashSet<OwnedEventId>,
    /// A message to select once it shows up in the current timeline (a
    /// search match inside a thread that is being opened).
    pub pending_select: Option<OwnedEventId>,
    /// Our display name and picture, once loaded.
    pub profile: Option<(Option<String>, Option<matrix_sdk::ruma::OwnedMxcUri>)>,
    /// The voice message playing, by event.
    pub playing: Option<(OwnedEventId, crate::voice::Player)>,
    /// A voice message being downloaded to be played.
    pub voice_loading: Option<OwnedEventId>,
    /// A voice message being recorded, and its loudness now (0 to 1).
    pub recorder: Option<crate::voice::Recorder>,
    pub rec_level: f32,
    /// Number of the latest user directory search; older answers are dropped.
    pub user_search_seq: u64,
    pub kill_ring: KillRing,
    pub history: Vec<String>,
    pub hist_pos: Option<usize>,
    pub hist_saved: String,
    pub prefix: Option<char>,
    pub popup: Option<Popup>,
    pub prompt: Option<Prompt>,
    pub status: Option<Status>,
    pub sync: SyncStatus,
    pub e2ee: String,
    pub typing: HashMap<OwnedRoomId, (Vec<String>, Instant)>,
    pub images: ImageCache,
    pub image_sources: HashMap<String, (MediaSource, Option<(u32, u32)>)>,
    pub hits: Vec<(Rect, Hit)>,
    pub mouse_enabled: bool,
    pub mouse_changed: bool,
    pub dragging_divider: bool,
    pub mouse_sel: Option<MouseSel>,
    /// Screen areas covered by pictures in the last frame (not text, so a
    /// mouse selection leaves them out).
    pub image_rects: Vec<Rect>,
    pub last_click: Option<(Instant, Hit)>,
    pub quit: bool,
    pub terminal_focused: bool,
    pub typing_sent: Option<Instant>,
    pub want_paginate: Option<ViewKey>,
    pub clear_screen: bool,
    pub composer_width: usize,
    pub room_list_width: u16,
    pub verified: Option<bool>,
    pub opening: Vec<ViewKey>,
    pub call: Option<crate::call::Call>,
    pub isearch: Option<crate::search::ISearch>,
    pub last_search: String,
}

fn is_ctrl(k: &KeyEvent, c: char) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char(c)
}
fn is_alt(k: &KeyEvent, c: char) -> bool {
    k.modifiers.contains(KeyModifiers::ALT) && k.code == KeyCode::Char(c)
}
fn is_plain(k: &KeyEvent) -> bool {
    !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Text content of a timeline event, if any.
pub fn item_body(ev: &EventTimelineItem) -> Option<String> {
    let msg = ev.content().as_message()?;
    Some(msg.body().to_string())
}

/// Media source & filename for an event with an attachment.
pub fn item_media(ev: &EventTimelineItem) -> Option<(MediaSource, String, MediaKind)> {
    let msg = ev.content().as_message()?;
    match msg.msgtype() {
        MessageType::Image(c) => Some((c.source.clone(), c.filename().to_string(), MediaKind::Image)),
        MessageType::Video(c) => Some((c.source.clone(), c.filename().to_string(), MediaKind::Video)),
        MessageType::Audio(c) => Some((c.source.clone(), c.filename().to_string(), MediaKind::Audio)),
        MessageType::File(c) => Some((c.source.clone(), c.filename().to_string(), MediaKind::File)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    File,
}

pub fn sender_name(ev: &EventTimelineItem) -> String {
    use matrix_sdk_ui::timeline::TimelineDetails;
    match ev.sender_profile() {
        TimelineDetails::Ready(p) => {
            p.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| ev.sender().localpart().to_string())
        }
        _ => ev.sender().localpart().to_string(),
    }
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Copy text to the system clipboard using OSC 52 (works in most modern
/// terminals, also over SSH), and also try wl-copy / xclip.
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    let seq = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
    for (prog, args) in [("wl-copy", vec![]), ("xclip", vec!["-selection", "clipboard"])] {
        if let Ok(mut child) = std::process::Command::new(prog)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            break;
        }
    }
}

fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Put text into the primary selection (what a middle-click pastes in
/// other X11 / Wayland programs). Tries wl-copy, xclip and xsel, and also
/// asks the terminal through OSC 52, which some terminals honour.
pub fn copy_to_primary(text: &str) {
    use std::io::Write;
    let seq = format!("\x1b]52;p;{}\x07", base64(text.as_bytes()));
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
    let mut tools: Vec<(&str, Vec<&str>)> =
        vec![("xclip", vec!["-selection", "primary", "-i"]), ("xsel", vec!["--primary", "--input"])];
    if on_wayland() {
        tools.insert(0, ("wl-copy", vec!["--primary"]));
    }
    for (prog, args) in tools {
        if let Ok(mut child) = std::process::Command::new(prog)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            // xclip / wl-copy keep running while they own the selection
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            break;
        }
    }
}

/// Read the primary selection in the background and deliver it as
/// [`AppEvent::PastePrimary`] (empty if no tool could read it).
fn request_primary(tx: UnboundedSender<AppEvent>) {
    tokio::task::spawn_blocking(move || {
        let mut tools: Vec<(&str, Vec<&str>)> =
            vec![("xclip", vec!["-selection", "primary", "-o"]), ("xsel", vec!["--primary", "--output"])];
        if on_wayland() {
            tools.insert(0, ("wl-paste", vec!["--primary", "--no-newline"]));
        }
        let mut text = String::new();
        for (prog, args) in tools {
            if let Ok(out) = std::process::Command::new(prog)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
            {
                if out.status.success() {
                    text = String::from_utf8_lossy(&out.stdout).into_owned();
                }
                break;
            }
        }
        let _ = tx.send(AppEvent::PastePrimary(text));
    });
}

pub fn fuzzy_score(needle: &str, hay: &str) -> Option<i64> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay_l = hay.to_lowercase();
    let needle_l = needle.to_lowercase();
    if let Some(pos) = hay_l.find(&needle_l) {
        return Some(1000 - pos as i64 * 2 - hay.len() as i64 / 4);
    }
    let mut score = 0i64;
    let mut it = hay_l.chars().enumerate();
    let mut last = None;
    for nc in needle_l.chars() {
        loop {
            let (i, hc) = it.next()?;
            if hc == nc {
                if let Some(l) = last
                    && i == l + 1
                {
                    score += 5;
                }
                last = Some(i);
                score += 1;
                break;
            }
        }
    }
    Some(score)
}

impl App {
    pub fn new(client: Client, cfg: Config, paths: Paths, tx: UnboundedSender<AppEvent>, images: ImageCache) -> Self {
        let me = client.user_id().expect("logged in").to_owned();
        let mut composer = Editor::new();
        composer.multiline = true;
        let mouse_enabled = cfg.mouse;
        let room_list_width = cfg.room_list_width;
        let saved_space = std::fs::read_to_string(paths.data_dir.join("space"))
            .ok()
            .and_then(|s| OwnedRoomId::try_from(s.trim()).ok());
        let history = std::fs::read_to_string(paths.data_dir.join("history"))
            .map(|s| s.lines().map(|l| l.replace("\\n", "\n")).collect())
            .unwrap_or_default();
        Self {
            client,
            cfg,
            paths,
            tx,
            me,
            rooms: Vec::new(),
            all_rooms: Vec::new(),
            spaces: Vec::new(),
            space: saved_space,
            room_cursor: None,
            room_scroll: 0,
            current: None,
            views: HashMap::new(),
            thread: None,
            pinned_view: false,
            focus: Focus::Composer,
            composer,
            mode: ComposeMode::Normal,
            drafts: HashMap::new(),
            members: HashMap::new(),
            mentions: Vec::new(),
            thread_texts: HashMap::new(),
            thread_texts_pending: Default::default(),
            pending_select: None,
            user_search_seq: 0,
            profile: None,
            playing: None,
            voice_loading: None,
            recorder: None,
            rec_level: 0.0,
            kill_ring: KillRing::default(),
            history,
            hist_pos: None,
            hist_saved: String::new(),
            prefix: None,
            popup: None,
            prompt: None,
            status: None,
            sync: SyncStatus::Connecting,
            e2ee: "unknown".into(),
            typing: HashMap::new(),
            images,
            image_sources: HashMap::new(),
            hits: Vec::new(),
            mouse_enabled,
            mouse_changed: false,
            dragging_divider: false,
            mouse_sel: None,
            image_rects: Vec::new(),
            last_click: None,
            quit: false,
            terminal_focused: true,
            typing_sent: None,
            want_paginate: None,
            clear_screen: false,
            composer_width: 40,
            room_list_width,
            verified: None,
            opening: Vec::new(),
            call: None,
            isearch: None,
            last_search: String::new(),
        }
    }

    pub fn info(&mut self, s: impl Into<String>) {
        self.status = Some(Status { text: s.into(), error: false, at: Instant::now() });
    }

    pub fn error(&mut self, s: impl Into<String>) {
        self.status = Some(Status { text: s.into(), error: true, at: Instant::now() });
    }

    fn save_history(&self) {
        let start = self.history.len().saturating_sub(500);
        let text: Vec<String> = self.history[start..].iter().map(|l| l.replace('\n', "\\n")).collect();
        let _ = std::fs::write(self.paths.data_dir.join("history"), text.join("\n"));
    }

    // ------------------------------------------------------------------
    // Matrix events

    pub fn on_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Rooms(rooms) => {
                self.all_rooms = rooms;
                self.apply_space_filter();
                if let Some(k) = self.current_key() {
                    self.ensure_timeline(&k);
                }
                if self.room_cursor.is_none() {
                    self.room_cursor = self.rooms.first().map(|r| r.id.clone());
                }
                if self.current.is_none() && !self.rooms.is_empty() {
                    let first =
                        self.rooms.iter().find(|r| r.kind != RoomKind::Invite).unwrap_or(&self.rooms[0]).id.clone();
                    self.open_room(first);
                }
            }
            AppEvent::SyncState(s) => self.sync = s,
            AppEvent::Spaces(spaces) => {
                self.spaces = spaces;
                self.apply_space_filter();
            }
            AppEvent::Profile(name, avatar) => self.profile = Some((name, avatar)),
            AppEvent::VoiceReady(id, path) => {
                if self.voice_loading.as_ref() == Some(&id) {
                    self.voice_loading = None;
                    self.playing = None;
                    match crate::voice::Player::start(&path, &self.cfg.audio_sink) {
                        Ok(p) => self.playing = Some((id, p)),
                        Err(e) => self.error(format!("Can't play the voice message: {e:#}")),
                    }
                }
            }
            AppEvent::SpaceRooms(space, r) => {
                if let Some(Popup::SpaceRooms { space: s, rooms, error, .. }) = self.popup.as_mut()
                    && *s == space
                {
                    match r {
                        Ok(v) => *rooms = Some(v),
                        Err(e) => *error = Some(e),
                    }
                }
            }
            AppEvent::Members(rid, members) => {
                self.members.insert(rid, members);
            }
            AppEvent::UserSearch(seq, r) => {
                if seq == self.user_search_seq
                    && let Some(Popup::Invite { results, selected, searching, error, .. }) = self.popup.as_mut()
                {
                    *searching = false;
                    match r {
                        Ok(found) => {
                            *results = found;
                            *error = None;
                        }
                        Err(e) => {
                            results.clear();
                            *error = Some(e);
                        }
                    }
                    *selected = 0;
                }
            }
            AppEvent::ThreadTexts(root, count, texts) => {
                self.thread_texts_pending.remove(&root);
                self.thread_texts.insert(root, (count, texts));
                // a search that found nothing may find it in this thread
                if self.isearch.as_ref().map(|s| s.failing).unwrap_or(false) {
                    self.isearch_step(true);
                }
            }
            AppEvent::TimelineReady(rid, tl, items, task) => {
                if self.views.contains_key(&rid) {
                    task.abort();
                    return;
                }
                self.opening.retain(|r| r != &rid);
                let view = RoomView {
                    timeline: tl.clone(),
                    task,
                    items,
                    scroll: 0,
                    selected: None,
                    ensure_visible: false,
                    // the pinned messages come whole; there is no history to page
                    paginating: !rid.pinned,
                    at_start: rid.pinned,
                    last_read_sent: None,
                };
                self.views.insert(rid.clone(), view);
                // load member profiles (names, avatars) for the senders
                {
                    let tl = tl.clone();
                    tokio::spawn(async move { tl.fetch_members().await });
                }
                if !rid.pinned {
                    matrix::paginate(tl, rid, 40, self.tx.clone());
                }
                self.try_pending_select();
            }
            AppEvent::TimelineDiff(rid, diffs) => {
                if let Some(v) = self.views.get_mut(&rid) {
                    // Any change may come with a gap in the history (e.g. after a
                    // burst of messages), so "everything loaded" is only trusted
                    // until the next change; the SDK answers instantly if it is
                    // really at the start.
                    if !diffs.is_empty() && !rid.pinned {
                        v.at_start = false;
                    }
                    for d in diffs {
                        d.apply(&mut v.items);
                    }
                    if self.current_key().as_ref() == Some(&rid) {
                        self.isearch_on_more(false);
                        self.try_pending_select();
                    }
                }
            }
            AppEvent::PaginationDone(rid, at_start) => {
                if let Some(v) = self.views.get_mut(&rid) {
                    v.paginating = false;
                    v.at_start = at_start;
                }
                if self.current_key().as_ref() == Some(&rid) {
                    self.isearch_on_more(at_start);
                    self.try_pending_select();
                }
            }
            AppEvent::Image(key, img) => self.images.insert(key, img),
            AppEvent::PastePrimary(text) => {
                let text = if text.is_empty() { self.kill_ring.top().cloned().unwrap_or_default() } else { text };
                if text.is_empty() {
                    return;
                }
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                if let Some(p) = self.prompt.as_mut() {
                    p.editor.insert_str(&text.replace('\n', " "));
                } else if let Some(
                    Popup::RoomSwitcher { editor, .. } | Popup::Members { editor, .. } | Popup::Invite { editor, .. },
                ) = self.popup.as_mut()
                {
                    editor.insert_str(&text.replace('\n', " "));
                } else if self.popup.is_none() && self.current.is_some() {
                    self.focus = Focus::Composer;
                    self.composer.insert_str(&text);
                }
            }
            AppEvent::Status(s) => {
                tracing::info!("status: {s}");
                self.info(s)
            }
            AppEvent::Error(s) => {
                tracing::warn!("error: {s}");
                self.error(s)
            }
            AppEvent::Typing(rid, names) => {
                self.typing.insert(rid, (names, Instant::now()));
            }
            AppEvent::VerificationRequest(req) => {
                let who = if req.is_self_verification() {
                    "another of your sessions".to_string()
                } else {
                    req.other_user_id().to_string()
                };
                if req.we_started() {
                    return;
                }
                self.popup = Some(Popup::VerifyRequest { req, who });
            }
            AppEvent::SasEmojis(sas, emojis, decimals) => {
                self.popup = Some(Popup::VerifyEmoji { sas, emojis, decimals });
            }
            AppEvent::VerificationDone(msg) => {
                self.popup = Some(Popup::Info { title: "Verified".into(), text: msg.clone() });
                self.info(msg);
                self.refresh_verified();
            }
            AppEvent::VerificationCancelled(reason) => {
                if matches!(
                    self.popup,
                    Some(Popup::VerifyEmoji { .. } | Popup::VerifyRequest { .. } | Popup::VerifyWaiting { .. })
                ) {
                    self.popup = None;
                }
                self.error(format!("Verification cancelled: {reason}"));
            }
            AppEvent::E2eeState(s) => {
                self.e2ee = s;
                self.refresh_verified();
            }
            AppEvent::Verified(v) => self.verified = Some(v),
            AppEvent::Info(title, text) => self.popup = Some(Popup::Info { title, text }),
            AppEvent::RecoveryKey(key) => {
                self.popup = Some(Popup::Info {
                    title: "Your recovery key".into(),
                    text: format!(
                        "Store this key somewhere safe (password manager).\nYou need it to read encrypted history on new devices:\n\n{key}\n\nIt was also copied to the clipboard."
                    ),
                });
                copy_to_clipboard(&key);
            }
            AppEvent::OpenRoom(rid) => self.open_room(rid),
            AppEvent::CallSignal(sig) => self.on_call_signal(sig),
            AppEvent::CallMedia(id, ev) => self.on_call_media(id, ev),
            AppEvent::CallReady(id, peer, ice) => self.on_call_ready(id, peer, ice),
            AppEvent::LoggedOut => self.quit = true,
        }
    }

    pub fn refresh_verified(&self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Ok(Some(dev)) = client.encryption().get_own_device().await {
                let v = dev.is_cross_signed_by_owner();
                let _ = tx.send(AppEvent::Verified(v));
            }
        });
    }

    /// Whether something moves on screen (a voice message playing or being
    /// recorded), so frames are wanted more often than the clock needs.
    pub fn animating(&self) -> bool {
        self.playing.is_some() || self.recorder.is_some() || self.voice_loading.is_some()
    }

    /// The frequent tick while [`Self::animating`]: notice the end of a
    /// voice message, read the recording level.
    pub fn tick_media(&mut self) {
        if let Some((_, p)) = self.playing.as_mut() {
            match p.finished() {
                Ok(false) => {}
                Ok(true) => self.playing = None,
                Err(e) => {
                    self.playing = None;
                    self.error(format!("Playing failed: {e}"));
                }
            }
        }
        if let Some(r) = self.recorder.as_mut() {
            match r.poll() {
                Ok(level) => self.rec_level = level,
                Err(e) => {
                    if let Some(r) = self.recorder.take() {
                        r.cancel();
                    }
                    self.error(format!("Recording failed: {e}"));
                }
            }
        }
    }

    /// Play the selected voice message, or pause / resume it if it is the
    /// one playing. False if the selected message is not a voice message.
    fn toggle_voice(&mut self) -> bool {
        // without GStreamer, voice messages open in the audio player
        if !cfg!(feature = "voice") {
            return false;
        }
        let Some(ev) = self.selected_event() else { return false };
        let Some(source) = voice_source(&ev) else { return false };
        let Some(id) = ev.event_id().map(|e| e.to_owned()) else { return false };
        if let Some((pid, p)) = self.playing.as_mut()
            && *pid == id
        {
            p.toggle_pause();
            return true;
        }
        self.playing = None;
        let name: String = id.as_str().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let path = self.paths.cache_dir.join("voice").join(format!("{name}.ogg"));
        self.voice_loading = Some(id.clone());
        matrix::fetch_voice(self.client.clone(), id, source, path, self.tx.clone());
        true
    }

    /// Seek the selected voice message if it is playing; false otherwise.
    fn seek_voice(&mut self, secs: i64) -> bool {
        let sel = self.selected_event().and_then(|e| e.event_id().map(|i| i.to_owned()));
        match self.playing.as_ref() {
            Some((id, p)) if Some(id) == sel.as_ref() => {
                p.seek_by(secs);
                true
            }
            _ => false,
        }
    }

    /// Start recording a voice message from the `audio_source` setting.
    fn start_recording(&mut self) {
        if self.recorder.is_some() {
            return;
        }
        if self.pinned_view || self.view().is_none() {
            return self.error("Open a room (or a thread) to record a voice message in");
        }
        let dir = self.paths.cache_dir.join("voice");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("recording-{}.ogg", chrono::Local::now().format("%Y%m%d-%H%M%S")));
        match crate::voice::Recorder::start(&self.cfg.audio_source, &path) {
            Ok(r) => {
                self.playing = None;
                self.recorder = Some(r);
                self.rec_level = 0.0;
                self.focus = Focus::Composer;
            }
            Err(e) => self.error(format!("Can't record: {e:#}")),
        }
    }

    /// Stop recording, and send the voice message or throw it away.
    fn finish_recording(&mut self, send: bool) {
        let Some(r) = self.recorder.take() else { return };
        if !send {
            r.cancel();
            return self.info("Voice message discarded");
        }
        if r.elapsed() < Duration::from_millis(700) {
            r.cancel();
            return self.error("Too short to send · hold on a little longer");
        }
        let Some(tl) = self.view().map(|v| v.timeline.clone()) else {
            r.cancel();
            return;
        };
        match r.stop() {
            Ok((path, duration, waveform)) => {
                self.info("Sending the voice message…");
                matrix::send_voice(tl, path, duration, waveform, self.tx.clone());
            }
            Err(e) => self.error(format!("Recording failed: {e:#}")),
        }
    }

    pub fn tick(&mut self) {
        // expire typing notices
        self.typing.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(30));
        // stop typing after inactivity
        if let Some(t) = self.typing_sent
            && t.elapsed() > Duration::from_secs(5)
        {
            self.send_typing(false);
        }
        if let Some(s) = &self.status {
            let ttl = if s.error { 10 } else { 5 };
            if s.at.elapsed() > Duration::from_secs(ttl) {
                self.status = None;
            }
        }
        self.maybe_mark_read();
        self.call_tick();
    }

    fn maybe_mark_read(&mut self) {
        if !self.cfg.send_read_receipts || !self.terminal_focused {
            return;
        }
        let Some(key) = self.current_key() else { return };
        let rid = key.room.clone();
        let Some(v) = self.views.get_mut(&key) else { return };
        if v.scroll != 0 {
            return;
        }
        let latest = v.items.iter().rev().find_map(|i| i.as_event().and_then(|e| e.event_id().map(|x| x.to_owned())));
        if latest.is_some() && latest != v.last_read_sent {
            v.last_read_sent = latest;
            let tl = v.timeline.clone();
            let has_unread = self.all_rooms.iter().any(|r| r.id == rid && (r.unread > 0 || r.marked_unread));
            tokio::spawn(async move {
                let _ = tl.mark_as_read(ReceiptType::Read).await;
                if has_unread {
                    let _ = tl.room().set_unread_flag(false).await;
                }
            });
        }
    }

    fn send_typing(&mut self, typing: bool) {
        if !self.cfg.send_typing {
            return;
        }
        let Some(room) = self.current.as_ref().and_then(|r| self.client.get_room(r)) else { return };
        if typing {
            if let Some(t) = self.typing_sent
                && t.elapsed() < Duration::from_secs(3)
            {
                return;
            }
            self.typing_sent = Some(Instant::now());
        } else {
            if self.typing_sent.is_none() {
                return;
            }
            self.typing_sent = None;
        }
        tokio::spawn(async move {
            let _ = room.typing_notice(typing).await;
        });
    }

    // ------------------------------------------------------------------
    // Rooms

    /// Show the rooms of the selected space in the room list.
    pub fn apply_space_filter(&mut self) {
        // a space that is gone (left, or not ours any more) shows all again;
        // before the spaces are known, everything is shown
        if let Some(s) = &self.space
            && !self.spaces.is_empty()
            && !self.spaces.iter().any(|e| &e.id == s)
        {
            self.space = None;
        }
        let set = self.space.as_ref().and_then(|s| self.spaces.iter().find(|e| &e.id == s)).map(|e| &e.rooms);
        self.rooms = match set {
            Some(set) => self.all_rooms.iter().filter(|r| set.contains(&r.id)).cloned().collect(),
            None => self.all_rooms.clone(),
        };
        if self.room_cursor.as_ref().map(|c| self.room_index(c).is_none()).unwrap_or(true) {
            self.room_cursor = self.rooms.first().map(|r| r.id.clone());
        }
    }

    /// Show the rooms of `space` (all rooms for `None`) in the room list.
    pub fn select_space(&mut self, space: Option<OwnedRoomId>) {
        self.space = space;
        let file = self.paths.data_dir.join("space");
        match &self.space {
            Some(s) => {
                let _ = std::fs::write(file, s.as_str());
            }
            None => {
                let _ = std::fs::remove_file(file);
            }
        }
        self.apply_space_filter();
        self.room_scroll = 0;
        let name = self.space_name();
        self.info(format!("Showing {name}"));
    }

    /// What the room list shows: the space's name, or "all rooms".
    pub fn space_name(&self) -> String {
        self.space
            .as_ref()
            .and_then(|s| self.spaces.iter().find(|e| &e.id == s))
            .map(|e| e.name.clone())
            .unwrap_or_else(|| "all rooms".into())
    }

    /// The previous or next space, "all rooms" being before the first.
    fn cycle_space(&mut self, delta: i64) {
        let mut ids: Vec<Option<OwnedRoomId>> = vec![None];
        ids.extend(self.spaces.iter().map(|s| Some(s.id.clone())));
        let cur = ids.iter().position(|i| *i == self.space).unwrap_or(0) as i64;
        let n = ids.len() as i64;
        let next = ((cur + delta) % n + n) % n;
        self.select_space(ids[next as usize].clone());
    }

    /// Unread messages and mentions in the rooms of `space` (all for `None`).
    pub fn space_unread(&self, space: Option<&SpaceEntry>) -> (u64, u64) {
        self.all_rooms
            .iter()
            .filter(|r| space.map(|s| s.rooms.contains(&r.id)).unwrap_or(true))
            .fold((0, 0), |(u, h), r| (u + r.unread, h + r.highlight))
    }

    fn open_spaces(&mut self) {
        let selected =
            self.space.as_ref().and_then(|s| self.spaces.iter().position(|e| &e.id == s)).map(|i| i + 1).unwrap_or(0);
        self.popup = Some(Popup::Spaces { selected });
    }

    /// Show the directory of `space`: its rooms, to open or join.
    pub fn browse_space(&mut self, space: OwnedRoomId, name: String) {
        matrix::load_space_rooms(self.client.clone(), space.clone(), self.tx.clone());
        self.popup = Some(Popup::SpaceRooms { space, name, rooms: None, selected: 0, error: None });
    }

    fn space_child_chosen(&mut self, c: SpaceChild) {
        if c.is_space {
            return self.browse_space(c.id, c.name);
        }
        if c.joined || self.all_rooms.iter().any(|r| r.id == c.id) {
            self.open_room(c.id);
            self.focus = Focus::Composer;
            return;
        }
        let (client, tx) = (self.client.clone(), self.tx.clone());
        self.info(format!("Joining {}…", c.name));
        tokio::spawn(async move {
            let target: &matrix_sdk::ruma::RoomOrAliasId = (&*c.id).into();
            match client.join_room_by_id_or_alias(target, &c.via).await {
                Ok(room) => {
                    let _ = tx.send(AppEvent::Status(format!("Joined {}", c.name)));
                    let _ = tx.send(AppEvent::OpenRoom(room.room_id().to_owned()));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!("Could not join {}: {e}", c.name)));
                }
            }
        });
    }

    pub fn room_index(&self, id: &OwnedRoomId) -> Option<usize> {
        self.rooms.iter().position(|r| &r.id == id)
    }

    pub fn current_entry(&self) -> Option<&RoomEntry> {
        let c = self.current.as_ref()?;
        self.all_rooms.iter().find(|r| &r.id == c)
    }

    pub fn open_room(&mut self, rid: OwnedRoomId) {
        if self.current.as_ref() != Some(&rid) {
            self.isearch = None;
            self.pending_select = None;
        }
        self.room_cursor = Some(rid.clone());
        if self.current.as_ref() != Some(&rid) {
            // save draft, move the read marker of the room we leave
            let cur_key = self.current_key();
            self.current = None;
            self.thread = None;
            self.pinned_view = false;
            if let Some(cur) = cur_key {
                if self.cfg.send_read_receipts
                    && let Some(v) = self.views.get(&cur)
                    && v.scroll == 0
                {
                    let tl = v.timeline.clone();
                    tokio::spawn(async move {
                        let _ = tl.mark_as_read(ReceiptType::FullyRead).await;
                    });
                }
                if cur.thread.is_some() || cur.pinned {
                    self.views.remove(&cur);
                }
                self.stash_draft(ViewKey { pinned: false, ..cur });
            }
            self.restore_draft(&ViewKey::room(rid.clone()));
            self.current = Some(rid.clone());
            self.hist_pos = None;
            let is_invite = self.all_rooms.iter().any(|r| r.id == rid && r.kind == RoomKind::Invite);
            if is_invite {
                self.focus = Focus::Timeline;
            } else if self.focus == Focus::Timeline {
                self.focus = Focus::Composer;
            }
        }
        if let Some(k) = self.current_key() {
            self.ensure_timeline(&k);
        }
    }

    /// The timeline shown in the conversation pane.
    pub fn current_key(&self) -> Option<ViewKey> {
        Some(ViewKey { room: self.current.clone()?, thread: self.thread.clone(), pinned: self.pinned_view })
    }

    /// Show the thread starting at `root` in the conversation pane. The
    /// composer keeps a draft per timeline, so the room's draft waits
    /// while the thread is open.
    pub fn open_thread(&mut self, root: OwnedEventId) {
        self.close_pinned();
        let Some(cur) = self.current_key() else { return };
        if cur.thread.as_ref() == Some(&root) {
            return;
        }
        self.isearch = None;
        self.stash_draft(cur);
        self.thread = Some(root);
        let key = self.current_key().unwrap();
        self.restore_draft(&key);
        self.focus = Focus::Composer;
        self.ensure_timeline(&key);
        self.info("Thread opened · Esc returns to the room");
    }

    /// Back from a thread to the room's main timeline.
    pub fn close_thread(&mut self) {
        self.pending_select = None;
        let Some(cur) = self.current_key() else { return };
        if cur.thread.is_none() {
            return;
        }
        self.isearch = None;
        self.stash_draft(cur.clone());
        self.thread = None;
        // the thread's timeline is not kept: it is cheap to build again and
        // would otherwise keep listening in the background
        self.views.remove(&cur);
        let key = self.current_key().unwrap();
        self.restore_draft(&key);
        // select the thread root again, where the reader came from
        if let Some(v) = self.views.get_mut(&key)
            && let Some(root) = cur.thread.as_ref()
            && let Some(it) = v.items.iter().find(|i| i.as_event().and_then(|e| e.event_id()) == Some(root.as_ref()))
        {
            v.selected = Some(it.unique_id().clone());
            v.ensure_visible = true;
            self.focus = Focus::Timeline;
        }
    }

    /// Select [`Self::pending_select`] if it has arrived in the current
    /// timeline, or load older history to look for it.
    pub fn try_pending_select(&mut self) {
        let Some(target) = self.pending_select.clone() else { return };
        let key = self.current_key();
        let Some(v) = self.view_mut() else { return };
        if let Some(it) = v.items.iter().find(|i| i.as_event().and_then(|e| e.event_id()) == Some(target.as_ref())) {
            v.selected = Some(it.unique_id().clone());
            v.ensure_visible = true;
            self.pending_select = None;
            self.focus = Focus::Timeline;
        } else if !v.paginating && !v.at_start {
            // not loaded yet (the items of a pagination can arrive after
            // it reports being done, so it stays pending until then)
            self.want_paginate = key;
        }
    }

    /// Show the pinned messages of the current room. The composer is kept
    /// for the room: the pinned messages can be read, not answered, here.
    pub fn open_pinned(&mut self) {
        if self.pinned_view || self.current.is_none() {
            return;
        }
        self.close_thread();
        self.isearch = None;
        self.pinned_view = true;
        self.focus = Focus::Timeline;
        if let Some(key) = self.current_key() {
            self.ensure_timeline(&key);
        }
        self.info("Pinned messages · Enter shows one in the room · Esc returns to the room");
    }

    pub fn close_pinned(&mut self) {
        if !self.pinned_view {
            return;
        }
        if let Some(cur) = self.current_key() {
            self.views.remove(&cur);
        }
        self.pinned_view = false;
        self.isearch = None;
        self.focus = Focus::Composer;
    }

    /// From the pinned messages, show the selected one where it was sent:
    /// in the room, or in its thread.
    fn jump_from_pinned(&mut self) {
        let Some(ev) = self.selected_event() else { return };
        let Some(id) = ev.event_id().map(|e| e.to_owned()) else { return };
        let thread = ev.content().thread_root();
        self.close_pinned();
        if let Some(root) = thread {
            self.open_thread(root);
        }
        self.pending_select = Some(id);
        self.try_pending_select();
    }

    /// The results of the poll `id` in the current timeline, and whether it
    /// is ours.
    pub fn poll_results(&self, id: &OwnedEventId) -> Option<(matrix_sdk_ui::timeline::PollResult, bool)> {
        use matrix_sdk_ui::timeline::{MsgLikeKind, TimelineItemContent};
        // the room's own timeline first: it has the votes (a pinned view
        // holds the poll alone)
        let room = self.current.clone().map(ViewKey::room);
        let ev = [room.and_then(|k| self.views.get(&k)), self.view()]
            .into_iter()
            .flatten()
            .find_map(|v| v.items.iter().filter_map(|i| i.as_event()).find(|e| e.event_id() == Some(id.as_ref())))?;
        match ev.content() {
            TimelineItemContent::MsgLike(ml) => match &ml.kind {
                MsgLikeKind::Poll(p) => Some((p.results(), ev.is_own())),
                _ => None,
            },
            _ => None,
        }
    }

    /// The actions of the profile dialog, in order.
    pub fn profile_actions(&self) -> Vec<(&'static str, &'static str)> {
        let has_picture = self.profile.as_ref().is_some_and(|p| p.1.is_some());
        let mut v = vec![("name", "Change your display name"), ("picture", "Change your picture")];
        if has_picture {
            v.push(("remove", "Remove your picture"));
        }
        v
    }

    fn open_profile(&mut self) {
        matrix::load_profile(self.client.clone(), self.tx.clone());
        self.popup = Some(Popup::Profile { selected: 0 });
    }

    fn profile_action(&mut self, action: &str) {
        match action {
            "name" => {
                let current = self.profile.as_ref().and_then(|p| p.0.clone()).unwrap_or_default();
                self.open_prompt(PromptKind::DisplayName, "Display name: ", &current);
            }
            "picture" => self.open_prompt(PromptKind::Avatar, "Picture: ", "~/"),
            "remove" => {
                self.popup = Some(Popup::Confirm {
                    question: "Remove your profile picture?".into(),
                    action: Action::Command("avatar-remove".into()),
                });
            }
            _ => {}
        }
    }

    /// Open the vote dialog of the selected message, if it is a poll.
    fn open_poll(&mut self) -> bool {
        let Some(id) = self.selected_event().and_then(|e| e.event_id().map(|i| i.to_owned())) else { return false };
        let Some((r, _)) = self.poll_results(&id) else { return false };
        let chosen: Vec<String> = r
            .answers
            .iter()
            .filter(|a| r.votes.get(&a.id).map(|v| v.contains(&self.me)).unwrap_or(false))
            .map(|a| a.id.clone())
            .collect();
        let selected = r.answers.iter().position(|a| chosen.contains(&a.id)).unwrap_or(0);
        self.popup = Some(Popup::Poll { id, selected, chosen });
        true
    }

    fn vote(&mut self, id: OwnedEventId, answers: Vec<String>) {
        use matrix_sdk::ruma::events::poll::unstable_response::UnstablePollResponseEventContent;
        self.send_event(UnstablePollResponseEventContent::new(answers, id).into(), "Voted");
    }

    /// Send `content` in the current timeline, and say `done` once sent.
    fn send_event(&mut self, content: matrix_sdk::ruma::events::AnyMessageLikeEventContent, done: &'static str) {
        let Some(tl) = self.view().map(|v| v.timeline.clone()) else { return };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            match tl.send(content).await {
                Ok(_) => {
                    let _ = tx.send(AppEvent::Status(done.into()));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!("Sending failed: {e}")));
                }
            }
        });
    }

    /// `/poll Question | Answer | Answer …`: an open poll, results shown
    /// to whoever has voted.
    fn cmd_poll(&mut self, arg: &str) {
        use matrix_sdk::ruma::events::poll::{
            start::PollKind,
            unstable_start::{
                NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollStartContentBlock,
                UnstablePollStartEventContent,
            },
        };
        let parts: Vec<&str> = arg.split('|').map(str::trim).filter(|s| !s.is_empty()).collect();
        if parts.len() < 3 || parts.len() > 21 {
            return self.error("Usage: poll Question? | Answer | Answer … (2 to 20 answers)");
        }
        let answers: Vec<UnstablePollAnswer> =
            parts[1..].iter().enumerate().map(|(i, a)| UnstablePollAnswer::new(format!("a{}", i + 1), *a)).collect();
        let Ok(answers) = answers.try_into() else { return self.error("Those answers can't make a poll") };
        let mut block = UnstablePollStartContentBlock::new(parts[0], answers);
        block.kind = PollKind::Disclosed;
        let fallback = std::iter::once(parts[0].to_string())
            .chain(parts[1..].iter().enumerate().map(|(i, a)| format!("{}. {a}", i + 1)))
            .collect::<Vec<_>>()
            .join("\n");
        let content = UnstablePollStartEventContent::New(NewUnstablePollStartEventContent::plain_text(fallback, block));
        self.send_event(content.into(), "Poll sent");
    }

    /// Pin the selected message, or unpin it if it is pinned.
    fn cmd_pin(&mut self) {
        let Some(ev) = self.selected_event() else {
            return self.error("Select a message first (Up), then P pins it");
        };
        let Some(id) = ev.event_id().map(|e| e.to_owned()) else {
            return self.error("This message hasn't been sent yet");
        };
        let Some(room) = self.current.as_ref().and_then(|r| self.client.get_room(r)) else { return };
        let pinned = self.current_entry().map(|e| e.pinned.contains(&id)).unwrap_or(false);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let r = if pinned { room.unpin_event(&id).await } else { room.pin_event(&id).await };
            let msg = match r {
                Ok(_) if pinned => AppEvent::Status("Unpinned the message".into()),
                Ok(_) => AppEvent::Status("Pinned the message".into()),
                Err(e) => AppEvent::Error(format!("Could not change the pinned messages: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn stash_draft(&mut self, key: ViewKey) {
        let text = self.composer.take();
        let mode = std::mem::replace(&mut self.mode, ComposeMode::Normal);
        let mentions = std::mem::take(&mut self.mentions);
        self.send_typing(false);
        if !text.is_empty() || !matches!(mode, ComposeMode::Normal) {
            self.drafts.insert(key, (text, mode, mentions));
        }
    }

    fn restore_draft(&mut self, key: &ViewKey) {
        if let Some((text, mode, mentions)) = self.drafts.remove(key) {
            self.composer.set_text(&text);
            self.mode = mode;
            self.mentions = mentions;
        }
    }

    /// Start building a timeline of a joined room if not done yet.
    pub fn ensure_timeline(&mut self, key: &ViewKey) {
        if self.views.contains_key(key) || self.opening.contains(key) {
            return;
        }
        if self.all_rooms.iter().any(|r| r.id == key.room && r.kind == RoomKind::Invite) {
            return;
        }
        let Some(room) = self.client.get_room(&key.room) else { return };
        if room.state() != matrix_sdk::RoomState::Joined {
            return;
        }
        let tx = self.tx.clone();
        if key.thread.is_none() && !self.members.contains_key(&key.room) {
            matrix::load_members(self.client.clone(), room.clone(), false, tx.clone());
        }
        self.opening.push(key.clone());
        let key = key.clone();
        tokio::spawn(async move {
            if let Err(e) = matrix::open_timeline(room, key, tx.clone()).await {
                let _ = tx.send(AppEvent::Error(format!("Could not open room: {e}")));
            }
        });
    }

    fn move_room(&mut self, delta: i64) {
        if self.rooms.is_empty() {
            return;
        }
        let cur = self.current.as_ref().and_then(|c| self.room_index(c)).unwrap_or(0) as i64;
        let n = self.rooms.len() as i64;
        let next = ((cur + delta) % n + n) % n;
        let id = self.rooms[next as usize].id.clone();
        self.open_room(id);
    }

    fn move_room_cursor(&mut self, delta: i64) {
        if self.rooms.is_empty() {
            return;
        }
        let cur = self.room_cursor.as_ref().and_then(|c| self.room_index(c)).unwrap_or(0) as i64;
        let next = (cur + delta).clamp(0, self.rooms.len() as i64 - 1);
        self.room_cursor = Some(self.rooms[next as usize].id.clone());
    }

    pub fn view(&self) -> Option<&RoomView> {
        self.views.get(&self.current_key()?)
    }

    pub fn view_mut(&mut self) -> Option<&mut RoomView> {
        let c = self.current_key()?;
        self.views.get_mut(&c)
    }

    pub fn selected_event(&self) -> Option<EventTimelineItem> {
        let v = self.view()?;
        let idx = v.selected_index()?;
        v.items.get(idx)?.as_event().cloned()
    }

    fn select_relative(&mut self, delta: i64) {
        self.pending_select = None;
        let Some(v) = self.view_mut() else { return };
        let evs = v.event_indices();
        if evs.is_empty() {
            return;
        }
        let pos = v.selected_index().and_then(|i| evs.iter().position(|&e| e == i));
        let new = match pos {
            None => evs.len() as i64 - 1,
            Some(p) => p as i64 + delta,
        };
        if new >= evs.len() as i64 {
            v.selected = None;
            v.scroll = 0;
            self.focus = Focus::Composer;
            return;
        }
        let new = new.clamp(0, evs.len() as i64 - 1) as usize;
        if new == 0 && !v.at_start && !v.paginating {
            self.want_paginate = self.current_key();
        }
        let v = self.view_mut().unwrap();
        v.selected = Some(v.items[evs[new]].unique_id().clone());
        v.ensure_visible = true;
    }

    fn select_last(&mut self) {
        self.pending_select = None;
        if let Some(v) = self.view_mut() {
            v.selected = None;
        }
        self.focus = Focus::Timeline;
        self.select_relative(0);
    }

    fn scroll_timeline(&mut self, delta: i64) {
        let Some(v) = self.view_mut() else { return };
        let s = (v.scroll as i64 + delta).max(0);
        v.scroll = s as usize;
    }

    fn page_height(&self) -> i64 {
        crossterm::terminal::size().map(|(_, h)| h as i64 - 8).unwrap_or(20).max(3)
    }

    // ------------------------------------------------------------------
    // Keys

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        self.mouse_sel = None;
        // a recording takes the keys: send it or throw it away
        if self.recorder.is_some() {
            match key.code {
                KeyCode::Enter => self.finish_recording(true),
                KeyCode::Esc => self.finish_recording(false),
                KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => self.finish_recording(false),
                _ => {}
            }
            return;
        }
        // Popups first
        if self.popup.is_some() {
            self.popup_key(key);
            return;
        }
        // Incremental search
        if self.isearch.is_some() && self.isearch_key(key) {
            return;
        }
        // Minibuffer prompt
        if self.prompt.is_some() {
            self.prompt_key(key);
            return;
        }
        // Prefix keys
        if let Some(p) = self.prefix.take() {
            self.prefixed_key(p, key);
            return;
        }
        if is_ctrl(&key, 'x') {
            self.prefix = Some('x');
            self.info("C-x-");
            return;
        }
        if is_ctrl(&key, 'c') {
            self.prefix = Some('c');
            self.info("C-c-");
            return;
        }
        // Global keys
        match key.code {
            KeyCode::F(1) => {
                self.popup = Some(Popup::Help { scroll: 0 });
                return;
            }
            KeyCode::F(2) => {
                self.toggle_mouse();
                return;
            }
            KeyCode::PageUp => {
                let h = self.page_height();
                self.scroll_timeline(h);
                return;
            }
            KeyCode::PageDown => {
                let h = self.page_height();
                self.scroll_timeline(-h);
                return;
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                self.move_room(-1);
                return;
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                self.move_room(1);
                return;
            }
            KeyCode::BackTab => {
                self.cycle_focus(-1);
                return;
            }
            _ => {}
        }
        if is_alt(&key, 'x') {
            self.open_prompt(PromptKind::Command, "M-x ", "");
            return;
        }
        if is_ctrl(&key, 'q') {
            self.quit = true;
            return;
        }
        if is_ctrl(&key, 's') || is_ctrl(&key, 'r') {
            self.start_isearch(is_ctrl(&key, 'r'));
            return;
        }
        if is_ctrl(&key, 'l') {
            self.clear_screen = true;
            if let Some(v) = self.view_mut() {
                v.scroll = 0;
                v.selected = None;
            }
            return;
        }
        if is_alt(&key, 'v') {
            let h = self.page_height();
            self.scroll_timeline(h);
            return;
        }
        if is_ctrl(&key, 'v') {
            let h = self.page_height();
            self.scroll_timeline(-h);
            return;
        }
        if let KeyCode::Char(c) = key.code
            && key.modifiers.contains(KeyModifiers::ALT)
            && c.is_ascii_digit()
            && c != '0'
        {
            let n = c.to_digit(10).unwrap() as usize - 1;
            if let Some(r) = self.rooms.get(n) {
                let id = r.id.clone();
                self.open_room(id);
            }
            return;
        }
        match self.focus {
            Focus::Composer => self.composer_key(key),
            Focus::Timeline => self.timeline_key(key),
            Focus::Rooms => self.rooms_key(key),
        }
    }

    fn cycle_focus(&mut self, dir: i32) {
        let order = [Focus::Rooms, Focus::Timeline, Focus::Composer];
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(2) as i32;
        let n = ((i + dir) % 3 + 3) % 3;
        self.focus = order[n as usize];
        if self.focus == Focus::Timeline
            && let Some(v) = self.view()
            && v.selected.is_none()
        {
            self.select_relative(0);
        }
        if self.focus == Focus::Rooms && self.room_cursor.is_none() {
            self.room_cursor = self.current.clone();
        }
    }

    fn prefixed_key(&mut self, p: char, key: KeyEvent) {
        self.status = None;
        match p {
            'x' => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
                KeyCode::Char('o') => self.cycle_focus(1),
                KeyCode::Char('b') => self.open_switcher(),
                KeyCode::Char('s') => self.open_spaces(),
                KeyCode::Char('k') => self.confirm_leave(),
                KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.open_prompt(PromptKind::Command, "M-x ", "upload ~/")
                }
                KeyCode::Char('u') => {
                    self.composer
                        .handle_key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL), &mut self.kill_ring);
                }
                KeyCode::Char('h') => {
                    // select all (mark whole buffer)
                    self.composer.select_all();
                }
                _ => self.info(format!("C-x {} is undefined", key_name(&key))),
            },
            'c' => {
                let k = match key.code {
                    KeyCode::Char(c) => c,
                    _ => '\0',
                };
                match k {
                    'r' => self.cmd_reply(),
                    'e' => self.cmd_edit(),
                    'o' => self.cmd_open(true),
                    's' => self.cmd_open(false),
                    'u' => self.open_prompt(PromptKind::Command, "M-x ", "upload ~/"),
                    'k' => {
                        self.mode = ComposeMode::Normal;
                        self.info("Cancelled reply/edit");
                    }
                    'd' => self.cmd_delete(),
                    't' => self.open_react_prompt(),
                    'v' => self.run_command("verify"),
                    'p' => self.start_call(false),
                    'w' => self.start_call(true),
                    'h' => self.run_command("hangup"),
                    'z' => self.toggle_mute(),
                    'm' => self.run_command("read"),
                    'l' => self.cmd_members(),
                    'a' => self.start_recording(),
                    _ => self.info(format!("C-c {} is undefined", key_name(&key))),
                }
            }
            _ => {}
        }
    }

    fn composer_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // invite rooms have no composer
        if self.current_entry().map(|r| r.kind == RoomKind::Invite).unwrap_or(false) {
            self.timeline_key(key);
            return;
        }
        match key.code {
            KeyCode::Enter if !alt && !shift => {
                self.submit();
                return;
            }
            KeyCode::Char('m') if ctrl => {
                self.submit();
                return;
            }
            KeyCode::Tab => {
                if self.composer.is_empty() || self.current.is_none() {
                    self.cycle_focus(1);
                } else {
                    self.complete_composer();
                }
                return;
            }
            KeyCode::Esc => {
                if !matches!(self.mode, ComposeMode::Normal) {
                    self.mode = ComposeMode::Normal;
                    self.info("Cancelled");
                } else if self.pinned_view {
                    self.close_pinned();
                } else if self.thread.is_some() {
                    self.close_thread();
                }
                return;
            }
            KeyCode::Char('g') if ctrl && !self.composer.mark_active() => {
                self.mode = ComposeMode::Normal;
                if let Some(v) = self.view_mut() {
                    v.selected = None;
                    v.scroll = 0;
                }
                self.info("Quit");
                return;
            }
            KeyCode::Char('p') if alt => {
                self.history_move(-1);
                return;
            }
            KeyCode::Char('n') if alt => {
                self.history_move(1);
                return;
            }
            KeyCode::Char('<') if alt && self.composer.is_empty() => {
                if let Some(v) = self.view_mut() {
                    v.scroll = usize::MAX / 2;
                }
                self.want_paginate = self.current_key();
                return;
            }
            KeyCode::Char('>') if alt && self.composer.is_empty() => {
                if let Some(v) = self.view_mut() {
                    v.scroll = 0;
                }
                return;
            }
            _ => {}
        }
        let before = self.composer.text().len();
        match self.composer.handle_key(key, &mut self.kill_ring) {
            EditResult::HistoryPrev => {
                if self.composer.is_empty() || self.hist_pos.is_some() {
                    if self.composer.is_empty() && self.hist_pos.is_none() {
                        self.select_last();
                    } else {
                        self.history_move(-1);
                    }
                } else {
                    self.select_last();
                }
            }
            EditResult::HistoryNext => {
                if self.hist_pos.is_some() {
                    self.history_move(1);
                }
            }
            EditResult::Handled => {
                if self.composer.text().len() != before {
                    let t = self.composer.text();
                    if !t.is_empty() && !t.starts_with('/') {
                        self.send_typing(true);
                    } else if t.is_empty() {
                        self.send_typing(false);
                    }
                }
            }
            EditResult::Ignored => {}
        }
    }

    fn history_move(&mut self, dir: i64) {
        if self.history.is_empty() {
            return;
        }
        let n = self.history.len() as i64;
        let pos = match self.hist_pos {
            None => {
                if dir > 0 {
                    return;
                }
                self.hist_saved = self.composer.text().to_string();
                n - 1
            }
            Some(p) => p as i64 + dir,
        };
        if pos >= n {
            self.hist_pos = None;
            let s = self.hist_saved.clone();
            self.composer.set_text(&s);
            return;
        }
        let pos = pos.max(0) as usize;
        self.hist_pos = Some(pos);
        let t = self.history[pos].clone();
        self.composer.set_text(&t);
    }

    fn complete_composer(&mut self) {
        let text = self.composer.text().to_string();
        let cur = self.composer.cursor();
        let before = &text[..cur];
        // command completion
        if before.starts_with('/') && !before.contains(' ') {
            let partial = &before[1..];
            let matches: Vec<&str> = COMMANDS.iter().map(|(c, _)| *c).filter(|c| c.starts_with(partial)).collect();
            if matches.len() == 1 {
                self.composer.set_text(&format!("/{} {}", matches[0], &text[cur..]));
            } else if !matches.is_empty() {
                self.info(matches.join("  "));
            }
            return;
        }
        // nick completion: complete the word before the cursor against
        // room members seen in the timeline.
        let word_start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let word = &before[word_start..];
        if word.is_empty() {
            return;
        }
        let w = word.trim_start_matches('@').to_lowercase();
        // recent speakers first, then everyone else in the room
        let mut names: Vec<(String, String)> = Vec::new();
        if let Some(v) = self.view() {
            for it in v.items.iter().rev() {
                if let Some(ev) = it.as_event()
                    && ev.sender() != self.me
                {
                    let name = sender_name(ev);
                    if !names.iter().any(|(_, u)| u == ev.sender().as_str()) {
                        names.push((name, ev.sender().to_string()));
                    }
                }
            }
        }
        if let Some(ms) = self.current.as_ref().and_then(|r| self.members.get(r)) {
            for m in ms {
                if m.user_id != self.me && !names.iter().any(|(_, u)| u == m.user_id.as_str()) {
                    names.push((m.name.clone(), m.user_id.to_string()));
                }
            }
        }
        let cands: Vec<&(String, String)> = names
            .iter()
            .filter(|(n, uid)| n.to_lowercase().starts_with(&w) || uid[1..].to_lowercase().starts_with(&w))
            .collect();
        if cands.is_empty() {
            return;
        }
        if cands.len() > 1 {
            self.info(cands.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join("  "));
        }
        let (name, uid) = cands[0];
        if let Ok(user_id) = OwnedUserId::try_from(uid.as_str()) {
            self.mentions.push(Mention { name: name.clone(), user_id });
        }
        let suffix = if word_start == 0 { ": " } else { " " };
        let new = format!("{}{}{}{}", &text[..word_start], name, suffix, &text[cur..]);
        let new_cursor = word_start + name.len() + suffix.len();
        self.composer.set_text(&new);
        // move cursor to after completion
        let back = new.len() - new_cursor;
        for _ in 0..new[new_cursor..].chars().count() {
            self.composer.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &mut self.kill_ring);
        }
        let _ = back;
    }

    fn timeline_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // invites
        if self.current_entry().map(|r| r.kind == RoomKind::Invite).unwrap_or(false) {
            match key.code {
                KeyCode::Char('a') | KeyCode::Enter => self.run_command("accept"),
                KeyCode::Char('d') => self.run_command("decline"),
                KeyCode::Tab => self.cycle_focus(1),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => self.select_relative(-1),
            KeyCode::Char('p') if ctrl => self.select_relative(-1),
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => self.select_relative(1),
            KeyCode::Char('n') if ctrl => self.select_relative(1),
            KeyCode::Home => {
                if let Some(v) = self.view_mut() {
                    v.selected = None;
                    v.scroll = usize::MAX / 2;
                }
                self.want_paginate = self.current_key();
            }
            KeyCode::Char('<') if alt => {
                if let Some(v) = self.view_mut() {
                    v.selected = None;
                    v.scroll = usize::MAX / 2;
                }
                self.want_paginate = self.current_key();
            }
            KeyCode::End => self.select_last(),
            KeyCode::Char('>') if alt => self.select_last(),
            KeyCode::Tab => self.cycle_focus(1),
            KeyCode::Esc | KeyCode::Char('q') if self.pinned_view => self.close_pinned(),
            KeyCode::Esc | KeyCode::Char('q') => self.leave_timeline(),
            KeyCode::Char('g') if ctrl => self.leave_timeline(),
            KeyCode::Enter if !ctrl && !alt && self.pinned_view => self.jump_from_pinned(),
            KeyCode::Enter if !ctrl && !alt && self.open_poll() => {}
            KeyCode::Enter if !ctrl && !alt && self.toggle_voice() => {}
            KeyCode::Left if !ctrl && !alt && self.seek_voice(-5) => {}
            KeyCode::Right if !ctrl && !alt && self.seek_voice(5) => {}
            KeyCode::Char('P') if !ctrl && !alt => self.cmd_pin(),
            KeyCode::Enter if !ctrl && !alt => {
                // a thread root without an attachment opens its thread
                match self.selected_event() {
                    Some(ev)
                        if self.thread.is_none()
                            && ev.content().thread_summary().is_some()
                            && item_media(&ev).is_none() =>
                    {
                        self.cmd_thread()
                    }
                    _ => self.cmd_open(true),
                }
            }
            KeyCode::Char('o') if !ctrl && !alt => self.cmd_open(true),
            KeyCode::Char('T') if !ctrl && !alt => self.cmd_thread(),
            KeyCode::Char('s') if !ctrl && !alt => self.cmd_open(false),
            KeyCode::Char('r') if !ctrl && !alt => self.cmd_reply(),
            KeyCode::Char('e') if !ctrl && !alt => self.cmd_edit(),
            KeyCode::Char('d') | KeyCode::Delete if !ctrl && !alt => self.cmd_delete(),
            KeyCode::Char('+') | KeyCode::Char('t') if !ctrl && !alt => self.open_react_prompt(),
            KeyCode::Char('y') if !ctrl && !alt => self.cmd_copy(),
            KeyCode::Char('w') if alt => self.cmd_copy(),
            KeyCode::Char('i') if !ctrl && !alt => self.cmd_details(),
            KeyCode::Char(c) if is_plain(&key) && c.is_ascii_digit() && c != '0' => {
                let idx = c.to_digit(10).unwrap() as usize - 1;
                if let Some(r) = QUICK_REACTIONS.get(idx) {
                    self.react(r.to_string());
                }
            }
            KeyCode::Char(_) if is_plain(&key) => {
                // start typing: jump to the composer
                self.leave_timeline();
                self.composer_key(key);
            }
            _ => {}
        }
    }

    /// Open the thread of the selected message: the one it starts, or a
    /// new one, which starts when the first reply is sent.
    fn cmd_thread(&mut self) {
        if self.thread.is_some() {
            self.error("Already in a thread · Esc returns to the room");
            return;
        }
        let Some(ev) = self.selected_event() else {
            self.error("Select a message first (Up), then T opens its thread");
            return;
        };
        let Some(id) = ev.event_id().map(|e| e.to_owned()) else {
            self.error("This message hasn't been sent yet");
            return;
        };
        // a message that is itself in a thread opens that thread
        let root = ev.content().thread_root().unwrap_or(id);
        self.open_thread(root);
    }

    fn leave_timeline(&mut self) {
        if let Some(v) = self.view_mut() {
            v.selected = None;
        }
        self.focus = Focus::Composer;
    }

    fn rooms_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('[') if !ctrl && !alt => self.cycle_space(-1),
            KeyCode::Char(']') if !ctrl && !alt => self.cycle_space(1),
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => self.move_room_cursor(-1),
            KeyCode::Char('p') if ctrl => self.move_room_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => self.move_room_cursor(1),
            KeyCode::Char('n') if ctrl => self.move_room_cursor(1),
            KeyCode::Char('<') if alt => self.move_room_cursor(-100000),
            KeyCode::Home => self.move_room_cursor(-100000),
            KeyCode::Char('>') if alt => self.move_room_cursor(100000),
            KeyCode::End => self.move_room_cursor(100000),
            KeyCode::Enter | KeyCode::Right => {
                if let Some(id) = self.room_cursor.clone() {
                    self.open_room(id);
                    if self.focus == Focus::Rooms {
                        self.focus = Focus::Composer;
                    }
                }
            }
            KeyCode::Tab => self.cycle_focus(1),
            KeyCode::Esc | KeyCode::Char('q') => self.focus = Focus::Composer,
            KeyCode::Char('g') if ctrl => self.focus = Focus::Composer,
            KeyCode::Char('/') | KeyCode::Char('s') if !alt => self.open_switcher(),
            _ => {}
        }
    }

    // ------------------------------------------------------------------
    // Prompts

    pub fn open_prompt(&mut self, kind: PromptKind, label: &str, initial: &str) {
        let mut editor = Editor::new();
        editor.multiline = false;
        editor.masked = kind == PromptKind::Recover;
        editor.set_text(initial);
        self.prompt = Some(Prompt { kind, label: label.into(), editor, completions: Vec::new(), comp_index: None });
        self.update_completions();
    }

    fn open_react_prompt(&mut self) {
        if self.selected_or_last_event(false).is_none() {
            self.error("No message to react to");
            return;
        }
        self.open_prompt(PromptKind::React, "React with: ", "");
    }

    fn update_completions(&mut self) {
        let Some(p) = self.prompt.as_mut() else { return };
        let text = p.editor.text().to_string();
        p.comp_index = None;
        p.completions = match p.kind {
            PromptKind::Command => {
                if let Some(rest) = text.strip_prefix("upload ") {
                    path_completions(rest).into_iter().map(|c| format!("upload {c}")).collect()
                } else if !text.contains(' ') {
                    COMMANDS
                        .iter()
                        .filter(|(c, _)| c.starts_with(text.trim()))
                        .map(|(c, d)| format!("{c:<15}\t{d}"))
                        .collect()
                } else {
                    Vec::new()
                }
            }
            PromptKind::React => {
                let t = text.to_lowercase();
                REACTION_CHOICES
                    .iter()
                    .filter(|(_, names)| t.is_empty() || names.split(' ').any(|n| n.starts_with(&t)))
                    .map(|(e, n)| format!("{e}\t{n}"))
                    .collect()
            }
            PromptKind::Recover | PromptKind::DisplayName => Vec::new(),
            PromptKind::Avatar => path_completions(&text),
        };
    }

    fn prompt_key(&mut self, key: KeyEvent) {
        let p = self.prompt.as_mut().unwrap();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.prompt = None;
                return;
            }
            KeyCode::Char('g') if ctrl => {
                self.prompt = None;
                self.info("Quit");
                return;
            }
            KeyCode::Enter => {
                let p = self.prompt.take().unwrap();
                let mut text = p.editor.text().trim().to_string();
                if let Some(i) = p.comp_index
                    && let Some(c) = p.completions.get(i)
                {
                    let c = c.split('\t').next().unwrap_or("").trim_end().to_string();
                    if matches!(p.kind, PromptKind::React | PromptKind::Command | PromptKind::Avatar) {
                        text = c;
                    }
                } else if p.kind == PromptKind::React
                    && !text.is_empty()
                    && text.is_ascii()
                    && let Some(c) = p.completions.first()
                {
                    text = c.split('\t').next().unwrap_or("").trim_end().to_string();
                }
                match p.kind {
                    PromptKind::Command => self.run_command(&text),
                    PromptKind::React => {
                        if !text.is_empty() {
                            self.react(text);
                        }
                    }
                    PromptKind::Recover => self.run_command(&format!("recover {text}")),
                    PromptKind::DisplayName => self.run_command(&format!("nick {text}")),
                    PromptKind::Avatar => {
                        // a directory goes on completing
                        if text.ends_with('/') {
                            self.open_prompt(PromptKind::Avatar, "Picture: ", &text);
                        } else {
                            self.run_command(&format!("avatar {text}"));
                        }
                    }
                }
                return;
            }
            KeyCode::Tab | KeyCode::Down => {
                if p.completions.is_empty() {
                    return;
                }
                let paths = matches!(p.kind, PromptKind::Command | PromptKind::Avatar);
                if p.completions.len() == 1 || paths && key.code == KeyCode::Tab {
                    // complete common prefix / single
                    let first = p.completions[p.comp_index.unwrap_or(0)]
                        .split('\t')
                        .next()
                        .unwrap_or("")
                        .trim_end()
                        .to_string();
                    if paths {
                        let suffix =
                            if first.ends_with('/') || first.starts_with("upload ") || p.kind == PromptKind::Avatar {
                                ""
                            } else {
                                " "
                            };
                        if p.completions.len() == 1 || p.comp_index.is_some() {
                            p.editor.set_text(&format!("{first}{suffix}"));
                            self.update_completions();
                            return;
                        }
                        let common = common_prefix(
                            &p.completions
                                .iter()
                                .map(|c| c.split('\t').next().unwrap_or("").trim_end().to_string())
                                .collect::<Vec<_>>(),
                        );
                        if common.len() > p.editor.text().len() {
                            p.editor.set_text(&common);
                            self.update_completions();
                            return;
                        }
                    }
                }
                let n = p.completions.len();
                p.comp_index = Some(p.comp_index.map(|i| (i + 1) % n).unwrap_or(0));
                return;
            }
            KeyCode::BackTab | KeyCode::Up => {
                if p.completions.is_empty() {
                    return;
                }
                let n = p.completions.len();
                p.comp_index = Some(p.comp_index.map(|i| (i + n - 1) % n).unwrap_or(n - 1));
                return;
            }
            KeyCode::Char('n') if ctrl => {
                let n = p.completions.len();
                if n > 0 {
                    p.comp_index = Some(p.comp_index.map(|i| (i + 1) % n).unwrap_or(0));
                }
                return;
            }
            KeyCode::Char('p') if ctrl => {
                let n = p.completions.len();
                if n > 0 {
                    p.comp_index = Some(p.comp_index.map(|i| (i + n - 1) % n).unwrap_or(n - 1));
                }
                return;
            }
            _ => {}
        }
        let before = p.editor.text().to_string();
        p.editor.handle_key(key, &mut self.kill_ring);
        if p.editor.text() != before {
            self.update_completions();
        }
    }

    /// Show the member list of the current room. It opens at once with
    /// what is known and fills in as the full list (with each member's
    /// verification state) arrives.
    fn cmd_members(&mut self) {
        let Some(room) = self.current.as_ref().and_then(|r| self.client.get_room(r)) else {
            self.error("No room selected");
            return;
        };
        matrix::load_members(self.client.clone(), room, true, self.tx.clone());
        let mut editor = Editor::new();
        editor.multiline = false;
        self.popup = Some(Popup::Members { editor, selected: 0 });
    }

    /// Members of the current room matching `filter` (by name or user ID),
    /// as indices into `self.members[current]`.
    pub fn member_matches(&self, filter: &str) -> Vec<usize> {
        let Some(ms) = self.current.as_ref().and_then(|r| self.members.get(r)) else { return Vec::new() };
        if filter.is_empty() {
            return (0..ms.len()).collect();
        }
        let mut v: Vec<(i64, usize)> = ms
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let s = fuzzy_score(filter, &m.name).or_else(|| fuzzy_score(filter, m.user_id.as_str()))?;
                Some((s, i))
            })
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.0));
        v.into_iter().map(|(_, i)| i).collect()
    }

    /// Open the invite dialog, searching for `text` if there is any.
    pub fn open_invite(&mut self, text: &str) {
        if self.current.is_none() {
            self.error("No room selected");
            return;
        }
        let mut editor = Editor::new();
        editor.multiline = false;
        editor.set_text(text);
        let searching = self.start_user_search(text);
        self.popup = Some(Popup::Invite { editor, results: Vec::new(), selected: 0, searching, error: None });
    }

    /// Search the user directory for `term`; false if it is too short to.
    fn start_user_search(&mut self, term: &str) -> bool {
        self.user_search_seq += 1;
        let term = term.trim();
        if term.chars().count() < 2 {
            return false;
        }
        matrix::search_users(self.client.clone(), self.user_search_seq, term.to_string(), self.tx.clone());
        true
    }

    fn invite_user(&mut self, hit: UserHit) {
        let Some(room) = self.current.as_ref().and_then(|r| self.client.get_room(r)) else { return };
        let label = match &hit.name {
            Some(n) => format!("{n} ({})", hit.user_id),
            None => hit.user_id.to_string(),
        };
        let known = self
            .current
            .as_ref()
            .and_then(|r| self.members.get(r))
            .and_then(|ms| ms.iter().find(|m| m.user_id == hit.user_id).map(|m| m.invited));
        match known {
            Some(false) => return self.error(format!("{label} is already in the room")),
            Some(true) => return self.error(format!("{label} is invited already")),
            None => {}
        }
        let (client, tx) = (self.client.clone(), self.tx.clone());
        self.info(format!("Inviting {label}…"));
        tokio::spawn(async move {
            match room.invite_user_by_id(&hit.user_id).await {
                Ok(()) => {
                    let _ = tx.send(AppEvent::Status(format!("Invited {label}")));
                    matrix::load_members(client, room, false, tx);
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!("Could not invite {label}: {e}")));
                }
            }
        });
    }

    fn open_member_menu(&mut self, i: usize) {
        let Some(m) = self.current.as_ref().and_then(|r| self.members.get(r)).and_then(|ms| ms.get(i)).cloned() else {
            return;
        };
        let mut items = Vec::new();
        if m.user_id != self.me {
            items.push(MenuItem {
                label: "Mention in the message".into(),
                action: Action::Mention(m.user_id.clone(), m.name.clone()),
            });
            items.push(MenuItem {
                label: "Direct message".into(),
                action: Action::Command(format!("dm {}", m.user_id)),
            });
            if m.verified != Some(true) {
                items.push(MenuItem {
                    label: "Verify with emoji".into(),
                    action: Action::Command(format!("verify {}", m.user_id)),
                });
            }
        }
        items.push(MenuItem {
            label: "Copy user ID".into(),
            action: Action::CopyText(m.user_id.to_string(), "user ID"),
        });
        self.popup = Some(Popup::Menu { x: 24, y: 6, items, selected: 0, target: None });
    }

    fn open_switcher(&mut self) {
        let mut editor = Editor::new();
        editor.multiline = false;
        self.popup = Some(Popup::RoomSwitcher { editor, selected: 0 });
    }

    pub fn switcher_matches(&self, filter: &str) -> Vec<usize> {
        let mut v: Vec<(i64, usize)> = self
            .all_rooms
            .iter()
            .enumerate()
            .filter_map(|(i, r)| fuzzy_score(filter, &r.name).map(|s| (s, i)))
            .collect();
        if !filter.is_empty() {
            v.sort_by(|a, b| b.0.cmp(&a.0).then(self.all_rooms[b.1].last_ts.cmp(&self.all_rooms[a.1].last_ts)));
        } else {
            v.sort_by(|a, b| {
                let ra = &self.all_rooms[a.1];
                let rb = &self.all_rooms[b.1];
                (rb.unread + rb.highlight * 100)
                    .cmp(&(ra.unread + ra.highlight * 100))
                    .then(rb.last_ts.cmp(&ra.last_ts))
            });
        }
        v.into_iter().map(|(_, i)| i).collect()
    }

    fn popup_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let cancel = key.code == KeyCode::Esc || is_ctrl(&key, 'g');
        let popup = self.popup.take().unwrap();
        match popup {
            Popup::RoomSwitcher { mut editor, mut selected } => {
                if cancel {
                    return;
                }
                let matches = self.switcher_matches(editor.text());
                match key.code {
                    KeyCode::Enter => {
                        if let Some(&i) = matches.get(selected) {
                            let id = self.all_rooms[i].id.clone();
                            self.open_room(id);
                            if self.focus == Focus::Rooms {
                                self.focus = Focus::Composer;
                            }
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab => selected = (selected + 1).min(matches.len().saturating_sub(1)),
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(matches.len().saturating_sub(1)),
                    KeyCode::Up | KeyCode::BackTab => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    _ => {
                        let before = editor.text().to_string();
                        editor.handle_key(key, &mut self.kill_ring);
                        if editor.text() != before {
                            selected = 0;
                        }
                    }
                }
                self.popup = Some(Popup::RoomSwitcher { editor, selected });
            }
            Popup::Members { mut editor, mut selected } => {
                if cancel {
                    return;
                }
                let matches = self.member_matches(editor.text());
                // row 0 is "Invite someone…"; members are rows 1..
                let last = matches.len();
                match key.code {
                    KeyCode::Enter => {
                        if selected == 0 {
                            let text = editor.text().to_string();
                            self.open_invite(&text);
                        } else if let Some(&i) = matches.get(selected - 1) {
                            self.open_member_menu(i);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab => selected = (selected + 1).min(last),
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(last),
                    KeyCode::Up | KeyCode::BackTab => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    KeyCode::PageDown => selected = (selected + 10).min(last),
                    KeyCode::PageUp => selected = selected.saturating_sub(10),
                    _ => {
                        let before = editor.text().to_string();
                        editor.handle_key(key, &mut self.kill_ring);
                        if editor.text() != before {
                            // the best match, or the invite row when nobody matches
                            selected = if self.member_matches(editor.text()).is_empty() { 0 } else { 1 };
                        }
                    }
                }
                self.popup = Some(Popup::Members { editor, selected });
            }
            Popup::Invite { mut editor, results, mut selected, mut searching, mut error } => {
                if cancel {
                    return;
                }
                let cands = invite_candidates(editor.text(), &results);
                let last = cands.len().saturating_sub(1);
                match key.code {
                    KeyCode::Enter => {
                        match cands.get(selected) {
                            Some(hit) => {
                                let hit = hit.clone();
                                self.invite_user(hit);
                            }
                            None => {
                                self.popup = Some(Popup::Invite { editor, results, selected, searching, error });
                            }
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab => selected = (selected + 1).min(last),
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(last),
                    KeyCode::Up | KeyCode::BackTab => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    _ => {
                        let before = editor.text().to_string();
                        editor.handle_key(key, &mut self.kill_ring);
                        if editor.text() != before {
                            selected = 0;
                            searching = self.start_user_search(editor.text());
                            error = None;
                        }
                    }
                }
                self.popup = Some(Popup::Invite { editor, results, selected, searching, error });
            }
            Popup::Profile { mut selected } => {
                if cancel {
                    return;
                }
                let actions = self.profile_actions();
                match key.code {
                    KeyCode::Enter => {
                        if let Some((a, _)) = actions.get(selected) {
                            self.profile_action(a);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                        selected = (selected + 1).min(actions.len().saturating_sub(1))
                    }
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(actions.len().saturating_sub(1)),
                    KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    _ => {}
                }
                self.popup = Some(Popup::Profile { selected });
            }
            Popup::Poll { id, mut selected, mut chosen } => {
                if cancel {
                    return;
                }
                let Some((r, own)) = self.poll_results(&id) else { return };
                let ended = r.end_time.is_some();
                let can_end = own && !ended;
                let n = r.answers.len() + usize::from(can_end);
                let multi = r.max_selections > 1;
                match key.code {
                    KeyCode::Enter if can_end && selected == r.answers.len() => {
                        self.popup = Some(Popup::Confirm {
                            question: "End the poll? Nobody can vote any more, and everyone sees the results.".into(),
                            action: Action::EndPoll(id),
                        });
                        return;
                    }
                    KeyCode::Enter if ended => return self.error("This poll has ended"),
                    KeyCode::Enter => {
                        let answer = r.answers.get(selected).map(|a| a.id.clone());
                        let answers = if multi && !chosen.is_empty() { chosen } else { answer.into_iter().collect() };
                        self.vote(id, answers);
                        return;
                    }
                    KeyCode::Char(' ') if multi && !ended => {
                        if let Some(a) = r.answers.get(selected) {
                            if let Some(i) = chosen.iter().position(|c| c == &a.id) {
                                chosen.remove(i);
                            } else if (chosen.len() as u64) < r.max_selections {
                                chosen.push(a.id.clone());
                            }
                        }
                    }
                    KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                        selected = (selected + 1).min(n.saturating_sub(1))
                    }
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(n.saturating_sub(1)),
                    KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    _ => {}
                }
                self.popup = Some(Popup::Poll { id, selected, chosen });
            }
            Popup::Spaces { mut selected } => {
                if cancel {
                    return;
                }
                let last = self.spaces.len();
                match key.code {
                    KeyCode::Enter => {
                        let s = if selected == 0 { None } else { self.spaces.get(selected - 1).map(|s| s.id.clone()) };
                        self.select_space(s);
                        return;
                    }
                    KeyCode::Char('b') | KeyCode::Right if selected > 0 => {
                        if let Some(s) = self.spaces.get(selected - 1).cloned() {
                            self.browse_space(s.id, s.name);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => selected = (selected + 1).min(last),
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(last),
                    KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    _ => {}
                }
                self.popup = Some(Popup::Spaces { selected });
            }
            Popup::SpaceRooms { space, name, rooms, mut selected, error } => {
                if cancel {
                    return;
                }
                let n = rooms.as_ref().map(|r| r.len()).unwrap_or(0);
                match key.code {
                    KeyCode::Enter => {
                        if let Some(c) = rooms.as_ref().and_then(|r| r.get(selected)).cloned() {
                            self.space_child_chosen(c);
                            return;
                        }
                    }
                    KeyCode::Left | KeyCode::Backspace => {
                        self.open_spaces();
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                        selected = (selected + 1).min(n.saturating_sub(1))
                    }
                    KeyCode::Char('n') if ctrl => selected = (selected + 1).min(n.saturating_sub(1)),
                    KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => selected = selected.saturating_sub(1),
                    KeyCode::PageDown => selected = (selected + 10).min(n.saturating_sub(1)),
                    KeyCode::PageUp => selected = selected.saturating_sub(10),
                    _ => {}
                }
                self.popup = Some(Popup::SpaceRooms { space, name, rooms, selected, error });
            }
            Popup::Menu { x, y, items, mut selected, target } => {
                if cancel {
                    return;
                }
                match key.code {
                    KeyCode::Enter => {
                        if let Some(it) = items.get(selected) {
                            let a = it.action.clone();
                            self.select_target(target);
                            self.do_action(a);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab => selected = (selected + 1) % items.len(),
                    KeyCode::Char('n') if ctrl => selected = (selected + 1) % items.len(),
                    KeyCode::Up | KeyCode::BackTab => selected = (selected + items.len() - 1) % items.len(),
                    KeyCode::Char('p') if ctrl => selected = (selected + items.len() - 1) % items.len(),
                    _ => {}
                }
                self.popup = Some(Popup::Menu { x, y, items, selected, target });
            }
            Popup::Help { mut scroll } => {
                match key.code {
                    KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                    KeyCode::Char('n') if ctrl => scroll = scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => scroll = scroll.saturating_add(10),
                    KeyCode::Char('v') if ctrl => scroll = scroll.saturating_add(10),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                    KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::ALT) => {
                        scroll = scroll.saturating_sub(10)
                    }
                    _ => return,
                }
                self.popup = Some(Popup::Help { scroll });
            }
            Popup::Confirm { question, action } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.do_action(action),
                KeyCode::Char('n') | KeyCode::Char('N') => {}
                _ if cancel => {}
                _ => self.popup = Some(Popup::Confirm { question, action }),
            },
            Popup::Info { .. } => {}
            Popup::VerifyRequest { req, who } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    matrix::drive_verification(self.client.clone(), req, true, self.tx.clone());
                    self.popup = Some(Popup::VerifyWaiting {
                        text: format!(
                            "Accepted request from {who}.\nWaiting for the other side to start emoji verification…"
                        ),
                    });
                }
                KeyCode::Char('n') => {
                    tokio::spawn(async move {
                        let _ = req.cancel().await;
                    });
                }
                _ if cancel => {
                    tokio::spawn(async move {
                        let _ = req.cancel().await;
                    });
                }
                _ => self.popup = Some(Popup::VerifyRequest { req, who }),
            },
            Popup::VerifyEmoji { sas, emojis, decimals } => match key.code {
                KeyCode::Char('y') => {
                    let s = sas.clone();
                    tokio::spawn(async move {
                        let _ = s.confirm().await;
                    });
                    self.popup = Some(Popup::VerifyWaiting { text: "Confirmed. Waiting for the other side…".into() });
                }
                KeyCode::Char('n') => {
                    tokio::spawn(async move {
                        let _ = sas.mismatch().await;
                    });
                    self.error("Emojis did not match — verification cancelled");
                }
                _ if cancel => {
                    tokio::spawn(async move {
                        let _ = sas.cancel().await;
                    });
                }
                _ => self.popup = Some(Popup::VerifyEmoji { sas, emojis, decimals }),
            },
            Popup::VerifyWaiting { text } => {
                if !cancel {
                    self.popup = Some(Popup::VerifyWaiting { text });
                }
            }
            Popup::IncomingCall { who, video } => match key.code {
                KeyCode::Char('a') | KeyCode::Char('y') | KeyCode::Enter => self.accept_call(false),
                KeyCode::Char('v') => self.accept_call(true),
                KeyCode::Char('d') | KeyCode::Char('n') => self.decline_call(),
                _ if cancel => self.decline_call(),
                _ => self.popup = Some(Popup::IncomingCall { who, video }),
            },
        }
    }

    fn select_target(&mut self, target: Option<TimelineUniqueId>) {
        if let Some(t) = target
            && let Some(v) = self.view_mut()
        {
            v.selected = Some(t);
        }
    }

    // ------------------------------------------------------------------
    // Mouse

    pub fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        // later entries are on top
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|(_, h)| h.clone())
    }

    /// Begin a possible text selection at a button press: find the pane
    /// under the pointer and clip the selection to its text.
    fn start_mouse_sel(&mut self, x: u16, y: u16) {
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let indent = if self.cfg.avatars { 6 } else { 2 };
        let clip = self.hits.iter().find_map(|(r, h)| match h {
            Hit::TimelineArea if inside(r) => {
                let dx = indent.min(r.width.saturating_sub(1));
                Some(Rect { x: r.x + dx, width: r.width - dx, ..*r })
            }
            Hit::RoomListArea | Hit::Composer if inside(r) => Some(*r),
            _ => None,
        });
        if let Some(clip) = clip
            && clip.width > 0
            && clip.height > 0
        {
            let p = (x.clamp(clip.x, clip.x + clip.width - 1), y);
            self.mouse_sel = Some(MouseSel { anchor: p, head: p, clip, moved: false, copy: false });
        }
    }

    pub fn toggle_mouse(&mut self) {
        self.mouse_enabled = !self.mouse_enabled;
        self.mouse_changed = true;
        self.info(if self.mouse_enabled {
            "Mouse enabled (F2 to disable for text selection)"
        } else {
            "Mouse disabled — select text with the terminal; F2 to re-enable"
        });
    }

    pub fn on_mouse(&mut self, m: MouseEvent) {
        let hit = self.hit_at(m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if let Some(Popup::Help { scroll }) = &mut self.popup {
                    *scroll = if up { scroll.saturating_sub(3) } else { scroll.saturating_add(3) };
                    return;
                }
                if let Some(
                    Popup::RoomSwitcher { selected, .. }
                    | Popup::Members { selected, .. }
                    | Popup::Invite { selected, .. }
                    | Popup::Spaces { selected }
                    | Popup::SpaceRooms { selected, .. },
                ) = &mut self.popup
                {
                    *selected = if up { selected.saturating_sub(1) } else { *selected + 1 };
                    return;
                }
                match hit {
                    Some(Hit::Room(_)) | Some(Hit::RoomListArea) => {
                        self.room_scroll = if up { self.room_scroll.saturating_sub(3) } else { self.room_scroll + 3 };
                    }
                    _ => self.scroll_timeline(if up { 3 } else { -3 }),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let double = matches!(&self.last_click, Some((t, h)) if Some(h) == hit.as_ref() && t.elapsed() < Duration::from_millis(400));
                if let Some(h) = &hit {
                    self.last_click = Some((Instant::now(), h.clone()));
                }
                self.mouse_sel = None;
                if self.popup.is_none() && !matches!(hit, Some(Hit::Divider)) {
                    self.start_mouse_sel(m.column, m.row);
                }
                if self.popup.is_some() {
                    match hit {
                        Some(Hit::PopupItem(i)) => self.popup_click(i),
                        Some(Hit::PopupArea) => {}
                        _ => self.popup = None,
                    }
                    return;
                }
                match hit {
                    Some(Hit::Divider) => self.dragging_divider = true,
                    Some(Hit::Room(id)) => {
                        self.room_cursor = Some(id.clone());
                        self.open_room(id);
                        self.focus = if self.current_entry().map(|r| r.kind == RoomKind::Invite).unwrap_or(false) {
                            Focus::Timeline
                        } else {
                            Focus::Composer
                        };
                    }
                    Some(Hit::RoomListArea) => self.focus = Focus::Rooms,
                    Some(Hit::TimelineItem(i)) => {
                        self.focus = Focus::Timeline;
                        if let Some(v) = self.view_mut()
                            && let Some(it) = v.items.get(i)
                        {
                            v.selected = Some(it.unique_id().clone());
                        }
                        if double {
                            self.cmd_open(true);
                        }
                    }
                    Some(Hit::TimelineMedia(i)) => {
                        if let Some(v) = self.view_mut()
                            && let Some(it) = v.items.get(i)
                        {
                            v.selected = Some(it.unique_id().clone());
                        }
                        self.focus = Focus::Timeline;
                        self.cmd_open(true);
                    }
                    Some(Hit::TimelineArea) => self.focus = Focus::Timeline,
                    Some(Hit::Composer) => {
                        self.focus = Focus::Composer;
                        if let Some((r, _)) = self.hits.iter().find(|(_, h)| *h == Hit::Composer) {
                            let col = m.column.saturating_sub(r.x) as usize;
                            let row = m.row.saturating_sub(r.y) as usize;
                            let w = self.composer_width;
                            self.composer.click(w, col, row);
                        }
                    }
                    Some(Hit::InviteAccept) => self.run_command("accept"),
                    Some(Hit::InviteDecline) => self.run_command("decline"),
                    Some(Hit::CallMute) => self.toggle_mute(),
                    Some(Hit::CallHangup) => self.run_command("hangup"),
                    Some(Hit::Members) => self.cmd_members(),
                    Some(Hit::Spaces) => self.open_spaces(),
                    Some(Hit::Profile) => self.open_profile(),
                    Some(Hit::Pinned) => self.open_pinned(),
                    Some(Hit::PinnedBack) => self.close_pinned(),
                    Some(Hit::ThreadBack) => self.close_thread(),
                    Some(Hit::CallRoom) => {
                        if let Some(r) = self.call.as_ref().map(|c| c.room.clone()) {
                            self.open_room(r);
                        }
                    }
                    _ => {}
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.popup.is_some() {
                    self.popup = None;
                    return;
                }
                match hit {
                    Some(Hit::TimelineItem(i)) | Some(Hit::TimelineMedia(i)) => {
                        self.open_message_menu(i, m.column, m.row)
                    }
                    Some(Hit::Room(id)) => self.open_room_menu(id, m.column, m.row),
                    _ => {}
                }
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                // paste the primary selection, like any X11 program
                if matches!(hit, Some(Hit::Room(_)) | Some(Hit::RoomListArea)) && self.prompt.is_none() {
                    return;
                }
                if let Some(Hit::Composer) = hit
                    && let Some((r, _)) = self.hits.iter().find(|(_, h)| *h == Hit::Composer)
                {
                    let col = m.column.saturating_sub(r.x) as usize;
                    let row = m.row.saturating_sub(r.y) as usize;
                    let w = self.composer_width;
                    self.composer.click(w, col, row);
                }
                request_primary(self.tx.clone());
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.dragging_divider {
                    self.room_list_width = m.column.clamp(12, 80);
                } else if let Some(sel) = self.mouse_sel.as_mut() {
                    let c = sel.clip;
                    let x = m.column.clamp(c.x, c.x + c.width - 1);
                    let y = m.row.clamp(c.y, c.y + c.height - 1);
                    if (x, y) != sel.anchor {
                        sel.moved = true;
                    }
                    sel.head = (x, y);
                }
            }
            MouseEventKind::Up(_) => {
                self.dragging_divider = false;
                match self.mouse_sel.as_mut() {
                    Some(sel) if sel.moved => sel.copy = true,
                    _ => self.mouse_sel = None,
                }
            }
            _ => {}
        }
    }

    fn popup_click(&mut self, i: usize) {
        let Some(popup) = self.popup.take() else { return };
        match popup {
            Popup::RoomSwitcher { editor, .. } => {
                let matches = self.switcher_matches(editor.text());
                if let Some(&ri) = matches.get(i) {
                    let id = self.all_rooms[ri].id.clone();
                    self.open_room(id);
                    self.focus = Focus::Composer;
                }
            }
            Popup::Members { editor, .. } => {
                if i == 0 {
                    let text = editor.text().to_string();
                    self.open_invite(&text);
                } else if let Some(&mi) = self.member_matches(editor.text()).get(i - 1) {
                    self.open_member_menu(mi);
                }
            }
            Popup::Invite { editor, results, .. } => {
                if let Some(hit) = invite_candidates(editor.text(), &results).get(i).cloned() {
                    self.invite_user(hit);
                }
            }
            Popup::Profile { .. } => {
                if let Some((a, _)) = self.profile_actions().get(i) {
                    self.profile_action(a);
                }
            }
            Popup::Poll { id, chosen, .. } => {
                // a click acts like Enter on that row
                self.popup = Some(Popup::Poll { id, selected: i, chosen });
                self.popup_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            Popup::Spaces { .. } => {
                let s = if i == 0 { None } else { self.spaces.get(i - 1).map(|s| s.id.clone()) };
                self.select_space(s);
            }
            Popup::SpaceRooms { rooms, .. } => {
                if let Some(c) = rooms.as_ref().and_then(|r| r.get(i)).cloned() {
                    self.space_child_chosen(c);
                }
            }
            Popup::Menu { items, target, .. } => {
                if let Some(it) = items.get(i) {
                    let a = it.action.clone();
                    self.select_target(target);
                    self.do_action(a);
                }
            }
            Popup::Confirm { action, question } => {
                if i == 0 {
                    self.do_action(action);
                } else if i != 1 {
                    self.popup = Some(Popup::Confirm { action, question });
                }
            }
            Popup::VerifyRequest { req, who } => {
                if i == 0 {
                    matrix::drive_verification(self.client.clone(), req, true, self.tx.clone());
                    self.popup = Some(Popup::VerifyWaiting {
                        text: format!(
                            "Accepted request from {who}.\nWaiting for the other side to start emoji verification…"
                        ),
                    });
                } else {
                    tokio::spawn(async move {
                        let _ = req.cancel().await;
                    });
                }
            }
            Popup::VerifyEmoji { sas, .. } => {
                if i == 0 {
                    tokio::spawn(async move {
                        let _ = sas.confirm().await;
                    });
                    self.popup = Some(Popup::VerifyWaiting { text: "Confirmed. Waiting for the other side…".into() });
                } else {
                    tokio::spawn(async move {
                        let _ = sas.mismatch().await;
                    });
                }
            }
            Popup::IncomingCall { .. } => match i {
                0 => self.accept_call(false),
                1 => self.accept_call(true),
                _ => self.decline_call(),
            },
            other => self.popup = Some(other),
        }
    }

    fn open_message_menu(&mut self, idx: usize, x: u16, y: u16) {
        let Some(v) = self.view_mut() else { return };
        let Some(item) = v.items.get(idx).cloned() else { return };
        let Some(ev) = item.as_event() else { return };
        v.selected = Some(item.unique_id().clone());
        self.focus = Focus::Timeline;
        let mut items = Vec::new();
        if ev.can_be_replied_to() {
            items.push(MenuItem { label: "Reply".into(), action: Action::Reply });
        }
        if self.thread.is_none() && ev.event_id().is_some() {
            let label = match ev.content().thread_summary() {
                Some(ts) => format!(
                    "Open thread ({} {})",
                    ts.num_replies,
                    if ts.num_replies == 1 { "reply" } else { "replies" }
                ),
                None => "Reply in thread".into(),
            };
            items.push(MenuItem { label, action: Action::Thread });
        }
        if ev.is_own() && ev.is_editable() {
            items.push(MenuItem { label: "Edit".into(), action: Action::Edit });
        }
        if let Some(id) = ev.event_id() {
            let pinned = self.current_entry().map(|e| e.pinned.iter().any(|p| p == id)).unwrap_or(false);
            items.push(MenuItem { label: if pinned { "Unpin" } else { "Pin" }.into(), action: Action::Pin });
        }
        if let Some((_, _, kind)) = item_media(ev) {
            let label = match kind {
                MediaKind::Image => "Open image",
                MediaKind::Video => "Play video",
                MediaKind::Audio => "Play audio",
                MediaKind::File => "Open file",
            };
            items.push(MenuItem { label: label.into(), action: Action::Open });
            items.push(MenuItem { label: "Save attachment".into(), action: Action::Save });
        }
        items.push(MenuItem { label: "React…".into(), action: Action::React });
        let quick: String = QUICK_REACTIONS[..6].join(" ");
        let _ = quick;
        for r in &QUICK_REACTIONS[..4] {
            items.push(MenuItem { label: format!("React {r}"), action: Action::QuickReact(r.to_string()) });
        }
        if item_body(ev).is_some() {
            items.push(MenuItem { label: "Copy text".into(), action: Action::Copy });
        }
        items.push(MenuItem { label: "Details".into(), action: Action::Details });
        if ev.is_own() {
            items.push(MenuItem { label: "Delete".into(), action: Action::Delete });
        }
        let target = Some(item.unique_id().clone());
        self.popup = Some(Popup::Menu { x, y, items, selected: 0, target });
    }

    fn open_room_menu(&mut self, id: OwnedRoomId, x: u16, y: u16) {
        let Some(r) = self.all_rooms.iter().find(|r| r.id == id) else { return };
        let mut items = vec![MenuItem { label: "Open".into(), action: Action::RoomOpen(id.clone()) }];
        if r.kind == RoomKind::Invite {
            items.push(MenuItem { label: "Accept invite".into(), action: Action::Command("accept".into()) });
            items.push(MenuItem { label: "Decline invite".into(), action: Action::Command("decline".into()) });
        } else {
            items.push(MenuItem { label: "Mark as read".into(), action: Action::RoomRead(id.clone()) });
            items.push(MenuItem {
                label: if r.kind == RoomKind::Favourite {
                    "Remove from favourites".into()
                } else {
                    "Add to favourites".into()
                },
                action: Action::RoomFavourite(id.clone()),
            });
            items.push(MenuItem {
                label: if r.kind == RoomKind::LowPriority { "Normal priority".into() } else { "Low priority".into() },
                action: Action::RoomLowPriority(id.clone()),
            });
            items.push(MenuItem { label: "Leave room".into(), action: Action::RoomLeave(id.clone()) });
        }
        if matches!(items.get(1).map(|i| &i.action), Some(Action::Command(_))) {
            // invites act on the current room: open it first
            self.open_room(id);
        }
        self.popup = Some(Popup::Menu { x, y, items, selected: 0, target: None });
    }

    fn do_action(&mut self, a: Action) {
        match a {
            Action::Reply => self.cmd_reply(),
            Action::Thread => self.cmd_thread(),
            Action::Pin => self.cmd_pin(),
            Action::EndPoll(id) => {
                use matrix_sdk::ruma::events::poll::unstable_end::UnstablePollEndEventContent;
                self.send_event(UnstablePollEndEventContent::new("The poll has ended.", id).into(), "Poll ended");
            }
            Action::Mention(user_id, name) => {
                // put the name where the cursor is, as a mention
                let text = self.composer.text().to_string();
                let before = &text[..self.composer.cursor()];
                let sep = if before.is_empty() || before.ends_with(char::is_whitespace) { "" } else { " " };
                let suffix = if before.is_empty() { ": " } else { " " };
                self.composer.insert_str(&format!("{sep}{name}{suffix}"));
                self.mentions.push(Mention { name, user_id });
                self.focus = Focus::Composer;
            }
            Action::CopyText(text, what) => {
                self.kill_ring.push(text.clone(), false, false);
                copy_to_clipboard(&text);
                self.info(format!("Copied {what} (C-y to yank)"));
            }
            Action::Edit => self.cmd_edit(),
            Action::React => self.open_react_prompt(),
            Action::QuickReact(r) => self.react(r),
            Action::Delete => self.cmd_delete(),
            Action::Open => self.cmd_open(true),
            Action::Save => self.cmd_open(false),
            Action::Copy => self.cmd_copy(),
            Action::Details => self.cmd_details(),
            Action::RoomOpen(id) => {
                self.open_room(id);
                self.focus = Focus::Composer;
            }
            Action::RoomRead(id) => {
                if let Some(room) = self.client.get_room(&id) {
                    let tl = self.views.get(&ViewKey::room(id.clone())).map(|v| v.timeline.clone());
                    tokio::spawn(async move {
                        if let Some(tl) = tl {
                            let _ = tl.mark_as_read(ReceiptType::Read).await;
                        } else if let Ok(tl) = matrix_sdk_ui::timeline::TimelineBuilder::new(&room).build().await {
                            let _ = tl.mark_as_read(ReceiptType::Read).await;
                        }
                        let _ = room.set_unread_flag(false).await;
                    });
                }
            }
            Action::RoomFavourite(id) => {
                if let Some(room) = self.client.get_room(&id) {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        let fav = !room.is_favourite();
                        if let Err(e) = room.set_is_favourite(fav, None).await {
                            let _ = tx.send(AppEvent::Error(format!("{e}")));
                        }
                    });
                }
            }
            Action::RoomLowPriority(id) => {
                if let Some(room) = self.client.get_room(&id) {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        let low = !room.is_low_priority();
                        if let Err(e) = room.set_is_low_priority(low, None).await {
                            let _ = tx.send(AppEvent::Error(format!("{e}")));
                        }
                    });
                }
            }
            Action::RoomLeave(id) => {
                if let Some(room) = self.client.get_room(&id) {
                    let tx = self.tx.clone();
                    let name = self.all_rooms.iter().find(|r| r.id == id).map(|r| r.name.clone()).unwrap_or_default();
                    self.views.retain(|k, _| k.room != id);
                    if self.current.as_ref() == Some(&id) {
                        self.current = None;
                        self.thread = None;
                    }
                    tokio::spawn(async move {
                        match room.leave().await {
                            Ok(()) => {
                                let _ = tx.send(AppEvent::Status(format!("Left {name}")));
                            }
                            Err(e) => {
                                let _ = tx.send(AppEvent::Error(format!("Leave failed: {e}")));
                            }
                        }
                    });
                }
            }
            Action::Command(c) => self.run_command(&c),
        }
    }

    fn confirm_leave(&mut self) {
        let Some(id) = self.current.clone() else { return };
        let name = self.current_entry().map(|r| r.name.clone()).unwrap_or_default();
        self.popup =
            Some(Popup::Confirm { question: format!("Leave room “{name}”?"), action: Action::RoomLeave(id) });
    }

    // ------------------------------------------------------------------
    // Message actions

    /// Selected event, or the last event (own only if `own`).
    fn selected_or_last_event(&self, own: bool) -> Option<EventTimelineItem> {
        if let Some(e) = self.selected_event() {
            return Some(e);
        }
        let v = self.view()?;
        v.items.iter().rev().filter_map(|i| i.as_event()).find(|e| !own || e.is_own()).cloned()
    }

    fn cmd_reply(&mut self) {
        let Some(ev) = self.selected_or_last_event(false) else {
            self.error("Nothing to reply to");
            return;
        };
        let Some(event_id) = ev.event_id().map(|e| e.to_owned()) else {
            self.error("Can't reply to a message that hasn't been sent yet");
            return;
        };
        let snippet = item_body(&ev).unwrap_or_else(|| "…".into());
        self.mode = ComposeMode::Reply {
            event_id,
            who: sender_name(&ev),
            snippet: matrix::truncate(&snippet.replace('\n', " "), 80),
        };
        self.leave_timeline();
    }

    fn cmd_edit(&mut self) {
        let ev = match self.selected_event() {
            Some(e) => Some(e),
            None => self.selected_or_last_event(true),
        };
        let Some(ev) = ev else {
            self.error("Nothing to edit");
            return;
        };
        if !ev.is_own() || !ev.is_editable() {
            self.error("You can only edit your own text messages");
            return;
        }
        let body = item_body(&ev).unwrap_or_default();
        self.composer.set_text(&body);
        self.mode = ComposeMode::Edit { id: ev.identifier(), snippet: matrix::truncate(&body.replace('\n', " "), 80) };
        self.leave_timeline();
    }

    fn cmd_delete(&mut self) {
        let Some(ev) = self.selected_event() else {
            self.error("Select a message first (Up / click)");
            return;
        };
        if self.popup.is_none() {
            let snippet = item_body(&ev).map(|b| matrix::truncate(&b.replace('\n', " "), 50)).unwrap_or_default();
            let question = format!("Delete message “{snippet}”?");
            // re-enter through the confirm popup
            self.popup = Some(Popup::Confirm { question, action: Action::Command("__delete".into()) });
        }
    }

    fn really_delete(&mut self) {
        let Some(ev) = self.selected_event() else { return };
        let Some(v) = self.view() else { return };
        let tl = v.timeline.clone();
        let id = ev.identifier();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(e) = tl.redact(&id, None).await {
                let _ = tx.send(AppEvent::Error(format!("Delete failed: {e}")));
            }
        });
    }

    fn react(&mut self, key: String) {
        let Some(ev) = self.selected_or_last_event(false) else { return };
        let Some(v) = self.view() else { return };
        let tl = v.timeline.clone();
        let id = ev.identifier();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(e) = tl.toggle_reaction(&id, &key).await {
                let _ = tx.send(AppEvent::Error(format!("Reaction failed: {e}")));
            }
        });
    }

    fn cmd_copy(&mut self) {
        let Some(ev) = self.selected_event() else { return };
        if let Some(body) = item_body(&ev) {
            self.kill_ring.push(body.clone(), false, false);
            copy_to_clipboard(&body);
            self.info("Copied message text (C-y to yank)");
        }
    }

    fn cmd_details(&mut self) {
        let Some(ev) = self.selected_event() else { return };
        let ts = chrono::DateTime::from_timestamp_millis(u64::from(ev.timestamp().0) as i64)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        let mut text = format!(
            "From:   {} ({})\nTime:   {}\nEvent:  {}\n",
            sender_name(&ev),
            ev.sender(),
            ts,
            ev.event_id().map(|e| e.to_string()).unwrap_or_else(|| "(local echo)".into())
        );
        if let Some(info) = ev.encryption_info() {
            text.push_str(&format!(
                "Encrypted: yes (device {})\n",
                info.sender_device.as_ref().map(|d| d.to_string()).unwrap_or_default()
            ));
        } else {
            text.push_str("Encrypted: no\n");
        }
        use matrix_sdk_ui::timeline::TimelineEventShieldState as S;
        match ev.get_shield(false) {
            S::Red { code } => text.push_str(&format!("Warning:   {code:?}\n")),
            S::Grey { code } => text.push_str(&format!("Notice:    {code:?}\n")),
            S::None => {}
        }
        let receipts: Vec<String> = ev.read_receipts().keys().map(|u| u.to_string()).collect();
        if !receipts.is_empty() {
            text.push_str(&format!("Read by:   {}\n", receipts.join(", ")));
        }
        self.popup = Some(Popup::Info { title: "Message details".into(), text });
    }

    fn cmd_open(&mut self, open: bool) {
        // a voice message plays here (a click on it comes this way too)
        if open && self.toggle_voice() {
            return;
        }
        let ev = self.selected_event().or_else(|| {
            let v = self.view()?;
            v.items.iter().rev().filter_map(|i| i.as_event()).find(|e| item_media(e).is_some()).cloned()
        });
        let Some(ev) = ev else {
            self.error("No attachment here");
            return;
        };
        // a location opens on the map
        if let Some(m) = ev.content().as_message()
            && let MessageType::Location(l) = m.msgtype()
        {
            match parse_geo_uri(&l.geo_uri) {
                Some((lat, lon)) => {
                    let url = map_url(lat, lon);
                    let _ = matrix::spawn_external(&self.cfg.file_opener, std::path::Path::new(&url));
                    self.info(format!("Opening {url}"));
                }
                None => self.error(format!("Can't read the location {}", l.geo_uri)),
            }
            return;
        }
        let Some((source, filename, kind)) = item_media(&ev) else {
            // maybe a link in the body
            if let Some(body) = item_body(&ev)
                && let Some(url) =
                    body.split_whitespace().find(|w| w.starts_with("http://") || w.starts_with("https://"))
            {
                let _ = matrix::spawn_external(&self.cfg.file_opener, std::path::Path::new(url));
                self.info(format!("Opening {url}"));
                return;
            }
            self.error("This message has no attachment");
            return;
        };
        let opener = if open {
            Some(match kind {
                MediaKind::Image => self.cfg.image_viewer.clone(),
                MediaKind::Video => self.cfg.video_player.clone(),
                MediaKind::Audio => self.cfg.audio_player.clone(),
                MediaKind::File => self.cfg.file_opener.clone(),
            })
        } else {
            None
        };
        let dir = if open { self.paths.cache_dir.join("media") } else { self.cfg.download_dir() };
        matrix::download_and_open(self.client.clone(), source, filename, dir, opener, self.tx.clone());
    }

    // ------------------------------------------------------------------
    // Sending

    fn submit(&mut self) {
        let text = self.composer.text().to_string();
        if text.trim().is_empty() {
            return;
        }
        if self.pinned_view && !text.starts_with('/') {
            return self.error("This shows the pinned messages · Esc returns to the room to write");
        }
        self.hist_pos = None;
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            self.save_history();
        }
        if let Some(cmd) = text.strip_prefix('/')
            && !cmd.starts_with('/')
        {
            self.composer.take();
            self.run_command(cmd);
            return;
        }
        // "//foo" sends "/foo"
        let text = if text.starts_with("//") { text[1..].to_string() } else { text };
        self.composer.take();
        self.send_typing(false);
        let mentions = std::mem::take(&mut self.mentions);
        self.send_message(message_content(&text, &mentions));
    }

    fn send_message(&mut self, content: RoomMessageEventContentWithoutRelation) {
        let Some(v) = self.view_mut() else {
            self.error("No room selected");
            return;
        };
        v.scroll = 0;
        v.selected = None;
        let tl = v.timeline.clone();
        let tx = self.tx.clone();
        let mode = std::mem::replace(&mut self.mode, ComposeMode::Normal);
        tokio::spawn(async move {
            use matrix_sdk::room::edit::EditedContent;
            let r = match mode {
                ComposeMode::Normal => {
                    let c: RoomMessageEventContent = content.with_relation(None);
                    tl.send(c.into()).await.map(|_| ())
                }
                ComposeMode::Reply { event_id, .. } => tl.send_reply(content, event_id).await.map(|_| ()),
                ComposeMode::Edit { id, .. } => tl.edit(&id, EditedContent::RoomMessage(content)).await,
            };
            if let Err(e) = r {
                let _ = tx.send(AppEvent::Error(format!("Send failed: {e}")));
            }
        });
    }

    pub fn run_command(&mut self, line: &str) {
        let line = line.trim();
        let (cmd, arg) = match line.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (line, ""),
        };
        let cmd = cmd.trim_start_matches('/');
        // allow unique prefixes
        let cmd_full: String = if COMMANDS.iter().any(|(c, _)| *c == cmd) || cmd.starts_with("__") {
            cmd.to_string()
        } else {
            let m: Vec<&str> = COMMANDS.iter().map(|(c, _)| *c).filter(|c| c.starts_with(cmd)).collect();
            if m.len() == 1 { m[0].to_string() } else { cmd.to_string() }
        };
        let client = self.client.clone();
        let tx = self.tx.clone();
        let room = self.current.as_ref().and_then(|r| client.get_room(r));
        macro_rules! need_room {
            () => {
                match room.clone() {
                    Some(r) => r,
                    None => {
                        self.error("No room selected");
                        return;
                    }
                }
            };
        }
        match cmd_full.as_str() {
            "" => {}
            "help" => self.popup = Some(Popup::Help { scroll: 0 }),
            "quit" | "q" => self.quit = true,
            "__delete" => self.really_delete(),
            "join" => {
                if arg.is_empty() {
                    self.open_prompt(PromptKind::Command, "M-x ", "join #");
                    return;
                }
                let arg = arg.to_string();
                tokio::spawn(async move {
                    match RoomOrAliasId::parse(&arg) {
                        Ok(id) => match client.join_room_by_id_or_alias(&id, &[]).await {
                            Ok(room) => {
                                let _ = tx.send(AppEvent::Status(format!("Joined {arg}")));
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                let _ = tx.send(AppEvent::OpenRoom(room.room_id().to_owned()));
                            }
                            Err(e) => {
                                let _ = tx.send(AppEvent::Error(format!("Join failed: {e}")));
                            }
                        },
                        Err(_) => {
                            let _ = tx.send(AppEvent::Error("Use #alias:server or !roomid:server".into()));
                        }
                    }
                });
            }
            "leave" => self.confirm_leave(),
            "invite" => {
                let room = need_room!();
                // a name (or nothing) opens the search
                let Ok(uid) = UserId::parse(arg) else {
                    self.open_invite(arg);
                    return;
                };
                tokio::spawn(async move {
                    match room.invite_user_by_id(&uid).await {
                        Ok(()) => {
                            let _ = tx.send(AppEvent::Status(format!("Invited {uid}")));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Invite failed: {e}")));
                        }
                    }
                });
            }
            "dm" => {
                let Ok(uid) = UserId::parse(arg) else {
                    self.error("Usage: dm @user:server");
                    return;
                };
                if let Some(room) = client.get_dm_room(&uid) {
                    self.open_room(room.room_id().to_owned());
                    return;
                }
                tokio::spawn(async move {
                    match client.create_dm(&uid).await {
                        Ok(room) => {
                            let _ = tx.send(AppEvent::Status(format!("Started chat with {uid}")));
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let _ = tx.send(AppEvent::OpenRoom(room.room_id().to_owned()));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Could not create DM: {e}")));
                        }
                    }
                });
            }
            "create" => {
                if arg.is_empty() {
                    self.error("Usage: create <room name>");
                    return;
                }
                let name = arg.to_string();
                tokio::spawn(async move {
                    use matrix_sdk::ruma::api::client::room::create_room::v3::Request;
                    use matrix_sdk::ruma::events::{InitialStateEvent, room::encryption::RoomEncryptionEventContent};
                    let mut req = Request::new();
                    req.name = Some(name.clone());
                    req.initial_state = vec![
                        InitialStateEvent::with_empty_state_key(RoomEncryptionEventContent::with_recommended_defaults())
                            .to_raw_any(),
                    ];
                    match client.create_room(req).await {
                        Ok(room) => {
                            let _ = tx.send(AppEvent::Status(format!("Created {name}")));
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let _ = tx.send(AppEvent::OpenRoom(room.room_id().to_owned()));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Create failed: {e}")));
                        }
                    }
                });
            }
            "topic" => {
                let room = need_room!();
                let t = arg.to_string();
                tokio::spawn(async move {
                    if let Err(e) = room.set_room_topic(&t).await {
                        let _ = tx.send(AppEvent::Error(format!("{e}")));
                    }
                });
            }
            "name" => {
                let room = need_room!();
                let t = arg.to_string();
                tokio::spawn(async move {
                    if let Err(e) = room.set_name(t).await {
                        let _ = tx.send(AppEvent::Error(format!("{e}")));
                    }
                });
            }
            "upload" => {
                let Some(v) = self.view() else {
                    self.error("No room selected");
                    return;
                };
                if arg.is_empty() {
                    self.open_prompt(PromptKind::Command, "M-x ", "upload ~/");
                    return;
                }
                let path = expand_tilde(arg);
                if !path.is_file() {
                    self.error(format!("No such file: {}", path.display()));
                    return;
                }
                matrix::upload_file(v.timeline.clone(), path, tx);
            }
            "me" => {
                if !arg.is_empty() {
                    self.send_message(RoomMessageEventContentWithoutRelation::emote_markdown(arg));
                }
            }
            "plain" => {
                if !arg.is_empty() {
                    self.send_message(RoomMessageEventContentWithoutRelation::text_plain(arg));
                }
            }
            "react" => {
                if arg.is_empty() {
                    self.open_react_prompt();
                } else {
                    self.react(arg.to_string());
                }
            }
            "reply" => self.cmd_reply(),
            "thread" => self.cmd_thread(),
            "members" => self.cmd_members(),
            "pin" => self.cmd_pin(),
            "poll" => self.cmd_poll(arg),
            "location" => {
                let Some((lat, lon, desc)) = parse_location_arg(arg) else {
                    return self.error("Usage: location <latitude>, <longitude> [description]");
                };
                let Some(tl) = self.view().map(|v| v.timeline.clone()) else { return };
                let geo = format!("geo:{lat},{lon}");
                let desc = (!desc.is_empty()).then(|| desc.to_string());
                let body = match &desc {
                    Some(d) => format!("{d} ({})", map_url(lat, lon)),
                    None => format!("Location {}", map_url(lat, lon)),
                };
                tokio::spawn(async move {
                    match tl.send_location(body, geo, desc, None, None, None).await {
                        Ok(_) => {
                            let _ = tx.send(AppEvent::Status("Location sent".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Sending failed: {e}")));
                        }
                    }
                });
            }
            "pinned" => self.open_pinned(),
            "voice" => self.start_recording(),
            "profile" => self.open_profile(),
            "nick" => {
                if arg.is_empty() {
                    return self.profile_action("name");
                }
                matrix::set_display_name(self.client.clone(), arg.to_string(), self.tx.clone());
            }
            "avatar" => {
                if arg.is_empty() {
                    return self.profile_action("picture");
                }
                let path = expand_tilde(arg);
                if !path.is_file() {
                    return self.error(format!("No such file: {}", path.display()));
                }
                matrix::set_avatar(self.client.clone(), path, self.tx.clone());
            }
            "avatar-remove" => matrix::remove_avatar(self.client.clone(), self.tx.clone()),
            "spaces" => self.open_spaces(),
            "edit" => self.cmd_edit(),
            "delete" | "redact" => self.cmd_delete(),
            "open" => self.cmd_open(true),
            "save" => self.cmd_open(false),
            "accept" => {
                let room = need_room!();
                let rid = room.room_id().to_owned();
                tokio::spawn(async move {
                    match room.join().await {
                        Ok(()) => {
                            let _ = tx.send(AppEvent::Status("Joined".into()));
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            let _ = tx.send(AppEvent::OpenRoom(rid));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Join failed: {e}")));
                        }
                    }
                });
                self.focus = Focus::Composer;
            }
            "decline" => {
                let room = need_room!();
                self.current = None;
                tokio::spawn(async move {
                    match room.leave().await {
                        Ok(()) => {
                            let _ = tx.send(AppEvent::Status("Invite declined".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Decline failed: {e}")));
                        }
                    }
                });
            }
            "verify" => {
                let user = if arg.is_empty() {
                    None
                } else {
                    match UserId::parse(arg) {
                        Ok(u) => Some(u),
                        Err(_) => {
                            self.error("Usage: verify [@user:server]");
                            return;
                        }
                    }
                };
                let own = user.is_none();
                self.popup = Some(Popup::VerifyWaiting {
                    text: if own {
                        "Verification request sent to your other sessions.\nAccept it in Element (or another client) and choose emoji verification…".into()
                    } else {
                        "Verification request sent.\nWaiting for the other user to accept…".into()
                    },
                });
                tokio::spawn(async move {
                    match matrix::request_verification(&client, user).await {
                        Ok(req) => matrix::drive_verification(client, req, false, tx),
                        Err(e) => {
                            let _ = tx.send(AppEvent::VerificationCancelled(format!("{e}")));
                        }
                    }
                });
            }
            "recover" => {
                if arg.is_empty() {
                    self.open_prompt(PromptKind::Recover, "Recovery key (or passphrase): ", "");
                    return;
                }
                let key = arg.to_string();
                self.info("Recovering keys…");
                tokio::spawn(async move {
                    match client.encryption().recovery().recover(&key).await {
                        Ok(()) => {
                            let _ = tx.send(AppEvent::Status("Recovery complete, encrypted history unlocked".into()));
                            let _ = tx.send(AppEvent::VerificationDone("Session unlocked with recovery key".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Recovery failed: {e}")));
                        }
                    }
                });
            }
            "setup-recovery" => {
                self.info("Setting up recovery…");
                tokio::spawn(async move {
                    match client.encryption().recovery().enable().wait_for_backups_to_upload().await {
                        Ok(key) => {
                            let _ = tx.send(AppEvent::RecoveryKey(key));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!(
                                "Could not set up recovery: {e} (if you already have a key, use `recover`)"
                            )));
                        }
                    }
                });
            }
            "e2ee" => {
                let e2ee = self.e2ee.clone();
                let verified = self.verified;
                tokio::spawn(async move {
                    let mut text = String::new();
                    if let Some(d) = client.device_id() {
                        text.push_str(&format!("Device:      {d}\n"));
                    }
                    if let Ok(Some(dev)) = client.encryption().get_own_device().await {
                        text.push_str(&format!(
                            "Fingerprint: {}\n",
                            dev.ed25519_key().map(|k| k.to_base64()).unwrap_or_default()
                        ));
                    }
                    text.push_str(&format!(
                        "Verified:    {}\n",
                        match verified {
                            Some(true) => "yes",
                            Some(false) => "no — run `verify` or `recover`",
                            None => "unknown",
                        }
                    ));
                    text.push_str(&format!("Recovery:    {e2ee}\n"));
                    if let Some(cs) = client.encryption().cross_signing_status().await {
                        text.push_str(&format!(
                            "Cross-signing keys: master {} / self-signing {} / user-signing {}\n",
                            yn(cs.has_master),
                            yn(cs.has_self_signing),
                            yn(cs.has_user_signing)
                        ));
                    }
                    text.push_str("\nTo read old encrypted messages on this device either\n  • verify:  M-x verify  (confirm emojis on another logged-in device), or\n  • recover: M-x recover (enter your recovery key / security key).");
                    let _ = tx.send(AppEvent::Info("Encryption".into(), text));
                });
            }
            "read" => {
                if let Some(id) = self.current.clone() {
                    self.do_action(Action::RoomRead(id));
                }
            }
            "favourite" | "fav" => {
                if let Some(id) = self.current.clone() {
                    self.do_action(Action::RoomFavourite(id));
                }
            }
            "lowpriority" => {
                if let Some(id) = self.current.clone() {
                    self.do_action(Action::RoomLowPriority(id));
                }
            }
            "mouse" => self.toggle_mouse(),
            "images" => {
                self.cfg.image_previews = !self.cfg.image_previews;
                self.clear_screen = true;
                self.info(format!("Image previews {}", if self.cfg.image_previews { "on" } else { "off" }));
            }
            "avatars" => {
                self.cfg.avatars = !self.cfg.avatars;
                self.clear_screen = true;
                self.info(format!("Avatars {}", if self.cfg.avatars { "on" } else { "off" }));
            }
            "icons" => {
                let on = !crate::icons::emoji();
                crate::icons::set_emoji(on);
                self.clear_screen = true;
                self.info(format!(
                    "Icons: {} (set icons = \"{}\" in config.toml to keep it)",
                    if on { "emoji" } else { "text" },
                    if on { "emoji" } else { "text" }
                ));
            }
            "search" => {
                self.start_isearch(true);
                if !arg.is_empty() {
                    if let Some(s) = self.isearch.as_mut() {
                        s.editor.set_text(arg);
                    }
                    self.isearch_step(true);
                }
            }
            "call" => self.start_call(false),
            "videocall" => self.start_call(true),
            "hangup" => {
                if self.call.is_some() {
                    self.end_call("user_hangup", None);
                } else {
                    self.error("No active call");
                }
            }
            "answer" => {
                if matches!(self.popup, Some(Popup::IncomingCall { .. })) {
                    self.popup = None;
                }
                self.accept_call(arg == "video");
            }
            "mute" => self.toggle_mute(),
            "logout" => {
                self.popup = Some(Popup::Confirm {
                    question: "Log out and delete local encryption keys? Make sure you have a recovery key!".into(),
                    action: Action::Command("__logout".into()),
                });
            }
            "__logout" => {
                let paths = Paths {
                    config_file: self.paths.config_file.clone(),
                    data_dir: self.paths.data_dir.clone(),
                    cache_dir: self.paths.cache_dir.clone(),
                };
                self.info("Logging out…");
                tokio::spawn(async move {
                    let _ = matrix::logout(&client, &paths).await;
                    let _ = tx.send(AppEvent::LoggedOut);
                });
            }
            other => self.error(format!("Unknown command: {other} (M-x help)")),
        }
    }
}

fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn key_name(k: &KeyEvent) -> String {
    let mut s = String::new();
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        s.push_str("C-");
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        s.push_str("M-");
    }
    match k.code {
        KeyCode::Char(c) => s.push(c),
        other => s.push_str(&format!("{other:?}")),
    }
    s
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

fn common_prefix(v: &[String]) -> String {
    let Some(first) = v.first() else { return String::new() };
    let mut end = first.len();
    for s in v.iter().skip(1) {
        end = end.min(first.bytes().zip(s.bytes()).take_while(|(a, b)| a == b).count());
    }
    while !first.is_char_boundary(end) {
        end -= 1;
    }
    first[..end].to_string()
}

fn path_completions(partial: &str) -> Vec<String> {
    let (dir_part, file_part) = match partial.rfind('/') {
        Some(i) => (&partial[..=i], &partial[i + 1..]),
        None => ("", partial),
    };
    let dir = if dir_part.is_empty() { PathBuf::from(".") } else { expand_tilde(dir_part) };
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with(file_part) || (name.starts_with('.') && !file_part.starts_with('.')) {
                return None;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            Some(format!("{dir_part}{name}{}", if is_dir { "/" } else { "" }))
        })
        .collect();
    out.sort();
    out.truncate(200);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        assert_eq!(parse_geo_uri("geo:48.19885,16.36994;u=10"), Some((48.19885, 16.36994)));
        assert_eq!(parse_geo_uri("geo:91,0"), None);
        assert_eq!(
            parse_location_arg("48.2082, 16.3738 Stephansplatz"),
            Some((48.2082, 16.3738, "Stephansplatz".to_string()))
        );
        assert_eq!(parse_location_arg("48.2082 16.3738"), Some((48.2082, 16.3738, String::new())));
        assert_eq!(parse_location_arg("geo:48.2,16.3 Wien Mitte"), Some((48.2, 16.3, "Wien Mitte".to_string())));
        assert_eq!(parse_location_arg("Stephansplatz"), None);
    }

    #[test]
    fn mentions_become_links() {
        let m = vec![Mention { name: "Carol Ann".into(), user_id: "@carol:localhost".try_into().unwrap() }];
        let c = message_content("Carol Ann: hi @room", &m);
        let mentions = c.mentions.unwrap();
        assert!(mentions.room);
        assert!(mentions.user_ids.contains(<&UserId>::try_from("@carol:localhost").unwrap()));
        let MessageType::Text(t) = c.msgtype else { panic!("not text") };
        assert!(t.formatted.unwrap().body.contains(r#"<a href="https://matrix.to/#/@carol:localhost">Carol Ann</a>"#));
    }
}
