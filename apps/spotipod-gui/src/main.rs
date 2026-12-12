//! SpotiPod window: the iPod Classic page (ui/ipod.html) in a webview, driven by the backend,
//! plus the menu bar Click Wheel popover (ui/wheel.html).

mod backend;
mod login_item;
#[cfg(target_os = "macos")]
mod macos_menu;

use std::time::{Duration, Instant};

use wry::http::{Response, header::CONTENT_TYPE};
use std::fs;

use backend::Cmd;
use spotipod_core::{Config, Paths};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget},
    window::{Window, WindowBuilder},
};
#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS, EventLoopWindowTargetExtMacOS};
use wry::WebViewBuilder;
use wry::PageLoadEvent;

const PAGE: &str = include_str!("../ui/ipod.html");
/// Click Wheel popover template; gets the styles and wheel markup of `PAGE` (see `wheel_page`).
const WHEEL_PAGE: &str = include_str!("../ui/wheel.html");
/// Marks the Click Wheel markup in ipod.html that the popover reuses.
const WHEEL_START: &str = "<!-- @wheel:start -->";
const WHEEL_END: &str = "<!-- @wheel:end -->";
/// Click Wheel popover window size, logical points.
pub(crate) const POPOVER_SIZE: f64 = 224.0;
/// A status item click right after the popover lost focus (that click) only closes it.
const POPOVER_REOPEN_GUARD: Duration = Duration::from_millis(300);

/// User events handled by the event loop itself.
const QUIT_EVENT: &str = "__quit__";
pub(crate) const SHOW_MAIN_EVENT: &str = "__show_main__";
/// `__tray_toggle__:<x>:<y>`, the popover's top-left corner.
pub(crate) const TRAY_TOGGLE_EVENT: &str = "__tray_toggle__";
const CLOSE_WINDOW_EVENT: &str = "__close_window__";
const HIDE_WHEEL_EVENT: &str = "__hide_wheel__";
const WHEEL_READY_EVENT: &str = "__wheel_ready__";
/// The menu bar item's "Launch at Login" entry.
pub(crate) const TOGGLE_LAUNCH_AT_LOGIN_EVENT: &str = "__toggle_launch_at_login__";
/// Waits this long for a clean stop (cache save, Connect unregister) on close.
const QUIT_TIMEOUT: Duration = Duration::from_secs(3);

const LOGOTYPE_SVG: &[u8] = include_bytes!("../../../assets/logotype.svg");
const SPOTIPOD_SVG: &[u8] = include_bytes!("../../../assets/spotipod.svg");
const UI_CLICK_MP3: &[u8] = include_bytes!("../../../assets/ui_.mp3");
const WINDOW_WIDTH: f64 = 431.0;
const WINDOW_HEIGHT: f64 = 764.0;

#[derive(serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WindowCommand {
    ResizeWindow { scale: f64 },
    SetUiScale { scale: f64 },
    /// The window's close button: hide to the menu bar, keep running.
    CloseWindow,
}

/// Commands from the Click Wheel popover that are not backend commands.
#[derive(serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WheelCommand {
    WheelReady,
    ShowMain,
    HideWheel,
}

/// The popover page: `ui/wheel.html` with the main page's whole stylesheet and its Click
/// Wheel markup spliced in, so the popover always looks like the configured iPod.
fn wheel_page() -> String {
    let css = between(PAGE, "<style>", "</style>").unwrap_or_else(|| {
        log::error!("ipod.html has no <style> block");
        ""
    });
    let wheel = between(PAGE, WHEEL_START, WHEEL_END).unwrap_or_else(|| {
        log::error!("ipod.html has no Click Wheel markers");
        ""
    });
    WHEEL_PAGE
        .replace("/*@ipod-css*/", css)
        .replace("<!--@ipod-wheel-->", wheel)
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let to = from + text[from..].find(end)?;
    Some(&text[from..to])
}

/// Parses `:<x>:<y>` after `TRAY_TOGGLE_EVENT`.
fn popover_origin(rest: &str) -> Option<LogicalPosition<f64>> {
    let mut parts = rest.strip_prefix(':')?.split(':');
    let x = parts.next()?.parse().ok()?;
    let y = parts.next()?.parse().ok()?;
    Some(LogicalPosition::new(x, y))
}

/// Hides the main window; SpotiPod keeps running in the menu bar without a Dock icon.
fn hide_main(window: &Window, target: &EventLoopWindowTarget<String>) {
    window.set_visible(false);
    #[cfg(target_os = "macos")]
    target.set_activation_policy_at_runtime(ActivationPolicy::Accessory);
    #[cfg(not(target_os = "macos"))]
    let _ = target;
}

fn show_main(window: &Window, target: &EventLoopWindowTarget<String>) {
    #[cfg(target_os = "macos")]
    {
        target.set_activation_policy_at_runtime(ActivationPolicy::Regular);
        set_dock_icon();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = target;
    window.set_visible(true);
    window.set_focus();
}

fn saved_ui_scale() -> f64 {
    let config = Paths::platform_default().and_then(|paths| Config::load(&paths));
    match config {
        Ok(config) if config.ui_scale.is_finite() && (0.5..=1.0).contains(&config.ui_scale) => {
            config.ui_scale
        }
        Ok(config) => {
            log::warn!("invalid saved UI scale {}, using 1.0", config.ui_scale);
            1.0
        }
        Err(e) => {
            log::warn!("could not load saved UI scale: {e}");
            1.0
        }
    }
}

#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(main_thread) = MainThreadMarker::new() else {
        log::error!("could not set Dock icon outside the main thread");
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../../../assets/icon/mac-1024.png"));
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        log::error!("could not load the SpotiPod Dock icon");
        return;
    };

    unsafe {
        NSApplication::sharedApplication(main_thread).setApplicationIconImage(Some(&image));
    }
}

fn main() -> wry::Result<()> {
    // Logs go to stderr and to the spotipod-debug feed.
    let logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(spotipod_core::telemetry::TeeLogger(logger)))
        .expect("logger");
    let initial_scale = saved_ui_scale();

    // Started by the login item: only the menu bar icon, no window and no Dock icon.
    let start_hidden = login_item::launched_at_login();
    login_item::refresh();

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<String>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        if start_hidden {
            event_loop.set_activation_policy(ActivationPolicy::Accessory);
        }
        set_dock_icon();
        macos_menu::install(event_loop.create_proxy());
    }

    let window = std::sync::Arc::new(
        WindowBuilder::new()
            .with_title("SpotiPod")
            .with_inner_size(LogicalSize::new(
                WINDOW_WIDTH * initial_scale,
                WINDOW_HEIGHT * initial_scale,
            ))
            .with_min_inner_size(LogicalSize::new(WINDOW_WIDTH * 0.5, WINDOW_HEIGHT * 0.5))
            .with_max_inner_size(LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT))
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_visible(!start_hidden)
            .build(&event_loop)
            .expect("window")
    );

    let proxy = event_loop.create_proxy();

    let quit_proxy = event_loop.create_proxy();

    let proxy_for_backend = proxy.clone();
    let (tx, done) = backend::spawn(Box::new(move |msg| _ = proxy_for_backend.send_event(msg)));

    let ipc_tx = tx.clone();
    let ipc_tx_for_loop = ipc_tx.clone();

    let window_for_ipc = window.clone();
    let proxy_for_ipc = proxy.clone();

    let builder = WebViewBuilder::new()
        .with_html(PAGE)
        .with_background_color((0, 0, 0, 0))
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, PageLoadEvent::Finished) {
                let _ = proxy_for_ipc.send_event("__page_loaded__".to_string());
            }
        })

        .with_custom_protocol("asset".into(), move |_, request| {
            let path = request.uri().path().trim_start_matches('/');
            let (body, mime) = match path {
                "assets/logotype.svg" => (LOGOTYPE_SVG.to_vec(), "image/svg+xml"),
                "assets/spotipod.svg" => (SPOTIPOD_SVG.to_vec(), "image/svg+xml"),
                "ipod_/ui_.mp3" => (UI_CLICK_MP3.to_vec(), "audio/mpeg"),
                _ => match fs::read(path) {
                    Ok(bytes) => {
                        let ext = path.split('.').last().unwrap_or("");
                        let mime = match ext {
                            "svg" => "image/svg+xml",
                            "png" => "image/png",
                            "jpg" | "jpeg" => "image/jpeg",
                            "mp3" => "audio/mpeg",
                            _ => "application/octet-stream",
                        };
                        (bytes, mime)
                    }
                    Err(e) => {
                        log::warn!("Asset not found {}: {}", path, e);
                        (Vec::new(), "text/plain")
                    }
                },
            };

            Response::builder()
                .header(CONTENT_TYPE, mime)
                .body(body.into())
                .unwrap()
        })
        .with_ipc_handler(move |req| {
            let body = req.body();

            match serde_json::from_str::<WindowCommand>(body) {
                Ok(WindowCommand::ResizeWindow { scale }) => {
                    if !scale.is_finite() {
                        log::warn!("ignored invalid window scale: {scale}");
                        return;
                    }
                    let scale = scale.clamp(0.5, 1.0);
                    window_for_ipc.set_inner_size(LogicalSize::new(
                        WINDOW_WIDTH * scale,
                        WINDOW_HEIGHT * scale,
                    ));
                    return;
                }
                Ok(WindowCommand::SetUiScale { scale }) => {
                    if let Err(e) = ipc_tx.send(Cmd::SetUiScale { scale }) {
                        log::warn!("could not save UI scale: {e}");
                    }
                    return;
                }
                Ok(WindowCommand::CloseWindow) => {
                    _ = quit_proxy.send_event(CLOSE_WINDOW_EVENT.to_string());
                    return;
                }
                Err(_) => {}
            }

            if req.body().contains("drag_window") {
                _ = window_for_ipc.drag_window();
                return;
            }
            if body.contains("minimize") {
                _ = window_for_ipc.set_minimized(true);
                return;
            }
            if body.contains("quit") {
                _ = quit_proxy.send_event(QUIT_EVENT.to_string());
                return;
            }

            // if body.contains("resize_to") {
            //     #[derive(serde::Deserialize, Debug)]
            //     struct ResizeTarget { width: f64, height: f64 }
                
            //     if let Ok(data) = serde_json::from_str::<ResizeTarget>(body) {
            //         let scale = window_for_ipc.scale_factor();
                    
            //         let target_w = (data.width * scale).clamp(320.0 * scale, 800.0 * scale) as u32;
            //         let target_h = (data.height * scale).clamp(500.0 * scale, 1000.0 * scale) as u32;
                    
            //         _ = window_for_ipc.set_inner_size(tao::dpi::PhysicalSize::new(target_w, target_h));
            //         window_for_ipc.request_redraw();
            //     }
            //     return;
            // }

            match serde_json::from_str::<Cmd>(req.body()) {
                Ok(cmd) => _ = ipc_tx.send(cmd),
                Err(e) => log::warn!("bad ui command {}: {e}", req.body()),
            }
        });

    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;

    // Menu bar Click Wheel popover: hidden until the status item is clicked.
    let tray_window = WindowBuilder::new()
        .with_title("SpotiPod Click Wheel")
        .with_inner_size(LogicalSize::new(POPOVER_SIZE, POPOVER_SIZE))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_visible(false)
        .build(&event_loop)
        .expect("click wheel window");
    tray_window.set_visible_on_all_workspaces(true);

    let wheel_tx = tx.clone();
    let wheel_proxy = proxy.clone();
    let tray_webview = WebViewBuilder::new()
        .with_html(wheel_page())
        .with_background_color((0, 0, 0, 0))
        .with_ipc_handler(move |req| {
            let body = req.body();
            let event = match serde_json::from_str::<WheelCommand>(body) {
                Ok(WheelCommand::WheelReady) => WHEEL_READY_EVENT,
                Ok(WheelCommand::ShowMain) => SHOW_MAIN_EVENT,
                Ok(WheelCommand::HideWheel) => HIDE_WHEEL_EVENT,
                Err(_) => {
                    match serde_json::from_str::<Cmd>(body) {
                        Ok(cmd) => _ = wheel_tx.send(cmd),
                        Err(e) => log::warn!("bad wheel command {body}: {e}"),
                    }
                    return;
                }
            };
            _ = wheel_proxy.send_event(event.to_string());
        })
        .build(&tray_window)?;
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().expect("gtk vbox"))?
    };

    let main_id = window.id();
    let tray_id = tray_window.id();
    // Latest `state` message, replayed to the popover when its page loads.
    let mut last_state: Option<String> = None;
    let mut tray_hidden_at: Option<Instant> = None;

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(msg) => {
                match msg.as_str() {
                    "__page_loaded__" => {
                        let _ = ipc_tx_for_loop.send(Cmd::Ready);
                        return;
                    }
                    WHEEL_READY_EVENT => {
                        if let Some(state) = &last_state {
                            send_to_page(&tray_webview, state);
                        }
                        return;
                    }
                    SHOW_MAIN_EVENT => {
                        tray_window.set_visible(false);
                        show_main(&window, target);
                        return;
                    }
                    CLOSE_WINDOW_EVENT => {
                        hide_main(&window, target);
                        return;
                    }
                    HIDE_WHEEL_EVENT => {
                        tray_window.set_visible(false);
                        return;
                    }
                    TOGGLE_LAUNCH_AT_LOGIN_EVENT => {
                        let enabled = !login_item::is_enabled();
                        _ = ipc_tx_for_loop.send(Cmd::SetLaunchAtLogin { enabled });
                        return;
                    }
                    QUIT_EVENT => {
                        tray_window.set_visible(false);
                        window.set_visible(false);
                        _ = tx.send(Cmd::Quit);
                        _ = done.recv_timeout(QUIT_TIMEOUT);
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    _ => {}
                }

                if let Some(rest) = msg.strip_prefix(TRAY_TOGGLE_EVENT) {
                    let just_closed =
                        tray_hidden_at.is_some_and(|at| at.elapsed() < POPOVER_REOPEN_GUARD);
                    if tray_window.is_visible() || just_closed {
                        tray_window.set_visible(false);
                    } else if let Some(origin) = popover_origin(rest) {
                        tray_window.set_outer_position(origin);
                        tray_window.set_visible(true);
                        tray_window.set_focus();
                    }
                    return;
                }

                send_to_page(&webview, &msg);
                // The popover only needs playback and appearance.
                if msg.contains("\"type\":\"state\"") {
                    send_to_page(&tray_webview, &msg);
                    last_state = Some(msg.clone());
                }

                if msg.contains("drag_window") {
                    _ = window.drag_window();
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Focused(false),
                ..
            } if window_id == tray_id => {
                if tray_window.is_visible() {
                    tray_window.set_visible(false);
                    tray_hidden_at = Some(Instant::now());
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == main_id => hide_main(&window, target),
            _ => {}
        }
    })
}

/// Delivers a backend message to a page's `ipod.receive`.
fn send_to_page(webview: &wry::WebView, msg: &str) {
    let js = format!("window.ipod && ipod.receive({msg})");
    if let Err(e) = webview.evaluate_script(&js) {
        log::warn!("ui update failed: {e}");
    }
}
