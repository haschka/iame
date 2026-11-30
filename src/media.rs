//! GStreamer media side of 1:1 calls: a `webrtcbin` pipeline with
//! microphone → Opus, webcam → VP8, remote audio → speakers and remote video
//! (with a small self view) in an OpenGL window.

#![cfg_attr(not(feature = "calls"), allow(dead_code))]

#[cfg(feature = "calls")]
use std::sync::Arc;
#[cfg(feature = "calls")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "calls")]
use anyhow::Context;
use anyhow::{Result, anyhow};
#[cfg(feature = "calls")]
use gstreamer as gst;
#[cfg(feature = "calls")]
use gstreamer::prelude::*;
#[cfg(feature = "calls")]
use gstreamer_sdp as gst_sdp;
#[cfg(feature = "calls")]
use gstreamer_webrtc as gst_webrtc;
use tokio::sync::mpsc::UnboundedSender;

/// Events from the media pipeline (sent from GStreamer threads).
#[derive(Debug)]
pub enum MediaEvent {
    LocalOffer(String),
    LocalAnswer(String),
    LocalCandidate(u32, String),
    IceState(String),
    RemoteVideo,
    WindowClosed,
    Error(String),
}

/// Devices / elements used for calls (from the config file).
#[derive(Clone, Debug)]
pub struct Devices {
    pub audio_source: String,
    pub audio_sink: String,
    pub video_source: String,
    pub video_sink: String,
}

/// TURN/STUN servers for ICE.
#[derive(Clone, Debug, Default)]
pub struct IceServers {
    pub stun: Option<String>,
    pub turn: Vec<String>,
}

#[cfg(feature = "calls")]
pub struct MediaSession {
    pub pipeline: gst::Pipeline,
    webrtc: gst::Element,
    stop: Arc<AtomicBool>,
}

/// Payload types chosen for the session.
#[derive(Clone, Copy, Debug)]
pub struct PayloadTypes {
    pub opus: u32,
    pub vp8: Option<u32>,
}

#[cfg(not(feature = "calls"))]
pub struct MediaSession;

#[cfg(not(feature = "calls"))]
pub fn init() -> Result<()> {
    Err(anyhow!("this iame was built without call support (cargo feature `calls`)"))
}

#[cfg(not(feature = "calls"))]
#[allow(dead_code)]
impl MediaSession {
    pub fn new(
        _dev: &Devices,
        _ice: &IceServers,
        _pts: PayloadTypes,
        _send_video: bool,
        _show_video: bool,
        _outgoing: bool,
        _tx: UnboundedSender<MediaEvent>,
    ) -> Result<Self> {
        init().map(|_| MediaSession)
    }
    pub fn answer_offer(&self, _sdp: &str, _tx: UnboundedSender<MediaEvent>) -> Result<()> {
        init()
    }
    pub fn set_remote_answer(&self, _sdp: &str) -> Result<()> {
        init()
    }
    pub fn add_remote_candidate(&self, _mline: u32, _cand: &str) {}
    pub fn set_muted(&self, _muted: bool) {}
    pub fn local_mids(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(feature = "calls")]
pub fn init() -> Result<()> {
    gst::init().context("GStreamer could not be initialised")?;
    for el in ["webrtcbin", "nicesrc", "dtlssrtpenc", "srtpenc", "opusenc", "opusdec", "rtpopuspay"] {
        if gst::ElementFactory::find(el).is_none() {
            return Err(anyhow!(
                "GStreamer element `{el}` is missing — install the gst-plugins-webrtc/dtls/srtp/libnice/opus packages"
            ));
        }
    }
    Ok(())
}

/// Find the payload types of Opus and VP8 in a remote SDP.
pub fn payload_types_from_sdp(sdp: &str) -> PayloadTypes {
    let mut opus = None;
    let mut vp8 = None;
    for line in sdp.lines() {
        if let Some(rest) = line.trim().strip_prefix("a=rtpmap:") {
            let mut it = rest.split_whitespace();
            let (Some(pt), Some(codec)) = (it.next(), it.next()) else { continue };
            let Ok(pt) = pt.parse::<u32>() else { continue };
            let codec = codec.to_ascii_lowercase();
            if codec.starts_with("opus/") && opus.is_none() {
                opus = Some(pt);
            } else if codec.starts_with("vp8/") && vp8.is_none() {
                vp8 = Some(pt);
            }
        }
    }
    PayloadTypes { opus: opus.unwrap_or(111), vp8 }
}

/// Whether the SDP has an active video section. Port 0 normally means
/// "rejected", except for bundled sections marked `a=bundle-only`.
pub fn sdp_has_video(sdp: &str) -> bool {
    let mut in_video = false;
    let mut port_zero = false;
    let mut bundle_only = false;
    let mut found = false;
    let finish = |in_video: bool, port_zero: bool, bundle_only: bool| in_video && (!port_zero || bundle_only);
    for l in sdp.lines() {
        let l = l.trim();
        if l.starts_with("m=") {
            found |= finish(in_video, port_zero, bundle_only);
            in_video = l.starts_with("m=video");
            port_zero = l.split_whitespace().nth(1) == Some("0");
            bundle_only = false;
        } else if l == "a=bundle-only" {
            bundle_only = true;
        } else if l == "a=inactive" {
            port_zero = true;
            bundle_only = false;
        }
    }
    found || finish(in_video, port_zero, bundle_only)
}

#[cfg(feature = "calls")]
fn sdp_to_desc(kind: gst_webrtc::WebRTCSDPType, sdp: &str) -> Result<gst_webrtc::WebRTCSessionDescription> {
    let msg = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes()).map_err(|_| anyhow!("invalid SDP"))?;
    Ok(gst_webrtc::WebRTCSessionDescription::new(kind, msg))
}

#[cfg(feature = "calls")]
impl MediaSession {
    /// Build and start the pipeline.
    ///
    /// `send_video`: capture and send the webcam. `show_video`: create the
    /// video window (also for receive-only video).
    pub fn new(
        dev: &Devices,
        ice: &IceServers,
        pts: PayloadTypes,
        send_video: bool,
        show_video: bool,
        outgoing: bool,
        tx: UnboundedSender<MediaEvent>,
    ) -> Result<Self> {
        let send_video = send_video && pts.vp8.is_some();
        let mut desc = String::from("webrtcbin name=webrtc bundle-policy=max-bundle latency=150 ");
        desc.push_str(&format!(
            "{src} ! queue ! audioconvert ! audioresample ! volume name=micvol ! \
             opusenc bitrate=48000 ! rtpopuspay pt={pt} ! \
             application/x-rtp,media=audio,encoding-name=OPUS,payload={pt},clock-rate=48000 ! webrtc. ",
            src = dev.audio_source,
            pt = pts.opus
        ));
        if show_video {
            desc.push_str(&format!(
                "compositor name=comp background=black ignore-inactive-pads=true ! \
                 video/x-raw,width=960,height=720,framerate=30/1 ! queue ! videoconvert ! {sink} name=vsink ",
                sink = dev.video_sink
            ));
        }
        if send_video {
            let vpt = pts.vp8.unwrap();
            desc.push_str(&format!(
                "{src} ! decodebin ! videoconvert ! videoscale ! videorate ! \
                 video/x-raw,width=640,height=480,framerate=30/1 ! tee name=camtee \
                 camtee. ! queue max-size-buffers=1 leaky=downstream ! videoconvert ! \
                 vp8enc deadline=1 cpu-used=8 target-bitrate=800000 keyframe-max-dist=60 error-resilient=partitions ! \
                 rtpvp8pay pt={vpt} picture-id-mode=15-bit ! \
                 application/x-rtp,media=video,encoding-name=VP8,payload={vpt},clock-rate=90000 ! webrtc. ",
                src = dev.video_source
            ));
            if show_video {
                desc.push_str(
                    "camtee. ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale ! \
                     video/x-raw,width=240,height=180 ! comp.sink_1 ",
                );
            }
        }
        tracing::info!("call pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)
            .context("could not build the call pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let webrtc = pipeline.by_name("webrtc").ok_or_else(|| anyhow!("no webrtcbin"))?;

        if let Some(comp) = pipeline.by_name("comp")
            && let Some(pad) = comp.static_pad("sink_1")
        {
            pad.set_property("xpos", 960i32 - 250);
            pad.set_property("ypos", 720i32 - 190);
            pad.set_property("zorder", 2u32);
        }

        // ICE servers
        if let Some(stun) = &ice.stun {
            webrtc.set_property_from_str("stun-server", stun);
        }
        for t in &ice.turn {
            let _ = webrtc.emit_by_name::<bool>("add-turn-server", &[t]);
        }

        // local candidates
        {
            let tx = tx.clone();
            webrtc.connect("on-ice-candidate", false, move |values| {
                let mline = values[1].get::<u32>().unwrap_or(0);
                let cand = values[2].get::<String>().unwrap_or_default();
                let _ = tx.send(MediaEvent::LocalCandidate(mline, cand));
                None
            });
        }
        // offer creation for outgoing calls
        if outgoing {
            let tx = tx.clone();
            webrtc.connect("on-negotiation-needed", false, move |values| {
                let el = values[0].get::<gst::Element>().unwrap();
                let el2 = el.clone();
                let tx = tx.clone();
                let promise = gst::Promise::with_change_func(move |reply| {
                    let offer = match reply {
                        Ok(Some(s)) => s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok(),
                        _ => None,
                    };
                    let Some(offer) = offer else {
                        let _ = tx.send(MediaEvent::Error("could not create offer".into()));
                        return;
                    };
                    el2.emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
                    match offer.sdp().as_text() {
                        Ok(t) => {
                            let _ = tx.send(MediaEvent::LocalOffer(t.to_string()));
                        }
                        Err(_) => {
                            let _ = tx.send(MediaEvent::Error("bad local SDP".into()));
                        }
                    }
                });
                el.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
                None
            });
        }
        // ICE state
        {
            let tx = tx.clone();
            webrtc.connect_notify(Some("ice-connection-state"), move |el, _| {
                let st = el.property::<gst_webrtc::WebRTCICEConnectionState>("ice-connection-state");
                let s = match st {
                    gst_webrtc::WebRTCICEConnectionState::New => "new",
                    gst_webrtc::WebRTCICEConnectionState::Checking => "checking",
                    gst_webrtc::WebRTCICEConnectionState::Connected => "connected",
                    gst_webrtc::WebRTCICEConnectionState::Completed => "completed",
                    gst_webrtc::WebRTCICEConnectionState::Failed => "failed",
                    gst_webrtc::WebRTCICEConnectionState::Disconnected => "disconnected",
                    gst_webrtc::WebRTCICEConnectionState::Closed => "closed",
                    _ => "unknown",
                };
                let _ = tx.send(MediaEvent::IceState(s.into()));
            });
        }
        // incoming media
        {
            let pipeline_weak = pipeline.downgrade();
            let tx = tx.clone();
            let audio_sink = dev.audio_sink.clone();
            webrtc.connect_pad_added(move |_, pad| {
                if pad.direction() != gst::PadDirection::Src {
                    return;
                }
                let Some(pipeline) = pipeline_weak.upgrade() else { return };
                let Ok(decodebin) = gst::ElementFactory::make("decodebin").build() else { return };
                let pw = pipeline.downgrade();
                let tx2 = tx.clone();
                let audio_sink = audio_sink.clone();
                decodebin.connect_pad_added(move |_, dpad| {
                    let Some(pipeline) = pw.upgrade() else { return };
                    let caps = dpad.current_caps().or_else(|| Some(dpad.query_caps(None)));
                    let name =
                        caps.as_ref().and_then(|c| c.structure(0).map(|s| s.name().to_string())).unwrap_or_default();
                    if let Err(e) = link_decoded(&pipeline, dpad, &name, &audio_sink) {
                        let _ = tx2.send(MediaEvent::Error(format!("{e:#}")));
                    } else if name.starts_with("video/") {
                        let _ = tx2.send(MediaEvent::RemoteVideo);
                    }
                });
                if pipeline.add(&decodebin).is_err() {
                    return;
                }
                let _ = decodebin.sync_state_with_parent();
                if let Some(sink) = decodebin.static_pad("sink") {
                    let _ = pad.link(&sink);
                }
            });
        }

        // bus watcher thread
        let stop = Arc::new(AtomicBool::new(false));
        {
            let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
            let stop = stop.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(250)) else { continue };
                    if let gst::MessageView::Error(err) = msg.view() {
                        let text = err.error().to_string();
                        let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                        tracing::warn!("gstreamer error from {src}: {text} {:?}", err.debug());
                        if text.to_lowercase().contains("window") && text.to_lowercase().contains("closed") {
                            let _ = tx.send(MediaEvent::WindowClosed);
                        } else {
                            let _ = tx.send(MediaEvent::Error(format!("{src}: {text}")));
                        }
                    }
                }
            });
        }

        pipeline
            .set_state(gst::State::Playing)
            .context("could not start the call pipeline (microphone/camera busy?)")?;
        Ok(Self { pipeline, webrtc, stop })
    }

    /// Apply the remote offer and create an answer (incoming calls).
    pub fn answer_offer(&self, sdp: &str, tx: UnboundedSender<MediaEvent>) -> Result<()> {
        let desc = sdp_to_desc(gst_webrtc::WebRTCSDPType::Offer, sdp)?;
        let el = self.webrtc.clone();
        let promise = gst::Promise::with_change_func(move |_| {
            let el2 = el.clone();
            let tx = tx.clone();
            let p2 = gst::Promise::with_change_func(move |reply| {
                let answer = match reply {
                    Ok(Some(s)) => s.get::<gst_webrtc::WebRTCSessionDescription>("answer").ok(),
                    _ => None,
                };
                let Some(answer) = answer else {
                    let _ = tx.send(MediaEvent::Error("could not create answer".into()));
                    return;
                };
                el2.emit_by_name::<()>("set-local-description", &[&answer, &None::<gst::Promise>]);
                if let Ok(t) = answer.sdp().as_text() {
                    let _ = tx.send(MediaEvent::LocalAnswer(t.to_string()));
                }
            });
            el.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &p2]);
        });
        self.webrtc.emit_by_name::<()>("set-remote-description", &[&desc, &promise]);
        Ok(())
    }

    /// Apply the remote answer (outgoing calls).
    pub fn set_remote_answer(&self, sdp: &str) -> Result<()> {
        let desc = sdp_to_desc(gst_webrtc::WebRTCSDPType::Answer, sdp)?;
        self.webrtc.emit_by_name::<()>("set-remote-description", &[&desc, &None::<gst::Promise>]);
        Ok(())
    }

    pub fn add_remote_candidate(&self, mline: u32, cand: &str) {
        if cand.trim().is_empty() {
            return;
        }
        self.webrtc.emit_by_name::<()>("add-ice-candidate", &[&mline, &cand]);
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(v) = self.pipeline.by_name("micvol") {
            v.set_property("mute", muted);
        }
    }

    /// Mid (m-line identifiers) of the local description, by index.
    pub fn local_mids(&self) -> Vec<String> {
        let desc = self.webrtc.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description");
        let Some(desc) = desc else { return Vec::new() };
        let Ok(text) = desc.sdp().as_text() else { return Vec::new() };
        mids_of(&text)
    }
}

#[cfg(feature = "calls")]
impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// `a=mid:` values of an SDP in m-line order.
pub fn mids_of(sdp: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_media = false;
    for l in sdp.lines() {
        let l = l.trim();
        if l.starts_with("m=") {
            in_media = true;
            out.push(String::new());
        } else if in_media && let Some(m) = l.strip_prefix("a=mid:") {
            if let Some(last) = out.last_mut() {
                *last = m.to_string();
            }
        }
    }
    out
}

#[cfg(feature = "calls")]
fn link_decoded(pipeline: &gst::Pipeline, pad: &gst::Pad, name: &str, audio_sink: &str) -> Result<()> {
    tracing::info!("call: receiving remote {name}");
    if name.starts_with("audio/") {
        let bin =
            gst::parse::bin_from_description(&format!("queue ! audioconvert ! audioresample ! {audio_sink}"), true)?;
        pipeline.add(&bin)?;
        bin.sync_state_with_parent()?;
        pad.link(&bin.static_pad("sink").unwrap())?;
    } else if name.starts_with("video/") {
        if let Some(comp) = pipeline.by_name("comp") {
            let bin = gst::parse::bin_from_description(
                "queue ! videoconvert ! videoscale ! capsfilter caps=video/x-raw,width=960,height=720,pixel-aspect-ratio=1/1",
                true,
            )?;
            pipeline.add(&bin)?;
            bin.sync_state_with_parent()?;
            pad.link(&bin.static_pad("sink").unwrap())?;
            let cpad = comp.request_pad_simple("sink_%u").ok_or_else(|| anyhow!("compositor pad"))?;
            cpad.set_property("zorder", 1u32);
            bin.static_pad("src").unwrap().link(&cpad)?;
        } else {
            let sink = gst::ElementFactory::make("fakesink").build()?;
            pipeline.add(&sink)?;
            sink.sync_state_with_parent()?;
            pad.link(&sink.static_pad("sink").unwrap())?;
        }
    } else {
        let sink = gst::ElementFactory::make("fakesink").build()?;
        pipeline.add(&sink)?;
        sink.sync_state_with_parent()?;
        pad.link(&sink.static_pad("sink").unwrap())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_payload_types() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=mid:0\r\na=rtpmap:111 opus/48000/2\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 97\r\na=mid:1\r\na=rtpmap:96 VP8/90000\r\n";
        let p = payload_types_from_sdp(sdp);
        assert_eq!(p.opus, 111);
        assert_eq!(p.vp8, Some(96));
        assert!(sdp_has_video(sdp));
        assert_eq!(mids_of(sdp), vec!["0".to_string(), "1".to_string()]);
        assert!(sdp_has_video("m=audio 9 X 111\r\nm=video 0 X 96\r\na=bundle-only\r\n"));
        assert!(!sdp_has_video("m=audio 9 X 111\r\nm=video 0 X 96\r\n"));
        assert!(!sdp_has_video("m=audio 9 X 111\r\n"));
    }
}
