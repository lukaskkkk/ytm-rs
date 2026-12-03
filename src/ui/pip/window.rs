//! The PiP's own window (Windows): a borderless popup with a WebView that shows
//! `index.html`, on a thread of its own with its own message loop. Ported from
//! Media Cover PiP; the app feeds it through [`Shared`] and hears it through [`Cmd`].

use std::mem::size_of;
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, CreateRoundRectRgn, DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow, SetWindowRgn,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_HWNDPREV, GWL_EXSTYLE, GWLP_USERDATA,
    GetCursorPos, GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IsIconic, IsWindowVisible, LoadCursorW,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
    WM_EXITSIZEMOVE, WM_NCHITTEST, WM_SIZE, WM_SIZING, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
};
use windows::core::PCWSTR;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{Rect as WebViewRect, WebContext, WebView, WebViewBuilder};

const CLASS_NAME: &str = "YtmRsPipWindow";
/// Posted by the app when [`Shared`] changed.
const MEDIA_UPDATED: u32 = WM_APP + 1;
const TIMER_HOVER: usize = 1;
const TIMER_REFRESH: usize = 2;
const WM_NCCALCSIZE_ID: u32 = 0x0083;
const WM_NCPAINT_ID: u32 = 0x0085;
const WM_NCACTIVATE_ID: u32 = 0x0086;
const WM_NCLBUTTONDOWN_ID: u32 = 0x00A1;
const RESIZE_GRIP: i32 = 8;

/// What the page shows, written by the app. `version` goes up with every change.
#[derive(Clone, Default, PartialEq)]
pub struct Media {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// `data:` URL of the cover ("" while there's none), so the page can read its pixels.
    pub cover: Arc<str>,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    /// Epoch ms at which `position` was read.
    pub sampled_ms: f64,
    pub volume: f64,
    pub muted: bool,
    pub repeat: Option<&'static str>,
    pub shuffle: Option<bool>,
    pub like: Option<&'static str>,
}

#[derive(Default)]
pub struct Shared {
    pub media: Mutex<Media>,
}

/// What the PiP asks of the app.
pub enum Cmd {
    Play,
    Pause,
    Previous,
    Next,
    Seek(f64),
    Shuffle,
    Repeat,
    Like,
    Mute(bool),
    Volume(f64),
    /// Bring the app's window to the front (a double-click on the PiP).
    FocusApp,
    /// The ☰ menu's "Editar metadados": not done yet, the app only hears it.
    EditMetadata,
    /// The window is gone.
    Closed,
}

/// The running PiP, as the app holds it.
pub struct Handle {
    hwnd: Arc<AtomicIsize>,
}

impl Handle {
    fn post(&self, msg: u32) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn updated(&self) {
        self.post(MEDIA_UPDATED);
    }

    pub fn close(&self) {
        self.post(WM_CLOSE);
    }
}

/// Open the PiP on a thread of its own. `notify` wakes the app after each [`Cmd`].
pub fn open(shared: Arc<Shared>, cmds: Sender<Cmd>, notify: impl Fn() + Send + Sync + 'static, dir: PathBuf) -> Handle {
    let hwnd = Arc::new(AtomicIsize::new(0));
    let hwnd_out = hwnd.clone();
    let spawned = std::thread::Builder::new().name("pip".into()).spawn(move || {
        let tx = cmds.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        if let Err(e) = run(shared, cmds, notify.clone(), dir, hwnd_out) {
            log::warn!("PiP: {e}");
        }
        let _ = tx.send(Cmd::Closed);
        notify();
    });
    if let Err(e) = spawned {
        log::warn!("PiP thread: {e}");
    }
    Handle { hwnd }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Compact,
    Square,
}

#[derive(Default, Serialize, Deserialize)]
struct Settings {
    compact_width: Option<i32>,
    compact_height: Option<i32>,
    square_size: Option<i32>,
    x: Option<i32>,
    y: Option<i32>,
    mode: Option<String>,
    ui: Option<serde_json::Value>,
}

struct State {
    shared: Arc<Shared>,
    cmds: Sender<Cmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
    settings_path: PathBuf,
    hover: bool,
    show_in_taskbar: bool,
    always_on_top: bool,
    corner_radius: i32,
    /// The page's own preferences, kept as it sends them.
    ui_settings: serde_json::Value,
    mode: Mode,
    width: i32,
    height: i32,
    compact_size: (i32, i32),
    square_size: (i32, i32),
    webview: Option<WebView>,
    /// What was last sent to the page, to send only changes.
    last_track: String,
    last_media: Option<Media>,
    hwnd: HWND,
}

impl State {
    fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
        (self.notify)();
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn ui_bool(ui: &serde_json::Value, key: &str, default: bool) -> bool {
    ui.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn ui_corner_radius(ui: &serde_json::Value) -> i32 {
    ui.get("cornerRadius").and_then(|v| v.as_f64()).unwrap_or(12.0).clamp(0.0, 32.0) as i32
}

fn ex_style(show_in_taskbar: bool, always_on_top: bool) -> WINDOW_EX_STYLE {
    let mut style = 0;
    if always_on_top {
        style |= WS_EX_TOPMOST.0;
    }
    if !show_in_taskbar {
        // No taskbar button, nor an Alt+Tab entry.
        style |= WS_EX_TOOLWINDOW.0;
    }
    WINDOW_EX_STYLE(style)
}

fn load_settings(path: &PathBuf) -> Settings {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_settings(state: &State) {
    let mut pos = RECT::default();
    let has_pos = unsafe { GetWindowRect(state.hwnd, &mut pos) }.is_ok();
    let settings = Settings {
        compact_width: Some(state.compact_size.0),
        compact_height: Some(state.compact_size.1),
        square_size: Some(state.square_size.0),
        x: has_pos.then_some(pos.left),
        y: has_pos.then_some(pos.top),
        mode: Some(if state.mode == Mode::Compact { "compact" } else { "square" }.into()),
        ui: Some(state.ui_settings.clone()),
    };
    if let Some(parent) = state.settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string_pretty(&settings) {
        let _ = std::fs::write(&state.settings_path, s);
    }
}

fn mode_dimensions(settings: &Settings, mode: Mode) -> (i32, i32) {
    match mode {
        Mode::Compact => (settings.compact_width.unwrap_or(420).clamp(280, 1200), settings.compact_height.unwrap_or(180).clamp(120, 520)),
        Mode::Square => {
            let size = settings.square_size.unwrap_or(360).clamp(220, 1000);
            (size, size)
        }
    }
}

/// Set once the window composes with per-pixel alpha (see [`enable_per_pixel_alpha`]).
static PER_PIXEL_ALPHA: AtomicBool = AtomicBool::new(false);

/// Lets DWM honour the alpha of this popup, so the transparent WebView draws the rounded
/// corners itself, anti-aliased: blur-behind with an empty region, as tao does.
unsafe fn enable_per_pixel_alpha(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{DWM_BB_BLURREGION, DWM_BB_ENABLE, DWM_BLURBEHIND, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DwmEnableBlurBehindWindow, DwmSetWindowAttribute};
    unsafe {
        let region = CreateRectRgn(0, 0, -1, -1);
        let blur = DWM_BLURBEHIND { dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION, fEnable: true.into(), hRgnBlur: region, fTransitionOnMaximized: false.into() };
        let ok = DwmEnableBlurBehindWindow(hwnd, &blur).is_ok();
        let _ = DeleteObject(region.into());
        // Windows 11: no system rounding or 1px border; the page draws both.
        let do_not_round: u32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&do_not_round as *const u32).cast(), size_of::<u32>() as u32);
        let no_border: u32 = 0xFFFF_FFFE;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&no_border as *const u32).cast(), size_of::<u32>() as u32);
        if ok {
            PER_PIXEL_ALPHA.store(true, Ordering::Relaxed);
        }
    }
}

unsafe fn apply_region(hwnd: HWND, width: i32, height: i32, radius: i32) {
    unsafe {
        if PER_PIXEL_ALPHA.load(Ordering::Relaxed) {
            SetWindowRgn(hwnd, None, true);
            return;
        }
        let d = radius.max(0) * 2;
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, d, d);
        SetWindowRgn(hwnd, Some(region), true);
    }
}

unsafe fn apply_native_settings(hwnd: HWND, s: &mut State) {
    let show_in_taskbar = ui_bool(&s.ui_settings, "showInTaskbar", false);
    let always_on_top = ui_bool(&s.ui_settings, "alwaysOnTop", true);
    let radius = ui_corner_radius(&s.ui_settings);
    let taskbar_changed = show_in_taskbar != s.show_in_taskbar;
    unsafe {
        if taskbar_changed {
            s.show_in_taskbar = show_in_taskbar;
            let visible = IsWindowVisible(hwnd).as_bool();
            // The shell reads WS_EX_TOOLWINDOW again only when the window is shown again.
            let _ = ShowWindow(hwnd, SW_HIDE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style(show_in_taskbar, always_on_top).0 as isize);
            if visible {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        if always_on_top != s.always_on_top || taskbar_changed {
            s.always_on_top = always_on_top;
            let after = if always_on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        if radius != s.corner_radius {
            s.corner_radius = radius;
            apply_region(hwnd, s.width, s.height, radius);
        }
    }
}

/// Back into the topmost band if a normal window got above it (Windows can leave
/// WS_EX_TOPMOST set while that happens).
unsafe fn keep_topmost(hwnd: HWND) {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return;
        }
        let own = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let mut covered = false;
        let mut above = GetWindow(hwnd, GW_HWNDPREV).ok();
        let mut guard = 0;
        while let Some(w) = above.filter(|w| !w.0.is_null()) {
            guard += 1;
            if guard > 4096 {
                break;
            }
            if IsWindowVisible(w).as_bool() && (GetWindowLongPtrW(w, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) == 0 {
                covered = true;
                break;
            }
            above = GetWindow(w, GW_HWNDPREV).ok();
        }
        if own & WS_EX_TOPMOST.0 == 0 || covered {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// The saved place if it's still on a monitor, else the primary work area's bottom right.
unsafe fn initial_position(settings: &Settings, width: i32, height: i32) -> (i32, i32) {
    unsafe {
        if let (Some(x), Some(y)) = (settings.x, settings.y) {
            let probe = POINT { x: x + width / 2, y: y + height / 2 };
            if !MonitorFromPoint(probe, MONITOR_DEFAULTTONULL).is_invalid() {
                return (x, y);
            }
        }
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let work = info.rcWork;
        ((work.right - width - 24).max(work.left), (work.bottom - height - 24).max(work.top))
    }
}

struct NativeWindow(HWND);

impl HasWindowHandle for NativeWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let h = Win32WindowHandle::new(NonZeroIsize::new(self.0.0 as isize).ok_or(raw_window_handle::HandleError::Unavailable)?);
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(h)) })
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn run(shared: Arc<Shared>, cmds: Sender<Cmd>, notify: Arc<dyn Fn() + Send + Sync>, dir: PathBuf, hwnd_out: Arc<AtomicIsize>) -> Result<(), String> {
    unsafe {
        // WebView2 wants a single-threaded apartment on the thread that owns it.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let instance = GetModuleHandleW(None).map_err(err)?;
        let class_name = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(err)?,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // Already registered from an earlier PiP is fine.
        RegisterClassW(&wc);

        let settings_path = dir.join("window.json");
        let settings = load_settings(&settings_path);
        let mode = if settings.mode.as_deref() == Some("compact") { Mode::Compact } else { Mode::Square };
        let ui_settings = settings.ui.clone().filter(|v| v.is_object()).unwrap_or_else(|| serde_json::json!({}));
        let show_in_taskbar = ui_bool(&ui_settings, "showInTaskbar", false);
        let always_on_top = ui_bool(&ui_settings, "alwaysOnTop", true);
        let corner_radius = ui_corner_radius(&ui_settings);
        let (width, height) = mode_dimensions(&settings, mode);
        let state = Box::new(State {
            shared,
            cmds,
            notify,
            settings_path,
            hover: false,
            show_in_taskbar,
            always_on_top,
            corner_radius,
            ui_settings: ui_settings.clone(),
            mode,
            width,
            height,
            compact_size: mode_dimensions(&settings, Mode::Compact),
            square_size: mode_dimensions(&settings, Mode::Square),
            webview: None,
            last_track: String::new(),
            last_media: None,
            hwnd: HWND::default(),
        });
        let (x, y) = initial_position(&settings, width, height);
        let title = wide("YT Music PiP");
        let hwnd = CreateWindowExW(
            ex_style(show_in_taskbar, always_on_top),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_THICKFRAME,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            Some(Box::into_raw(state).cast()),
        )
        .map_err(err)?;

        enable_per_pixel_alpha(hwnd);
        apply_region(hwnd, width, height, corner_radius);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        // The WebView2 profile lives with the app's data, apart from the login's.
        let mut context = WebContext::new(Some(dir.join("WebView2")));
        let init = format!(
            "window.__PIP_SETTINGS__={};window.__PIP_MODE__={};",
            ui_settings,
            serde_json::json!(if mode == Mode::Compact { "compact" } else { "square" })
        );
        let ipc_hwnd = hwnd.0 as isize;
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_background_color((14, 15, 17, 255))
            .with_transparent(PER_PIXEL_ALPHA.load(Ordering::Relaxed))
            // Opening it mustn't take the keyboard from the app's window (Ctrl+M closes it there).
            .with_focused(false)
            .with_initialization_script(init)
            .with_custom_protocol("pip".into(), |_id, _request| {
                wry::http::Response::builder()
                    .header("Content-Type", "text/html; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .body(std::borrow::Cow::Borrowed(include_str!("index.html").as_bytes()))
                    .expect("static response")
            })
            .with_url("pip://localhost/")
            .with_bounds(WebViewRect { position: PhysicalPosition::new(0, 0).into(), size: PhysicalSize::new(width as u32, height as u32).into() })
            .with_ipc_handler(move |request| handle_ui_message(HWND(ipc_hwnd as *mut _), request.body()))
            .build_as_child(&NativeWindow(hwnd))
            .map_err(err)?;
        if let Some(s) = state_of(hwnd) {
            s.webview = Some(webview);
        }
        SetTimer(Some(hwnd), TIMER_HOVER, 60, None);
        SetTimer(Some(hwnd), TIMER_REFRESH, 500, None);
        hwnd_out.store(hwnd.0 as isize, Ordering::Release);
        sync_webview(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        hwnd_out.store(0, Ordering::Release);
        // The WebView goes before its profile's context.
        drop(context);
    }
    Ok(())
}

#[derive(Deserialize)]
struct UiMessage {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "currentTime")]
    current_time: Option<f64>,
    mode: Option<String>,
    muted: Option<bool>,
    volume: Option<f64>,
    edge: Option<String>,
    settings: Option<serde_json::Value>,
}

fn handle_ui_message(hwnd: HWND, body: &str) {
    let Ok(m) = serde_json::from_str::<UiMessage>(body) else {
        return;
    };
    let Some(s) = (unsafe { state_of(hwnd) }) else {
        return;
    };
    match m.kind.as_str() {
        "pip:play" => s.send(Cmd::Play),
        "pip:pause" => s.send(Cmd::Pause),
        "pip:previous" => s.send(Cmd::Previous),
        "pip:next" => s.send(Cmd::Next),
        "pip:seek" => {
            if let Some(t) = m.current_time.filter(|t| t.is_finite()) {
                s.send(Cmd::Seek(t.max(0.0)));
            }
        }
        "pip:shuffle" => s.send(Cmd::Shuffle),
        "pip:repeat" => s.send(Cmd::Repeat),
        "pip:like" => s.send(Cmd::Like),
        "pip:volumechange" => s.send(Cmd::Mute(m.muted.unwrap_or(false))),
        "pip:setvolume" => {
            if let Some(v) = m.volume.filter(|v| v.is_finite()) {
                s.send(Cmd::Volume(v.clamp(0.0, 1.0)));
            }
        }
        // The ×, Esc and "Esconder" close the PiP; the app's window stays as it is.
        "pip:close" | "pip:minimize" => unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        "pip:focussource" => s.send(Cmd::FocusApp),
        "pip:editmetadata" => s.send(Cmd::EditMetadata),
        "pip:settings" => {
            if let Some(settings) = m.settings.filter(|v| v.is_object()) {
                s.ui_settings = settings;
                unsafe { apply_native_settings(hwnd, s) };
                save_settings(s);
            }
        }
        "pip:dragstart" => unsafe { start_size_move(hwnd, 2) },
        "pip:resizestart" => {
            let hit = match m.edge.as_deref() {
                Some("left") => 10,
                Some("right") => 11,
                Some("top") => 12,
                Some("topleft") => 13,
                Some("topright") => 14,
                Some("bottom") => 15,
                Some("bottomleft") => 16,
                Some("bottomright") => 17,
                _ => return,
            };
            unsafe { start_size_move(hwnd, hit) };
        }
        "pip:modechange" => {
            remember_size(s);
            s.mode = if m.mode.as_deref() == Some("compact") { Mode::Compact } else { Mode::Square };
            let (w, h) = mode_size(s);
            unsafe { resize_on_screen(hwnd, s, w, h) };
            save_settings(s);
        }
        // The Song/Video switch and the music video aren't here yet.
        _ => {}
    }
}

/// Windows' own move/size loop, as if that part of the frame was pressed.
unsafe fn start_size_move(hwnd: HWND, hit: usize) {
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
        let _ = ReleaseCapture();
        let packed = ((cursor.y as i16 as u16 as isize) << 16) | (cursor.x as i16 as u16 as isize);
        SendMessageW(hwnd, WM_NCLBUTTONDOWN_ID, Some(WPARAM(hit)), Some(LPARAM(packed)));
    }
}

/// Sends the page what changed in [`Shared`].
unsafe fn sync_webview(hwnd: HWND) {
    let Some(s) = (unsafe { state_of(hwnd) }) else {
        return;
    };
    let media = s.shared.media.lock().map(|m| m.clone()).unwrap_or_default();
    let Some(webview) = &s.webview else {
        return;
    };
    if s.last_media.as_ref() == Some(&media) {
        return;
    }
    let mut calls = vec![
        format!("window.PiPPlayer?.setPlaying({});", media.playing),
        format!("window.PiPPlayer?.setProgress({}, {}, {});", media.position, media.duration, media.sampled_ms),
        format!("window.PiPPlayer?.setVolume({}, {});", media.volume, media.muted),
        format!(
            "window.PiPPlayer?.setModes({});",
            serde_json::json!({ "repeat": media.repeat, "shuffle": media.shuffle, "like": media.like, "av": null, "avAvailable": false, "videoId": "", "videoAspect": null })
        ),
    ];
    let key = format!("{}|{}|{}|{}", media.title, media.artist, media.album, media.cover.len());
    if key != s.last_track {
        s.last_track = key;
        let track = serde_json::json!({
            "title": media.title,
            "artist": media.artist,
            "album": media.album,
            "cover": &*media.cover,
            "currentTime": media.position,
            "duration": media.duration,
        });
        calls.push(format!("window.PiPPlayer?.setTrack({track});"));
        calls.push(format!("window.PiPPlayer?.setDebug?.({});", serde_json::json!({ "source": "ytm-rs", "detail": "", "resolution": "" })));
    }
    let _ = webview.evaluate_script(&calls.join(""));
    s.last_media = Some(media);
}

/// The window's size, kept as the size of what it shows.
fn remember_size(s: &mut State) {
    match s.mode {
        Mode::Compact => s.compact_size = (s.width, s.height),
        Mode::Square => s.square_size = (s.width, s.width),
    }
}

fn mode_size(s: &State) -> (i32, i32) {
    match s.mode {
        Mode::Compact => s.compact_size,
        Mode::Square => (s.square_size.0, s.square_size.0),
    }
}

unsafe fn resize_on_screen(hwnd: HWND, s: &mut State, width: i32, height: i32) {
    unsafe {
        let mut current = RECT::default();
        let _ = GetWindowRect(hwnd, &mut current);
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        // Not `clamp`: it panics when the window is bigger than the work area.
        let work = info.rcWork;
        let x = current.left.min(work.right - width).max(work.left);
        let y = current.top.min(work.bottom - height).max(work.top);
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), x, y, width, height, SWP_NOACTIVATE | SWP_NOZORDER);
        apply_region(hwnd, width, height, s.corner_radius);
    }
    s.width = width;
    s.height = height;
    set_bounds(s);
}

fn set_bounds(s: &State) {
    if let Some(w) = &s.webview {
        let _ = w.set_bounds(WebViewRect { position: PhysicalPosition::new(0, 0).into(), size: PhysicalSize::new(s.width.max(1) as u32, s.height.max(1) as u32).into() });
    }
}

fn enforce_aspect(rect: &mut RECT, edge: i32, mode: Mode) {
    let (ratio, min_width) = match mode {
        Mode::Compact => (420.0f32 / 180.0, 280),
        Mode::Square => (1.0, 220),
    };
    let w = (rect.right - rect.left) as f32;
    let h = (rect.bottom - rect.top) as f32;
    // WMSZ_*: 1 left, 2 right, 3 top, 4 top-left, 5 top-right, 6 bottom, 7 bottom-left, 8 bottom-right.
    let from_drag = match edge {
        1 | 2 => w,
        3 | 6 => h * ratio,
        _ => w.max(h * ratio),
    };
    let width = (from_drag.round() as i32).max(min_width);
    let height = (width as f32 / ratio).round() as i32;
    match edge {
        1 | 4 | 7 => rect.left = rect.right - width,
        _ => rect.right = rect.left + width,
    }
    match edge {
        3..=5 => rect.top = rect.bottom - height,
        _ => rect.bottom = rect.top + height,
    }
}

unsafe fn state_of(hwnd: HWND) -> Option<&'static mut State> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut State;
    unsafe { ptr.as_mut() }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                let create = l.0 as *const CREATESTRUCTW;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as isize);
                if let Some(s) = state_of(hwnd) {
                    s.hwnd = hwnd;
                }
                LRESULT(0)
            }
            // The client area is the whole window: WS_THICKFRAME stays for sizing and snap,
            // without its frame.
            WM_NCCALCSIZE_ID if w.0 != 0 => LRESULT(0),
            // Keep the activation bookkeeping but skip the frame's repaint, which would show
            // through the transparent corners as a white border.
            WM_NCACTIVATE_ID => DefWindowProcW(hwnd, msg, w, LPARAM(-1)),
            WM_NCPAINT_ID if PER_PIXEL_ALPHA.load(Ordering::Relaxed) => LRESULT(0),
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => {
                let mut rect = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rect);
                let x = (l.0 as i16) as i32;
                let y = ((l.0 >> 16) as i16) as i32;
                let g = RESIZE_GRIP;
                let left = x >= rect.left && x < rect.left + g;
                let right = x < rect.right && x >= rect.right - g;
                let top = y >= rect.top && y < rect.top + g;
                let bottom = y < rect.bottom && y >= rect.bottom - g;
                LRESULT(match (left, right, top, bottom) {
                    (true, false, true, false) => 13,
                    (false, true, true, false) => 14,
                    (true, false, false, true) => 16,
                    (false, true, false, true) => 17,
                    (true, false, false, false) => 10,
                    (false, true, false, false) => 11,
                    (false, false, true, false) => 12,
                    (false, false, false, true) => 15,
                    _ => 1,
                })
            }
            WM_SIZING => {
                if let Some(s) = state_of(hwnd) {
                    let proposed = l.0 as *mut RECT;
                    if !proposed.is_null() {
                        enforce_aspect(&mut *proposed, w.0 as i32, s.mode);
                    }
                }
                LRESULT(1)
            }
            WM_SIZE => {
                if let Some(s) = state_of(hwnd) {
                    s.width = (l.0 & 0xffff) as i32;
                    s.height = ((l.0 >> 16) & 0xffff) as i32;
                    apply_region(hwnd, s.width, s.height, s.corner_radius);
                    set_bounds(s);
                }
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                if let Some(s) = state_of(hwnd) {
                    remember_size(s);
                    save_settings(s);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if let Some(s) = state_of(hwnd) {
                    if w.0 == TIMER_HOVER {
                        // Tracked natively: the WebView misses mouse-leave after native drags.
                        let mut cursor = POINT::default();
                        let mut rect = RECT::default();
                        let inside = IsWindowVisible(hwnd).as_bool()
                            && GetCursorPos(&mut cursor).is_ok()
                            && GetWindowRect(hwnd, &mut rect).is_ok()
                            && cursor.x >= rect.left
                            && cursor.x < rect.right
                            && cursor.y >= rect.top
                            && cursor.y < rect.bottom;
                        if inside != s.hover {
                            s.hover = inside;
                            if let Some(webview) = &s.webview {
                                let _ = webview.evaluate_script(&format!("window.PiPPlayer?.setHover({inside});"));
                            }
                        }
                    } else if w.0 == TIMER_REFRESH {
                        if s.always_on_top {
                            keep_topmost(hwnd);
                        }
                        sync_webview(hwnd);
                    }
                }
                LRESULT(0)
            }
            MEDIA_UPDATED => {
                sync_webview(hwnd);
                LRESULT(0)
            }
            WM_CLOSE => {
                if let Some(s) = state_of(hwnd) {
                    save_settings(s);
                }
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
                if !ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}
