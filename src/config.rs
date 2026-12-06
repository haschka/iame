//! Configuration file handling (`~/.config/iame/config.toml`).

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

pub const DEFAULT_CONFIG: &str = r#"# iame configuration file
#
# All settings are optional; the values shown here are the defaults.

# External programs used to open attachments. The file path is appended
# as the last argument. Use "xdg-open" if you prefer your desktop defaults.
image_viewer = "feh --scale-down --auto-zoom"
video_player = "mpv"
audio_player = "mpv --force-window=yes"
file_opener  = "xdg-open"

# Where downloaded attachments are stored (defaults to ~/Downloads/iame).
# download_dir = "/home/me/Downloads/matrix"

# Show inline image previews in the timeline.
image_previews = true
# Maximum height (in terminal rows) of inline previews.
max_preview_height = 14
# Maximum width (in terminal columns) of inline previews.
max_preview_width = 60

# Graphics protocol: "auto", "kitty", "sixel", "iterm2" or "halfblocks".
# "auto" queries the terminal and falls back to unicode half blocks.
image_protocol = "auto"

# Icon style: "text" uses only symbols found in ordinary monospace fonts
# (e.g. DejaVu Sans Mono) and shows common emoji as text like +1 or :D.
# Use "emoji" if your terminal font setup can display colour emoji.
icons = "text"

# Colours: "auto" uses 24-bit colour when $COLORTERM says the terminal has
# it and the 256 colour palette otherwise; "truecolor" and "256" force one
# of them; "terminal" uses only the 16 colours of your terminal palette.
colors = "auto"

# Show profile pictures in the room list and next to messages.
avatars = true

# Width of the room list pane (can also be dragged with the mouse).
room_list_width = 34

# Two-line room list entries with avatar + last message preview.
# Set to false for a compact one-line list.
room_list_previews = true

# Enable mouse support (click, scroll, right-click menus, drag the divider).
# Toggle at runtime with F2 (handy to select text with the terminal).
mouse = true

# Desktop notifications via notify-send for DMs and mentions.
notifications = true

# Send typing notifications and read receipts.
send_typing = true
send_read_receipts = true

# Calls (1:1 voice/video via GStreamer). These are GStreamer element
# descriptions; e.g. audio_source = "alsasrc device=hw:1" or
# video_source = "v4l2src device=/dev/video2".
audio_source = "alsasrc"
audio_sink   = "autoaudiosink"
video_source = "v4l2src device=/dev/video0"
video_sink   = "glimagesink"

# strftime format for message times.
time_format = "%H:%M"

# Messages from the same sender within this many minutes are grouped.
group_minutes = 10

# Show join/leave and other membership/state events in the timeline.
show_state_events = true
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub image_viewer: String,
    pub video_player: String,
    pub audio_player: String,
    pub file_opener: String,
    pub download_dir: Option<PathBuf>,
    pub image_previews: bool,
    pub max_preview_height: u16,
    pub max_preview_width: u16,
    pub image_protocol: String,
    pub avatars: bool,
    pub icons: String,
    pub colors: String,
    pub room_list_width: u16,
    pub room_list_previews: bool,
    pub mouse: bool,
    pub notifications: bool,
    pub send_typing: bool,
    pub send_read_receipts: bool,
    pub time_format: String,
    pub audio_source: String,
    pub audio_sink: String,
    pub video_source: String,
    pub video_sink: String,
    pub group_minutes: u64,
    pub show_state_events: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            image_viewer: "feh --scale-down --auto-zoom".into(),
            video_player: "mpv".into(),
            audio_player: "mpv --force-window=yes".into(),
            file_opener: "xdg-open".into(),
            download_dir: None,
            image_previews: true,
            max_preview_height: 14,
            max_preview_width: 60,
            image_protocol: "auto".into(),
            avatars: true,
            icons: "text".into(),
            colors: "auto".into(),
            room_list_width: 34,
            room_list_previews: true,
            mouse: true,
            notifications: true,
            send_typing: true,
            send_read_receipts: true,
            time_format: "%H:%M".into(),
            audio_source: "alsasrc".into(),
            audio_sink: "autoaudiosink".into(),
            video_source: "v4l2src device=/dev/video0".into(),
            video_sink: "glimagesink".into(),
            group_minutes: 10,
            show_state_events: true,
        }
    }
}

#[derive(Clone)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    pub fn new(profile: &str) -> Result<Self> {
        let config_dir = dirs::config_dir().context("no config dir")?.join("iame");
        let data_dir = dirs::data_dir().context("no data dir")?.join("iame").join(profile);
        let cache_dir = dirs::cache_dir().context("no cache dir")?.join("iame").join(profile);
        std::fs::create_dir_all(&config_dir)?;
        std::fs::create_dir_all(&data_dir)?;
        std::fs::create_dir_all(&cache_dir)?;
        Ok(Self { config_file: config_dir.join("config.toml"), data_dir, cache_dir })
    }

    pub fn session_file(&self) -> PathBuf {
        self.data_dir.join("session.json")
    }

    pub fn store_dir(&self) -> PathBuf {
        self.data_dir.join("store")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        if !paths.config_file.exists() {
            std::fs::write(&paths.config_file, DEFAULT_CONFIG)?;
        }
        let text = std::fs::read_to_string(&paths.config_file)?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", paths.config_file.display()))?;
        Ok(cfg)
    }

    pub fn download_dir(&self) -> PathBuf {
        self.download_dir.clone().unwrap_or_else(|| {
            dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")).join("iame")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses_and_matches_defaults() {
        let parsed: Config = toml::from_str(DEFAULT_CONFIG).expect("DEFAULT_CONFIG must parse");
        let d = Config::default();
        assert_eq!(parsed.image_viewer, d.image_viewer);
        assert_eq!(parsed.icons, d.icons);
        assert_eq!(parsed.colors, d.colors);
        assert_eq!(parsed.audio_source, d.audio_source);
        assert_eq!(parsed.video_sink, d.video_sink);
        assert_eq!(parsed.room_list_width, d.room_list_width);
        assert_eq!(parsed.group_minutes, d.group_minutes);
    }
}
