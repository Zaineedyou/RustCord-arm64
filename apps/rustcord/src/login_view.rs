//! The login screen: Discord's real login page in an embedded webview
//! (WebView2 on Windows). Adapted from Serein's `LoginView`
//! (crates/platform/src/lib.rs), MIT OR Apache-2.0.
//!
//! The page is incognito (nothing persists), navigation is locked to
//! discord.com and hCaptcha, links that lead elsewhere open in the browser,
//! downloads are refused, and the token only comes back over IPC messages
//! carrying a random per-session prefix.
//!
//! The page's requests to Discord's API are RustCord's: the page passes each
//! one on over IPC, RustCord makes it on its own connection to discord.com
//! (`discord::http::page_request`) and the answer goes back to the page with
//! [`LoginView::deliver_answers`]. So Discord hands the login to the client
//! that then uses it, not to the page's browser engine (#153). An answer that
//! carries the login is read here and never reaches the page.

use eframe::egui;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::raw_window_handle::HasWindowHandle;
use wry::{WebView, WebViewBuilder};
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;

/// The biggest request the page may pass on (a captcha's answer and a login
/// form are a few KB; `login-handoff.js` keeps to the same limit).
const MAX_PAGE_REQUEST: usize = 256 * 1024;
/// The page's requests under way at once (it makes a handful).
const MAX_IN_FLIGHT: usize = 24;
/// Answers handed to the page per frame (the rest in the next one).
const ANSWERS_PER_FRAME: usize = 16;
/// Replies waiting for a frame, at most: past that (the page asking far too
/// much at once) a reply is dropped, and the page's request times out.
const MAX_QUEUED: usize = 2 * MAX_IN_FLIGHT;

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

/// A request the page passes on, and the name its answer goes back under
/// (the page load's random tag and a number).
#[derive(serde::Deserialize)]
struct PageCall {
    id: String,
    #[serde(flatten)]
    request: discord::http::PageRequest,
}

/// What goes back to the page for one of its requests.
enum Reply {
    Answer(discord::http::PageAnswer),
    /// It failed, as a browser's request does when it can't reach the site.
    Failed,
    /// It signed in: the login is RustCord's, and the page gets no answer.
    Held,
}

/// An answer on its way to the page: the request's name, what goes back,
/// and the request's slot.
type Queued = (String, Reply, Option<Slot>);

/// One of the [`MAX_IN_FLIGHT`] places for the page's requests. It is held
/// until the request's answer has reached the page, or been dropped, so
/// answers waiting for a frame count too.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(count: &Arc<AtomicUsize>) -> Option<Self> {
        if count.fetch_add(1, Ordering::AcqRel) >= MAX_IN_FLIGHT {
            count.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(count.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The page's requests, and whether it may still make any. A request is
/// named by the tag of the page load that made it and a number.
struct Calls {
    /// Until the login is RustCord's or the page is retired. Whoever closes
    /// it has the login: there is one, the first.
    open: bool,
    /// The page load whose requests count. Each load names itself first, so
    /// nothing an earlier one asked for is made or answered, nor a login it
    /// started taken.
    page: String,
    /// This load's requests under way, each with the flag it goes out on.
    /// One the page gives up on (aborted, timed out, opened again) leaves:
    /// it doesn't go out if it hasn't yet, and its answer goes nowhere, a
    /// sign-in's included. (Each holds a [`Slot`], so there are few.)
    active: HashMap<String, Arc<AtomicBool>>,
}

impl Default for Calls {
    fn default() -> Self {
        Self { open: true, page: String::new(), active: HashMap::new() }
    }
}

impl Calls {
    fn page_loaded(&mut self, tag: &str) {
        self.page = tag.to_string();
        self.stop_all();
    }

    /// The page may ask for nothing more. Whether it could until now (so
    /// whether the login that closes it is the first).
    fn close(&mut self) -> bool {
        self.stop_all();
        std::mem::replace(&mut self.open, false)
    }

    fn stop_all(&mut self) {
        for (_, go) in self.active.drain() {
            go.store(false, Ordering::Release);
        }
    }

    /// A request of this page load going out: the flag it goes out on. None
    /// for an earlier load's, or a name already in use.
    fn start(&mut self, id: &str) -> Option<Arc<AtomicBool>> {
        let ours = !self.page.is_empty() && id.split_once('-').is_some_and(|(tag, _)| tag == self.page);
        if !self.open || !ours || self.active.contains_key(id) {
            return None;
        }
        let go = Arc::new(AtomicBool::new(true));
        self.active.insert(id.to_string(), go.clone());
        Some(go)
    }

    fn cancel(&mut self, id: &str) {
        if let Some(go) = self.active.remove(id) {
            go.store(false, Ordering::Release);
        }
    }

    /// Whether `id`'s answer is still the page's (and it leaves the list).
    fn finish(&mut self, id: &str) -> bool {
        self.active.remove(id).is_some()
    }
}

/// Valid request names: a page load's tag, a dash and a number.
fn call_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Where a request's answer goes, and what it may do there.
#[derive(Clone)]
struct Answers {
    send: SyncSender<Queued>,
    tokens: SyncSender<String>,
    calls: Arc<Mutex<Calls>>,
    in_flight: Arc<AtomicUsize>,
    ctx: egui::Context,
}

impl Answers {
    /// (It never blocks: see [`MAX_QUEUED`].)
    fn reply(&self, id: String, reply: Reply, slot: Option<Slot>) {
        if self.send.try_send((id, reply, slot)).is_ok() {
            self.ctx.request_repaint();
        }
    }

    /// Discord answered the page's request to `url`.
    fn answered(&self, id: String, url: &str, slot: Slot, answer: Result<discord::http::PageAnswer, String>) {
        // (Read before the lock: an answer can be a few MB.)
        let login = answer.as_ref().ok().and_then(|a| a.login(url));
        let answer = answer.map(|a| if login.is_some() { a } else { a.for_page(url) });
        let reply = {
            let Ok(mut calls) = self.calls.lock() else { return };
            // Whether the page still wants the answer, and the login if it
            // is one, are settled under one lock: a request the page gave
            // up on can't sign in, nor one an earlier load of it made.
            if !calls.finish(&id) {
                return;
            }
            match (answer, login) {
                (Ok(_), Some(login)) => {
                    calls.close();
                    if let Some(locale) = &login.locale {
                        // (Before the login itself goes: its requests carry it.)
                        discord::http::set_account_locale(locale);
                    }
                    if !login.required_actions.is_empty() {
                        log::info!("login page: Discord's login answer lists required actions: {}", login.required_actions.join(", "));
                    }
                    log::info!("login page: signed in (login answer)");
                    let _ = self.tokens.try_send(login.token);
                    Reply::Held
                }
                (Ok(a), None) => Reply::Answer(a),
                (Err(e), _) => {
                    log::info!("login page: a request failed: {e}");
                    Reply::Failed
                }
            }
        };
        self.reply(id, reply, Some(slot));
    }
}

pub struct LoginView {
    #[cfg(not(target_os = "linux"))]
    view: WebView,
    /// The GTK login window process on Linux (our own binary re-run with
    /// `--rustcord-login-helper`): the embedded webviews have no usable
    /// rendering on Bellatrix, so the page lives next door instead.
    #[cfg(target_os = "linux")]
    helper: Mutex<std::process::Child>,
    tokens: Receiver<String>,
    /// Problems the page reports that need the person's attention.
    #[cfg(not(target_os = "linux"))]
    notes: Receiver<String>,
    /// Links on the page that lead away from Discord: for the browser.
    #[cfg(not(target_os = "linux"))]
    links: Receiver<String>,
    /// Answers to the page's requests, on their way back to it.
    #[cfg(not(target_os = "linux"))]
    answers: Receiver<Queued>,
    /// The page's function that takes them (a random name, per page).
    #[cfg(not(target_os = "linux"))]
    answer_fn: String,
    /// See [`Calls`].
    #[cfg(not(target_os = "linux"))]
    calls: Arc<Mutex<Calls>>,
    /// Events from the Linux helper window, on their way in.
    #[cfg(target_os = "linux")]
    events: Receiver<LoginEvent>,
    /// What arrived but hasn't been picked up yet.
    pending: Mutex<PendingEvents>,
    ctx: egui::Context,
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
    /// page sends wakes `ctx`, so a login is picked up at once. `proxy` makes
    /// the page's requests to Discord's API (see the module's doc), as long
    /// as the flag it gets stays set.
    pub fn open(
        parent: &impl HasWindowHandle,
        ctx: &egui::Context,
        rect: egui::Rect,
        pixels_per_point: f32,
        background: egui::Color32,
        proxy: impl Fn(discord::http::PageRequest, Arc<AtomicBool>, crate::backend::PageReply) + 'static,
    ) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let _ = (parent, background, &proxy);
            return Self::open_linux_helper(ctx, rect, pixels_per_point);
        }
        #[cfg(not(target_os = "linux"))]
        {
        #[cfg(target_os = "linux")]
        crate::linux::web_pages_available()?;
        let (send, tokens) = sync_channel(1);
        let (send_note, notes) = sync_channel(16);
        let (send_link, links) = sync_channel(8);
        let (send_answer, answers) = sync_channel(MAX_QUEUED);
        let random_hex = |bytes: usize| (0..bytes).map(|_| format!("{:02x}", rand::random::<u8>())).collect::<String>();
        let capability = random_hex(32) + ":";
        let answer_fn = format!("__rustcord_{}", random_hex(12));
        let (diag_prefix, note_prefix, env_prefix, api_prefix) = (format!("diag:{capability}"), format!("note:{capability}"), format!("env:{capability}"), format!("api:{capability}"));
        let (page_prefix, cancel_prefix) = (format!("page:{capability}"), format!("cancel:{capability}"));
        let script = include_str!("login-handoff.js")
            .replace("__RUSTCORD_LOGIN_CAPABILITY__", &capability)
            .replace("__RUSTCORD_ANSWER__", &answer_fn)
            .replace("__RUSTCORD_MAX_REQUEST__", &MAX_PAGE_REQUEST.to_string());
        let calls = Arc::new(Mutex::new(Calls::default()));
        let replies = Answers { send: send_answer, tokens: send.clone(), calls: calls.clone(), in_flight: Default::default(), ctx: ctx.clone() };
        let nav_link = send_link.clone();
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
                // A link off Discord (help pages, terms): the browser opens it.
                if crate::embed_view::is_web(&url) {
                    log::info!("login page: opening {} in the browser", short(&url));
                    let _ = nav_link.try_send(url);
                    nav_ctx.request_repaint();
                } else {
                    log::warn!("login page: blocked navigation to {}", short(&url));
                }
                false
            })
            .with_new_window_req_handler(move |url, _| {
                if crate::embed_view::is_web(&url) {
                    log::info!("login page: opening {} in the browser", short(&url));
                    let _ = send_link.try_send(url);
                    popup_ctx.request_repaint();
                } else {
                    log::warn!("login page: blocked popup {}", short(&url));
                }
                wry::NewWindowResponse::Deny
            })
            .with_download_started_handler(|_, _| false)
            .with_ipc_handler(move |request| {
                if !discord_origin(&request.uri().to_string()) {
                    return;
                }
                let body = request.body();
                if let Some(call) = body.strip_prefix(&api_prefix) {
                    // (A request RustCord can't read gets no answer: the page
                    // gives up on it after a while, as on a silent server.)
                    let Some(PageCall { id, request }) = (call.len() <= MAX_PAGE_REQUEST).then(|| serde_json::from_str::<PageCall>(call).ok()).flatten() else {
                        log::warn!("login page: a request RustCord couldn't read");
                        return;
                    };
                    if !call_id(&id) {
                        return;
                    }
                    let Ok(mut calls) = replies.calls.lock() else { return };
                    if !calls.open {
                        drop(calls);
                        return replies.reply(id, Reply::Held, None);
                    }
                    let Some(slot) = Slot::take(&replies.in_flight) else {
                        drop(calls);
                        log::warn!("login page: too many requests at once");
                        return replies.reply(id, Reply::Failed, None);
                    };
                    // (An earlier load of the page is gone: nothing it asked for goes out.)
                    let Some(go) = calls.start(&id) else { return };
                    drop(calls);
                    let (answers, url) = (replies.clone(), request.url.clone());
                    proxy(request, go, Box::new(move |answer| answers.answered(id, &url, slot, answer)));
                    return;
                }
                if body.len() > 2200 {
                    return;
                }
                if let Some(tag) = body.strip_prefix(&page_prefix) {
                    if tag.len() == 16 && tag.bytes().all(|b| b.is_ascii_hexdigit()) {
                        if let Ok(mut calls) = replies.calls.lock() {
                            calls.page_loaded(tag);
                        }
                    }
                } else if let Some(id) = body.strip_prefix(&cancel_prefix) {
                    if call_id(id) {
                        if let Ok(mut calls) = replies.calls.lock() {
                            calls.cancel(id);
                        }
                    }
                } else if let Some(message) = body.strip_prefix(&diag_prefix) {
                    log::info!("login page: {message}");
                } else if let Some(env) = body.strip_prefix(&env_prefix) {
                    // (Taken here, before the token that follows it is.)
                    crate::browser_locale::from_login_page(env);
                } else if let Some(message) = body.strip_prefix(&note_prefix) {
                    log::warn!("login page: {message}");
                    let _ = send_note.try_send(message.to_string());
                    ipc_ctx.request_repaint();
                } else if let Some(token) = body.strip_prefix(&capability) {
                    // (The page's own login, as with a QR code: if none is RustCord's yet.)
                    if replies.calls.lock().is_ok_and(|mut calls| calls.close()) {
                        let _ = send.try_send(token.to_string());
                        ipc_ctx.request_repaint();
                    }
                }
            })
            .with_bounds(bounds(rect, pixels_per_point))
            .build_as_child(parent)
            .map_err(|e| format!("Couldn't open Discord's login page: {e}"))?;
        Ok(Self { view, tokens, notes, links, answers, answer_fn, calls, pending: Mutex::new(PendingEvents::default()), ctx: ctx.clone() })
        }
    }

    /// The Linux helper window has no page requests to answer.
    #[cfg(target_os = "linux")]
    pub fn deliver_answers(&self) {}

    #[cfg(not(target_os = "linux"))]
    /// Give the page the answers Discord has sent it since the last frame.
    pub fn deliver_answers(&self) {
        let mut given = 0;
        // (A request's slot is given back once its answer is the page's.)
        for (id, reply, _slot) in self.answers.try_iter() {
            let answer = match reply {
                Reply::Answer(a) => serde_json::to_string(&a).unwrap_or_else(|_| r#"{"error":true}"#.into()),
                Reply::Failed => r#"{"error":true}"#.into(),
                Reply::Held => r#"{"held":true}"#.into(),
            };
            let id = serde_json::to_string(&id).unwrap_or_default();
            let _ = self.view.evaluate_script(&format!("window.{0}&&window.{0}({id},{answer})", self.answer_fn));
            given += 1;
            if given == ANSWERS_PER_FRAME {
                self.ctx.request_repaint();
                break;
            }
        }
    }

    /// Hide the page and empty it, so Discord's app doesn't go on loading
    /// behind RustCord. Dropping the view afterwards ends its WebView2
    /// processes. What it still asks of Discord is dropped.
    pub fn retire(&self) {
        #[cfg(target_os = "linux")]
        {
            self.stop_helper();
        }
        #[cfg(not(target_os = "linux"))]
        {
            if let Ok(mut calls) = self.calls.lock() {
                calls.close();
            }
            let _ = self.view.set_visible(false);
            let _ = self.view.load_url("about:blank");
        }
    }

    #[cfg(target_os = "linux")]
    pub fn token(&self) -> Option<String> {
        self.collect_events();
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .token
            .take()
    }

    #[cfg(target_os = "linux")]
    /// Latest problem the page reported, if any arrived.
    pub fn note(&self) -> Option<String> {
        self.collect_events();
        self.pending.lock().unwrap_or_else(|error| error.into_inner()).note.take()
    }

    #[cfg(target_os = "linux")]
    /// Links clicked on the page that lead away from Discord.
    pub fn links(&self) -> Vec<String> {
        self.collect_events();
        std::mem::take(&mut self.pending.lock().unwrap_or_else(|error| error.into_inner()).links)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn token(&self) -> Option<String> {
        self.tokens.try_recv().ok()
    }

    #[cfg(not(target_os = "linux"))]
    /// Latest problem the page reported, if any arrived.
    pub fn note(&self) -> Option<String> {
        self.notes.try_iter().last()
    }

    #[cfg(not(target_os = "linux"))]
    /// Links clicked on the page that lead away from Discord.
    pub fn links(&self) -> Vec<String> {
        self.links.try_iter().collect()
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
                ctx: ctx.clone(),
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

    fn answer(status: u16, body: &str) -> discord::http::PageAnswer {
        discord::http::PageAnswer { status, status_text: String::new(), headers: vec![("content-type".into(), "application/json".into())], body: body.into(), base64: false }
    }

    const API: &str = "https://discord.com/api/v9";
    const PAGE: &str = "0123456789abcdef";

    /// An open page's answers, and what reaches the page and RustCord.
    fn page() -> (Answers, Receiver<Queued>, Receiver<String>) {
        let (send, replies) = sync_channel(MAX_QUEUED);
        let (tokens_in, tokens) = sync_channel(1);
        let answers = Answers { send, tokens: tokens_in, calls: Default::default(), in_flight: Default::default(), ctx: egui::Context::default() };
        answers.calls.lock().unwrap().page_loaded(PAGE);
        (answers, replies, tokens)
    }

    fn sign_in(token: &str) -> discord::http::PageAnswer {
        answer(200, &format!(r#"{{"user_id":"1","token":"{token}"}}"#))
    }

    /// A request the page makes: its slot and the flag it goes out on.
    fn start(answers: &Answers, id: &str) -> Option<(Slot, Arc<AtomicBool>)> {
        let slot = Slot::take(&answers.in_flight)?;
        let go = answers.calls.lock().unwrap().start(id)?;
        Some((slot, go))
    }

    /// Discord answers request `n` of this page load, to `path`.
    fn request(answers: &Answers, n: u32, path: &str, a: discord::http::PageAnswer) {
        let id = format!("{PAGE}-{n}");
        let (slot, _) = start(answers, &id).unwrap();
        answers.answered(id, &format!("{API}{path}"), slot, Ok(a));
    }

    fn open(answers: &Answers) -> bool {
        answers.calls.lock().unwrap().open
    }

    /// A sign-in answer: the login goes to RustCord, the page only hears it was
    /// held, and nothing the page asked for after it goes out (#153).
    #[test]
    fn a_sign_in_answer_is_kept_from_the_page() {
        let (answers, replies, tokens) = page();
        request(&answers, 1, "/experiments", answer(200, r#"{"fingerprint":"x","assignments":[]}"#));
        assert!(matches!(replies.try_recv(), Ok((id, Reply::Answer(a), Some(_))) if id == format!("{PAGE}-1") && a.status == 200));
        assert!(tokens.try_recv().is_err() && open(&answers));

        // Discord asks for a captcha: that answer is the page's to show.
        request(&answers, 2, "/auth/login", answer(400, r#"{"captcha_key":["captcha-required"],"captcha_sitekey":"s"}"#));
        assert!(matches!(replies.try_recv(), Ok((_, Reply::Answer(a), _)) if a.status == 400));
        assert!(tokens.try_recv().is_err() && open(&answers));

        let (waiting, go) = start(&answers, &format!("{PAGE}-4")).unwrap();
        let token = "a-login-made-up-for-this-test";
        request(&answers, 3, "/auth/login", sign_in(token));
        assert!(matches!(replies.try_recv(), Ok((id, Reply::Held, _)) if id == format!("{PAGE}-3")));
        assert_eq!(tokens.try_recv().as_deref(), Ok(token));
        assert!(!open(&answers), "the page may ask nothing more once the login is RustCord's");

        // What was still waiting to go out doesn't, its answer goes nowhere,
        // and the page can't start another.
        assert!(!go.load(Ordering::Relaxed));
        answers.answered(format!("{PAGE}-4"), &format!("{API}/auth/mfa/totp"), waiting, Ok(sign_in("another-made-up-login-here")));
        assert!(start(&answers, &format!("{PAGE}-5")).is_none());
        assert!(replies.try_recv().is_err() && tokens.try_recv().is_err());
    }

    /// A login the page gave up on, or that an earlier load of the page
    /// started, is never taken: the account could be another one.
    #[test]
    fn a_login_the_page_gave_up_on_is_not_taken() {
        let (answers, replies, tokens) = page();
        let one = format!("{PAGE}-1");
        let (slot, go) = start(&answers, &one).unwrap();
        answers.calls.lock().unwrap().cancel(&one);
        assert!(!go.load(Ordering::Relaxed), "it would still go out");
        answers.answered(one, &format!("{API}/auth/login"), slot, Ok(sign_in("a-login-from-an-aborted-sign-in")));
        assert!(replies.try_recv().is_err() && tokens.try_recv().is_err() && open(&answers));

        // The page loads again: what the last load asked for is dropped.
        let two = format!("{PAGE}-2");
        let (slot, go) = start(&answers, &two).unwrap();
        answers.calls.lock().unwrap().page_loaded("fedcba9876543210");
        assert!(!go.load(Ordering::Relaxed));
        answers.answered(two, &format!("{API}/auth/login"), slot, Ok(sign_in("a-login-the-last-page-asked-for")));
        assert!(replies.try_recv().is_err() && tokens.try_recv().is_err() && open(&answers));
        assert!(start(&answers, &format!("{PAGE}-3")).is_none(), "an earlier load's request went out");
        assert!(start(&answers, "fedcba9876543210-1").is_some());
    }

    #[test]
    fn a_login_in_a_refusal_never_reaches_the_page() {
        let (answers, replies, tokens) = page();
        request(&answers, 1, "/auth/login", answer(400, r#"{"message":"x","token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#));
        let Ok((_, Reply::Answer(a), _)) = replies.try_recv() else { panic!("no answer") };
        assert_eq!(a.status, 400);
        assert!(!a.body.contains("aaaaaaaa"), "{}", a.body);
        assert!(tokens.try_recv().is_err() && open(&answers));
    }

    /// A request holds its slot until its answer has reached the page, and
    /// replies never pile up past MAX_QUEUED or make the page wait.
    #[test]
    fn answers_waiting_for_the_page_are_bounded() {
        let (answers, replies, _tokens) = page();
        for n in 1..=3 {
            request(&answers, n, "/experiments", answer(200, "{}"));
        }
        assert_eq!(answers.in_flight.load(Ordering::Relaxed), 3);
        drop(replies.try_recv());
        assert_eq!(answers.in_flight.load(Ordering::Relaxed), 2);
        // One that is dropped gives its slot back at once.
        let nine = format!("{PAGE}-9");
        let (slot, _) = start(&answers, &nine).unwrap();
        answers.calls.lock().unwrap().cancel(&nine);
        answers.answered(nine, &format!("{API}/experiments"), slot, Ok(answer(200, "{}")));
        assert_eq!(answers.in_flight.load(Ordering::Relaxed), 2);
        let held: Vec<_> = (0..MAX_IN_FLIGHT).map_while(|_| Slot::take(&answers.in_flight)).collect();
        assert_eq!(held.len(), MAX_IN_FLIGHT - 2);
        assert!(Slot::take(&answers.in_flight).is_none());
        for n in 0..MAX_QUEUED * 2 {
            answers.reply(format!("{PAGE}-x{n}"), Reply::Failed, None);
        }
        assert_eq!(replies.try_iter().count(), MAX_QUEUED);
    }

    #[test]
    fn a_request_that_failed_fails_on_the_page_too() {
        let (answers, replies, tokens) = page();
        let one = format!("{PAGE}-1");
        let (slot, _) = start(&answers, &one).unwrap();
        answers.answered(one, &format!("{API}/auth/login"), slot, Err("timed out".into()));
        assert!(matches!(replies.try_recv(), Ok((_, Reply::Failed, _))));
        assert!(tokens.try_recv().is_err());
    }
}
