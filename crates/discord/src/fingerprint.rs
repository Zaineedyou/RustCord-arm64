//! Client identity presented to Discord over REST and the gateway.
//!
//! Adapted from Serein (crates/client-core/src/fingerprint.rs),
//! Copyright (c) Serein contributors, MIT OR Apache-2.0.
//!
//! Discord's anti-spam classifies user sessions by their client fingerprint. A
//! custom user agent with no super-properties reads as an automated tool and can
//! get the account restricted, so RustCord presents the same browser-shaped
//! identity as Discord's web client, consistently on every transport. Nothing
//! here carries account data or anything about the PC it runs on: it's
//! identical for every user.
//!
//! What this is not: a disguise. It names the client the way the web client
//! names itself and nothing more. The web client's integrity fields
//! (`has_client_mods`, `launch_signature`, its launch ID) and its telemetry
//! (the analytics `client_heartbeat_session_id`, and `client_app_state`:
//! whether the window is focused) are deliberately not imitated, and the
//! connection itself (TLS and HTTP/2 as Windows makes them, not as Chrome
//! does) is RustCord's own, so Discord can tell RustCord from its own client
//! if it looks. Keep it that way: the values below are read from the live
//! web client, never invented.
//!
//! A stale identity stands out too: Discord ships a new web build every day
//! or two, and a client still claiming last month's build is a custom one.
//! So the build number is looked up from discord.com now and then
//! ([`fetch_client_build_number`], kept between runs by the app), and on
//! Windows the Chrome version follows the PC's own WebView2, which updates
//! along with Chrome. The constants below are only the floor.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Chrome version advertised on Windows and Linux when the PC's own isn't
/// known (stable on 2026-11-22).
const CHROME_MAJOR: u32 = 156;
/// Safari version advertised on macOS.
const SAFARI_VERSION: &str = "18.5";
/// Build number of the official web client when no newer one has been
/// looked up (the stable web client's on 2026-12-03).
pub const CLIENT_BUILD_NUMBER: u64 = 685_495;
/// What IDENTIFY says this client can read (`capabilities`), as the web
/// client sends it (2026-11-27). What each bit asks for, and what RustCord
/// does with it, is listed in [`crate::gateway`].
pub const CAPABILITIES: u64 = 1_767_421;
pub const LOCALE: &str = "en-US";
/// `X-Debug-Options`: the web client's developer options that are on, and
/// out of the box that is only the bug reporter (2026-12-03).
pub const DEBUG_OPTIONS: &str = "bugReporterEnabled";
pub const ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

/// Newer values found at startup (0: use the constants).
static LIVE_CHROME: AtomicU32 = AtomicU32::new(0);
static LIVE_BUILD: AtomicU64 = AtomicU64::new(0);

/// Use the Chromium version this PC has (`158.0.4370.33`, WebView2's on
/// Windows) when it's newer than [`CHROME_MAJOR`]. Call at startup, before
/// the first request: the identity must not change mid-session.
pub fn set_chrome_version(version: &str) {
    let major = version.split('.').next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    // A major version every 4 weeks; anything far ahead is garbage.
    if major > CHROME_MAJOR && major < CHROME_MAJOR + 40 {
        LIVE_CHROME.store(major, Ordering::Relaxed);
    }
}

/// Use a newer web client build number (see [`fetch_client_build_number`]).
/// Call at startup, before the first request.
pub fn set_client_build_number(build: u64) {
    if plausible_build(build) {
        LIVE_BUILD.store(build, Ordering::Relaxed);
    }
}

fn plausible_build(build: u64) -> bool {
    build > CLIENT_BUILD_NUMBER && build < CLIENT_BUILD_NUMBER + 1_000_000
}

pub fn client_build_number() -> u64 {
    CLIENT_BUILD_NUMBER.max(LIVE_BUILD.load(Ordering::Relaxed))
}

fn chrome_major() -> u32 {
    CHROME_MAJOR.max(LIVE_CHROME.load(Ordering::Relaxed))
}

pub fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "Mac OS X",
        "windows" => "Windows",
        _ => "Linux",
    }
}

fn platform_token() -> &'static str {
    match std::env::consts::OS {
        "macos" => "Macintosh; Intel Mac OS X 10_15_7",
        "windows" => "Windows NT 10.0; Win64; x64",
        _ => "X11; Linux x86_64",
    }
}

/// The OS version as the web client reads it out of the user agent.
fn os_version() -> &'static str {
    match std::env::consts::OS {
        "macos" => "10.15.7",
        "windows" => "10",
        _ => "",
    }
}

/// `X-Discord-Timezone`. The web client sends the PC's own time zone here;
/// RustCord tells Discord nothing about the PC that the service doesn't need,
/// so everyone is in UTC. (Times are shown in your zone all the same: that
/// happens here, not at Discord.)
pub const TIMEZONE: &str = "UTC";

pub fn browser() -> &'static str {
    if cfg!(target_os = "macos") {
        "Safari"
    } else {
        "Chrome"
    }
}

pub fn browser_version() -> String {
    if cfg!(target_os = "macos") {
        SAFARI_VERSION.to_owned()
    } else {
        format!("{}.0.0.0", chrome_major())
    }
}

/// `User-Agent` shared by REST and the login webview.
pub fn user_agent() -> String {
    if cfg!(target_os = "macos") {
        format!(
            "Mozilla/5.0 ({}) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{SAFARI_VERSION} Safari/605.1.15",
            platform_token()
        )
    } else {
        format!(
            "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{} Safari/537.36",
            platform_token(),
            browser_version()
        )
    }
}

/// Gateway `identify.d.properties`, and the decoded `X-Super-Properties`.
pub fn properties() -> serde_json::Value {
    serde_json::json!({
        "os": os_name(),
        "browser": browser(),
        "device": "",
        "device_model_name": "",
        "system_locale": LOCALE,
        "browser_user_agent": user_agent(),
        "browser_version": browser_version(),
        "os_version": os_version(),
        "referrer": "",
        "referring_domain": "",
        "referrer_current": "",
        "referring_domain_current": "",
        "release_channel": "stable",
        "client_build_number": client_build_number(),
        "client_event_source": null,
    })
}

/// `X-Super-Properties` header value: standard base64 of [`properties`].
pub fn super_properties() -> String {
    STANDARD.encode(properties().to_string())
}

/// Headers a browser sends when it opens the gateway's WebSocket from
/// discord.com (besides the handshake's own).
pub fn websocket_headers() -> [(&'static str, String); 5] {
    [
        ("user-agent", user_agent()),
        ("origin", "https://discord.com".into()),
        ("accept-language", ACCEPT_LANGUAGE.into()),
        ("cache-control", "no-cache".into()),
        ("pragma", "no-cache".into()),
    ]
}

/// The current stable web client's build number, read the way a browser
/// loading Discord gets it: the app page names its scripts, and the small
/// error-reporting one carries the build number. No token, nothing about
/// the account; about 80 KB.
pub async fn fetch_client_build_number() -> anyhow::Result<u64> {
    let client = reqwest::Client::builder()
        .user_agent(user_agent())
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let get = |url: String| {
        let req = client.get(url).header("accept-language", ACCEPT_LANGUAGE);
        async move { anyhow::Ok(req.send().await?.error_for_status()?.text().await?) }
    };
    let html = get("https://discord.com/app".into()).await?;
    let script = asset_path(&html, "sentry.").ok_or_else(|| anyhow::anyhow!("the app page names no build-info script"))?;
    let js = get(format!("https://discord.com{script}")).await?;
    build_number_in(&js).filter(|b| plausible_build(*b)).ok_or_else(|| anyhow::anyhow!("no build number in {script}"))
}

/// `/assets/<prefix><hash>.js` as the app page names it.
fn asset_path<'a>(html: &'a str, prefix: &str) -> Option<&'a str> {
    let start = html.find(&format!("\"/assets/{prefix}"))? + 1;
    let len = html[start..].find('"')?;
    let path = &html[start..start + len];
    let clean = path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    (clean && path.ends_with(".js")).then_some(path)
}

/// The number in `"buildNumber","681625"`.
fn build_number_in(js: &str) -> Option<u64> {
    const KEY: &str = "\"buildNumber\",\"";
    let start = js.find(KEY)? + KEY.len();
    let len = js[start..].find('"')?;
    js[start..start + len].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_consistent_with_itself() {
        let p = properties();
        // One user agent everywhere, and the version in it is the version claimed.
        assert_eq!(p["browser_user_agent"], user_agent());
        assert!(user_agent().contains(&browser_version()));
        assert_eq!(p["client_build_number"], client_build_number());
        // The header is the same object, base64.
        let decoded: serde_json::Value = serde_json::from_slice(&STANDARD.decode(super_properties()).unwrap()).unwrap();
        assert_eq!(decoded, p);
        // Integrity fields are the web client's to send, not ours to make up.
        for forged in ["has_client_mods", "launch_signature", "client_launch_id"] {
            assert!(p.get(forged).is_none(), "{forged}");
        }
    }

    #[test]
    fn the_build_number_is_read_from_the_app_page() {
        let html = r#"<script src="/assets/fast-connect.2acbe61f.js"></script><script defer src="/assets/sentry.f0c1db4720a1a128.js"></script>"#;
        assert_eq!(asset_path(html, "sentry."), Some("/assets/sentry.f0c1db4720a1a128.js"));
        assert_eq!(asset_path(r#"src="/assets/sentry.x.js?a=<b>""#, "sentry."), None);
        let js = r#"allowUrls:[/discord\.com/,/betterdiscord:\/\//]}),a.NA("buildNumber","685495"),a.NA("builtAt",String("1796285950288"#;
        assert_eq!(build_number_in(js), Some(685_495));
        assert!(plausible_build(CLIENT_BUILD_NUMBER + 1));
        assert!(!plausible_build(1) && !plausible_build(u64::MAX));
    }

    #[test]
    fn only_newer_versions_are_taken() {
        set_chrome_version("12.0.1");
        set_chrome_version("not a version");
        assert_eq!(chrome_major(), CHROME_MAJOR);
        set_client_build_number(5);
        assert_eq!(client_build_number(), CLIENT_BUILD_NUMBER);
    }

    #[test]
    fn nothing_about_the_pc_is_sent() {
        // The same identity on every PC: no time zone, no locale of its own.
        assert_eq!(TIMEZONE, "UTC");
        assert_eq!(properties()["system_locale"], LOCALE);
    }
}
