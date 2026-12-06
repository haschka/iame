# iame

**iame** is a friendly terminal client for [Matrix](https://matrix.org):
two panes, Emacs key bindings, full mouse support, end-to-end encryption,
profile pictures and inline images (sixel or Unicode half blocks), and 1:1
voice/video calls.

![iame in xterm with sixel graphics: room list with avatars, sections and unread counts, a conversation with an inline photo, reactions and a reply, the composer and the key hint line](doc/screenshot.png)

<sub>iame in xterm (sixel graphics, DejaVu Sans Mono), with fictional demo data.</sub>

## Features

* **Two panes** — rooms and direct chats on the left (avatars, unread and
  mention badges, last message, sections for invites / favourites / people /
  rooms / low priority); the conversation on the right. Drag the divider
  with the mouse to resize.
* **Conversations** — display names and profile pictures, messages grouped by
  sender, day dividers, "new" marker, replies, reactions, edits, deletions,
  typing notifications, read receipts, Markdown, desktop notifications.
* **Threads** — replies in a thread stay out of the room; the message that
  starts the thread shows how many replies it has and the latest one. Open
  a thread to read and answer in it, or start one on any message.
* **Mentions** — complete a name with `Tab` and it is sent as a real mention
  (a link other clients show as a pill, and a notification for that person);
  `@room` notifies everyone. Messages that mention you are marked.
* **Spaces** — the room list shows all rooms or the rooms of one space
  (with its subspaces), switched with `C-x s` or `[` / `]`; unread messages
  in other spaces are counted in its title. Browse a space's rooms, joined
  or not, and join them from there.
* **Pinned messages** — pin with `P`, see them with `M-x pinned` (or click
  "N pinned" in the room's title) and jump to where each was sent.
* **Voice messages** — play them inside iame with a progress bar, seek
  with `Left` / `Right`; record and send them with `C-c C-a`.
* **Polls** — results as bars, vote with `Enter`, end your own polls,
  start one with `/poll Question? | Answer | Answer`.
* **Locations** — the place and its coordinates; `Enter` opens it on
  OpenStreetMap. Send one with `/location 48.2082, 16.3738 Stephansplatz`.
* **Your profile** — change your display name and picture with
  `M-x profile` (or a click on your user ID at the top); pictures are
  scaled down before they are uploaded.
* **Member list** — who is in the room, their role (owner, admin,
  moderator, invited) and whether they are verified; mention, message or
  verify them from there. **Invite** people by name: the server's user
  directory is searched as you type, so you don't need their Matrix ID.
* **End-to-end encryption** (matrix-rust-sdk): emoji verification with your
  other devices or other users, recovery key and key backup, automatic
  decryption once keys arrive.
* **Images** — inline previews and video thumbnails, drawn with **sixel**
  graphics when the terminal supports it and with true-colour half blocks
  otherwise. Open attachments in `feh`, `mpv`, `xdg-open` (configurable),
  save them, upload files with path completion.
* **Emacs keys** — kill ring, yank-pop, mark/region, undo, word motion,
  `M-x` with completion, `C-x b` fuzzy room switcher, `C-s`/`C-r`
  incremental search through the messages, input history.
* **Mouse** — click rooms and messages, scroll, click images to open them,
  right-click context menus. Drag to select text into the X11 / Wayland
  primary selection, middle-click to paste it, as in any other X program.
  `F2` hands the mouse back to the terminal.
* **Calls** — 1:1 voice and video calls with GStreamer, interoperable with
  Element Web / Desktop; an OpenGL window shows the other person with your
  own camera as picture-in-picture.
* Works with plain monospace fonts (no emoji font needed) and follows the
  colours of your terminal palette.

## Installation

### Requirements

* Rust ≥ 1.96 and Cargo
* SQLite 3 (the encrypted local store)
* For calls (optional, cargo feature `calls`, on by default): GStreamer ≥ 1.22
  with the base/good plugins and `webrtcbin`, `dtls`, `srtp`, `nice`
  (libnice), `opus`, `vpx` and `v4l2`
* For voice messages (optional, cargo feature `voice`, on by default):
  GStreamer with the base/good plugins and `opus`; without it voice
  messages open in the external audio player and can't be recorded
* Optional at runtime: `feh`, `mpv`, `xdg-open`, `notify-send`, `xclip` or
  `wl-copy`

### Build and install

```sh
make                              # = cargo build --release --locked
sudo make install                 # binary, man page, README, example config
make install PREFIX=$HOME/.local  # or into your home directory
make FEATURES=                    # build without call support (no GStreamer)
```

or directly with Cargo: `cargo install --locked --path .`
(`--no-default-features` disables calls and voice messages; add
`--features voice` or `--features calls` to have one of them).

`make dist` creates a source tarball with all crates vendored, for offline
or distribution builds.

### Gentoo

An ebuild is in [`packaging/gentoo`](packaging/gentoo); copy it into a local
overlay:

```sh
sudo mkdir -p /var/db/repos/local/net-im
sudo cp -r packaging/gentoo/net-im/iame /var/db/repos/local/net-im/
cd /var/db/repos/local/net-im/iame && sudo ebuild iame-0.1.0.ebuild manifest
sudo emerge -av net-im/iame        # USE="calls" for voice/video calls
```

`iame-9999.ebuild` builds the latest git version.

## First start

```sh
iame
```

iame asks for your Matrix ID (e.g. `@alice:matrix.org`). Servers with OAuth
2.0 login (Matrix Authentication Service, as on matrix.org) log you in in
your browser; otherwise iame asks for your password, or uses single sign-on
in the browser if your server offers it. If your server
can't be discovered automatically you are asked for its URL. The session is
stored, later starts go straight to your chats.

### Encryption

A new login is a new, **unverified** device that can't read older encrypted
messages yet. Either

* `M-x verify` — accept the request in Element (or another logged-in
  client), choose *verify with emoji* and compare the emojis, **or**
* `M-x recover` — enter your recovery key / security key.

`M-x setup-recovery` creates a recovery key if you don't have one;
`M-x e2ee` shows the state of this session.

## Using iame

Press **F1** for the complete list of key bindings, or see `man iame`.

| Keys | Action |
|---|---|
| `C-x b` | switch room (fuzzy search) |
| `M-Up` / `M-Down`, `M-1` … `M-9` | previous / next room, jump to room *n* |
| `C-x o`, `Tab` (empty composer) | cycle focus: rooms, timeline, composer |
| `M-x` | run a command (`join`, `dm`, `upload`, `verify`, `recover`, `call`, …) |
| `Enter` / `M-Enter`, `C-j` | send / newline |
| `Up` in an empty composer | select messages |
| `r` `e` `t` `d` `y` `i` `s` `Enter` | reply, edit, react, delete, copy, info, save, open the selected message |
| `T` | open the thread of the selected message, or start one; `Esc` returns to the room |
| `C-c C-l` | members of the room (or click the room's title); its first row invites people, found by name |
| `C-x s`, `[` `]` in the room list | choose the space whose rooms are listed; browse and join its rooms |
| `P` | pin or unpin the selected message (`M-x pinned` shows the pinned ones) |
| `C-c C-a` | record a voice message: `Enter` sends it, `Esc` discards it |
| `Enter` on a voice message / poll / location | play or pause (`Left` `Right` seek) / vote / open the map |
| `1` … `8` | quick reactions |
| `C-r` / `C-s` | search messages backward / forward |
| `PgUp` `PgDn`, `M-v` `C-v` | scroll |
| `C-c C-p` / `C-c C-w` / `C-c C-h` | voice call / video call / hang up |
| `C-g`, `Esc` | cancel |
| `C-x C-c`, `C-q` | quit |

All usual Emacs editing keys work in the composer and the minibuffer:
`C-a C-e C-f C-b M-f M-b C-d M-d C-k C-u C-w M-w C-y M-y C-Space C-t M-u M-l M-c C-/`.

Commands can also be typed as `/command` in the composer; `//text` sends a
message that starts with a slash.

### Searching

`C-r` searches backward through the messages of the current room, `C-s`
forward — incrementally, while you type. Repeat `C-r`/`C-s` for the next
match, `C-r C-r` repeats the last search, `Enter` stops at the match (then
reply with `r`, open with `Enter` …), `C-g` cancels. The search is
case-insensitive unless the query contains capitals. Encrypted rooms can't be
searched on the server, so iame searches locally and loads older history
automatically until the beginning of the room.

The search also looks inside threads: a match in a reply stops at the
message that starts the thread, marked *in its thread*, and `Enter` opens
the thread with the reply selected. Inside an open thread, the search goes
through that thread.

### Calls

Calls work in direct chats with exactly one other person.

| Keys / command | Action |
|---|---|
| `C-c C-p`, `M-x call` | voice call |
| `C-c C-w`, `M-x videocall` | video call (opens an OpenGL window) |
| `a` / `v` / `d` on an incoming call | answer / answer with video / decline |
| `C-c C-z`, `M-x mute` | mute / unmute |
| `C-c C-h`, `M-x hangup` | hang up (closing the video window also hangs up) |

They use the classic Matrix call protocol supported by Element Web and
Element Desktop. Media is encrypted with DTLS-SRTP and relayed through your
homeserver's TURN server when needed. Group calls (Element Call / MatrixRTC)
are not supported. Devices are set in the configuration:

```toml
audio_source = "alsasrc"                    # e.g. "alsasrc device=hw:1", "pulsesrc"
audio_sink   = "autoaudiosink"
video_source = "v4l2src device=/dev/video0"
video_sink   = "glimagesink"
```

## Configuration

`~/.config/iame/config.toml` is created with commented defaults on the first
start (`iame --print-config` prints them, see also
[`doc/config.toml`](doc/config.toml)). For example:

```toml
image_viewer   = "feh --scale-down --auto-zoom"
image_protocol = "auto"      # auto, sixel, kitty, iterm2, halfblocks
icons          = "text"      # "emoji" if your font has colour emoji
colors         = "auto"      # truecolor, 256, or terminal (16 ANSI colours)
avatars        = true
room_list_width = 34
mouse          = true
notifications  = true
```

## Terminal setup (xterm)

iame works in any terminal with true colour; for xterm put this into
`~/.Xresources` and run `xrdb -merge ~/.Xresources`:

```
! Alt sends an ESC prefix (needed for M-x, M-f, …; otherwise xterm sends
! 8-bit characters that look like umlauts)
XTerm*metaSendsEscape: true

! UTF-8
XTerm*locale: true

! Sixel graphics for real inline images (xterm must be built with sixel,
! on Gentoo: USE=sixel for x11-terms/xterm)
XTerm*decTerminalID:     vt340
XTerm*numColorRegisters: 256
```

Without sixel, images are drawn with half blocks automatically. Dragging
with the mouse selects text into the primary selection and a middle click
pastes it (needs `xclip` or `xsel` on X11, `wl-clipboard` on Wayland);
holding **Shift** or pressing **F2** lets xterm select instead. `y` / `M-w`
copy message text to the clipboard (OSC 52, `xclip`, `wl-copy`); the Emacs
kill ring (`C-w`, `M-w`, `C-k`, `C-y`, `M-y`) works as usual in the composer.

iame uses 24-bit colour when `$COLORTERM` is `truecolor`; xterm does not set
it, so either export `COLORTERM=truecolor` or set `colors = "truecolor"`.
Otherwise the nearest colours of the 256 colour palette are used.

## Files

| Path | Contents |
|---|---|
| `~/.config/iame/config.toml` | configuration |
| `~/.local/share/iame/<profile>/` | session, encrypted store with this device's keys, input history |
| `~/.cache/iame/<profile>/` | logs (`IAME_LOG=debug` for more), media opened externally |
| `~/Downloads/iame/` | saved attachments |

`iame --profile work` uses a second account, `iame --logout` logs out and
deletes the local data of a profile.

## Development

```sh
cargo test
cargo run -- --profile dev
```

`examples/testbot.rs` is a scripted peer for testing against a local
homeserver: it opens an encrypted DM, sends text and an image and echoes
messages.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
