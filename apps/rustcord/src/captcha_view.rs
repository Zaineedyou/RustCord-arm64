//! Discord sometimes answers a request with "captcha required", served by hCaptcha or
//! Cloudflare Turnstile. This shows that challenge for the person to solve: the
//! service's own widget in an embedded webview (WebView2), locked down like the login
//! page. RustCord never solves anything itself; it only carries the widget's answer
//! back to Discord with the request.
//!
//! The page is incognito and never sees the account's token: it is Discord's
//! `robots.txt` (so the widget runs on discord.com, the host the site key belongs to)
//! with its content replaced by the widget.

use eframe::egui;
use std::sync::mpsc::{sync_channel, Receiver};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::raw_window_handle::HasWindowHandle;
use wry::{WebView, WebViewBuilder};
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;

/// Who serves the challenge (Discord's `captcha_service`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Service {
    HCaptcha,
    Turnstile,
}

impl Service {
    fn name(self) -> &'static str {
        match self {
            Self::HCaptcha => "hCaptcha",
            Self::Turnstile => "Cloudflare Turnstile",
        }
    }
}

/// What Discord's "captcha required" reply asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Challenge {
    pub service: Service,
    pub sitekey: String,
    pub rqdata: Option<String>,
    pub rqtoken: Option<String>,
    pub session_id: Option<String>,
}

impl Challenge {
    /// Read the challenge out of a failed request's error text (Discord's JSON reply
    /// follows the status). `None` unless it is an hCaptcha or Turnstile challenge
    /// (Discord's reCAPTCHA ones aren't shown).
    pub fn from_error(error: &str) -> Option<Self> {
        let json = &error[error.find('{')?..];
        let v: serde_json::Value = serde_json::from_str(json).ok()?;
        let service = match v["captcha_service"].as_str() {
            None | Some("hcaptcha") => Service::HCaptcha,
            Some("turnstile") => Service::Turnstile,
            Some(_) => return None,
        };
        let sitekey = v["captcha_sitekey"].as_str()?.to_string();
        // A site key goes into the page's script: only the characters one is made of.
        if sitekey.is_empty() || sitekey.len() > 64 || !sitekey.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return None;
        }
        let text = |k: &str| v[k].as_str().map(String::from);
        Some(Self { service, sitekey, rqdata: text("captcha_rqdata"), rqtoken: text("captcha_rqtoken"), session_id: text("captcha_session_id") })
    }
}

pub struct CaptchaView {
    /// The embedded page, where there is one (everywhere but a Linux phone,
    /// whose captcha is a separate GTK window in `helper`).
    view: Option<WebView>,
    #[cfg(target_os = "linux")]
    helper: Option<std::sync::Mutex<std::process::Child>>,
    answers: Receiver<String>,
    service: Service,
}

fn https_host(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    (url.scheme() == "https").then(|| url.host_str().map(str::to_ascii_lowercase)).flatten()
}

fn allowed_navigation(value: &str) -> bool {
    match https_host(value) {
        Some(h) => h == "discord.com" || h == "hcaptcha.com" || h.ends_with(".hcaptcha.com") || h == "challenges.cloudflare.com",
        None => value == "about:blank",
    }
}

fn bounds(rect: egui::Rect, pixels_per_point: f32) -> wry::Rect {
    wry::Rect {
        position: PhysicalPosition::new((rect.left() * pixels_per_point) as i32, (rect.top() * pixels_per_point) as i32).into(),
        size: PhysicalSize::new((rect.width() * pixels_per_point) as u32, (rect.height() * pixels_per_point) as u32).into(),
    }
}

/// The widget's script and the code that renders it, as Discord web does for each
/// service. hCaptcha gets the request data; Turnstile takes none, and Discord web
/// resets it after an error (3 s later, at most three times) instead of letting it
/// retry on its own.
fn widget(challenge: &Challenge, capability: &str) -> (&'static str, String) {
    match challenge.service {
        Service::HCaptcha => {
            let rqdata = serde_json::to_string(&challenge.rqdata).unwrap_or_else(|_| "null".into());
            (
                "https://js.hcaptcha.com/1/api.js?render=explicit&onload=__rustcordCaptcha",
                format!(
                    r#"var id = hcaptcha.render("c", {{
        sitekey: "{sitekey}",
        theme: "dark",
        callback: function (token) {{ window.ipc.postMessage("{capability}" + token); }}
      }});
      var rqdata = {rqdata};
      if (rqdata) hcaptcha.setData(id, {{ rqdata: rqdata }});"#,
                    sitekey = challenge.sitekey,
                ),
            )
        }
        Service::Turnstile => (
            "https://challenges.cloudflare.com/turnstile/v0/api.js?onload=__rustcordCaptcha&render=explicit",
            format!(
                r#"var resets = 0;
      var id = turnstile.render(document.getElementById("c"), {{
        sitekey: "{sitekey}",
        theme: "dark",
        size: "normal",
        retry: "never",
        callback: function (token) {{ window.ipc.postMessage("{capability}" + token); }},
        "error-callback": function () {{
          if (resets < 3) {{ resets++; setTimeout(function () {{ turnstile.reset(id); }}, 3000); }}
          return true;
        }}
      }});"#,
                sitekey = challenge.sitekey,
            ),
        ),
    }
}

/// The page script: once Discord's (text) page is there, replace it with the
/// service's widget and post the widget's answer back under this session's random
/// prefix.
fn script(challenge: &Challenge, capability: &str) -> String {
    let (src, render) = widget(challenge, capability);
    format!(
        r#"(function () {{
  if (window.top !== window || location.hostname !== "discord.com") return;
  var start = function () {{
    document.documentElement.innerHTML = "<head><meta name='viewport' content='width=device-width'></head><body style='margin:0;background:#2b2d31;display:flex;align-items:center;justify-content:center;min-height:100vh'><div id='c'></div></body>";
    window.__rustcordCaptcha = function () {{
      {render}
    }};
    var s = document.createElement("script");
    s.src = "{src}";
    s.onerror = function () {{ window.ipc.postMessage("{capability}!blocked"); }};
    document.head.appendChild(s);
  }};
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start); else start();
}})();"#
    )
}

impl CaptchaView {
    pub fn open(parent: &impl HasWindowHandle, challenge: &Challenge, rect: egui::Rect, pixels_per_point: f32) -> Result<Self, String> {
        // On a Linux phone the embedded page can't exist (native Wayland):
        // the challenge opens in its own GTK window, like the login page.
        #[cfg(target_os = "linux")]
        if crate::linux::native_wayland() {
            let _ = parent;
            return Self::open_linux_helper(challenge, rect, pixels_per_point);
        }
        #[cfg(target_os = "linux")]
        crate::linux::web_pages_available()?;
        let (send, answers) = sync_channel(1);
        let capability: String = (0..32).map(|_| format!("{:02x}", rand::random::<u8>())).collect::<String>() + ":";
        let prefix = capability.clone();
        let view = WebViewBuilder::new()
            .with_url("https://discord.com/robots.txt")
            .with_user_agent(discord::fingerprint::user_agent())
            .with_incognito(true)
            .with_devtools(false)
            .with_initialization_script(script(challenge, &capability))
            .with_navigation_handler(|url| {
                let ok = allowed_navigation(&url);
                if !ok {
                    log::warn!("captcha page: blocked navigation to {}", crate::login_view::short(&url));
                }
                ok
            })
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_ipc_handler(move |request| {
                // Only the top page on discord.com, and nothing absurdly long.
                if https_host(&request.uri().to_string()).as_deref() != Some("discord.com") || request.body().len() > 32_768 {
                    return;
                }
                if let Some(answer) = request.body().strip_prefix(&prefix) {
                    let _ = send.try_send(answer.to_string());
                }
            })
            .with_bounds(bounds(rect, pixels_per_point))
            .build_as_child(parent)
            .map_err(|e| crate::i18n::trf("Couldn't open the captcha: {e}", &[("e", &e)]))?;
        Ok(Self {
            view: Some(view),
            #[cfg(target_os = "linux")]
            helper: None,
            answers,
            service: challenge.service,
        })
    }

    /// The solved captcha's answer, once the person has completed it. `Err` if the
    /// widget could not load.
    pub fn answer(&self) -> Option<Result<String, String>> {
        let answer = self.answers.try_recv().ok()?;
        Some(if answer == "!blocked" {
            Err(crate::i18n::trf("{service}'s script could not be loaded", &[("service", &self.service.name())]))
        } else if answer == "!closed" {
            Err(crate::i18n::tr("The captcha window was closed.").to_string())
        } else {
            Ok(answer)
        })
    }

    pub fn set_bounds(&self, rect: egui::Rect, pixels_per_point: f32) {
        if let Some(view) = &self.view {
            let _ = view.set_bounds(bounds(rect, pixels_per_point));
        }
    }

    pub fn hide(&self) {
        if let Some(view) = &self.view {
            let _ = view.set_visible(false);
        }
        #[cfg(target_os = "linux")]
        self.stop_helper();
    }

    /// The challenge in its own GTK Wayland window (see `run_linux_helper`):
    /// the widget's answer comes back over the helper's stdout.
    #[cfg(target_os = "linux")]
    fn open_linux_helper(challenge: &Challenge, rect: egui::Rect, pixels_per_point: f32) -> Result<Self, String> {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
            sync::mpsc,
            time::Duration,
        };

        let executable = std::env::current_exe().map_err(|error| format!("Couldn't locate RustCord for its captcha window: {error}"))?;
        let width = (rect.width() * pixels_per_point).round().clamp(320.0, 900.0) as u32;
        let height = (rect.height() * pixels_per_point).round().clamp(420.0, 1100.0) as u32;
        let service = match challenge.service {
            Service::HCaptcha => "hcaptcha",
            Service::Turnstile => "turnstile",
        };
        let mut command = Command::new(executable);
        command
            .arg("--rustcord-captcha-helper")
            .arg(service)
            .arg(&challenge.sitekey)
            .arg(challenge.rqdata.as_deref().unwrap_or_default())
            .arg(width.to_string())
            .arg(height.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(display) = crate::linux::wayland_display_for_login() {
            command.env("WAYLAND_DISPLAY", display);
            command.env("GDK_BACKEND", "wayland");
        } else {
            command.env_remove("WAYLAND_DISPLAY");
            command.env("GDK_BACKEND", "x11");
        }
        let mut child = command.spawn().map_err(|error| format!("Couldn't start the captcha window: {error}"))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            "The captcha window did not provide its answer pipe.".to_string()
        })?;
        let (answer_send, answers) = sync_channel(1);
        let (ready_send, ready) = sync_channel(1);
        if let Err(error) = std::thread::Builder::new().name("rustcord-captcha-events".into()).spawn(move || {
            use base64::Engine as _;
            let decode = |line: &str| -> Option<(String, String)> {
                let (kind, encoded) = line.split_once('\t')?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
                Some((kind.to_string(), String::from_utf8_lossy(&bytes).into_owned()))
            };
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match line.as_str() {
                    "READY" => {
                        let _ = ready_send.try_send(Ok(()));
                    }
                    _ => match decode(&line) {
                        Some((kind, value)) if kind == "TOKEN" => {
                            let _ = answer_send.try_send(value);
                        }
                        Some((kind, value)) if kind == "FAIL" => {
                            let _ = ready_send.try_send(Err(value));
                            let _ = answer_send.try_send("!blocked".to_string());
                            return;
                        }
                        _ => {}
                    },
                }
            }
            let _ = ready_send.try_send(Err("The captcha window exited before it was ready.".to_string()));
            let _ = answer_send.try_send("!closed".to_string());
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Couldn't monitor the captcha window: {error}"));
        }
        match ready.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                view: None,
                helper: Some(std::sync::Mutex::new(child)),
                answers,
                service: challenge.service,
            }),
            Ok(Err(message)) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(message)
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(match error {
                    mpsc::RecvTimeoutError::Timeout => "The captcha window didn't become ready in time.".into(),
                    mpsc::RecvTimeoutError::Disconnected => "The captcha window exited before it was ready.".into(),
                })
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn stop_helper(&self) {
        let Some(helper) = &self.helper else { return };
        let mut child = helper.lock().unwrap_or_else(|error| error.into_inner());
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = child.kill() {
                    log::warn!("captcha: couldn't close the captcha window: {error}");
                }
                if let Err(error) = child.wait() {
                    log::warn!("captcha: couldn't reap the captcha window: {error}");
                }
            }
            Err(error) => log::warn!("captcha: couldn't inspect the captcha window: {error}"),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for CaptchaView {
    fn drop(&mut self) {
        self.stop_helper();
    }
}

/// The captcha helper process (`--rustcord-captcha-helper`): the challenge's
/// widget in its own GTK window, its answer written to stdout as
/// `TOKEN\t<base64>` (the login helper's pipe, see `login_view`).
#[cfg(target_os = "linux")]
pub fn run_linux_helper() {
    use std::io::Write as _;
    let result = run_linux_helper_inner();
    if let Err(message) = result {
        let _ = crate::login_view::write_helper_event("FAIL", &message);
    }
    let _ = std::io::stdout().flush();
}

#[cfg(target_os = "linux")]
fn run_linux_helper_inner() -> Result<(), String> {
    use std::{cell::Cell, rc::Rc, sync::mpsc, thread, time::Duration};

    use gtk::prelude::*;

    let mut args = std::env::args().skip(2);
    let mut read_arg = || args.next().ok_or_else(|| "RustCord's captcha window received incomplete startup settings.".to_string());
    let service = match read_arg()?.as_str() {
        "turnstile" => Service::Turnstile,
        _ => Service::HCaptcha,
    };
    let sitekey = read_arg()?;
    let rqdata = read_arg()?;
    let width = read_arg()?.parse::<i32>().map_err(|_| "Invalid captcha window width.".to_string())?.clamp(320, 1200);
    let height = read_arg()?.parse::<i32>().map_err(|_| "Invalid captcha window height.".to_string())?.clamp(420, 1400);
    let challenge = Challenge {
        service,
        sitekey,
        rqdata: (!rqdata.is_empty()).then_some(rqdata),
        rqtoken: None,
        session_id: None,
    };

    gtk::init().map_err(|error| format!("GTK couldn't open the captcha window: {error}"))?;
    let (token_send, tokens) = mpsc::sync_channel(1);
    let prefix: String = (0..32).map(|_| format!("{:02x}", rand::random::<u8>())).collect::<String>() + ":";
    let ipc_prefix = prefix.clone();
    let builder = WebViewBuilder::new()
        .with_url("https://discord.com/robots.txt")
        .with_user_agent(discord::fingerprint::user_agent())
        .with_incognito(true)
        .with_devtools(false)
        .with_background_color((43, 45, 49, 255))
        .with_initialization_script(script(&challenge, &prefix))
        .with_navigation_handler(|url| {
            let ok = allowed_navigation(&url);
            if !ok {
                log::warn!("captcha page: blocked navigation to {}", crate::login_view::short(&url));
            }
            ok
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_ipc_handler(move |request| {
            if https_host(&request.uri().to_string()).as_deref() != Some("discord.com") || request.body().len() > 32_768 {
                return;
            }
            if let Some(answer) = request.body().strip_prefix(&ipc_prefix) {
                let _ = token_send.try_send(answer.to_string());
            }
        });

    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Security check - RustCord");
    window.set_default_size(width, height);
    window.set_position(gtk::WindowPosition::Center);
    let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
    window.add(&container);
    let _view = builder
        .with_bounds(bounds(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32, height as f32)), 1.0))
        .build_gtk(&container)
        .map_err(|error| format!("Couldn't create the captcha page: {error}"))?;
    let open = Rc::new(Cell::new(true));
    let close = open.clone();
    window.connect_delete_event(move |_, _| {
        close.set(false);
        gtk::glib::Propagation::Stop
    });
    window.show_all();
    window.present();
    crate::login_view::write_helper_ready().map_err(|error| format!("Couldn't announce the captcha window: {error}"))?;

    while open.get() {
        while gtk::events_pending() && open.get() {
            gtk::main_iteration_do(false);
        }
        if let Ok(token) = tokens.try_recv() {
            crate::login_view::write_helper_event("TOKEN", &token).map_err(|error| format!("Couldn't send the captcha answer: {error}"))?;
            open.set(false);
        }
        if open.get() {
            thread::sleep(Duration::from_millis(8));
        }
    }
    drop(_view);
    window.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_are_read_from_discords_reply_and_nothing_else() {
        let error = r#"Discord returned 400: {"captcha_key":["captcha-required"],"captcha_sitekey":"a9b5fb07-92ff-493f-86fe-352a2803b3df","captcha_service":"hcaptcha","captcha_session_id":"sess","captcha_rqdata":"data","captcha_rqtoken":"tok"}"#;
        let c = Challenge::from_error(error).unwrap();
        assert_eq!((c.service, c.sitekey.as_str()), (Service::HCaptcha, "a9b5fb07-92ff-493f-86fe-352a2803b3df"));
        assert_eq!((c.rqdata.as_deref(), c.rqtoken.as_deref(), c.session_id.as_deref()), (Some("data"), Some("tok"), Some("sess")));
        assert!(Challenge::from_error("Discord returned 403: Missing Permissions").is_none());
        assert!(Challenge::from_error(r#"x {"captcha_sitekey":"a\"; alert(1); \""}"#).is_none());
        assert!(Challenge::from_error(r#"x {"captcha_sitekey":"abc","captcha_service":"recaptcha"}"#).is_none());
        // The script carries the site key and the request data as a JSON string.
        let page = script(&c, "cap:");
        assert!(page.contains(r#"sitekey: "a9b5fb07-92ff-493f-86fe-352a2803b3df""#) && page.contains(r#"var rqdata = "data";"#));
        assert!(page.contains("js.hcaptcha.com") && !page.contains("turnstile"));
        assert!(allowed_navigation("https://newassets.hcaptcha.com/x") && !allowed_navigation("https://example.com/"));
    }

    #[test]
    fn turnstile_challenges_get_cloudflares_widget() {
        // Discord's reply from issue #234 (DMs to someone new), with its values shortened.
        let error = r#"Message failed to send: Discord returned 400: {"captcha_key":["captcha-required"],"captcha_sitekey":"0x4AAAAAAAkL","captcha_service":"turnstile","captcha_session_id":"sess","captcha_rqdata":"data","captcha_rqtoken":"tok"}"#;
        let c = Challenge::from_error(error).unwrap();
        assert_eq!((c.service, c.sitekey.as_str(), c.rqtoken.as_deref(), c.session_id.as_deref()), (Service::Turnstile, "0x4AAAAAAAkL", Some("tok"), Some("sess")));
        let page = script(&c, "cap:");
        assert!(page.contains("https://challenges.cloudflare.com/turnstile/v0/api.js?onload=__rustcordCaptcha&render=explicit"));
        assert!(page.contains(r#"sitekey: "0x4AAAAAAAkL""#) && page.contains(r#"retry: "never""#));
        // Turnstile takes no request data, and nothing of hCaptcha's is loaded.
        assert!(!page.contains("rqdata") && !page.contains("hcaptcha"));
        assert!(allowed_navigation("https://challenges.cloudflare.com/cdn-cgi/challenge-platform/x"));
        assert!(!allowed_navigation("https://cloudflare.com/") && !allowed_navigation("https://challenges.cloudflare.com.example.com/"));
    }
}
