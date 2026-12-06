//! iame — a friendly terminal Matrix client with Emacs key bindings,
//! mouse support, end-to-end encryption and inline images.
#![recursion_limit = "512"]
// Long, flat `if` chains and a few nested generic types are deliberate here.
#![allow(clippy::collapsible_if, clippy::type_complexity)]

mod app;
mod call;
mod config;
mod editor;
mod icons;
mod images;
mod matrix;
mod media;
mod search;
mod theme;
mod ui;
mod voice;

use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
        EnableMouseCapture, Event, EventStream,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::app::{App, Focus};
use crate::config::{Config, Paths};

fn usage() {
    println!(
        "iame — terminal Matrix client\n\n\
         USAGE: iame [--profile NAME] [--logout] [--print-config] [--version] [--help]\n\n\
         --profile NAME   use a separate account/profile (default: \"default\")\n\
         --logout         log out and delete the local session for the profile\n\
         --print-config   print the default configuration file with comments\n\
         --version        print the version\n\n\
         Config: ~/.config/iame/config.toml   Logs: ~/.cache/iame/<profile>/logs\n\
         Press F1 inside iame for key bindings; see also iame(1)."
    );
}

static SAVED_STDERR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// GLib/GStreamer/ALSA libraries print warnings to stderr, which would
/// garble the TUI: send stderr to a log file while the TUI runs.
fn redirect_stderr(path: &std::path::Path) {
    use std::os::fd::IntoRawFd;
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let fd = f.into_raw_fd();
        // SAFETY: plain fd duplication.
        unsafe {
            let saved = libc::dup(2);
            SAVED_STDERR.store(saved, std::sync::atomic::Ordering::SeqCst);
            libc::dup2(fd, 2);
            libc::close(fd);
        }
    }
}

fn restore_stderr() {
    let saved = SAVED_STDERR.swap(-1, std::sync::atomic::Ordering::SeqCst);
    if saved >= 0 {
        // SAFETY: restoring the original stderr fd.
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
    }
}

fn restore_terminal() {
    restore_stderr();
    let _ = disable_raw_mode();
    let mut out = std::io::stdout();
    let _ = execute!(out, DisableMouseCapture, DisableFocusChange, DisableBracketedPaste, LeaveAlternateScreen);
    let _ = execute!(out, crossterm::cursor::Show);
    let _ = out.flush();
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut profile = "default".to_string();
    let mut do_logout = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--profile" | "-p" => profile = args.next().unwrap_or(profile),
            "--logout" => do_logout = true,
            "--help" | "-h" => {
                usage();
                return Ok(());
            }
            "--print-config" => {
                print!("{}", config::DEFAULT_CONFIG);
                return Ok(());
            }
            "--version" | "-V" => {
                println!("iame {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}");
                usage();
                std::process::exit(2);
            }
        }
    }

    let paths = Paths::new(&profile)?;
    std::fs::create_dir_all(paths.log_dir())?;
    let appender = tracing_appender::rolling::daily(paths.log_dir(), "iame.log");
    let (writer, _guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("IAME_LOG")
                .unwrap_or_else(|_| "warn,iame=info,matrix_sdk_crypto=error,matrix_sdk_ui=error".into()),
        )
        .init();

    let cfg = Config::load(&paths)?;
    icons::set_emoji(cfg.icons == "emoji");
    theme::init(&cfg.colors);

    let client = match matrix::restore(&paths).await {
        Ok(Some(c)) => c,
        Ok(None) => matrix::login_interactive(&paths).await?,
        Err(e) => {
            eprintln!("Could not restore the previous session: {e:#}\nPlease log in again.\n");
            let _ = std::fs::remove_file(paths.session_file());
            matrix::login_interactive(&paths).await?
        }
    };

    matrix::persist_session_changes(client.clone(), paths.clone());

    if do_logout {
        matrix::logout(&client, &paths).await?;
        println!("Logged out.");
        return Ok(());
    }

    // Terminal setup
    let panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        panic_hook(info);
    }));
    redirect_stderr(&paths.log_dir().join("stderr.log"));
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste, EnableFocusChange)?;
    if cfg.mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    // query graphics capabilities (sixel etc.) before reading events
    let picker = images::make_picker(&cfg.image_protocol);
    tracing::info!("image protocol: {:?}, font size {:?}", picker.protocol_type(), picker.font_size());
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    hard_clear(&mut terminal)?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    matrix::start_sync(client.clone(), tx.clone(), cfg.notifications);
    let mut app = App::new(client, cfg, paths, tx, images::ImageCache::new(picker));
    app.refresh_verified();

    let result = run(&mut terminal, &mut app, &mut rx).await;

    restore_terminal();
    if let Err(e) = &result {
        eprintln!("error: {e:#}");
    }
    // Don't wait for the long-polling sync request.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

/// Clear the screen and force a full redraw. (Avoids `Terminal::clear`,
/// which queries the cursor position and can hang on some terminals.)
fn hard_clear(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
    execute!(terminal.backend_mut(), crossterm::terminal::Clear(crossterm::terminal::ClearType::All))?;
    *terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    Ok(())
}

async fn run(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<matrix::AppEvent>,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        if app.mouse_changed {
            app.mouse_changed = false;
            if app.mouse_enabled {
                execute!(terminal.backend_mut(), EnableMouseCapture)?;
            } else {
                execute!(terminal.backend_mut(), DisableMouseCapture)?;
            }
        }
        if app.clear_screen {
            app.clear_screen = false;
            hard_clear(terminal)?;
        }
        terminal.draw(|f| ui::draw(f, app))?;

        // start background work requested during rendering
        for key in app.images.take_wanted() {
            if let Some((src, thumb)) = app.image_sources.get(&key).cloned() {
                matrix::load_image(app.client.clone(), key, src, thumb, app.tx.clone());
            }
        }
        if let Some(rid) = app.want_paginate.take()
            && !rid.pinned
            && let Some(v) = app.views.get_mut(&rid)
            && !v.paginating
            && !v.at_start
        {
            v.paginating = true;
            matrix::paginate(v.timeline.clone(), rid, 30, app.tx.clone());
        }

        tokio::select! {
            ev = events.next() => {
                match ev {
                    Some(Ok(Event::Key(k))) => {
                        tracing::debug!("key: {:?}", k);
                        app.on_key(k)
                    }
                    Some(Ok(Event::Mouse(m))) => app.on_mouse(m),
                    Some(Ok(Event::Paste(s))) => {
                        if let Some(p) = app.prompt.as_mut() {
                            p.editor.insert_str(&s.replace('\n', " "));
                        } else {
                            app.focus = Focus::Composer;
                            app.composer.insert_str(&s.replace("\r\n", "\n").replace('\r', "\n"));
                        }
                    }
                    Some(Ok(Event::FocusGained)) => app.terminal_focused = true,
                    Some(Ok(Event::FocusLost)) => app.terminal_focused = false,
                    Some(Ok(Event::Resize(..))) => app.clear_screen = true,
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                }
            }
            Some(ev) = rx.recv() => {
                app.on_app_event(ev);
                // drain bursts before redrawing
                let mut n = 0;
                while n < 200 {
                    match rx.try_recv() {
                        Ok(ev) => app.on_app_event(ev),
                        Err(_) => break,
                    }
                    n += 1;
                }
            }
            _ = tick.tick() => app.tick(),
            // ten frames a second while a voice message plays or records
            _ = tokio::time::sleep(Duration::from_millis(100)), if app.animating() => app.tick_media(),
        }
        if app.quit {
            if app.call.is_some() {
                app.end_call("user_hangup", None);
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            return Ok(());
        }
    }
}
