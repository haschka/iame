//! 1:1 voice/video calls using the Matrix VoIP events (`m.call.*`, v1),
//! with media handled by GStreamer (see `media.rs`).

use std::time::{Duration, Instant};

use matrix_sdk::{
    Client, Room,
    event_handler::Ctx,
    ruma::{
        OwnedRoomId, OwnedUserId,
        api::client::voip::get_turn_server_info,
        events::call::{
            answer::OriginalSyncCallAnswerEvent, candidates::OriginalSyncCallCandidatesEvent,
            hangup::OriginalSyncCallHangupEvent, invite::OriginalSyncCallInviteEvent,
            reject::OriginalSyncCallRejectEvent, select_answer::OriginalSyncCallSelectAnswerEvent,
        },
    },
};
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;

use crate::app::{App, Popup};
use crate::matrix::AppEvent;
use crate::media::{self, Devices, IceServers, MediaEvent, MediaSession, PayloadTypes};

const INVITE_LIFETIME_MS: u64 = 60_000;

/// Signalling events received from the homeserver.
#[derive(Debug)]
pub enum Signal {
    Invite {
        room: OwnedRoomId,
        sender: OwnedUserId,
        call_id: String,
        party_id: String,
        sdp: String,
        video: bool,
    },
    Answer {
        sender: OwnedUserId,
        call_id: String,
        party_id: String,
        sdp: String,
    },
    Candidates {
        sender: OwnedUserId,
        call_id: String,
        party_id: String,
        cands: Vec<(Option<u32>, Option<String>, String)>,
    },
    Hangup {
        sender: OwnedUserId,
        call_id: String,
        party_id: String,
        reason: String,
    },
    Reject {
        sender: OwnedUserId,
        call_id: String,
        party_id: String,
    },
    SelectAnswer {
        sender: OwnedUserId,
        call_id: String,
        selected: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallState {
    /// Incoming call, ringing.
    Ringing,
    /// Outgoing call, waiting for an answer.
    Inviting,
    Connecting,
    Connected,
}

pub struct Call {
    pub room: OwnedRoomId,
    pub peer: OwnedUserId,
    pub peer_name: String,
    pub call_id: String,
    pub party_id: String,
    pub remote_party: Option<String>,
    pub outgoing: bool,
    /// We send video.
    pub video: bool,
    /// The remote offered / sends video.
    pub remote_video: bool,
    pub state: CallState,
    pub offer_sdp: Option<String>,
    pub media: Option<MediaSession>,
    pub remote_desc_set: bool,
    pub pending_remote: Vec<(Option<u32>, Option<String>, String)>,
    pub local_cands: Vec<(u32, String)>,
    pub signaling_sent: bool,
    pub started: Instant,
    pub connected_at: Option<Instant>,
    pub muted: bool,
    pub last_ring: Option<Instant>,
}

impl Call {
    pub fn status_text(&self) -> String {
        let what = if self.video || self.remote_video { "Video call" } else { "Call" };
        match self.state {
            CallState::Ringing => format!("{what} from {} — ringing", self.peer_name),
            CallState::Inviting => format!("{what} with {} — calling…", self.peer_name),
            CallState::Connecting => format!("{what} with {} — connecting…", self.peer_name),
            CallState::Connected => {
                let d = self.connected_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                format!(
                    "{what} with {} — {:02}:{:02}{}",
                    self.peer_name,
                    d / 60,
                    d % 60,
                    if self.muted { " — muted" } else { "" }
                )
            }
        }
    }
}

fn random_id() -> String {
    use std::io::Read;
    let mut b = [0u8; 12];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Receiving signalling events

pub fn register_handlers(client: &Client) {
    client.add_event_handler(on_invite);
    client.add_event_handler(on_answer);
    client.add_event_handler(on_candidates);
    client.add_event_handler(on_hangup);
    client.add_event_handler(on_reject);
    client.add_event_handler(on_select_answer);
}

async fn on_invite(ev: OriginalSyncCallInviteEvent, room: Room, tx: Ctx<UnboundedSender<AppEvent>>) {
    let age = ev.unsigned.age.map(|a| i64::from(a).max(0) as u64).unwrap_or(0);
    let lifetime = u64::from(ev.content.lifetime);
    if age > lifetime.min(INVITE_LIFETIME_MS * 2) {
        return; // stale invite from history
    }
    let sdp = ev.content.offer.sdp.clone();
    let video = media::sdp_has_video(&sdp);
    tracing::debug!(
        "call invite m-lines: {:?} video={video}",
        sdp.lines().filter(|l| l.starts_with("m=")).collect::<Vec<_>>()
    );
    let _ = tx.send(AppEvent::CallSignal(Signal::Invite {
        room: room.room_id().to_owned(),
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        party_id: ev.content.party_id.map(|p| p.to_string()).unwrap_or_default(),
        sdp,
        video,
    }));
}

async fn on_answer(ev: OriginalSyncCallAnswerEvent, tx: Ctx<UnboundedSender<AppEvent>>) {
    let _ = tx.send(AppEvent::CallSignal(Signal::Answer {
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        party_id: ev.content.party_id.map(|p| p.to_string()).unwrap_or_default(),
        sdp: ev.content.answer.sdp,
    }));
}

async fn on_candidates(ev: OriginalSyncCallCandidatesEvent, tx: Ctx<UnboundedSender<AppEvent>>) {
    let cands = ev
        .content
        .candidates
        .into_iter()
        .map(|c| (c.sdp_m_line_index.map(|i| u64::from(i) as u32), c.sdp_mid, c.candidate))
        .collect();
    let _ = tx.send(AppEvent::CallSignal(Signal::Candidates {
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        party_id: ev.content.party_id.map(|p| p.to_string()).unwrap_or_default(),
        cands,
    }));
}

async fn on_hangup(ev: OriginalSyncCallHangupEvent, tx: Ctx<UnboundedSender<AppEvent>>) {
    let _ = tx.send(AppEvent::CallSignal(Signal::Hangup {
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        party_id: ev.content.party_id.map(|p| p.to_string()).unwrap_or_default(),
        reason: ev.content.reason.as_str().to_string(),
    }));
}

async fn on_reject(ev: OriginalSyncCallRejectEvent, tx: Ctx<UnboundedSender<AppEvent>>) {
    let _ = tx.send(AppEvent::CallSignal(Signal::Reject {
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        party_id: ev.content.party_id.to_string(),
    }));
}

async fn on_select_answer(ev: OriginalSyncCallSelectAnswerEvent, tx: Ctx<UnboundedSender<AppEvent>>) {
    let _ = tx.send(AppEvent::CallSignal(Signal::SelectAnswer {
        sender: ev.sender,
        call_id: ev.content.call_id.to_string(),
        selected: ev.content.selected_party_id.to_string(),
    }));
}

// ---------------------------------------------------------------------------
// Sending

fn send_event(
    client: &Client,
    room: &OwnedRoomId,
    ty: &'static str,
    content: serde_json::Value,
    tx: &UnboundedSender<AppEvent>,
) {
    let Some(room) = client.get_room(room) else { return };
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Err(e) = room.send_raw(ty, content).await {
            let _ = tx.send(AppEvent::Error(format!("Call signalling ({ty}) failed: {e}")));
        }
    });
}

/// Fetch TURN servers from the homeserver and convert them for webrtcbin.
async fn fetch_ice(client: &Client) -> IceServers {
    let mut out = IceServers::default();
    let Ok(resp) = client.send(get_turn_server_info::v3::Request::new()).await else {
        return out;
    };
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    for uri in resp.uris {
        // turn:host:port?transport=udp  /  turns:host:port?transport=tcp
        let (scheme, rest) = match uri.split_once(':') {
            Some((s, r)) => (s, r),
            None => continue,
        };
        if scheme != "turn" && scheme != "turns" {
            continue;
        }
        let hostport = rest.split('?').next().unwrap_or(rest);
        let query = rest.split_once('?').map(|(_, q)| format!("?{q}")).unwrap_or_default();
        out.turn.push(format!("{scheme}://{}:{}@{hostport}{query}", enc(&resp.username), enc(&resp.password)));
        if out.stun.is_none() && scheme == "turn" {
            out.stun = Some(format!("stun://{hostport}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// App integration

impl App {
    fn devices(&self) -> Devices {
        Devices {
            audio_source: self.cfg.audio_source.clone(),
            audio_sink: self.cfg.audio_sink.clone(),
            video_source: self.cfg.video_source.clone(),
            video_sink: self.cfg.video_sink.clone(),
        }
    }

    fn party_id(&self) -> String {
        self.client.device_id().map(|d| d.to_string()).unwrap_or_else(random_id)
    }

    /// Start an outgoing call in the current room.
    pub fn start_call(&mut self, video: bool) {
        if self.call.is_some() {
            self.error("A call is already in progress (M-x hangup)");
            return;
        }
        if let Err(e) = media::init() {
            self.error(format!("{e:#}"));
            return;
        }
        let Some(rid) = self.current.clone() else {
            self.error("Open a direct chat first");
            return;
        };
        let Some(room) = self.client.get_room(&rid) else { return };
        if room.joined_members_count() != 2 {
            self.error("Calls are only supported in 1:1 rooms (with exactly one other member)");
            return;
        }
        let me = self.me.clone();
        let tx = self.tx.clone();
        let call_id = random_id();
        let party_id = self.party_id();
        let entry_name = self.all_rooms.iter().find(|r| r.id == rid).map(|r| r.name.clone()).unwrap_or_default();
        self.call = Some(Call {
            room: rid.clone(),
            peer: me.clone(), // fixed up below once members are known
            peer_name: entry_name,
            call_id: call_id.clone(),
            party_id,
            remote_party: None,
            outgoing: true,
            video,
            remote_video: false,
            state: CallState::Inviting,
            offer_sdp: None,
            media: None,
            remote_desc_set: false,
            pending_remote: Vec::new(),
            local_cands: Vec::new(),
            signaling_sent: false,
            started: Instant::now(),
            connected_at: None,
            muted: false,
            last_ring: None,
        });
        let client = self.client.clone();
        tokio::spawn(async move {
            let peer = match room.members(matrix_sdk::RoomMemberships::JOIN).await {
                Ok(m) => m.into_iter().map(|m| m.user_id().to_owned()).find(|u| *u != me),
                Err(_) => None,
            };
            let ice = fetch_ice(&client).await;
            let _ = tx.send(AppEvent::CallReady(call_id, peer, ice));
        });
        self.info(if video { "Starting video call…" } else { "Starting call…" });
    }

    /// TURN servers fetched: build the pipeline.
    pub fn on_call_ready(&mut self, call_id: String, peer: Option<OwnedUserId>, ice: IceServers) {
        let devices = self.devices();
        let Some(call) = self.call.as_mut().filter(|c| c.call_id == call_id) else { return };
        if let Some(p) = peer {
            call.peer = p;
        }
        let (mtx, mut mrx) = tokio::sync::mpsc::unbounded_channel();
        {
            let tx = self.tx.clone();
            let cid = call_id.clone();
            tokio::spawn(async move {
                while let Some(ev) = mrx.recv().await {
                    if tx.send(AppEvent::CallMedia(cid.clone(), ev)).is_err() {
                        break;
                    }
                }
            });
        }
        let (pts, send_video, show_video) = if call.outgoing {
            (PayloadTypes { opus: 111, vp8: Some(96) }, call.video, call.video)
        } else {
            let offer = call.offer_sdp.clone().unwrap_or_default();
            let pts = media::payload_types_from_sdp(&offer);
            (pts, call.video && call.remote_video, call.remote_video)
        };
        if ice.turn.is_empty() {
            tracing::info!("no TURN server from the homeserver; only direct connections possible");
        }
        match MediaSession::new(&devices, &ice, pts, send_video, show_video, call.outgoing, mtx.clone()) {
            Ok(m) => {
                if !call.outgoing {
                    let offer = call.offer_sdp.clone().unwrap_or_default();
                    if let Err(e) = m.answer_offer(&offer, mtx) {
                        let msg = format!("Could not answer: {e:#}");
                        call.media = Some(m);
                        self.end_call("user_media_failed", Some(msg));
                        return;
                    }
                    call.remote_desc_set = true;
                    call.state = CallState::Connecting;
                }
                call.media = Some(m);
                self.flush_remote_candidates();
            }
            Err(e) => {
                self.end_call("user_media_failed", Some(format!("Call failed: {e:#}")));
            }
        }
    }

    fn flush_remote_candidates(&mut self) {
        let Some(call) = self.call.as_mut() else { return };
        if !call.remote_desc_set {
            return;
        }
        let Some(m) = call.media.as_ref() else { return };
        let remote_mids: Vec<String> = call.offer_sdp.as_deref().map(media::mids_of).unwrap_or_default();
        for (idx, mid, cand) in call.pending_remote.drain(..) {
            let mline = idx.or_else(|| mid.and_then(|m| remote_mids.iter().position(|x| *x == m).map(|p| p as u32)));
            m.add_remote_candidate(mline.unwrap_or(0), &cand);
        }
    }

    /// Send queued local ICE candidates; called from the tick.
    pub fn call_tick(&mut self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        let mut end: Option<(&'static str, String)> = None;
        if let Some(call) = self.call.as_mut() {
            if call.signaling_sent && !call.local_cands.is_empty() {
                let mids = call.media.as_ref().map(|m| m.local_mids()).unwrap_or_default();
                let cands: Vec<serde_json::Value> = call
                    .local_cands
                    .drain(..)
                    .map(|(i, c)| {
                        let mid = mids.get(i as usize).cloned().unwrap_or_else(|| i.to_string());
                        json!({ "candidate": c, "sdpMLineIndex": i, "sdpMid": mid })
                    })
                    .collect();
                send_event(
                    &client,
                    &call.room,
                    "m.call.candidates",
                    json!({ "call_id": call.call_id, "party_id": call.party_id, "version": "1", "candidates": cands }),
                    &tx,
                );
            }
            match call.state {
                CallState::Ringing => {
                    if call.started.elapsed() > Duration::from_millis(INVITE_LIFETIME_MS) {
                        end = Some(("invite_timeout", "Missed call".into()));
                    } else if call.last_ring.map(|t| t.elapsed() > Duration::from_secs(2)).unwrap_or(true) {
                        call.last_ring = Some(Instant::now());
                        use std::io::Write;
                        let _ = std::io::stdout().write_all(b"\x07");
                        let _ = std::io::stdout().flush();
                    }
                }
                CallState::Inviting if call.started.elapsed() > Duration::from_millis(INVITE_LIFETIME_MS) => {
                    end = Some(("invite_timeout", "No answer".into()));
                }
                _ => {}
            }
        }
        if let Some((reason, msg)) = end {
            self.end_call(reason, Some(msg));
        }
    }

    pub fn on_call_media(&mut self, call_id: String, ev: MediaEvent) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        let Some(call) = self.call.as_mut().filter(|c| c.call_id == call_id) else { return };
        match ev {
            MediaEvent::LocalOffer(sdp) => {
                if call.signaling_sent {
                    return; // renegotiation is not supported
                }
                let mut content = json!({
                    "call_id": call.call_id,
                    "party_id": call.party_id,
                    "version": "1",
                    "lifetime": INVITE_LIFETIME_MS,
                    "offer": { "type": "offer", "sdp": sdp },
                });
                if call.peer != self.me {
                    content["invitee"] = json!(call.peer);
                }
                send_event(&client, &call.room, "m.call.invite", content, &tx);
                call.signaling_sent = true;
                call.offer_sdp = None;
            }
            MediaEvent::LocalAnswer(sdp) => {
                send_event(
                    &client,
                    &call.room,
                    "m.call.answer",
                    json!({
                        "call_id": call.call_id,
                        "party_id": call.party_id,
                        "version": "1",
                        "answer": { "type": "answer", "sdp": sdp },
                    }),
                    &tx,
                );
                call.signaling_sent = true;
            }
            MediaEvent::LocalCandidate(i, c) => call.local_cands.push((i, c)),
            MediaEvent::IceState(s) => {
                tracing::info!("call ICE state: {s}");
                match s.as_str() {
                    "connected" | "completed" => {
                        if call.state != CallState::Connected {
                            call.state = CallState::Connected;
                            call.connected_at = Some(Instant::now());
                            self.info("Call connected");
                        }
                    }
                    "failed" => self.end_call("ice_failed", Some("Call failed: no network path (ICE failed)".into())),
                    _ => {}
                }
            }
            MediaEvent::RemoteVideo => call.remote_video = true,
            MediaEvent::WindowClosed => self.end_call("user_hangup", Some("Video window closed — call ended".into())),
            MediaEvent::Error(e) => self.end_call("unknown_error", Some(format!("Call error: {e}"))),
        }
    }

    pub fn on_call_signal(&mut self, sig: Signal) {
        tracing::debug!("call signal: {}", format!("{sig:?}").chars().take(200).collect::<String>());
        let me = self.me.clone();
        let my_party = self.party_id();
        match sig {
            Signal::Invite { room, sender, call_id, party_id, sdp, video } => {
                if sender == me {
                    return;
                }
                if let Some(c) = &self.call {
                    if c.call_id != call_id {
                        // busy
                        send_event(
                            &self.client,
                            &room,
                            "m.call.hangup",
                            json!({ "call_id": call_id, "party_id": my_party, "version": "1", "reason": "user_busy" }),
                            &self.tx,
                        );
                    }
                    return;
                }
                let peer_name = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room)
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| sender.to_string());
                self.call = Some(Call {
                    room,
                    peer: sender,
                    peer_name: peer_name.clone(),
                    call_id,
                    party_id: my_party,
                    remote_party: Some(party_id),
                    outgoing: false,
                    video: false,
                    remote_video: video,
                    state: CallState::Ringing,
                    offer_sdp: Some(sdp),
                    media: None,
                    remote_desc_set: false,
                    pending_remote: Vec::new(),
                    local_cands: Vec::new(),
                    signaling_sent: false,
                    started: Instant::now(),
                    connected_at: None,
                    muted: false,
                    last_ring: None,
                });
                self.popup = Some(Popup::IncomingCall { who: peer_name.clone(), video });
                if self.cfg.notifications {
                    let _ = std::process::Command::new("notify-send")
                        .args([
                            "--app-name=iame",
                            "--urgency=critical",
                            "Incoming call",
                            &format!("{peer_name} is calling{}", if video { " (video)" } else { "" }),
                        ])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
            }
            Signal::Answer { sender, call_id, party_id, sdp } => {
                let Some(call) = self.call.as_mut().filter(|c| c.call_id == call_id) else { return };
                if sender == me && party_id == call.party_id {
                    return; // our own echo
                }
                if !call.outgoing {
                    if sender == me {
                        self.end_call_silent("Answered on another device");
                    }
                    return;
                }
                if call.remote_party.is_some() {
                    return; // already selected an answer
                }
                call.remote_party = Some(party_id.clone());
                call.offer_sdp = Some(sdp.clone()); // remote description, for mid lookup
                call.state = CallState::Connecting;
                if let Some(m) = &call.media
                    && let Err(e) = m.set_remote_answer(&sdp)
                {
                    let msg = format!("Bad answer: {e:#}");
                    self.end_call("unknown_error", Some(msg));
                    return;
                }
                call.remote_desc_set = true;
                send_event(
                    &self.client,
                    &call.room,
                    "m.call.select_answer",
                    json!({ "call_id": call.call_id, "party_id": call.party_id, "version": "1", "selected_party_id": party_id }),
                    &self.tx,
                );
                self.flush_remote_candidates();
            }
            Signal::Candidates { sender, call_id, party_id, cands } => {
                let Some(call) = self.call.as_mut().filter(|c| c.call_id == call_id) else { return };
                if sender == me && party_id == call.party_id {
                    return;
                }
                if let Some(rp) = &call.remote_party
                    && !party_id.is_empty()
                    && rp != &party_id
                {
                    return;
                }
                call.pending_remote.extend(cands);
                self.flush_remote_candidates();
            }
            Signal::Hangup { sender, call_id, party_id, reason } => {
                let Some(call) = self.call.as_ref().filter(|c| c.call_id == call_id) else { return };
                if sender == me && party_id == call.party_id {
                    return;
                }
                if sender == me && !call.outgoing && call.state == CallState::Ringing {
                    self.end_call_silent("Call declined on another device");
                    return;
                }
                let msg = match reason.as_str() {
                    "user_busy" => "The other side is busy".to_string(),
                    "invite_timeout" => "Call not answered".to_string(),
                    "ice_failed" => "Call failed (no network path)".to_string(),
                    _ => "Call ended".to_string(),
                };
                self.end_call_silent(&msg);
            }
            Signal::Reject { sender, call_id, party_id } => {
                let Some(call) = self.call.as_ref().filter(|c| c.call_id == call_id) else { return };
                if sender == me && party_id == call.party_id {
                    return;
                }
                if sender == me && !call.outgoing {
                    self.end_call_silent("Call declined on another device");
                } else if call.outgoing && call.remote_party.is_none() {
                    self.end_call_silent("Call declined");
                }
            }
            Signal::SelectAnswer { sender, call_id, selected } => {
                let Some(call) = self.call.as_ref().filter(|c| c.call_id == call_id) else { return };
                if sender != me && !call.outgoing && selected != call.party_id {
                    self.end_call_silent("Call answered on another device");
                }
            }
        }
    }

    /// Accept the ringing call.
    pub fn accept_call(&mut self, with_video: bool) {
        if let Err(e) = media::init() {
            self.error(format!("{e:#}"));
            return;
        }
        let Some(call) = self.call.as_mut().filter(|c| c.state == CallState::Ringing) else { return };
        call.video = with_video;
        call.state = CallState::Connecting;
        let call_id = call.call_id.clone();
        let rid = call.room.clone();
        let client = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let ice = fetch_ice(&client).await;
            let _ = tx.send(AppEvent::CallReady(call_id, None, ice));
        });
        // show the room of the call
        self.open_room(rid);
        self.info("Answering…");
    }

    pub fn decline_call(&mut self) {
        let Some(call) = self.call.as_ref() else { return };
        send_event(
            &self.client,
            &call.room,
            "m.call.reject",
            json!({ "call_id": call.call_id, "party_id": call.party_id, "version": "1" }),
            &self.tx,
        );
        self.call = None;
        self.info("Call declined");
    }

    /// Hang up / cancel, notifying the other side.
    pub fn end_call(&mut self, reason: &str, msg: Option<String>) {
        tracing::info!("end_call: {reason} {msg:?}");
        let Some(call) = self.call.take() else { return };
        if call.state == CallState::Ringing && reason == "user_hangup" {
            self.call = Some(call);
            self.decline_call();
            return;
        }
        send_event(
            &self.client,
            &call.room,
            "m.call.hangup",
            json!({ "call_id": call.call_id, "party_id": call.party_id, "version": "1", "reason": reason }),
            &self.tx,
        );
        drop(call);
        if matches!(self.popup, Some(Popup::IncomingCall { .. })) {
            self.popup = None;
        }
        match msg {
            Some(m) if reason != "user_hangup" || m != "Call ended" => self.error(m),
            _ => self.info("Call ended"),
        }
    }

    /// End locally without sending anything (the other side ended it).
    fn end_call_silent(&mut self, msg: &str) {
        tracing::info!("end_call_silent: {msg}");
        self.call = None;
        if matches!(self.popup, Some(Popup::IncomingCall { .. })) {
            self.popup = None;
        }
        self.info(msg.to_string());
    }

    pub fn toggle_mute(&mut self) {
        let Some(call) = self.call.as_mut() else {
            self.error("No active call");
            return;
        };
        call.muted = !call.muted;
        if let Some(m) = &call.media {
            m.set_muted(call.muted);
        }
        let muted = call.muted;
        self.info(if muted { "Microphone muted" } else { "Microphone on" });
    }
}
