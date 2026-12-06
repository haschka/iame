//! Matrix side of the client: login, session persistence, sync, room list,
//! timelines, media and verification. Everything here runs in background
//! tasks and reports to the UI through [`AppEvent`]s.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::{
    Client, LoopCtrl, Room, RoomState, SessionChange,
    authentication::{AuthSession, matrix::MatrixSession, oauth::OAuthSession},
    config::SyncSettings,
    encryption::{
        BackupDownloadStrategy, EncryptionSettings,
        verification::{SasState, SasVerification, VerificationRequest, VerificationRequestState},
    },
    event_handler::Ctx,
    media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings},
    ruma::{
        OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId, UInt, UserId,
        api::client::filter::FilterDefinition,
        api::client::sync::sync_events::v3::Filter,
        events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent,
            key::verification::request::ToDeviceKeyVerificationRequestEvent,
            room::{
                MediaSource,
                message::{MessageType, OriginalSyncRoomMessageEvent},
            },
            typing::SyncTypingEvent,
        },
    },
};
use matrix_sdk_base::latest_event::LatestEventValue;
use matrix_sdk_ui::{
    Timeline,
    eyeball_im::{Vector, VectorDiff},
    timeline::{TimelineBuilder, TimelineFocus, TimelineItem, TimelineReadReceiptTracking},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc::UnboundedSender};

use crate::config::Paths;

/// A timeline shown in the conversation pane: a room's main timeline,
/// one of its threads, or its pinned messages.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ViewKey {
    pub room: OwnedRoomId,
    /// The thread root, for a thread.
    pub thread: Option<OwnedEventId>,
    /// The room's pinned messages.
    pub pinned: bool,
}

impl ViewKey {
    pub fn room(room: OwnedRoomId) -> Self {
        Self { room, thread: None, pinned: false }
    }
}

/// Events sent from background tasks to the UI loop.
pub enum AppEvent {
    Rooms(Vec<RoomEntry>),
    SyncState(SyncStatus),
    TimelineReady(ViewKey, Arc<Timeline>, Vector<Arc<TimelineItem>>, futures_util::future::AbortHandle),
    TimelineDiff(ViewKey, Vec<VectorDiff<Arc<TimelineItem>>>),
    PaginationDone(ViewKey, bool),
    Image(String, Option<image::DynamicImage>),
    Status(String),
    Error(String),
    Typing(OwnedRoomId, Vec<String>),
    VerificationRequest(VerificationRequest),
    SasEmojis(SasVerification, Vec<(String, String)>, Option<(u16, u16, u16)>),
    VerificationDone(String),
    VerificationCancelled(String),
    E2eeState(String),
    Verified(bool),
    Info(String, String),
    RecoveryKey(String),
    OpenRoom(OwnedRoomId),
    CallSignal(crate::call::Signal),
    CallMedia(String, crate::media::MediaEvent),
    CallReady(String, Option<OwnedUserId>, crate::media::IceServers),
    LoggedOut,
    /// Contents of the primary selection, read for a middle-click paste.
    PastePrimary(String),
    /// The joined members of a room.
    Members(OwnedRoomId, Vec<MemberInfo>),
    /// The replies of a thread (root, number of replies it had, then each
    /// reply's event ID and text, oldest first), for searching a room.
    ThreadTexts(OwnedEventId, u32, Vec<(OwnedEventId, String)>),
    /// Answer to user directory search number `.0`.
    UserSearch(u64, std::result::Result<Vec<UserHit>, String>),
    /// The joined spaces, top-level ones each followed by their subspaces.
    Spaces(Vec<SpaceEntry>),
    /// Our own profile: display name and picture.
    Profile(Option<String>, Option<OwnedMxcUri>),
    /// A voice message is downloaded and can be played.
    VoiceReady(OwnedEventId, PathBuf),
    /// The rooms of a space, joined or not (its directory).
    SpaceRooms(OwnedRoomId, std::result::Result<Vec<SpaceChild>, String>),
}

/// A joined space, for filtering the room list.
#[derive(Clone, Debug)]
pub struct SpaceEntry {
    pub id: OwnedRoomId,
    pub name: String,
    /// 0 for a top-level space, 1 for a space inside one.
    pub level: u8,
    /// Every room in the space, including those in its subspaces.
    pub rooms: HashSet<OwnedRoomId>,
}

/// A room listed in a space's directory.
#[derive(Clone, Debug)]
pub struct SpaceChild {
    pub id: OwnedRoomId,
    pub name: String,
    pub topic: Option<String>,
    pub members: u64,
    pub joined: bool,
    pub is_space: bool,
    pub via: Vec<matrix_sdk::ruma::OwnedServerName>,
}

/// The spaces of the space filters: each top-level space with every room
/// below it, then its subspaces (the SDK lists the direct children of a
/// top-level space and the whole tree below a subspace).
fn space_entries(filters: &Vector<matrix_sdk_ui::spaces::SpaceFilter>) -> Vec<SpaceEntry> {
    let entry = |f: &matrix_sdk_ui::spaces::SpaceFilter, rooms: HashSet<OwnedRoomId>| SpaceEntry {
        id: f.space_room.room_id.clone(),
        name: f.space_room.display_name.clone(),
        level: f.level.min(1),
        rooms,
    };
    let mut out = Vec::new();
    for top in filters.iter().filter(|f| f.level == 0) {
        let subs: Vec<_> =
            filters.iter().filter(|f| f.level > 0 && top.descendants.contains(&f.space_room.room_id)).collect();
        let mut rooms: HashSet<OwnedRoomId> = top.descendants.iter().cloned().collect();
        for s in &subs {
            rooms.extend(s.descendants.iter().cloned());
        }
        out.push(entry(top, rooms));
        for s in subs {
            out.push(entry(s, s.descendants.iter().cloned().collect()));
        }
    }
    out
}

/// Every room in the tree of `space`, as its server's hierarchy lists it:
/// this includes rooms in subspaces we have not joined, whose contents
/// the joined rooms alone do not tell.
async fn space_tree(client: &Client, space: &OwnedRoomId) -> HashSet<OwnedRoomId> {
    use matrix_sdk::ruma::api::client::space::get_hierarchy;
    let mut out = HashSet::new();
    let mut from: Option<String> = None;
    for _ in 0..10 {
        let mut req = get_hierarchy::v1::Request::new(space.clone());
        req.from = from.take();
        req.limit = Some(UInt::from(100u32));
        let Ok(resp) = client.send(req).await else { break };
        out.extend(resp.rooms.into_iter().map(|r| r.summary.room_id));
        match resp.next_batch {
            Some(t) => from = Some(t),
            None => break,
        }
    }
    out.remove(space);
    out
}

/// Keep the UI's list of spaces current: the SDK's spaces, with the rooms
/// of each completed from the server's hierarchy.
fn start_spaces(client: Client, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let service = matrix_sdk_ui::spaces::SpaceService::new(client.clone()).await;
        let (mut filters, mut stream) = service.subscribe_to_space_filters().await;
        let mut trees: HashMap<OwnedRoomId, HashSet<OwnedRoomId>> = HashMap::new();
        loop {
            let mut entries = space_entries(&filters);
            // what is known now at once, the rest when the server has answered
            for e in &mut entries {
                if let Some(t) = trees.get(&e.id) {
                    e.rooms.extend(t.iter().cloned());
                }
            }
            if tx.send(AppEvent::Spaces(entries.clone())).is_err() {
                break;
            }
            let mut grew = false;
            for e in &mut entries {
                let t = space_tree(&client, &e.id).await;
                if trees.get(&e.id) != Some(&t) {
                    grew = true;
                    trees.insert(e.id.clone(), t.clone());
                }
                e.rooms.extend(t);
            }
            if grew && tx.send(AppEvent::Spaces(entries)).is_err() {
                break;
            }
            // a change of the joined spaces, or every few minutes, since a
            // room can be added to a space we have not joined
            match tokio::time::timeout(Duration::from_secs(300), stream.next()).await {
                Ok(Some(diffs)) => {
                    for d in diffs {
                        d.apply(&mut filters);
                    }
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
    });
}

/// Load the directory of a space: the rooms in it, joined or not.
pub fn load_space_rooms(client: Client, space: OwnedRoomId, tx: UnboundedSender<AppEvent>) {
    use matrix_sdk_ui::spaces::{SpaceRoomList, room_list::SpaceRoomListPaginationState};
    tokio::spawn(async move {
        let list = SpaceRoomList::new(client, space.clone()).await;
        // a space's directory comes in pages; a few hundred rooms is plenty
        for _ in 0..20 {
            if let Err(e) = list.paginate().await {
                let _ = tx.send(AppEvent::SpaceRooms(space, Err(e.to_string())));
                return;
            }
            if matches!(list.pagination_state(), SpaceRoomListPaginationState::Idle { end_reached: true }) {
                break;
            }
        }
        let rooms = list
            .rooms()
            .await
            .into_iter()
            .map(|r| SpaceChild {
                joined: r.state == Some(RoomState::Joined),
                is_space: r.room_type == Some(matrix_sdk::ruma::room::RoomType::Space),
                id: r.room_id,
                name: r.display_name,
                topic: r.topic,
                members: r.num_joined_members,
                via: r.via,
            })
            .collect();
        let _ = tx.send(AppEvent::SpaceRooms(space, Ok(rooms)));
    });
}

/// A user found in the server's user directory.
#[derive(Clone, Debug)]
pub struct UserHit {
    pub user_id: OwnedUserId,
    pub name: Option<String>,
}

/// Search the server's user directory for `term` (names and IDs) and
/// send the result as [`AppEvent::UserSearch`] numbered `seq`. Waits a
/// moment first, so that typing a name sends one search, not one per key:
/// the caller only uses the answer to its latest search.
pub fn search_users(client: Client, seq: u64, term: String, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut r: std::result::Result<Vec<UserHit>, String> = client
            .search_users(&term, 30)
            .await
            .map(|resp| {
                resp.results.into_iter().map(|u| UserHit { user_id: u.user_id, name: u.display_name }).collect()
            })
            .map_err(|e| e.to_string());
        // a complete Matrix ID the directory does not list: ask for the
        // profile, so the dialog can show who it is
        if let Ok(uid) = UserId::parse(term.trim())
            && r.as_ref().map(|v| !v.iter().any(|h| h.user_id == uid)).unwrap_or(true)
            && let Ok(profile) = client.account().fetch_user_profile_of(&uid).await
        {
            use matrix_sdk::ruma::api::client::profile::DisplayName;
            let name = profile.get_static::<DisplayName>().ok().flatten();
            let hit = UserHit { user_id: uid, name };
            match &mut r {
                Ok(v) => v.insert(0, hit),
                Err(_) => r = Ok(vec![hit]),
            }
        }
        let _ = tx.send(AppEvent::UserSearch(seq, r));
    });
}

/// Fetch the text of the replies of each thread in `roots` (root and its
/// number of replies), decrypted where the keys are at hand, and send it
/// as [`AppEvent::ThreadTexts`]. A room's main timeline leaves thread
/// replies out, so this is what lets a search find them.
pub fn load_thread_texts(room: Room, roots: Vec<(OwnedEventId, u32)>, tx: UnboundedSender<AppEvent>) {
    use matrix_sdk::room::{IncludeRelations, RelationsOptions};
    use matrix_sdk::ruma::{api::Direction, events::relation::RelationType};
    tokio::spawn(async move {
        for (root, count) in roots {
            let mut texts: Vec<(OwnedEventId, String)> = Vec::new();
            let mut from: Option<String> = None;
            // a few pages are plenty for a thread; stop there regardless
            for _ in 0..10 {
                let opts = RelationsOptions {
                    from: from.take(),
                    dir: Direction::Backward,
                    limit: Some(UInt::from(100u32)),
                    include_relations: IncludeRelations::RelationsOfType(RelationType::Thread),
                    recurse: false,
                };
                let Ok(rel) = room.relations(root.clone(), opts).await else { break };
                for ev in &rel.chunk {
                    if let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(m))) =
                        ev.raw().deserialize()
                        && let Some(o) = m.as_original()
                        // edits are relations of the reply, not of the thread
                        && o.content.relates_to.as_ref().map(|r| r.rel_type()) != Some(Some(RelationType::Replacement))
                    {
                        texts.push((o.event_id.clone(), o.content.body().to_string()));
                    }
                }
                match rel.prev_batch_token {
                    Some(t) => from = Some(t),
                    None => break,
                }
            }
            texts.reverse();
            if tx.send(AppEvent::ThreadTexts(root, count, texts)).is_err() {
                break;
            }
        }
    });
}

/// A joined member of a room, for the member list and name completion.
#[derive(Clone, Debug)]
pub struct MemberInfo {
    pub user_id: OwnedUserId,
    pub name: String,
    /// Sort key: the power level, with room creators (who have unlimited
    /// power from room version 12) above everyone.
    pub power: i64,
    pub role: &'static str,
    /// Whether their cross-signing identity is verified; `None` when not
    /// looked up or when they have none.
    pub verified: Option<bool>,
    /// Invited, not joined yet.
    pub invited: bool,
}

/// Load the joined and invited members of `room` (asking the server for the full list
/// if lazy loading left it incomplete) and send them as
/// [`AppEvent::Members`], most powerful first. `verification` also looks
/// up whether each member is verified, which the member list shows.
pub fn load_members(client: Client, room: Room, verification: bool, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
        let wanted = matrix_sdk::RoomMemberships::JOIN | matrix_sdk::RoomMemberships::INVITE;
        let members = match room.members(wanted).await {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Could not load the members: {e}")));
                return;
            }
        };
        // verification state is only worth its lookups in rooms of people
        let verification = verification && members.len() <= 500;
        let mut out = Vec::with_capacity(members.len());
        for m in members {
            let (power, role) = match m.power_level() {
                UserPowerLevel::Infinite => (i64::MAX, "Owner"),
                UserPowerLevel::Int(p) => {
                    let p = i64::from(p);
                    (
                        p,
                        if p >= 100 {
                            "Admin"
                        } else if p >= 50 {
                            "Moderator"
                        } else {
                            ""
                        },
                    )
                }
                _ => (0, ""),
            };
            let verified = if verification {
                match client.encryption().get_user_identity(m.user_id()).await {
                    Ok(Some(id)) => Some(id.is_verified()),
                    _ => None,
                }
            } else {
                None
            };
            let invited = *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Invite;
            out.push(MemberInfo {
                user_id: m.user_id().to_owned(),
                name: m.name().to_string(),
                power,
                role: if invited { "invited" } else { role },
                verified,
                invited,
            });
        }
        // joined members by power, then the invited
        out.sort_by(|a, b| {
            a.invited
                .cmp(&b.invited)
                .then(b.power.cmp(&a.power))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let _ = tx.send(AppEvent::Members(room.room_id().to_owned(), out));
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SyncStatus {
    Connecting,
    Ok,
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum RoomKind {
    Invite,
    Favourite,
    Dm,
    Room,
    LowPriority,
}

impl RoomKind {
    pub fn title(self) -> &'static str {
        match self {
            RoomKind::Invite => "Invites",
            RoomKind::Favourite => "Favourites",
            RoomKind::Dm => "People",
            RoomKind::Room => "Rooms",
            RoomKind::LowPriority => "Low priority",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RoomEntry {
    pub id: OwnedRoomId,
    pub name: String,
    pub avatar: Option<OwnedMxcUri>,
    pub kind: RoomKind,
    pub unread: u64,
    pub highlight: u64,
    pub marked_unread: bool,
    pub last_ts: u64,
    pub preview: String,
    pub encrypted: bool,
    pub topic: String,
    pub members: u64,
    /// The pinned messages of the room.
    pub pinned: Vec<OwnedEventId>,
}

// ---------------------------------------------------------------------------
// Session handling

/// What is kept between runs to log in again without asking. A session
/// is either one of the original Matrix login API (password, SSO) or an
/// OAuth 2.0 one.
#[derive(Clone, Serialize, Deserialize)]
struct SessionFile {
    homeserver: String,
    passphrase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<MatrixSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth: Option<OAuthSession>,
}

impl SessionFile {
    /// The file for the session `client` has now.
    fn of(client: &Client, homeserver: String, passphrase: String) -> Result<Self> {
        let (session, oauth) = match client.session().ok_or_else(|| anyhow!("no session after login"))? {
            AuthSession::Matrix(s) => (Some(s), None),
            AuthSession::OAuth(s) => (None, Some(*s)),
            _ => bail!("unsupported kind of session"),
        };
        Ok(Self { homeserver, passphrase, session, oauth })
    }
}

/// Write the session file again whenever the client refreshes its access
/// token (OAuth sessions do every few minutes), so that the next start
/// has a token that still works.
pub fn persist_session_changes(client: Client, paths: Paths) {
    tokio::spawn(async move {
        let mut changes = client.subscribe_to_session_changes();
        while let Ok(change) = changes.recv().await {
            if let SessionChange::TokensRefreshed = change {
                let Ok(file) = std::fs::read(paths.session_file()) else { continue };
                let Ok(old) = serde_json::from_slice::<SessionFile>(&file) else { continue };
                match SessionFile::of(&client, old.homeserver, old.passphrase) {
                    Ok(new) => {
                        if let Err(e) = save_session(&paths, &new) {
                            tracing::warn!("could not save the refreshed session: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("no session to save after refresh: {e}"),
                }
            }
        }
    });
}

fn random_passphrase() -> String {
    use std::io::Read;
    let mut buf = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        buf[..16].copy_from_slice(&t.as_nanos().to_le_bytes());
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn encryption_settings() -> EncryptionSettings {
    EncryptionSettings {
        auto_enable_cross_signing: true,
        backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
        auto_enable_backups: true,
    }
}

async fn build_client(paths: &Paths, homeserver: &str, passphrase: &str, by_server_name: bool) -> Result<Client> {
    let mut b = Client::builder()
        .sqlite_store(paths.store_dir(), Some(passphrase))
        .with_encryption_settings(encryption_settings())
        // OAuth access tokens expire; refresh them as needed
        .handle_refresh_tokens()
        // threads: replies in a thread stay out of the room's main timeline,
        // and read receipts and unread counts are kept per thread
        .with_threading_support(matrix_sdk::ThreadingSupport::Enabled { with_subscriptions: false });
    b = if by_server_name { b.server_name_or_homeserver_url(homeserver) } else { b.homeserver_url(homeserver) };
    Ok(b.build().await?)
}

fn save_session(paths: &Paths, file: &SessionFile) -> Result<()> {
    let p = paths.session_file();
    let data = serde_json::to_vec_pretty(file)?;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(&data)?;
    Ok(())
}

/// Restore a previously saved session, if any.
pub async fn restore(paths: &Paths) -> Result<Option<Client>> {
    let p = paths.session_file();
    if !p.exists() {
        return Ok(None);
    }
    let file: SessionFile = serde_json::from_slice(&std::fs::read(&p)?)?;
    let client = build_client(paths, &file.homeserver, &file.passphrase, false).await?;
    match (file.session, file.oauth) {
        (_, Some(oauth)) => client.restore_session(oauth).await?,
        (Some(session), None) => client.restore_session(session).await?,
        (None, None) => bail!("the session file {} holds no session", p.display()),
    }
    Ok(Some(client))
}

fn prompt(q: &str) -> Result<String> {
    print!("{q}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "terminal".into())
}

/// Interactive first-time login on the plain terminal (before the TUI starts).
pub async fn login_interactive(paths: &Paths) -> Result<Client> {
    println!("\x1b[1mWelcome to iame\x1b[0m — a friendly terminal Matrix client.\n");
    println!("Log in with your Matrix ID (e.g. @alice:matrix.org).");
    println!("If your homeserver can't be discovered, enter its URL instead.\n");
    let ident = prompt("Matrix ID or homeserver URL: ")?;
    if ident.is_empty() {
        bail!("no login given");
    }
    // wipe a stale store (we have no passphrase for it)
    let _ = std::fs::remove_dir_all(paths.store_dir());
    let passphrase = random_passphrase();

    let (client, username) = if ident.starts_with('@') {
        let uid = UserId::parse(&ident).context("invalid Matrix ID")?;
        match build_client(paths, uid.server_name().as_str(), &passphrase, true).await {
            Ok(c) => (c, Some(ident.clone())),
            Err(e) => {
                println!("Could not discover the homeserver for {} ({e}).", uid.server_name());
                let url = prompt("Homeserver URL (e.g. https://matrix.example.org): ")?;
                let url = if url.starts_with("http") { url } else { format!("https://{url}") };
                let _ = std::fs::remove_dir_all(paths.store_dir());
                let c = build_client(paths, &url, &passphrase, false).await?;
                (c, Some(ident.clone()))
            }
        }
    } else {
        let url = if ident.starts_with("http") { ident.clone() } else { format!("https://{ident}") };
        let c = build_client(paths, &url, &passphrase, false).await?;
        (c, None)
    };
    println!("Homeserver: {}", client.homeserver());
    let device_name = format!("iame on {}", hostname());

    // Servers with OAuth 2.0 (Matrix Authentication Service, as matrix.org
    // runs) log in through the browser; it is the way they recommend, and
    // the only one some of them allow.
    if client.oauth().server_metadata().await.is_ok() {
        let uid = username.as_deref().and_then(|u| UserId::parse(u).ok());
        login_oauth(&client, uid.as_deref(), &device_name).await?;
        save_session(paths, &SessionFile::of(&client, client.homeserver().to_string(), passphrase)?)?;
        println!("Logged in as {}. Starting…", client.user_id().map(|u| u.to_string()).unwrap_or_default());
        return Ok(client);
    }

    let types = client.matrix_auth().get_login_types().await?;
    use matrix_sdk::ruma::api::client::session::get_login_types::v3::LoginType;
    let has_password = types.flows.iter().any(|f| matches!(f, LoginType::Password(_)));
    let has_sso = types.flows.iter().any(|f| matches!(f, LoginType::Sso(_)));

    let mut use_sso = !has_password && has_sso;
    let mut password = String::new();
    if has_password {
        let hint = if has_sso { " (leave empty for SSO / browser login)" } else { "" };
        password = rpassword::prompt_password(format!("Password{hint}: "))?;
        if password.is_empty() && has_sso {
            use_sso = true;
        }
    }

    if use_sso {
        println!("Opening your browser for single sign-on…");
        client
            .matrix_auth()
            .login_sso(|url| async move {
                println!("If the browser does not open, visit:\n  {url}\n");
                let _ = std::process::Command::new("xdg-open")
                    .arg(&url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                Ok(())
            })
            .initial_device_display_name(&device_name)
            .await?;
    } else {
        let user = match username {
            Some(u) => u,
            None => prompt("Username: ")?,
        };
        client.matrix_auth().login_username(&user, &password).initial_device_display_name(&device_name).await?;
    }

    save_session(paths, &SessionFile::of(&client, client.homeserver().to_string(), passphrase)?)?;
    println!("Logged in as {}. Starting…", client.user_id().map(|u| u.to_string()).unwrap_or_default());
    Ok(client)
}

/// Log in with OAuth 2.0: register iame with the server, let the user
/// log in in their browser, and take the answer on a short-lived web
/// server on localhost that the browser is sent back to.
async fn login_oauth(client: &Client, user: Option<&UserId>, device_name: &str) -> Result<()> {
    use matrix_sdk::authentication::oauth::registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType};
    use matrix_sdk::utils::{
        UrlOrQuery,
        local_server::{LocalServerBuilder, LocalServerResponse},
    };

    let page = "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>iame</title></head>\
                <body style=\"font-family:sans-serif;margin:4em\"><h2>Logged in to iame</h2>\
                <p>You can close this tab and return to the terminal.</p></body></html>";
    let (redirect_uri, answer) =
        LocalServerBuilder::new().response(LocalServerResponse::Html(page.into())).spawn().await?;

    let mut metadata = ClientMetadata::new(
        ApplicationType::Native,
        vec![OAuthGrantType::AuthorizationCode { redirect_uris: vec![redirect_uri.clone()] }],
        Localized::new(url::Url::parse("https://github.com/haschka/iame")?, []),
    );
    metadata.client_name = Some(Localized::new("iame".to_string(), []));
    let registration = matrix_sdk::ruma::serde::Raw::new(&metadata)?.into();

    let mut builder = client.oauth().login(redirect_uri, None, Some(registration), None);
    if let Some(u) = user {
        builder = builder.user_id_hint(u);
    }
    let auth = builder.build().await.context("the server refused the login request")?;

    println!("This server logs in through your browser.");
    println!("If the browser does not open, visit:\n  {}\n", auth.url);
    let _ = std::process::Command::new("xdg-open")
        .arg(auth.url.as_str())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    println!("Waiting for the login to finish in the browser… (C-c to cancel)");

    let Some(query) = answer.await else {
        client.oauth().abort_login(&auth.state).await;
        bail!("the browser login did not finish");
    };
    client.oauth().finish_login(UrlOrQuery::Query(query.0)).await.context("the login failed")?;

    // the device can only be named after it exists
    if let Some(device) = client.device_id() {
        let _ = client.rename_device(device, device_name).await;
    }
    Ok(())
}

pub async fn logout(client: &Client, paths: &Paths) -> Result<()> {
    // the local data goes either way; say so if the server was not told
    if let Err(e) = client.logout().await {
        eprintln!("Could not log out on the server ({e}); the session may stay listed among your devices.");
    }
    let _ = std::fs::remove_file(paths.session_file());
    let _ = std::fs::remove_dir_all(paths.store_dir());
    Ok(())
}

// ---------------------------------------------------------------------------
// Sync & room list

/// Start the sync loop and the room list producer.
pub fn start_sync(client: Client, tx: UnboundedSender<AppEvent>, notify_enabled: bool) {
    let rooms_dirty = Arc::new(Notify::new());

    // event handlers
    client.add_event_handler_context(tx.clone());
    client.add_event_handler_context(NotifyCfg(notify_enabled));
    client.add_event_handler(on_typing);
    client.add_event_handler(on_room_message);
    client.add_event_handler(on_to_device_verification_request);
    crate::call::register_handlers(&client);
    start_spaces(client.clone(), tx.clone());

    // room list producer
    {
        let client = client.clone();
        let tx = tx.clone();
        let dirty = rooms_dirty.clone();
        tokio::spawn(async move {
            let mut listened: HashSet<OwnedRoomId> = HashSet::new();
            loop {
                let rooms = compute_rooms(&client, &mut listened).await;
                if tx.send(AppEvent::Rooms(rooms)).is_err() {
                    break;
                }
                dirty.notified().await;
                // debounce bursts of updates
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
    }

    // periodic refresh (latest events update asynchronously)
    {
        let dirty = rooms_dirty.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                dirty.notify_one();
            }
        });
    }

    // E2EE state reporting
    {
        let client = client.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut stream = client.encryption().recovery().state_stream();
            while let Some(state) = stream.next().await {
                let _ = tx.send(AppEvent::E2eeState(describe_recovery(state)));
            }
        });
    }

    // sync loop
    tokio::spawn(async move {
        let filter = FilterDefinition::with_lazy_loading();
        let settings =
            SyncSettings::default().filter(Filter::FilterDefinition(filter)).timeout(Duration::from_secs(30));
        let _ = tx.send(AppEvent::SyncState(SyncStatus::Connecting));
        // quick first sync so the UI is populated immediately
        if client.sync_once(settings.clone().timeout(Duration::ZERO)).await.is_ok() {
            let _ = tx.send(AppEvent::SyncState(SyncStatus::Ok));
            rooms_dirty.notify_one();
        }
        let mut backoff = 1;
        loop {
            let tx2 = tx.clone();
            let dirty = rooms_dirty.clone();
            let res = client
                .sync_with_callback(settings.clone(), move |_resp| {
                    let tx2 = tx2.clone();
                    let dirty = dirty.clone();
                    async move {
                        let _ = tx2.send(AppEvent::SyncState(SyncStatus::Ok));
                        dirty.notify_one();
                        LoopCtrl::Continue
                    }
                })
                .await;
            match res {
                Ok(()) => break,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("M_UNKNOWN_TOKEN") {
                        let _ = tx.send(AppEvent::Error(
                            "Session expired or logged out remotely. Run `iame --logout` and log in again.".into(),
                        ));
                        let _ = tx.send(AppEvent::SyncState(SyncStatus::Error));
                        break;
                    }
                    tracing::warn!("sync error: {msg}");
                    let _ = tx.send(AppEvent::SyncState(SyncStatus::Error));
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(60);
                }
            }
        }
    });
}

pub fn describe_recovery(state: matrix_sdk::encryption::recovery::RecoveryState) -> String {
    use matrix_sdk::encryption::recovery::RecoveryState as R;
    match state {
        R::Enabled => "ok".into(),
        R::Incomplete => "incomplete".into(),
        R::Disabled => "disabled".into(),
        R::Unknown => "unknown".into(),
    }
}

#[derive(Clone)]
struct NotifyCfg(bool);

async fn on_typing(ev: SyncTypingEvent, room: Room, client: Client, tx: Ctx<UnboundedSender<AppEvent>>) {
    let me = client.user_id().map(|u| u.to_owned());
    let mut names = Vec::new();
    for uid in ev.content.user_ids {
        if Some(&uid) == me.as_ref() {
            continue;
        }
        let name = match room.get_member_no_sync(&uid).await {
            Ok(Some(m)) => m.name().to_string(),
            _ => uid.localpart().to_string(),
        };
        names.push(name);
    }
    let _ = tx.send(AppEvent::Typing(room.room_id().to_owned(), names));
}

async fn on_room_message(
    ev: OriginalSyncRoomMessageEvent,
    room: Room,
    client: Client,
    tx: Ctx<UnboundedSender<AppEvent>>,
    cfg: Ctx<NotifyCfg>,
) {
    let Some(me) = client.user_id() else { return };
    if ev.sender == me {
        return;
    }
    if let MessageType::VerificationRequest(_) = &ev.content.msgtype {
        if let Some(req) = client.encryption().get_verification_request(&ev.sender, &ev.event_id).await {
            let _ = tx.send(AppEvent::VerificationRequest(req));
        }
        return;
    }
    if !cfg.0.0 {
        return;
    }
    // Only notify for fresh events (not history replays).
    let age_ms = ev.unsigned.age.map(|a| i64::from(a).max(0) as u64).unwrap_or(0);
    if age_ms > 60_000 {
        return;
    }
    let is_dm = room.is_direct().await.unwrap_or(false);
    let body = ev.content.body().to_string();
    let my_name = client.account().get_display_name().await.ok().flatten().unwrap_or_default();
    let mentioned = body.contains(me.localpart())
        || (!my_name.is_empty() && body.to_lowercase().contains(&my_name.to_lowercase()))
        || ev.content.mentions.as_ref().map(|m| m.user_ids.contains(me)).unwrap_or(false);
    if !(is_dm || mentioned) {
        return;
    }
    let sender = match room.get_member_no_sync(&ev.sender).await {
        Ok(Some(m)) => m.name().to_string(),
        _ => ev.sender.localpart().to_string(),
    };
    let room_name = room.display_name().await.map(|n| n.to_string()).unwrap_or_default();
    let title = if is_dm { sender.clone() } else { format!("{sender} in {room_name}") };
    let body = match &ev.content.msgtype {
        MessageType::Image(_) => "sent an image".to_string(),
        MessageType::Video(_) => "sent a video".to_string(),
        MessageType::File(_) => "sent a file".to_string(),
        MessageType::Audio(_) => "sent audio".to_string(),
        _ => body,
    };
    let _ = tokio::process::Command::new("notify-send")
        .arg("--app-name=iame")
        .arg(title)
        .arg(truncate(&body, 200))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

async fn on_to_device_verification_request(
    ev: ToDeviceKeyVerificationRequestEvent,
    client: Client,
    tx: Ctx<UnboundedSender<AppEvent>>,
) {
    if let Some(req) = client.encryption().get_verification_request(&ev.sender, &ev.content.transaction_id).await {
        let _ = tx.send(AppEvent::VerificationRequest(req));
    }
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push('…');
        t
    }
}

async fn member_name(room: &Room, uid: &UserId) -> String {
    match room.get_member_no_sync(uid).await {
        Ok(Some(m)) => m.name().to_string(),
        _ => uid.localpart().to_string(),
    }
}

fn describe_msgtype(m: &MessageType) -> String {
    match m {
        MessageType::Image(i) => format!("Image: {}", i.filename()),
        MessageType::Video(v) => format!("Video: {}", v.filename()),
        MessageType::Audio(a) if a.voice.is_some() => "Voice message".into(),
        MessageType::Audio(a) => format!("Audio: {}", a.filename()),
        MessageType::File(f) => format!("File: {}", f.filename()),
        MessageType::Emote(e) => format!("* {}", e.body),
        MessageType::Location(_) => "Location".into(),
        other => other.body().to_string(),
    }
}

async fn room_preview(room: &Room, me: Option<&UserId>) -> (String, u64) {
    let ts = room.latest_event_timestamp().map(|t| u64::from(t.0)).unwrap_or(0);
    let text = match room.latest_event() {
        LatestEventValue::Remote(ev) => match ev.raw().deserialize() {
            Ok(AnySyncTimelineEvent::MessageLike(m)) => {
                let sender = m.sender().to_owned();
                let who =
                    if Some(sender.as_ref()) == me { "You".to_string() } else { member_name(room, &sender).await };
                match m {
                    AnySyncMessageLikeEvent::RoomMessage(rm) => match rm.as_original() {
                        Some(o) => {
                            let body = describe_msgtype(&o.content.msgtype);
                            format!("{who}: {}", body.replace('\n', " "))
                        }
                        None => format!("{who}: (deleted)"),
                    },
                    AnySyncMessageLikeEvent::RoomEncrypted(_) => format!("{who}: encrypted message"),
                    AnySyncMessageLikeEvent::Sticker(_) => format!("{who}: sticker"),
                    AnySyncMessageLikeEvent::UnstablePollStart(_) | AnySyncMessageLikeEvent::PollStart(_) => {
                        format!("{who}: poll")
                    }
                    _ => String::new(),
                }
            }
            _ => String::new(),
        },
        LatestEventValue::RemoteInvite { inviter, .. } => match inviter {
            Some(i) => format!("Invited by {i}"),
            None => "Invitation".into(),
        },
        LatestEventValue::LocalIsSending(_) => "You: sending…".into(),
        _ => String::new(),
    };
    (text, ts)
}

async fn compute_rooms(client: &Client, listened: &mut HashSet<OwnedRoomId>) -> Vec<RoomEntry> {
    let me = client.user_id().map(|u| u.to_owned());
    let latest = client.latest_events().await;
    let mut out = Vec::new();
    for room in client.rooms() {
        let state = room.state();
        if !matches!(state, RoomState::Joined | RoomState::Invited) {
            continue;
        }
        if room.is_space() {
            continue;
        }
        if state == RoomState::Joined
            && !listened.contains(room.room_id())
            && let Some(l) = latest
        {
            if l.listen_to_room(room.room_id()).await.is_ok() {
                listened.insert(room.room_id().to_owned());
            }
        }
        let name = room.display_name().await.map(|n| n.to_string()).unwrap_or_else(|_| room.room_id().to_string());
        let is_dm = room.is_direct().await.unwrap_or(false);
        let kind = if state == RoomState::Invited {
            RoomKind::Invite
        } else if room.is_favourite() {
            RoomKind::Favourite
        } else if room.is_low_priority() {
            RoomKind::LowPriority
        } else if is_dm {
            RoomKind::Dm
        } else {
            RoomKind::Room
        };
        let (mut preview, ts) = room_preview(&room, me.as_deref()).await;
        let mut name = name;
        if state == RoomState::Invited {
            preview = "Invitation".into();
            let mut inviter: Option<(String, String)> = None;
            if let Ok(inv) = room.invite_details().await
                && let Some(m) = inv.inviter
            {
                inviter = Some((m.name().to_string(), m.user_id().to_string()));
            }
            if inviter.is_none()
                && let Some(me) = me.as_deref()
                && let Ok(Some(own)) = room.get_member_no_sync(me).await
            {
                let sender = own.event().sender().to_owned();
                if sender != me {
                    let who = match room.get_member_no_sync(&sender).await {
                        Ok(Some(m)) => m.name().to_string(),
                        _ => sender.localpart().to_string(),
                    };
                    inviter = Some((who, sender.to_string()));
                }
            }
            if let Some((who, uid)) = inviter {
                preview = format!("Invited by {who} ({uid})");
                if name == "Empty Room" || name.is_empty() || name.starts_with("Empty Room") {
                    name = if is_dm { who } else { format!("Invite from {who}") };
                }
            }
        }
        let mut avatar = room.avatar_url();
        if avatar.is_none() && is_dm {
            for target in room.direct_targets() {
                if let Some(uid) = target.as_user_id()
                    && let Ok(Some(m)) = room.get_member_no_sync(uid).await
                    && let Some(url) = m.avatar_url()
                {
                    avatar = Some(url.to_owned());
                    break;
                }
            }
        }
        let counts = room.unread_notification_counts();
        out.push(RoomEntry {
            id: room.room_id().to_owned(),
            name,
            avatar,
            kind,
            unread: counts.notification_count,
            highlight: counts.highlight_count,
            marked_unread: room.is_marked_unread(),
            last_ts: ts,
            preview,
            encrypted: room.encryption_state().is_encrypted(),
            topic: room.topic().unwrap_or_default(),
            members: room.joined_members_count(),
            pinned: room.pinned_event_ids().unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| a.kind.cmp(&b.kind).then(b.last_ts.cmp(&a.last_ts)).then(a.name.cmp(&b.name)));
    out
}

// ---------------------------------------------------------------------------
// Timelines

/// Build the timeline for `key`: the main timeline of the room, where
/// replies in threads are left out (the thread root shows a summary
/// instead), or one thread. Its initial items, and afterwards its updates,
/// are delivered in order through the channel, starting with
/// [`AppEvent::TimelineReady`].
pub async fn open_timeline(room: Room, key: ViewKey, tx: UnboundedSender<AppEvent>) -> Result<()> {
    let focus = match &key.thread {
        _ if key.pinned => TimelineFocus::PinnedEvents,
        Some(root) => TimelineFocus::Thread { thread_id: root.clone() },
        None => TimelineFocus::Live { hide_threaded_events: true },
    };
    let tl = TimelineBuilder::new(&room)
        .with_focus(focus)
        .track_read_marker_and_receipts(TimelineReadReceiptTracking::MessageLikeEvents)
        .build()
        .await?;
    let tl = Arc::new(tl);
    let rid = key;
    let (abort, reg) = futures_util::future::AbortHandle::new_pair();
    let fut = async move {
        let (items, mut stream) = tl.subscribe().await;
        if tx.send(AppEvent::TimelineReady(rid.clone(), tl.clone(), items, abort)).is_err() {
            return;
        }
        while let Some(diffs) = stream.next().await {
            if tx.send(AppEvent::TimelineDiff(rid.clone(), diffs)).is_err() {
                break;
            }
        }
    };
    tokio::spawn(futures_util::future::Abortable::new(fut, reg));
    Ok(())
}

pub fn paginate(tl: Arc<Timeline>, rid: ViewKey, n: u16, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let r = tl.paginate_backwards(n).await;
        tracing::debug!("paginate {rid:?}: {:?}", r.as_ref().map_err(|e| e.to_string()));
        match r {
            Ok(at_start) => {
                let _ = tx.send(AppEvent::PaginationDone(rid, at_start));
            }
            Err(e) => {
                let _ = tx.send(AppEvent::PaginationDone(rid, false));
                let _ = tx.send(AppEvent::Error(format!("Loading history failed: {e}")));
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Media

/// Fetch media bytes, either as a thumbnail or the full file.
pub async fn fetch_media(client: &Client, source: MediaSource, thumb: Option<(u32, u32)>) -> Result<Vec<u8>> {
    let format = match thumb {
        Some((w, h)) => MediaFormat::Thumbnail(MediaThumbnailSettings::new(UInt::from(w), UInt::from(h))),
        None => MediaFormat::File,
    };
    let req = MediaRequestParameters { source, format };
    Ok(client.media().get_media_content(&req, true).await?)
}

/// Download and decode an image in the background; result arrives as
/// [`AppEvent::Image`].
pub fn load_image(
    client: Client,
    key: String,
    source: MediaSource,
    thumb: Option<(u32, u32)>,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        let mut bytes = fetch_media(&client, source.clone(), thumb).await;
        if bytes.is_err() && thumb.is_some() {
            // some servers can't thumbnail; fall back to the full file
            bytes = fetch_media(&client, source, None).await;
        }
        let img = match bytes {
            Ok(b) => tokio::task::spawn_blocking(move || {
                image::load_from_memory(&b)
                    .ok()
                    .map(|img| if img.width() > 1200 || img.height() > 1200 { img.thumbnail(1200, 1200) } else { img })
            })
            .await
            .ok()
            .flatten(),
            Err(e) => {
                tracing::debug!("media fetch failed: {e}");
                None
            }
        };
        let _ = tx.send(AppEvent::Image(key, img));
    });
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let clean: String = name.chars().map(|c| if c == '/' || c == '\0' { '_' } else { c }).collect();
    let clean = if clean.trim().is_empty() { "attachment".to_string() } else { clean };
    let mut p = dir.join(&clean);
    let mut i = 1;
    let (stem, ext) = match clean.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (clean.clone(), String::new()),
    };
    while p.exists() {
        p = dir.join(format!("{stem}-{i}{ext}"));
        i += 1;
    }
    p
}

/// Download an attachment to the download directory and optionally open it
/// with an external program.
pub fn download_and_open(
    client: Client,
    source: MediaSource,
    filename: String,
    dir: PathBuf,
    opener: Option<String>,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        let _ = tx.send(AppEvent::Status(format!("Downloading {filename}…")));
        let res: Result<PathBuf> = async {
            let bytes = fetch_media(&client, source, None).await?;
            std::fs::create_dir_all(&dir)?;
            // reuse an identical earlier download
            let candidate = dir.join(&filename);
            if candidate.exists() && std::fs::read(&candidate).map(|b| b == bytes).unwrap_or(false) {
                return Ok(candidate);
            }
            let path = unique_path(&dir, &filename);
            std::fs::write(&path, &bytes)?;
            Ok(path)
        }
        .await;
        match res {
            Ok(path) => {
                if let Some(cmd) = opener {
                    match spawn_external(&cmd, &path) {
                        Ok(()) => {
                            let _ = tx.send(AppEvent::Status(format!("Opened {}", path.display())));
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::Error(format!("Could not run `{cmd}`: {e}")));
                        }
                    }
                } else {
                    let _ = tx.send(AppEvent::Status(format!("Saved to {}", path.display())));
                }
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Download failed: {e}")));
            }
        }
    });
}

pub fn spawn_external(cmd: &str, arg: &Path) -> Result<()> {
    let mut parts = cmd.split_whitespace();
    let prog = parts.next().ok_or_else(|| anyhow!("empty command"))?;
    let mut c = std::process::Command::new(prog);
    c.args(parts)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c.spawn()?;
    Ok(())
}

pub fn upload_file(tl: Arc<Timeline>, path: PathBuf, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        use matrix_sdk::attachment::{AttachmentInfo, BaseImageInfo};
        use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let _ = tx.send(AppEvent::Status(format!("Uploading {name}…")));
        let mime = mime_guess::from_path(&path).first_or_octet_stream();
        let mut config = AttachmentConfig::default();
        if mime.type_() == mime_guess::mime::IMAGE {
            if let Ok((w, h)) = image::image_dimensions(&path) {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                config.info = Some(AttachmentInfo::Image(BaseImageInfo {
                    width: Some(UInt::from(w)),
                    height: Some(UInt::from(h)),
                    size: UInt::new(size),
                    blurhash: None,
                    is_animated: None,
                }));
            }
        }
        match tl.send_attachment(AttachmentSource::File(path.clone()), mime, config).await {
            Ok(()) => {
                let _ = tx.send(AppEvent::Status(format!("Uploaded {name}")));
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Upload failed: {e}")));
            }
        }
    });
}

/// Load our display name and picture from the server.
pub fn load_profile(client: Client, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let account = client.account();
        let name = account.get_display_name().await.ok().flatten();
        let avatar = account.get_avatar_url().await.ok().flatten();
        let _ = tx.send(AppEvent::Profile(name, avatar));
    });
}

/// Set our display name (for every room), then load the profile again.
pub fn set_display_name(client: Client, name: String, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        match client.account().set_display_name(Some(&name)).await {
            Ok(()) => {
                let _ = tx.send(AppEvent::Status(format!("You are {name} now")));
                load_profile(client, tx);
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Could not change your name: {e}")));
            }
        }
    });
}

/// Make the picture at `path` our profile picture. Large pictures are
/// scaled down to 1024 pixels on the longer side first; profile pictures
/// are shown small, and nobody needs to download a 12 megapixel photo.
pub fn set_avatar(client: Client, path: PathBuf, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let prepared = tokio::task::spawn_blocking(move || -> Result<(mime_guess::mime::Mime, Vec<u8>)> {
            let bytes = std::fs::read(&path).with_context(|| format!("can't read {}", path.display()))?;
            let img = image::load_from_memory(&bytes).context("that is not a picture iame can read")?;
            if img.width() <= 1024 && img.height() <= 1024 {
                let mime = mime_guess::from_path(&path).first_or_octet_stream();
                if mime.type_() == mime_guess::mime::IMAGE {
                    return Ok((mime, bytes));
                }
            }
            let small = img.thumbnail(1024, 1024);
            let mut out = std::io::Cursor::new(Vec::new());
            small.write_to(&mut out, image::ImageFormat::Png)?;
            Ok((mime_guess::mime::IMAGE_PNG, out.into_inner()))
        })
        .await;
        let (mime, data) = match prepared {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                let _ = tx.send(AppEvent::Error(format!("Could not use the picture: {e:#}")));
                return;
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Could not use the picture: {e}")));
                return;
            }
        };
        let _ = tx.send(AppEvent::Status("Uploading your picture…".into()));
        match client.account().upload_avatar(&mime, data).await {
            Ok(_) => {
                let _ = tx.send(AppEvent::Status("Your picture is changed".into()));
                load_profile(client, tx);
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Could not change your picture: {e}")));
            }
        }
    });
}

/// Remove our profile picture.
pub fn remove_avatar(client: Client, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        match client.account().set_avatar_url(None).await {
            Ok(()) => {
                let _ = tx.send(AppEvent::Status("Your picture is removed".into()));
                load_profile(client, tx);
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Could not remove your picture: {e}")));
            }
        }
    });
}

/// Send a recorded voice message: Opus in Ogg, marked as voice, with its
/// duration and waveform, as Element sends them. The file is removed after.
pub fn send_voice(
    tl: Arc<Timeline>,
    path: PathBuf,
    duration: Duration,
    waveform: Vec<f32>,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        use matrix_sdk::attachment::{AttachmentInfo, BaseAudioInfo};
        use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let info = BaseAudioInfo { duration: Some(duration), size: UInt::new(size), waveform: Some(waveform) };
        let config = AttachmentConfig { info: Some(AttachmentInfo::Voice(info)), ..Default::default() };
        let mime: mime_guess::mime::Mime = "audio/ogg".parse().expect("a valid MIME type");
        // named as Element names them: the name is the text of the message
        // for clients without voice messages
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("The recording is gone: {e}")));
                return;
            }
        };
        let source = AttachmentSource::Data { bytes, filename: "Voice message.ogg".into() };
        let r = tl.send_attachment(source, mime, config).await;
        let _ = std::fs::remove_file(&path);
        let _ = tx.send(match r {
            Ok(()) => AppEvent::Status("Voice message sent".into()),
            Err(e) => AppEvent::Error(format!("Sending the voice message failed: {e}")),
        });
    });
}

/// Download a voice message to `path` (once) and report it ready to play.
pub fn fetch_voice(
    client: Client,
    id: OwnedEventId,
    source: MediaSource,
    path: PathBuf,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        if !path.exists() {
            match fetch_media(&client, source, None).await {
                Ok(bytes) => {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = std::fs::write(&path, bytes) {
                        let _ = tx.send(AppEvent::Error(format!("Could not store the voice message: {e}")));
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!("Could not load the voice message: {e}")));
                    return;
                }
            }
        }
        let _ = tx.send(AppEvent::VoiceReady(id, path));
    });
}

// ---------------------------------------------------------------------------
// Verification

/// Drive a verification request (incoming or outgoing) to completion.
pub fn drive_verification(client: Client, req: VerificationRequest, accept: bool, tx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        if accept && let Err(e) = req.accept().await {
            let _ = tx.send(AppEvent::VerificationCancelled(format!("accept failed: {e}")));
            return;
        }
        let mut changes = req.changes();
        let mut state = req.state();
        loop {
            match state {
                VerificationRequestState::Ready { .. } => {
                    if req.we_started() {
                        match req.start_sas().await {
                            Ok(Some(sas)) => {
                                drive_sas(sas, tx.clone()).await;
                                return;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let _ = tx.send(AppEvent::VerificationCancelled(format!("{e}")));
                                return;
                            }
                        }
                    } else {
                        let _ = tx.send(AppEvent::Status(
                            "Verification ready — choose \"Verify with emoji\" on the other device".into(),
                        ));
                    }
                }
                VerificationRequestState::Transitioned { .. } => {
                    let flow = req.flow_id().to_string();
                    if let Some(v) = client.encryption().get_verification(req.other_user_id(), &flow).await {
                        if let Some(sas) = v.sas() {
                            drive_sas(sas, tx.clone()).await;
                            return;
                        } else {
                            let _ = tx.send(AppEvent::VerificationCancelled(
                                "only emoji verification is supported — choose emoji on the other device".into(),
                            ));
                            let _ = req.cancel().await;
                            return;
                        }
                    }
                }
                VerificationRequestState::Done => {
                    let _ = tx.send(AppEvent::VerificationDone("Verification complete".into()));
                    return;
                }
                VerificationRequestState::Cancelled(info) => {
                    let _ = tx.send(AppEvent::VerificationCancelled(info.reason().to_string()));
                    return;
                }
                _ => {}
            }
            match changes.next().await {
                Some(s) => state = s,
                None => return,
            }
        }
    });
}

async fn drive_sas(sas: SasVerification, tx: UnboundedSender<AppEvent>) {
    if !sas.we_started() {
        if let Err(e) = sas.accept().await {
            let _ = tx.send(AppEvent::VerificationCancelled(format!("{e}")));
            return;
        }
    }
    let mut changes = sas.changes();
    let mut state = sas.state();
    loop {
        match &state {
            SasState::KeysExchanged { emojis, decimals } => {
                let em: Vec<(String, String)> = emojis
                    .as_ref()
                    .map(|e| e.emojis.iter().map(|x| (x.symbol.to_string(), x.description.to_string())).collect())
                    .unwrap_or_default();
                let _ = tx.send(AppEvent::SasEmojis(sas.clone(), em, Some(*decimals)));
            }
            SasState::Done { .. } => {
                let dev = sas.other_device();
                let _ = tx.send(AppEvent::VerificationDone(format!(
                    "Verified {} ({})",
                    sas.other_user_id(),
                    dev.display_name().unwrap_or(dev.device_id().as_str())
                )));
                return;
            }
            SasState::Cancelled(info) => {
                let _ = tx.send(AppEvent::VerificationCancelled(info.reason().to_string()));
                return;
            }
            _ => {}
        }
        match changes.next().await {
            Some(s) => state = s,
            None => return,
        }
    }
}

pub async fn request_verification(client: &Client, user: Option<OwnedUserId>) -> Result<VerificationRequest> {
    let enc = client.encryption();
    let uid = match user {
        Some(u) => u,
        None => client.user_id().ok_or_else(|| anyhow!("not logged in"))?.to_owned(),
    };
    let identity = match enc.get_user_identity(&uid).await? {
        Some(i) => i,
        None => enc.request_user_identity(&uid).await?.ok_or_else(|| anyhow!("{uid} has no cross-signing identity"))?,
    };
    Ok(identity.request_verification().await?)
}
