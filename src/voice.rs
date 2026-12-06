//! Voice messages: playing them inside iame, and recording them.
//!
//! Both are GStreamer pipelines. Playback is a `playbin` on the downloaded
//! file, asked for its position at every frame; recording runs the audio
//! source through a `level` element (whose loudness readings become the
//! waveform other clients draw) into Opus in an Ogg file, the format
//! Element and the others send voice messages in.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

/// The loudness readings of a recording, averaged down to this many bars
/// for the waveform sent with it.
#[cfg_attr(not(feature = "voice"), allow(dead_code))]
const WAVEFORM_BARS: usize = 64;

#[cfg(feature = "voice")]
mod imp {
    use super::*;
    use anyhow::{Context, anyhow};
    use gstreamer as gst;
    use gstreamer::prelude::*;

    /// A voice message being played.
    pub struct Player {
        playbin: gst::Element,
        paused: bool,
        finished: bool,
    }

    impl Player {
        /// Play `path` on `sink`, a GStreamer sink description such as
        /// `autoaudiosink` (the `audio_sink` setting, shared with calls).
        pub fn start(path: &Path, sink: &str) -> Result<Self> {
            gst::init().context("GStreamer could not be initialised")?;
            let uri = url::Url::from_file_path(path).map_err(|_| anyhow!("bad path {}", path.display()))?;
            let playbin = gst::ElementFactory::make("playbin")
                .property("uri", uri.as_str())
                .build()
                .context("GStreamer has no playbin (gst-plugins-base)")?;
            // audio only: a voice message never needs a window
            if let Ok(fake) = gst::ElementFactory::make("fakesink").build() {
                playbin.set_property("video-sink", &fake);
            }
            if let Ok(s) = gst::parse::bin_from_description(sink, true) {
                playbin.set_property("audio-sink", &s);
            }
            playbin.set_state(gst::State::Playing).context("could not start playing")?;
            Ok(Self { playbin, paused: false, finished: false })
        }

        pub fn toggle_pause(&mut self) {
            self.paused = !self.paused;
            let st = if self.paused { gst::State::Paused } else { gst::State::Playing };
            let _ = self.playbin.set_state(st);
        }

        pub fn paused(&self) -> bool {
            self.paused
        }

        pub fn position(&self) -> Option<Duration> {
            self.playbin.query_position::<gst::ClockTime>().map(|t| Duration::from_nanos(t.nseconds()))
        }

        pub fn duration(&self) -> Option<Duration> {
            self.playbin.query_duration::<gst::ClockTime>().map(|t| Duration::from_nanos(t.nseconds()))
        }

        /// Move by `secs` (back when negative).
        pub fn seek_by(&self, secs: i64) {
            let Some(pos) = self.position() else { return };
            let to = (pos.as_secs_f64() + secs as f64).max(0.0);
            let to = self.duration().map(|d| to.min(d.as_secs_f64())).unwrap_or(to);
            let _ = self.playbin.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                gst::ClockTime::from_nseconds((to * 1e9) as u64),
            );
        }

        /// Whether it has played to the end (or failed); checked each frame.
        pub fn finished(&mut self) -> Result<bool, String> {
            if self.finished {
                return Ok(true);
            }
            let Some(bus) = self.playbin.bus() else { return Ok(false) };
            while let Some(msg) = bus.pop() {
                match msg.view() {
                    gst::MessageView::Eos(_) => self.finished = true,
                    gst::MessageView::Error(e) => {
                        self.finished = true;
                        return Err(e.error().to_string());
                    }
                    _ => {}
                }
            }
            Ok(self.finished)
        }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.playbin.set_state(gst::State::Null);
        }
    }

    /// A voice message being recorded.
    pub struct Recorder {
        pipeline: gst::Pipeline,
        path: PathBuf,
        /// Loudness, 0 to 1, a reading every 50 ms.
        levels: Vec<f32>,
        started: std::time::Instant,
    }

    impl Recorder {
        /// Record from `source`, a GStreamer source description such as
        /// `autoaudiosrc` (the default microphone) or `pulsesrc device=…`.
        pub fn start(source: &str, path: &Path) -> Result<Self> {
            gst::init().context("GStreamer could not be initialised")?;
            let desc = format!(
                "{source} ! audioconvert ! audioresample ! audio/x-raw,channels=1,rate=48000 ! \
                 level interval=50000000 post-messages=true ! audioconvert ! \
                 opusenc bitrate=32000 ! oggmux ! filesink name=sink"
            );
            let pipeline = gst::parse::launch(&desc)
                .context("GStreamer can't build the recording (gst-plugins-base/-good, opus)")?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow!("not a pipeline"))?;
            let sink = pipeline.by_name("sink").ok_or_else(|| anyhow!("no file sink"))?;
            sink.set_property("location", path.to_string_lossy().as_ref());
            pipeline.set_state(gst::State::Playing).context("could not start recording")?;
            // a missing microphone shows up as an error right away
            if let Some(bus) = pipeline.bus()
                && let Some(msg) = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(300),
                    &[gst::MessageType::Error, gst::MessageType::AsyncDone],
                )
                && let gst::MessageView::Error(e) = msg.view()
            {
                let _ = pipeline.set_state(gst::State::Null);
                return Err(anyhow!("no microphone to record from ({})", e.error()));
            }
            Ok(Self { pipeline, path: path.to_owned(), levels: Vec::new(), started: std::time::Instant::now() })
        }

        pub fn elapsed(&self) -> Duration {
            self.started.elapsed()
        }

        /// Take the loudness readings and errors that have arrived; returns
        /// the latest loudness, 0 to 1.
        pub fn poll(&mut self) -> Result<f32, String> {
            let Some(bus) = self.pipeline.bus() else { return Ok(0.0) };
            while let Some(msg) = bus.pop() {
                match msg.view() {
                    gst::MessageView::Element(e) => {
                        if let Some(s) = e.structure()
                            && s.name() == "level"
                            && let Ok(rms) = s.get::<gst::glib::ValueArray>("rms")
                            && let Some(db) = rms.iter().filter_map(|v| v.get::<f64>().ok()).next()
                        {
                            // -60 dB and below is silence, 0 dB is full
                            self.levels.push(((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32);
                        }
                    }
                    gst::MessageView::Error(e) => return Err(e.error().to_string()),
                    _ => {}
                }
            }
            Ok(self.levels.last().copied().unwrap_or(0.0))
        }

        /// Finish the file: the recording, how long it is and its waveform.
        pub fn stop(mut self) -> Result<(PathBuf, Duration, Vec<f32>)> {
            let duration = self.elapsed();
            let _ = self.poll();
            self.pipeline.send_event(gst::event::Eos::new());
            // wait for the end to reach the file, so that the Ogg is complete
            if let Some(bus) = self.pipeline.bus() {
                let _ = bus.timed_pop_filtered(
                    gst::ClockTime::from_seconds(3),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
            }
            let _ = self.pipeline.set_state(gst::State::Null);
            let waveform = super::waveform(&self.levels);
            Ok((self.path.clone(), duration, waveform))
        }

        pub fn cancel(self) {
            let _ = self.pipeline.set_state(gst::State::Null);
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(feature = "voice"))]
mod imp {
    use super::*;
    use anyhow::bail;

    pub struct Player;
    impl Player {
        pub fn start(_: &Path, _: &str) -> Result<Self> {
            bail!("this iame was built without voice messages")
        }
        pub fn toggle_pause(&mut self) {}
        pub fn paused(&self) -> bool {
            false
        }
        pub fn position(&self) -> Option<Duration> {
            None
        }
        pub fn duration(&self) -> Option<Duration> {
            None
        }
        pub fn seek_by(&self, _: i64) {}
        pub fn finished(&mut self) -> Result<bool, String> {
            Ok(true)
        }
    }

    pub struct Recorder;
    impl Recorder {
        pub fn start(_: &str, _: &Path) -> Result<Self> {
            bail!("this iame was built without voice messages")
        }
        pub fn elapsed(&self) -> Duration {
            Duration::ZERO
        }
        pub fn poll(&mut self) -> Result<f32, String> {
            Ok(0.0)
        }
        pub fn stop(self) -> Result<(PathBuf, Duration, Vec<f32>)> {
            bail!("unavailable")
        }
        pub fn cancel(self) {}
    }
}

pub use imp::{Player, Recorder};

#[cfg_attr(not(feature = "voice"), allow(dead_code))]
/// `levels` averaged into at most [`WAVEFORM_BARS`] bars, scaled so the
/// loudest is full height.
pub fn waveform(levels: &[f32]) -> Vec<f32> {
    if levels.is_empty() {
        return Vec::new();
    }
    let n = WAVEFORM_BARS.min(levels.len());
    let bars: Vec<f32> = (0..n)
        .map(|i| {
            let a = i * levels.len() / n;
            let b = ((i + 1) * levels.len() / n).max(a + 1);
            levels[a..b].iter().sum::<f32>() / (b - a) as f32
        })
        .collect();
    let top = bars.iter().cloned().fold(0.0f32, f32::max);
    if top <= 0.0 { bars } else { bars.iter().map(|v| v / top).collect() }
}

/// `m:ss`.
pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_is_averaged_and_scaled() {
        let w = waveform(&[0.0, 0.5, 0.25, 0.25]);
        assert_eq!(w.len(), 4);
        assert_eq!(w[1], 1.0);
        let long: Vec<f32> = (0..640).map(|i| (i % 10) as f32 / 10.0).collect();
        let w = waveform(&long);
        assert_eq!(w.len(), WAVEFORM_BARS);
        assert!(w.iter().all(|v| (0.0..=1.0).contains(v)));
        assert_eq!(fmt_duration(Duration::from_secs(75)), "1:15");
    }
}
