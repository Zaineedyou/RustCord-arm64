//! The login screen: Discord's real login page in an embedded webview
//! (WebView2 on Windows). Adapted from Serein's `LoginView`
//! (crates/platform/src/lib.rs), MIT OR Apache-2.0.
//!
//! The page is incognito (nothing persists), navigation is locked to
//! discord.com and hCaptcha, links that lead elsewhere open in the browser,
//! downloads are refused, and the token only comes back over IPC messages
//! carrying a random per-session prefix.

use eframe::egui;
use std::sync::mpsc::Receiver;
#[cfg(not(target_os = "linux"))]
use std::sync::mpsc::sync_channel;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::raw_window_handle::HasWindowHandle;
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;
use wry::WebViewBuilder;
#[cfg(not(target_os = "linux"))]
use wry::WebView;

#[cfg(target_os = "linux")]
const MAX_HELPER_MESSAGE_BYTES: usize = 8192;

#[derive(Debug)]
enum LoginEvent {
    #[cfg(target_os = "linux")]
    Token(String),
    Note(String),
    Link(String),
    Diagnostic(String),
    /// The page's languages, time zone and account language (`env:` in
    /// login-handoff.js), taken before the login it hands over.
    #[cfg(target_os = "linux")]
    Env(String),
    #[cfg(target_os = "linux")]
    Ready,
    #[cfg(target_os = "linux")]
    Failure(String),
    #[cfg(target_os = "linux")]
    Closed,
}

#[derive(Default)]
struct PendingEvents {
    token: Option<String>,
    note: Option<String>,
    links: Vec<String>,
}

pub struct LoginView {
    #[cfg(not(target_os = "linux"))]
    view: WebView,
    #[cfg(target_os = "linux")]
    helper: std::sync::Mutex<std::process::Child>,
    tokens: Receiver<String>,
    events: Receiver<LoginEvent>,
    pending: std::sync::Mutex<PendingEvents>,
}

fn https_host(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

fn discord_origin(value: &str) -> bool {
    https_host(value).as_deref() == Some("discord.com")
}

fn allowed_navigation(value: &str) -> bool {
    match https_host(value) {
        Some(h) => h == "discord.com" || h == "hcaptcha.com" || h.ends_with(".hcaptcha.com"),
        None => value == "about:blank",
    }
}

/// Scheme + host + path, without query strings or fragments (which can carry
/// secrets): the only form of a page's address that goes to the log or the screen.
pub fn short(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), u.path()).chars().take(120).collect(),
        Err(_) => url.split(['?', '#']).next().unwrap_or("").chars().take(60).collect(),
    }
}

fn bounds(rect: egui::Rect, pixels_per_point: f32) -> wry::Rect {
    wry::Rect {
        position: PhysicalPosition::new((rect.left() * pixels_per_point) as i32, (rect.top() * pixels_per_point) as i32).into(),
        size: PhysicalSize::new((rect.width() * pixels_per_point) as u32, (rect.height() * pixels_per_point) as u32).into(),
    }
}

impl LoginView {
    /// `background` shows until the page draws (no white flash). Anything the
    /// page sends wakes `ctx`, so a login is picked up at once.
    pub fn open(parent: &impl HasWindowHandle, ctx: &egui::Context, rect: egui::Rect, pixels_per_point: f32, background: egui::Color32) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let _ = (parent, background);
            return Self::open_linux_helper(ctx, rect, pixels_per_point);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (token_send, tokens) = sync_channel(1);
            let (send, events) = sync_channel(32);
            let capability: String = (0..32)
                .map(|_| format!("{:02x}", rand::random::<u8>()))
                .collect::<String>()
                + ":";
            let (diag_prefix, note_prefix, env_prefix) = (
                format!("diag:{capability}"),
                format!("note:{capability}"),
                format!("env:{capability}"),
            );
            let script = include_str!("login-handoff.js")
                .replace("__RUSTCORD_LOGIN_CAPABILITY__", &capability);
            let nav_link = send.clone();
            let popup_link = send.clone();
            let ipc_send = send;
            let (nav_ctx, popup_ctx, ipc_ctx) = (ctx.clone(), ctx.clone(), ctx.clone());
            let view = WebViewBuilder::new()
                .with_url("https://discord.com/login")
                .with_user_agent(discord::fingerprint::user_agent())
                .with_incognito(true)
                .with_devtools(false)
                .with_background_color((background.r(), background.g(), background.b(), 255))
                .with_initialization_script(script)
                .with_navigation_handler(move |url| {
                    if allowed_navigation(&url) {
                        return true;
                    }
                    if crate::embed_view::is_web(&url) {
                        log::info!("login page: opening {} in the browser", short(&url));
                        let _ = nav_link.try_send(LoginEvent::Link(url));
                        nav_ctx.request_repaint();
                    } else {
                        log::warn!("login page: blocked navigation to {}", short(&url));
                    }
                    false
                })
                .with_new_window_req_handler(move |url, _| {
                    if crate::embed_view::is_web(&url) {
                        log::info!("login page: opening {} in the browser", short(&url));
                        let _ = popup_link.try_send(LoginEvent::Link(url));
                        popup_ctx.request_repaint();
                    } else {
                        log::warn!("login page: blocked popup {}", short(&url));
                    }
                    wry::NewWindowResponse::Deny
                })
                .with_download_started_handler(|_, _| false)
                .with_ipc_handler(move |request| {
                    if !discord_origin(&request.uri().to_string()) || request.body().len() > 2200 {
                        return;
                    }
                    let body = request.body();
                    if let Some(env) = body.strip_prefix(&env_prefix) {
                        // (Taken here, before the token that follows it is.)
                        crate::browser_locale::from_login_page(env);
                        return;
                    }
                    let event = if let Some(message) = body.strip_prefix(&diag_prefix) {
                        Some(LoginEvent::Diagnostic(message.to_string()))
                    } else if let Some(message) = body.strip_prefix(&note_prefix) {
                        ipc_ctx.request_repaint();
                        Some(LoginEvent::Note(message.to_string()))
                    } else {
                        if let Some(token) = body.strip_prefix(&capability) {
                            let _ = token_send.try_send(token.to_string());
                            ipc_ctx.request_repaint();
                        }
                        None
                    };
                    if let Some(event) = event {
                        let _ = ipc_send.try_send(event);
                        ipc_ctx.request_repaint();
                    }
                })
                .with_bounds(bounds(rect, pixels_per_point))
                .build_as_child(parent)
                .map_err(|e| format!("Couldn't open Discord's login page: {e}"))?;
            Ok(Self {
                view,
                tokens,
                events,
                pending: std::sync::Mutex::new(PendingEvents::default()),
            })
        }
    }

    /// Hide the page and empty it, so Discord's app doesn't go on loading
    /// behind RustCord. Dropping the view afterwards ends its WebView2 processes.
    pub fn retire(&self) {
        #[cfg(target_os = "linux")]
        {
            self.stop_helper();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.view.set_visible(false);
            let _ = self.view.load_url("about:blank");
        }
    }

    pub fn token(&self) -> Option<String> {
        self.collect_events();
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .token
            .take()
    }

    /// Latest problem the page reported, if any arrived.
    pub fn note(&self) -> Option<String> {
        self.collect_events();
        self.pending.lock().unwrap_or_else(|error| error.into_inner()).note.take()
    }

    /// Links clicked on the page that lead away from Discord.
    pub fn links(&self) -> Vec<String> {
        self.collect_events();
        std::mem::take(&mut self.pending.lock().unwrap_or_else(|error| error.into_inner()).links)
    }

    pub fn set_bounds(&self, rect: egui::Rect, pixels_per_point: f32) {
        #[cfg(target_os = "linux")]
        let _ = (rect, pixels_per_point);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.view.set_bounds(bounds(rect, pixels_per_point));
        }
    }

    fn collect_events(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|error| error.into_inner());
        while let Ok(token) = self.tokens.try_recv() {
            pending.token = Some(token);
        }
        while let Ok(event) = self.events.try_recv() {
            match event {
                #[cfg(target_os = "linux")]
                LoginEvent::Token(token) => pending.token = Some(token),
                // (Taken as it arrives, in the reader thread.)
                #[cfg(target_os = "linux")]
                LoginEvent::Env(_) => {}
                LoginEvent::Note(note) => pending.note = Some(note),
                LoginEvent::Link(url) => pending.links.push(url),
                LoginEvent::Diagnostic(message) => log::info!("login page: {message}"),
                #[cfg(target_os = "linux")]
                LoginEvent::Ready => {}
                #[cfg(target_os = "linux")]
                LoginEvent::Failure(note) => pending.note = Some(note),
                #[cfg(target_os = "linux")]
                LoginEvent::Closed if pending.token.is_none() => {
                    pending.note = Some("The Discord login window closed.".into());
                }
                #[cfg(target_os = "linux")]
                LoginEvent::Closed => {}
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn open_linux_helper(
        ctx: &egui::Context,
        rect: egui::Rect,
        _pixels_per_point: f32,
    ) -> Result<Self, String> {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
            sync::mpsc,
            time::Duration,
        };

        let executable = std::env::current_exe()
            .map_err(|error| format!("Couldn't locate RustCord for its login window: {error}"))?;
        let width = rect.width().round().clamp(640.0, 1920.0) as u32;
        let height = rect.height().round().clamp(480.0, 1200.0) as u32;
        let mut command = Command::new(executable);
        command
            .arg("--rustcord-login-helper")
            .arg(width.to_string())
            .arg(height.to_string())
            .arg(ctx.style().visuals.window_fill.r().to_string())
            .arg(ctx.style().visuals.window_fill.g().to_string())
            .arg(ctx.style().visuals.window_fill.b().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(display) = crate::linux::wayland_display_for_login() {
            command.env("WAYLAND_DISPLAY", display);
            command.env("GDK_BACKEND", "wayland");
        } else {
            command.env_remove("WAYLAND_DISPLAY");
            command.env("GDK_BACKEND", "x11");
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("Couldn't start Discord's login window: {error}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| {
                let _ = child.kill();
                let _ = child.wait();
                "Discord's login window did not provide its event pipe.".to_string()
            })?;
        let (token_send, tokens) = mpsc::sync_channel(1);
        let (send, events) = mpsc::sync_channel(32);
        let wake = ctx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("rustcord-login-events".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let event = match line {
                        Ok(line) => match decode_helper_event(&line) {
                            Ok(event) => event,
                            Err(message) => {
                                let _ = send.send(LoginEvent::Failure(message));
                                break;
                            }
                        },
                        Err(error) => {
                            let _ = send.send(LoginEvent::Failure(format!(
                                "Couldn't read the Discord login window: {error}"
                            )));
                            break;
                        }
                    };
                    match event {
                        LoginEvent::Token(token) => {
                            if token_send.send(token).is_err() {
                                return;
                            }
                        }
                        // (Taken here, before the token that follows it is.)
                        LoginEvent::Env(env) => crate::browser_locale::from_login_page(&env),
                        event => {
                            if send.send(event).is_err() {
                                return;
                            }
                        }
                    }
                    wake.request_repaint();
                }
                let _ = send.send(LoginEvent::Closed);
                wake.request_repaint();
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Couldn't monitor Discord's login window: {error}"));
        }

        match events.recv_timeout(Duration::from_secs(10)) {
            Ok(LoginEvent::Ready) => Ok(Self {
                helper: std::sync::Mutex::new(child),
                tokens,
                events,
                pending: std::sync::Mutex::new(PendingEvents::default()),
            }),
            Ok(LoginEvent::Failure(message)) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(message)
            }
            Ok(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("Discord's login window returned an unexpected startup message.".into())
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(match error {
                    mpsc::RecvTimeoutError::Timeout => {
                        "Discord's login window didn't become ready in time.".into()
                    }
                    mpsc::RecvTimeoutError::Disconnected => {
                        "Discord's login window exited before it was ready.".into()
                    }
                })
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn stop_helper(&self) {
        let mut child = self.helper.lock().unwrap_or_else(|error| error.into_inner());
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = child.kill() {
                    log::warn!("login: couldn't close the login window: {error}");
                }
                if let Err(error) = child.wait() {
                    log::warn!("login: couldn't reap the login window: {error}");
                }
            }
            Err(error) => log::warn!("login: couldn't inspect the login window: {error}"),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LoginView {
    fn drop(&mut self) {
        self.stop_helper();
    }
}

#[cfg(target_os = "linux")]
pub fn run_linux_helper() {
    let result = run_linux_helper_inner();
    if let Err(message) = result {
        let _ = write_helper_event("FAIL", &message);
    }
}

#[cfg(target_os = "linux")]
fn run_linux_helper_inner() -> Result<(), String> {
    use std::{cell::Cell, rc::Rc, sync::mpsc, thread, time::Duration};

    use gtk::prelude::*;

    let mut args = std::env::args().skip(2);
    let mut read_arg = || {
        args.next()
            .ok_or_else(|| "RustCord's login window received incomplete startup settings.".to_string())
    };
    let width = read_arg()?.parse::<i32>().map_err(|_| "Invalid login window width.".to_string())?.clamp(640, 1920);
    let height = read_arg()?.parse::<i32>().map_err(|_| "Invalid login window height.".to_string())?.clamp(480, 1200);
    let red = read_arg()?.parse::<u8>().map_err(|_| "Invalid login window colour.".to_string())?;
    let green = read_arg()?.parse::<u8>().map_err(|_| "Invalid login window colour.".to_string())?;
    let blue = read_arg()?.parse::<u8>().map_err(|_| "Invalid login window colour.".to_string())?;

    gtk::init().map_err(|error| format!("GTK couldn't open the login window: {error}"))?;
    let (token_send, tokens) = mpsc::sync_channel(1);
    let (send, events) = mpsc::sync_channel(32);
    let capability: String = (0..32)
        .map(|_| format!("{:02x}", rand::random::<u8>()))
        .collect::<String>()
        + ":";
    let (diag_prefix, note_prefix, env_prefix) = (
        format!("diag:{capability}"),
        format!("note:{capability}"),
        format!("env:{capability}"),
    );
    let script =
        include_str!("login-handoff.js").replace("__RUSTCORD_LOGIN_CAPABILITY__", &capability);
    let nav_send = send.clone();
    let popup_send = send.clone();
    let ipc_send = send;
    let ipc_token_send = token_send;
    let builder = WebViewBuilder::new()
        .with_url("https://discord.com/login")
        .with_user_agent(discord::fingerprint::user_agent())
        .with_incognito(true)
        .with_devtools(false)
        .with_background_color((red, green, blue, 255))
        .with_initialization_script(script)
        .with_navigation_handler(move |url| {
            if allowed_navigation(&url) {
                return true;
            }
            if crate::embed_view::is_web(&url) && url.len() <= 4096 {
                let _ = nav_send.try_send(LoginEvent::Link(url));
            } else {
                log::warn!("login page: blocked navigation to {}", short(&url));
            }
            false
        })
        .with_new_window_req_handler(move |url, _| {
            if crate::embed_view::is_web(&url) && url.len() <= 4096 {
                let _ = popup_send.try_send(LoginEvent::Link(url));
            } else {
                log::warn!("login page: blocked popup {}", short(&url));
            }
            wry::NewWindowResponse::Deny
        })
        .with_download_started_handler(|_, _| false)
        .with_ipc_handler(move |request| {
            if !discord_origin(&request.uri().to_string()) || request.body().len() > 2200 {
                return;
            }
            let body = request.body();
            let event = if let Some(env) = body.strip_prefix(&env_prefix) {
                Some(LoginEvent::Env(env.to_string()))
            } else if let Some(message) = body.strip_prefix(&diag_prefix) {
                Some(LoginEvent::Diagnostic(message.to_string()))
            } else if let Some(message) = body.strip_prefix(&note_prefix) {
                Some(LoginEvent::Note(message.to_string()))
            } else {
                if let Some(token) = body.strip_prefix(&capability) {
                    let _ = ipc_token_send.try_send(token.to_string());
                }
                None
            };
            if let Some(event) = event {
                let _ = ipc_send.try_send(event);
            }
        });

    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Discord sign-in - RustCord");
    window.set_default_size(width, height);
    window.set_position(gtk::WindowPosition::Center);
    let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
    window.add(&container);
    let view = builder
        .with_bounds(bounds(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32, height as f32)),
            1.0,
        ))
        .build_gtk(&container)
        .map_err(|error| format!("Couldn't create Discord's login page: {error}"))?;
    let open = Rc::new(Cell::new(true));
    let close = open.clone();
    window.connect_delete_event(move |_, _| {
        close.set(false);
        gtk::glib::Propagation::Stop
    });
    window.show_all();
    window.present();
    write_helper_ready().map_err(|error| format!("Couldn't announce the login window: {error}"))?;

    while open.get() {
        while gtk::events_pending() && open.get() {
            gtk::main_iteration_do(false);
        }
        if let Ok(token) = tokens.try_recv() {
            write_helper_event("TOKEN", &token)
                .map_err(|error| format!("Couldn't send the login result: {error}"))?;
            open.set(false);
        }
        loop {
            if !open.get() {
                break;
            }
            match events.try_recv() {
                Ok(LoginEvent::Token(_)) => {}
                Ok(LoginEvent::Env(env)) => write_helper_event("ENV", &env)
                    .map_err(|error| format!("Couldn't send the login page's settings: {error}"))?,
                Ok(LoginEvent::Note(note)) => write_helper_event("NOTE", &note)
                    .map_err(|error| format!("Couldn't send login status: {error}"))?,
                Ok(LoginEvent::Link(url)) => write_helper_event("LINK", &url)
                    .map_err(|error| format!("Couldn't send the login link: {error}"))?,
                Ok(LoginEvent::Diagnostic(message)) => write_helper_event("DIAG", &message)
                    .map_err(|error| format!("Couldn't send login diagnostics: {error}"))?,
                Ok(LoginEvent::Ready | LoginEvent::Failure(_) | LoginEvent::Closed) => {}
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    open.set(false);
                    break;
                }
            }
        }
        if open.get() {
            thread::sleep(Duration::from_millis(8));
        }
    }
    drop(view);
    window.close();
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn write_helper_ready() -> std::io::Result<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "READY")?;
    stdout.flush()
}

#[cfg(target_os = "linux")]
pub(crate) fn write_helper_event(kind: &str, value: &str) -> std::io::Result<()> {
    use base64::Engine as _;
    use std::io::Write;
    if value.len() > MAX_HELPER_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "login event exceeds the permitted size",
        ));
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{kind}\t{encoded}")?;
    stdout.flush()
}

#[cfg(target_os = "linux")]
fn decode_helper_event(line: &str) -> Result<LoginEvent, String> {
    use base64::Engine as _;

    if line.len() > MAX_HELPER_MESSAGE_BYTES * 2 {
        return Err("Discord's login window sent an oversized event.".into());
    }
    if line == "READY" {
        return Ok(LoginEvent::Ready);
    }
    if line == "CLOSED" {
        return Ok(LoginEvent::Closed);
    }
    let (kind, encoded) = line
        .split_once('\t')
        .ok_or_else(|| "Discord's login window sent an invalid event.".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "Discord's login window sent malformed data.".to_string())?;
    let value = String::from_utf8(bytes)
        .map_err(|_| "Discord's login window sent invalid text.".to_string())?;
    match kind {
        "TOKEN" => Ok(LoginEvent::Token(value)),
        "ENV" => Ok(LoginEvent::Env(value)),
        "NOTE" => Ok(LoginEvent::Note(value)),
        "LINK" => Ok(LoginEvent::Link(value)),
        "DIAG" => Ok(LoginEvent::Diagnostic(value)),
        "FAIL" => Ok(LoginEvent::Failure(value)),
        _ => Err("Discord's login window sent an unknown event.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_addresses_carry_no_query_or_fragment() {
        assert_eq!(short("https://example.com/cb?code=secret&state=x#token=abc"), "https://example.com/cb");
        assert_eq!(short("not a url?token=abc"), "not a url");
        assert!(short(&format!("https://example.com/{}", "a".repeat(500))).len() <= 120);
    }

    #[test]
    fn only_discord_and_hcaptcha_may_load() {
        assert!(allowed_navigation("https://discord.com/login") && allowed_navigation("https://newassets.hcaptcha.com/x") && allowed_navigation("about:blank"));
        for other in ["http://discord.com/login", "https://discord.com.example.com/", "https://discord.com@example.com/", "https://examplehcaptcha.com/", "file:///C:/x"] {
            assert!(!allowed_navigation(other), "{other}");
        }
        assert!(discord_origin("https://discord.com/api/v9/auth/login") && !discord_origin("https://canary.discord.com.example.com/"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_pipe_decodes_bounded_events() {
        use base64::Engine as _;

        let token = base64::engine::general_purpose::STANDARD.encode("test-token");
        assert!(matches!(
            decode_helper_event(&format!("TOKEN\t{token}")),
            Ok(LoginEvent::Token(value)) if value == "test-token"
        ));
        assert!(decode_helper_event("UNKNOWN\tdGVzdA==").is_err());
        assert!(decode_helper_event(&"A".repeat(MAX_HELPER_MESSAGE_BYTES * 2 + 1)).is_err());
    }
}
