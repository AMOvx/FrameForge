#![windows_subsystem = "windows"]

mod nvapi;
mod optimizer;
mod razer_ec;

use nvapi::NvApiController;
use optimizer::SystemOptimizer;
use razer_ec::RazerEcController;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon as TrayIconImg, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../ui/index.html");

#[derive(Debug)]
enum UserEvent {
    EvalJs(String),
    TrayShow,
    TrayQuit,
}

#[derive(Deserialize)]
#[serde(tag = "cmd")]
enum IpcCommand {
    #[serde(rename = "get_telemetry")]
    GetTelemetry,
    #[serde(rename = "set_fan_rpm")]
    SetFanRpm { rpm: u32 },
    #[serde(rename = "set_fan_auto")]
    SetFanAuto,
    #[serde(rename = "set_watchdog")]
    SetWatchdog { enabled: bool },
    #[serde(rename = "set_game_booster")]
    SetGameBooster { enabled: bool },
    #[serde(rename = "set_fps_cap")]
    SetFpsCap { fps: u32 },
    #[serde(rename = "apply_max_power")]
    ApplyMaxPower,
    #[serde(rename = "restore_defaults")]
    RestoreDefaults,
    #[serde(rename = "trim_ram")]
    TrimRam,
    #[serde(rename = "hide_to_tray")]
    HideToTray,
}

#[derive(Serialize)]
struct TelemetryPayload {
    gpu: Option<nvapi::GpuTelemetry>,
    sys: optimizer::SystemTelemetry,
    ec: razer_ec::RazerEcStatus,
    fps_limit: i32,
}

struct AppState {
    ec: RazerEcController,
    nv: NvApiController,
    opt: SystemOptimizer,
    manual_fan_locked: AtomicBool,
    locked_fan_rpm: AtomicU32,
    watchdog_enabled: AtomicBool,
    game_booster_enabled: AtomicBool,
    window_visible: AtomicBool,
    last_gpu_temp: Mutex<f64>,
}

fn push_js_event(proxy: &tao::event_loop::EventLoopProxy<UserEvent>, event_name: &str, payload: &impl Serialize) {
    if let Ok(json) = serde_json::to_string(payload) {
        let js = format!(
            "window.__onRustEvent && window.__onRustEvent({}, {});",
            serde_json::to_string(event_name).unwrap(),
            json
        );
        let _ = proxy.send_event(UserEvent::EvalJs(js));
    }
}

fn push_log(proxy: &tao::event_loop::EventLoopProxy<UserEvent>, msg: impl Into<String>) {
    let s = msg.into();
    push_js_event(proxy, "log", &s);
}

fn collect_and_push_telemetry(state: &Arc<AppState>, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
    let gpu = state.nv.read_live_telemetry();
    if let Some(ref g) = gpu {
        if let Ok(mut t) = state.last_gpu_temp.lock() {
            *t = g.temp_c;
        }
    }
    let payload = TelemetryPayload {
        gpu,
        sys: state.opt.read_telemetry(),
        ec: state.ec.get_status(),
        fps_limit: state.nv.get_global_fps_limit(),
    };
    push_js_event(proxy, "telemetry", &payload);
}

fn main() {
    let state = Arc::new(AppState {
        ec: RazerEcController::new(),
        nv: NvApiController::new(),
        opt: SystemOptimizer::new(),
        manual_fan_locked: AtomicBool::new(false),
        locked_fan_rpm: AtomicU32::new(5300),
        watchdog_enabled: AtomicBool::new(true),
        game_booster_enabled: AtomicBool::new(true),
        window_visible: AtomicBool::new(true),
        last_gpu_temp: Mutex::new(55.0),
    });

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // System Tray with embedded Win32 icon resource #1
    let tray_menu = Menu::new();
    let item_open = MenuItem::new("Open Razer Controller", true, None);
    let item_quit = MenuItem::new("Quit Completely", true, None);
    let open_id = item_open.id().clone();
    let quit_id = item_quit.id().clone();
    let _ = tray_menu.append(&item_open);
    let _ = tray_menu.append(&item_quit);

    let tray_icon = TrayIconImg::from_resource(1, Some((32, 32))).ok();
    let mut tray_builder = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("Razer Controller — by AMOx (Zero-Resource Tray Mode)");
    if let Some(ico) = tray_icon {
        tray_builder = tray_builder.with_icon(ico);
    }
    let _tray = tray_builder.build().ok();

    // Forward tray events to event loop
    {
        let px = proxy.clone();
        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if ev.id == open_id {
                let _ = px.send_event(UserEvent::TrayShow);
            } else if ev.id == quit_id {
                let _ = px.send_event(UserEvent::TrayQuit);
            }
        }));
    }
    {
        let px = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                let _ = px.send_event(UserEvent::TrayShow);
            }
        }));
    }

    let window = WindowBuilder::new()
        .with_title("Razer Controller — by AMOx")
        .with_inner_size(LogicalSize::new(1080.0, 790.0))
        .with_min_inner_size(LogicalSize::new(920.0, 680.0))
        .build(&event_loop)
        .expect("Failed to create window");

    // Zero-Resource Background Thread:
    // - When window is VISIBLE: polls live telemetry every 2s.
    // - When window is IN TRAY: 0 telemetry polling (0% CPU/GPU); ONLY lightweight EC fan lock check every 5s if locked!
    {
        let st = Arc::clone(&state);
        let px = proxy.clone();
        thread::spawn(move || {
            let mut tick = 0u64;
            loop {
                let visible = st.window_visible.load(Ordering::Relaxed);
                if visible {
                    collect_and_push_telemetry(&st, &px);
                }

                tick += 1;
                if tick % 2 == 0 {
                    if st.game_booster_enabled.load(Ordering::Relaxed) {
                        let boosted = st.opt.boost_running_games();
                        if boosted > 0 && visible {
                            push_log(&px, format!("Auto-Boosted {} active Call of Duty / MW4 process(es) to HIGH priority.", boosted));
                        }
                    }

                    if st.manual_fan_locked.load(Ordering::Relaxed) {
                        let target = st.locked_fan_rpm.load(Ordering::Relaxed);
                        let gpu_t = if visible {
                            st.last_gpu_temp.lock().map(|g| *g).unwrap_or(0.0)
                        } else {
                            // Only query GPU temp when fan is set low (<4800) to protect hardware
                            if target < 4800 {
                                st.nv.read_live_telemetry().map(|g| g.temp_c).unwrap_or(0.0)
                            } else {
                                0.0
                            }
                        };

                        if gpu_t >= 88.0 && target < 4800 {
                            st.locked_fan_rpm.store(5300, Ordering::Relaxed);
                            let _ = st.ec.set_manual_fan_rpm(5300);
                            if visible {
                                push_log(&px, format!("[THERMAL SAFETY] GPU reached {:.0}°C! Auto-boosted fan to MAX 5300 RPM.", gpu_t));
                            }
                        } else if st.watchdog_enabled.load(Ordering::Relaxed) {
                            let ec = st.ec.get_status();
                            if ec.connected && (!ec.is_manual_fan || ec.fan_rpm.abs_diff(target) >= 200) {
                                if let Ok(msg) = st.ec.set_manual_fan_rpm(target) {
                                    if visible {
                                        push_log(&px, format!("[Watchdog] Re-applied fan lock: {}", msg));
                                    }
                                }
                            }
                        }
                    }
                }

                thread::sleep(Duration::from_millis(if visible { 2200 } else { 5000 }));
            }
        });
    }

    let ipc_state = Arc::clone(&state);
    let ipc_proxy = proxy.clone();

    let mut web_ctx = {
        let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
        let data_dir = std::path::PathBuf::from(base).join("AMOx").join("RazerController").join("WebView2");
        let _ = std::fs::create_dir_all(&data_dir);
        wry::WebContext::new(Some(data_dir))
    };

    let webview = WebViewBuilder::with_web_context(&mut web_ctx)
        .with_html(INDEX_HTML)
        .with_ipc_handler(move |req| {
            let body = req.body().to_string();
            let st = Arc::clone(&ipc_state);
            let px = ipc_proxy.clone();
            thread::spawn(move || {
                let Ok(cmd) = serde_json::from_str::<IpcCommand>(&body) else {
                    return;
                };
                match cmd {
                    IpcCommand::GetTelemetry => collect_and_push_telemetry(&st, &px),
                    IpcCommand::SetFanRpm { rpm } => {
                        st.locked_fan_rpm.store(rpm.clamp(2500, 5300), Ordering::Relaxed);
                        st.manual_fan_locked.store(true, Ordering::Relaxed);
                        match st.ec.set_manual_fan_rpm(rpm) {
                            Ok(m) => push_log(&px, m),
                            Err(e) => push_log(&px, format!("Fan Error: {}", e)),
                        }
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::SetFanAuto => {
                        st.manual_fan_locked.store(false, Ordering::Relaxed);
                        match st.ec.set_auto_fan() {
                            Ok(m) => push_log(&px, m),
                            Err(e) => push_log(&px, format!("Fan Error: {}", e)),
                        }
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::SetWatchdog { enabled } => {
                        st.watchdog_enabled.store(enabled, Ordering::Relaxed);
                        push_log(&px, format!("Anti-Synapse Fan Lock Watchdog: {}", if enabled { "ON" } else { "OFF" }));
                    }
                    IpcCommand::SetGameBooster { enabled } => {
                        st.game_booster_enabled.store(enabled, Ordering::Relaxed);
                        push_log(&px, format!("MW4/Warzone Auto-Booster: {}", if enabled { "ARMED" } else { "OFF" }));
                    }
                    IpcCommand::SetFpsCap { fps } => {
                        match st.nv.set_global_fps_limit(fps) {
                            Ok(m) => push_log(&px, m),
                            Err(e) => push_log(&px, format!("FPS Error: {}", e)),
                        }
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::ApplyMaxPower => {
                        push_log(&px, "Activating Maximum Power suite (NVAPI64 + Windows Kernel)...");
                        match st.nv.apply_max_perf_profile() {
                            Ok(m) => push_log(&px, m),
                            Err(e) => push_log(&px, format!("NVAPI Warning: {}", e)),
                        }
                        for line in st.opt.apply_max_power_tweaks() {
                            push_log(&px, line);
                        }
                        push_log(&px, "⚡ MAXIMUM POWER ACTIVE! Set CPU/GPU to High/Boost in Razer Synapse, then lock Fan Speed here.");
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::RestoreDefaults => {
                        push_log(&px, "Restoring Windows & NVIDIA defaults...");
                        match st.nv.restore_default_profile() {
                            Ok(m) => push_log(&px, m),
                            Err(e) => push_log(&px, format!("NVAPI Warning: {}", e)),
                        }
                        for line in st.opt.restore_default_tweaks() {
                            push_log(&px, line);
                        }
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::TrimRam => {
                        let mb = st.opt.trim_background_ram_mb();
                        push_log(&px, format!("Safe RAM Cleaner: Reclaimed ~{:.0} MB.", mb));
                        collect_and_push_telemetry(&st, &px);
                    }
                    IpcCommand::HideToTray => {
                        let _ = px.send_event(UserEvent::EvalJs("window.__setPaused && window.__setPaused(true);".into()));
                    }
                }
            });
        })
        .build(&window)
        .expect("Failed to initialize WebView2");

    let loop_state = Arc::clone(&state);
    let loop_proxy = proxy.clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::EvalJs(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UserEvent::TrayShow) => {
                loop_state.window_visible.store(true, Ordering::Relaxed);
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                let _ = webview.evaluate_script("window.__setPaused && window.__setPaused(false);");
                let st = Arc::clone(&loop_state);
                let px = loop_proxy.clone();
                thread::spawn(move || collect_and_push_telemetry(&st, &px));
            }
            Event::UserEvent(UserEvent::TrayQuit) => {
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // NEVER close on X — hide to System Tray & pause all 3D rendering for 0% resource usage!
                loop_state.window_visible.store(false, Ordering::Relaxed);
                let _ = webview.evaluate_script("window.__setPaused && window.__setPaused(true);");
                window.set_visible(false);
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(focused),
                ..
            } => {
                // Pause 3D animations whenever window is minimized/unfocused during gaming to consume ZERO FPS!
                if !focused && window.is_minimized() {
                    loop_state.window_visible.store(false, Ordering::Relaxed);
                    let _ = webview.evaluate_script("window.__setPaused && window.__setPaused(true);");
                } else if focused {
                    loop_state.window_visible.store(true, Ordering::Relaxed);
                    let _ = webview.evaluate_script("window.__setPaused && window.__setPaused(false);");
                }
            }
            _ => {}
        }
    });
}
