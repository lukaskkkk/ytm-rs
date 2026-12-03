//! Fork: Media Cover PiP in place of the mini player, on Windows. Ctrl+M and the player
//! bar's mini player button open it (or close it, when it's open) beside the app's
//! window, which stays as it is. Elsewhere the mini player is left as it was.
//!
//! The window and its page are in `window.rs` and `index.html`. Here the app's state is
//! put in [`window::Media`] and what the PiP asks for is done.
//!
//! Kept apart from upstream's files on purpose: they only call [`take_over`] and [`tick`].

#[cfg(windows)]
mod window;

#[cfg(not(windows))]
use super::App;

/// The mini player's switch, taken over: true when the PiP handled it.
#[cfg(not(windows))]
pub(super) fn take_over(_app: &mut App, _ctx: &egui::Context, _on: bool) -> bool {
    false
}

#[cfg(not(windows))]
pub(super) fn tick(_app: &mut App, _ctx: &egui::Context) {}

#[cfg(windows)]
pub(super) use imp::{take_over, tick};

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use base64::Engine;
    use crossbeam_channel::Receiver;
    use egui::load::BytesPoll;

    use super::super::{Action, App, Repeat};
    use super::window::{self, Cmd, Media, Shared};

    /// How far the shown position may drift from where the page puts it before it's sent
    /// again, and how long a sample may go unrefreshed.
    const DRIFT_SECS: f64 = 0.35;
    const RESEND_MS: f64 = 2000.0;
    /// After a command, the app keeps looking this long for what it changed.
    const SETTLE: Duration = Duration::from_millis(1200);
    /// The cover asked for, in pixels.
    const COVER_PX: u32 = 720;

    struct Session {
        handle: window::Handle,
        shared: Arc<Shared>,
        cmds: Receiver<Cmd>,
        cover_uri: Option<String>,
        cover: Arc<str>,
        sent: Option<Media>,
        /// The volume before Mute, for unmuting.
        unmuted: f32,
        settle_until: Option<std::time::Instant>,
    }

    thread_local! {
        /// The app's state is on the UI thread; so is the PiP's end of it.
        static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    }

    fn open(app: &App, ctx: &egui::Context) -> Session {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = crossbeam_channel::unbounded();
        let wake = ctx.clone();
        let dir = app.backend.data_dir().join("pip");
        let handle = window::open(shared.clone(), tx, move || wake.request_repaint(), dir);
        Session { handle, shared, cmds: rx, cover_uri: None, cover: Arc::from(""), sent: None, unmuted: 0.6, settle_until: None }
    }

    /// Ctrl+M or the mini player button: the PiP opens, or closes when it's open.
    pub(in crate::ui) fn take_over(app: &mut App, ctx: &egui::Context, on: bool) -> bool {
        SESSION.with_borrow_mut(|s| {
            match s {
                // It goes once its window has (`Cmd::Closed`).
                Some(session) => session.handle.close(),
                None if on => *s = Some(open(app, ctx)),
                // Back to the full window with nothing open: the mini player's own, if any.
                None => return false,
            }
            true
        })
    }

    /// Every frame of `logic`: what the PiP asked for, then what it shows.
    pub(in crate::ui) fn tick(app: &mut App, ctx: &egui::Context) {
        SESSION.with_borrow_mut(|slot| {
            let Some(s) = slot else {
                return;
            };
            let mut closed = false;
            while let Ok(cmd) = s.cmds.try_recv() {
                s.settle_until = Some(std::time::Instant::now() + SETTLE);
                match cmd {
                    Cmd::Closed => closed = true,
                    cmd => apply(app, ctx, s, cmd),
                }
            }
            if closed {
                *slot = None;
                return;
            }
            let media = snapshot(app, ctx, s);
            if changed(s.sent.as_ref(), &media) {
                if let Ok(mut m) = s.shared.media.lock() {
                    *m = media.clone();
                }
                s.handle.updated();
                s.sent = Some(media);
            }
            match s.settle_until {
                Some(t) if t > std::time::Instant::now() => ctx.request_repaint_after(Duration::from_millis(100)),
                Some(_) => s.settle_until = None,
                None => {}
            }
        });
    }

    fn apply(app: &mut App, ctx: &egui::Context, s: &mut Session, cmd: Cmd) {
        let active = app.playing() || app.buffering;
        match cmd {
            Cmd::Play if !active => app.toggle(),
            Cmd::Pause if active => app.toggle(),
            Cmd::Play | Cmd::Pause => {}
            Cmd::Previous => app.prev(),
            Cmd::Next => app.next(),
            Cmd::Seek(t) => app.actions.push(Action::Seek(t as f32)),
            Cmd::Shuffle => app.toggle_shuffle(),
            Cmd::Repeat => app.queue.repeat = app.queue.repeat.next(),
            Cmd::Like => {
                if let Some(a) = app.heard_like_action(!app.heard_liked()) {
                    app.actions.push(a);
                }
            }
            Cmd::Mute(true) => {
                let v = app.audio.volume();
                if v > 0.0 {
                    s.unmuted = v;
                }
                app.audio.set_volume(0.0);
            }
            Cmd::Mute(false) => app.audio.set_volume(s.unmuted.max(0.05)),
            Cmd::Volume(v) => app.audio.set_volume(v as f32),
            Cmd::FocusApp => app.show_window(ctx),
            // To come: the metadata editor of the song playing.
            Cmd::EditMetadata => log::info!("PiP: Editar metadados ainda não foi implementado"),
            Cmd::Closed => {}
        }
    }

    fn now_ms() -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
    }

    fn snapshot(app: &App, ctx: &egui::Context, s: &mut Session) -> Media {
        let track = app.current().cloned();
        let uri = track.as_ref().and_then(|t| t.thumbs.iter().max_by_key(|t| t.width)).map(|t| crate::model::sized(&t.url, COVER_PX));
        if uri != s.cover_uri {
            s.cover_uri = uri;
            s.cover = Arc::from("");
        }
        if s.cover.is_empty()
            && let Some(uri) = &s.cover_uri
        {
            // Through the app's own image loader: its client, proxy and cache.
            match ctx.try_load_bytes(uri) {
                Ok(BytesPoll::Ready { bytes, .. }) => s.cover = data_url(&bytes).into(),
                Ok(BytesPoll::Pending { .. }) => ctx.request_repaint_after(Duration::from_millis(200)),
                Err(_) => {}
            }
        }
        let status = &app.audio.status;
        let duration = status.duration().map(|d| d.as_secs_f64()).or(track.as_ref().and_then(|t| t.duration).map(f64::from)).unwrap_or(0.0);
        let volume = f64::from(app.audio.volume());
        Media {
            title: track.as_ref().map(|t| t.title.clone()).unwrap_or_default(),
            artist: track.as_ref().map(|t| t.artist_line()).unwrap_or_default(),
            album: track.as_ref().and_then(|t| t.album.as_ref()).map(|a| a.name.clone()).unwrap_or_default(),
            cover: s.cover.clone(),
            playing: app.playing(),
            position: status.position_smooth().as_secs_f64().min(duration.max(0.0)),
            duration,
            sampled_ms: now_ms(),
            volume,
            muted: volume <= 0.0,
            repeat: Some(match app.queue.repeat {
                Repeat::Off => "off",
                Repeat::All => "all",
                Repeat::One => "one",
            }),
            shuffle: Some(app.queue.shuffled()),
            like: app.playing_id().map(|_| if app.heard_liked() { "like" } else { "none" }),
        }
    }

    /// Worth sending: anything but the position changed, or the position isn't where the
    /// page has moved it on to by itself.
    fn changed(sent: Option<&Media>, now: &Media) -> bool {
        let Some(sent) = sent else {
            return true;
        };
        let still = |m: &Media| Media { position: 0.0, sampled_ms: 0.0, ..m.clone() };
        if still(sent) != still(now) {
            return true;
        }
        let elapsed = now.sampled_ms - sent.sampled_ms;
        let expected = sent.position + if sent.playing { elapsed / 1000.0 } else { 0.0 };
        (now.position - expected).abs() > DRIFT_SECS || (now.playing && elapsed > RESEND_MS)
    }

    fn data_url(bytes: &[u8]) -> String {
        let mime = match bytes {
            [0x89, b'P', b'N', b'G', ..] => "image/png",
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
            _ => "image/jpeg",
        };
        format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
    }
}
