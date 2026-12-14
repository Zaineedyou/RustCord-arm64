#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod accounts;
mod apex;
mod app;
mod cache;
mod clipboard;
mod i18n;
mod quest_video;
mod registry;
mod rgb;
mod rpc;
mod tray;
mod voice_call;
mod camera;
mod golive;
mod audio;
mod autostart;
mod backdrop;
mod backend;
mod browser_locale;
mod dates;
mod decompress;
mod demo;
mod diagnostics;
mod emoji;
mod emoji_data;
mod features;
mod games;
mod login_view;
mod captcha_view;
#[cfg(feature = "memprof")]
mod memprof;
mod embed_view;
mod video_player;
mod net_images;
#[cfg(windows)]
mod overlay;
mod lottie;
mod palette;
mod paths;
mod presence;
mod shortcodes;
mod spellcheck;
mod highlight;
mod invites;
mod hotkey;
#[cfg(target_os = "linux")]
mod linux;
mod markdown;
mod media_copy;
mod store;
mod style;
mod svg;
mod system_fonts;
mod ui;
mod updater;
mod video;
mod window_frame;
mod window_place;

use eframe::egui;

/// mimalloc hands freed memory back to Windows (the default heap mostly
/// keeps it), so the big burst while loading 100+ servers doesn't stay
/// resident for the rest of the session.
#[cfg(not(feature = "memprof"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[cfg(feature = "memprof")]
#[global_allocator]
static GLOBAL: memprof::Prof = memprof::Prof;

/// Window / taskbar icon: the blurple "R" (the .exe gets it from rustcord.rc).
fn app_icon() -> egui::IconData {
    match image::load_from_memory(include_bytes!("../assets/icon-256.png")) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            egui::IconData { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() }
        }
        Err(_) => egui::IconData::default(),
    }
}

/// Whether a real GPU is reachable through Vulkan. Bellatrix gives OpenGL
/// only the CPU rasterizer (llvmpipe, a whole core per full-window repaint),
/// but the phone's GPU (Turnip) is available through Vulkan, so the window is
/// drawn with wgpu there instead.
fn vulkan_gpu_present() -> bool {
    let instance = eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::VULKAN,
        ..Default::default()
    });
    instance.enumerate_adapters(eframe::wgpu::Backends::VULKAN).iter().any(|adapter| {
        matches!(
            adapter.get_info().device_type,
            eframe::wgpu::DeviceType::IntegratedGpu
                | eframe::wgpu::DeviceType::DiscreteGpu
                | eframe::wgpu::DeviceType::VirtualGpu
        )
    })
}

/// The saved DeviceSpoof plugin choice, read straight from its config file
/// (see the call site in `main` for why this runs before the backend).
fn apply_device_spoof() {
    let Some(path) = paths::config_dir().map(|d| d.join("rencord.json")) else { return };
    let Ok(bytes) = std::fs::read(&path) else { return };
    let Ok(config) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return };
    let Some(plugin) = config["plugins"]["DeviceSpoof"].as_object() else { return };
    if plugin.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
        return;
    }
    let kind = match plugin["settings"]["device"].as_str() {
        Some("android") => discord::fingerprint::DeviceKind::Android,
        Some("ios") => discord::fingerprint::DeviceKind::Ios,
        Some("windows") => discord::fingerprint::DeviceKind::Windows,
        Some("macos") => discord::fingerprint::DeviceKind::Macos,
        Some("linux") => discord::fingerprint::DeviceKind::Linux,
        _ => discord::fingerprint::DeviceKind::Auto,
    };
    discord::fingerprint::set_device_spoof(kind);
}

fn main() -> eframe::Result<()> {
    // Before anything (the log, the saved accounts) is written there.
    cache::make_folders_private();
    #[cfg(target_os = "linux")]
    if std::env::args().any(|arg| arg == "--altair-login-helper") {
        login_view::run_linux_helper();
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if std::env::args().any(|arg| arg == "--altair-captcha-helper") {
        captcha_view::run_linux_helper();
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    linux::prefer_x11();
    // The uninstaller's "delete my saved login": end every saved session at
    // Discord and forget it, with no window.
    if std::env::args().any(|a| a == "--logout-all") {
        accounts::log_out_all();
        return Ok(());
    }
    // Launched again while RustCord runs (a pinned taskbar shortcut while
    // it sits in the tray, or during a call): the running one shows its
    // window and this launch ends, as Discord does, before it starts a log
    // of its own over the running one's (#343). A restart, an update, sign-in
    // or a demo, test window or developer build replaces it or runs beside
    // it as before (see `app::single_instance` and
    // `diagnostics::close_other_instances`).
    #[cfg(windows)]
    if app::single_instance()
        && !std::env::args().any(|a| a == app::REPLACE_RUNNING)
        && !autostart::started_minimized()
        && tray::ask_other_to_show()
    {
        return Ok(());
    }
    diagnostics::tune_allocator();
    diagnostics::init();
    #[cfg(target_os = "linux")]
    linux::init();
    diagnostics::close_other_instances();
    diagnostics::idle::start();
    i18n::init();
    // The DeviceSpoof plugin's choice, applied before the backend connects:
    // plugin start() runs with the window, which can lose the race against
    // the first IDENTIFY (and a RESUME never resends properties).
    apply_device_spoof();
    let demo = std::env::args().any(|a| a == "--demo");
    // The network thread and the saved login's session start now, while the
    // window, its GPU context and the fonts are being set up.
    let backend = backend::Backend::spawn(demo);
    let launch = app::Launch::begin(&backend, demo);

    let phone_mode = std::env::var_os("ALTAIR_PHONE_MODE").is_some();
    let min_size = if phone_mode { [400.0, 240.0] } else { [940.0, 560.0] };
    let viewport = egui::ViewportBuilder::default()
        .with_title(if demo { "Altair (demo)" } else { "Altair" })
        // Linux: matches rustcord.desktop, so the dock shows Altair's icon.
        .with_app_id("altair")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size(min_size)
        .with_icon(app_icon())
        // Started at sign-in with "Start RustCord minimized": shown without
        // taking the focus, on its way to the tray (see `RustCord::update`).
        .with_active(!autostart::started_minimized());
    let viewport = if phone_mode { viewport.with_maximized(true) } else { viewport };
    // Discord's desktop app draws its own title bar. On macOS it keeps the
    // window's traffic lights, over the left end of that bar. On Windows it
    // can be Windows' own instead (see window_frame.rs).
    #[cfg(not(target_os = "macos"))]
    let viewport = viewport.with_decorations(cfg!(windows) && features::windows_title_bar(paths::config_dir().as_deref()));
    #[cfg(target_os = "macos")]
    let viewport = viewport.with_fullsize_content_view(true).with_titlebar_shown(false).with_title_shown(false);
    // Bellatrix's OpenGL is the CPU rasterizer, so a full-window repaint
    // costs a core there; its GPU is reachable through Vulkan, so draw with
    // wgpu when there is one. `ALTAIR_RENDERER=glow|wgpu` overrides it.
    let forced = std::env::var("ALTAIR_RENDERER").ok();
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if phone_mode {
        // Never fall back to Vulkan's software rasterizer (lavapipe): it is
        // slower than OpenGL's llvmpipe.
        wgpu_options.supported_backends = eframe::wgpu::Backends::VULKAN;
    }
    let use_wgpu = match forced.as_deref() {
        Some("glow") => false,
        Some("wgpu") => true,
        _ => phone_mode && vulkan_gpu_present(),
    };
    let renderer = if use_wgpu { eframe::Renderer::Wgpu } else { eframe::Renderer::Glow };
    log::info!(
        "renderer: {} ({})",
        if use_wgpu { "wgpu" } else { "OpenGL" },
        if use_wgpu { "Vulkan, the phone's GPU" } else { "the CPU rasterizer under Bellatrix" }
    );
    let options = eframe::NativeOptions { viewport, renderer, wgpu_options, ..Default::default() };
    // Dev aid: RUSTCORD_DEV_DISPLAY_HZ=200 paces frames that weren't drawn as
    // on a 200 Hz screen, whatever screen the (test) window is on.
    if let Some(hz) = diagnostics::dev_var("RUSTCORD_DEV_DISPLAY_HZ").ok().and_then(|v| v.parse().ok()) {
        eframe::DISPLAY_HZ.store(hz, std::sync::atomic::Ordering::Relaxed);
    }
    // Dev aid: RUSTCORD_DEV_CPU_SHAPES=1 builds every shape's edges on the CPU,
    // as egui does, for comparing looks and speed with the GPU's.
    if diagnostics::dev_var_os("RUSTCORD_DEV_CPU_SHAPES").is_some() {
        eframe::egui_glow::painter::CPU_SHAPES.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    let result = eframe::run_native(
        "Altair",
        options,
        Box::new(move |cc| {
            #[cfg(target_os = "linux")]
            {
                linux::keep_x_errors_apart(cc);
                linux::wake_on_quit_request(&cc.egui_ctx);
            }
            #[cfg(target_os = "macos")]
            tray::add_edit_menu();
            if phone_mode {
                cc.egui_ctx.set_zoom_factor(0.85);
            }
            crate::ui::set_glow_renderer(cc.wgpu_render_state.is_none());
            // Icons: the glow shader marks icon glyphs with a negative v, wgpu
            // samples the atlas as it is (see epaint's `set_gray_v_sign`).
            egui::epaint::text::set_gray_v_sign(cc.wgpu_render_state.is_none());
            Ok(Box::new(app::Altair::new(cc, demo, backend, launch)))
        }),
    );
    // No icon left behind in the notification area.
    tray::remove();
    match &result {
        Ok(()) => log::info!("Altair exited normally (window closed)"),
        Err(e) => log::error!("Altair exited with an error: {e}"),
    }
    // A window that never opened is worse than a slower one: if the Vulkan
    // path failed (no usable swapchain on this phone's driver), start again
    // with OpenGL.
    #[cfg(unix)]
    if use_wgpu && result.is_err() {
        log::warn!("wgpu/Vulkan didn't start; starting again with OpenGL");
        use std::os::unix::process::CommandExt as _;
        if let Ok(exe) = std::env::current_exe() {
            let error = std::process::Command::new(exe).env("ALTAIR_RENDERER", "glow").args(std::env::args_os().skip(1)).exec();
            log::error!("could not start again with OpenGL: {error}");
        }
    }
    result
}
