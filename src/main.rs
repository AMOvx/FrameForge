#![windows_subsystem = "windows"]

mod fan;
mod memory;
mod nvapi;
mod razer_ec;
mod settings;
mod sysinfo;
mod system;
mod tweaks;
mod util;

use razer_ec::RazerEc;
use serde_json::{json, Value};
use settings::{CloseAction, FanMode, Settings};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::SysMonitor;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
use tao::window::{Icon as WinIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIco, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../ui/index.html");

#[derive(Debug)]
enum UserEvent {
    Js(String),
    Show,
    Hide,
    Quit,
    Tooltip(String),
}

type Proxy = EventLoopProxy<UserEvent>;

struct GameSession {
    exe: String,
    prev_plan: Option<String>,
    prev_razer_mode: Option<u8>,
}

struct App {
    ec: Option<RazerEc>,
    mon: SysMonitor,
    nv: nvapi::NvApi,
    settings: Mutex<Settings>,
    visible: AtomicBool,
    curve: Mutex<fan::CurveState>,
    game: Mutex<Option<GameSession>>,
    busy: AtomicBool,
    restore_point_done: AtomicBool,
}

impl App {
    fn effective_fan_mode(&self) -> FanMode {
        let s = self.settings.lock().unwrap();
        if s.game.enabled && s.game.fan_curve_in_game && self.game.lock().unwrap().is_some() {
            FanMode::Curve
        } else {
            s.fan.mode.clone()
        }
    }
}

fn emit(px: &Proxy, event: &str, payload: Value) {
    let js = format!("window.ff && window.ff.on({}, {});", json!(event), payload);
    let _ = px.send_event(UserEvent::Js(js));
}

fn log(px: &Proxy, msg: impl Into<String>) {
    let m = msg.into();
    util::log_file(&m);
    emit(px, "log", json!({ "t": util::clock(), "msg": m }));
}

// ---------------------------------------------------------- single instance --

fn single_instance() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::{CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let name = util::wide("Local\\FrameForge.Instance");
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let ev = util::wide("Local\\FrameForge.Show");
            let e = OpenEventW(EVENT_MODIFY_STATE, 0, ev.as_ptr());
            if !e.is_null() {
                SetEvent(e);
            }
            return false;
        }
        // Intentionally leak the mutex handle for the process lifetime.
    }
    true
}

fn listen_for_second_instance(px: Proxy) {
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    thread::spawn(move || unsafe {
        let ev = util::wide("Local\\FrameForge.Show");
        let h = CreateEventW(std::ptr::null(), 0, 0, ev.as_ptr());
        if h.is_null() {
            return;
        }
        loop {
            if WaitForSingleObject(h, INFINITE) == 0 {
                let _ = px.send_event(UserEvent::Show);
            }
        }
    });
}

fn is_admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

fn open_external(target: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let op = util::wide("open");
    let t = util::wide(target);
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), t.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}

// ------------------------------------------------------------- background --

fn telemetry(app: &App) -> Value {
    let snap = app.mon.snapshot();
    let ec = app.ec.as_ref().map(|e| e.status());
    let mem = memory::standby_and_free_mb();
    let game = app.game.lock().unwrap().as_ref().map(|g| g.exe.clone());
    json!({
        "sys": snap,
        "ec": ec,
        "standby_mb": mem.map(|m| m.0),
        "free_mb": mem.map(|m| m.1),
        "fan_mode": app.effective_fan_mode(),
        "fan_target": app.curve.lock().unwrap().applied_rpm,
        "game": game,
    })
}

fn apply_fan_mode(app: &App, px: &Proxy) {
    let Some(ec) = &app.ec else { return };
    let mode = app.effective_fan_mode();
    app.curve.lock().unwrap().reset();
    let fixed = app.settings.lock().unwrap().fan.fixed_rpm;
    match mode {
        FanMode::Auto => match ec.set_fan_auto() {
            Ok(_) => log(px, "Fans: handed back to the laptop's automatic curve"),
            Err(e) => log(px, format!("Fans: {e}")),
        },
        FanMode::Fixed => match ec.set_fan_rpm(fixed) {
            Ok(r) => {
                app.curve.lock().unwrap().applied_rpm = r;
                log(px, format!("Fans: both fans locked to {r} RPM"))
            }
            Err(e) => log(px, format!("Fans: {e}")),
        },
        FanMode::Curve => log(px, "Fans: custom curve active"),
    }
}

fn fan_tick(app: &App, px: &Proxy, check_ec: bool) {
    let Some(ec) = &app.ec else { return };
    let mode = app.effective_fan_mode();
    if mode == FanMode::Auto {
        return;
    }
    let (fs, max_rpm) = {
        let s = app.settings.lock().unwrap();
        (s.fan.clone(), ec.model().map(|m| m.max_rpm).unwrap_or(5000))
    };
    let gpu_t = app.mon.gpu().map(|g| g.temp_c).unwrap_or(0);
    let (cpu, _) = app.mon.cpu_load();

    let want = match mode {
        FanMode::Curve => app.curve.lock().unwrap().next(&fs, gpu_t, cpu, max_rpm),
        FanMode::Fixed if gpu_t >= fs.safety_temp_c => {
            let mut c = app.curve.lock().unwrap();
            if c.applied_rpm != max_rpm {
                c.applied_rpm = max_rpm;
                log(px, format!("Thermal guard: GPU at {gpu_t}°C, fans to maximum"));
                Some(max_rpm)
            } else {
                None
            }
        }
        _ => None,
    };
    if let Some(rpm) = want {
        if let Err(e) = ec.set_fan_rpm(rpm) {
            log(px, format!("Fans: {e}"));
        }
        return;
    }
    if check_ec && fs.enforce {
        let target = app.curve.lock().unwrap().applied_rpm;
        let target = if target == 0 && mode == FanMode::Fixed { fs.fixed_rpm } else { target };
        if target == 0 {
            return;
        }
        let st = ec.status();
        if st.connected && (!st.fan_manual || st.fan1_rpm.abs_diff(target) > 300 || st.fan2_rpm.abs_diff(target) > 300) {
            if ec.set_fan_rpm(target).is_ok() {
                log(px, format!("Fans: re-applied {target} RPM (another app or the firmware changed it)"));
            }
        }
    }
}

fn game_tick(app: &App, px: &Proxy) {
    let gp = app.settings.lock().unwrap().game.clone();
    if !gp.enabled {
        return;
    }
    let procs = sysinfo::process_names();
    let running = system::game_running(&gp.games, &procs);
    let mut cur = app.game.lock().unwrap();
    match (&*cur, running) {
        (None, Some(exe)) => {
            let prev_plan = if !gp.game_power_plan.is_empty() { system::active_plan() } else { None };
            if !gp.game_power_plan.is_empty() {
                let _ = system::set_plan(&gp.game_power_plan);
            }
            let mut prev_mode = None;
            if let (Some(ec), Some(mode)) = (&app.ec, gp.razer_power_mode) {
                let st = ec.status();
                if st.connected && st.power_mode != mode {
                    prev_mode = Some(st.power_mode);
                    let _ = ec.set_power_mode(mode);
                }
            }
            if gp.purge_standby_on_launch {
                let _ = memory::purge_standby();
            }
            log(px, format!("Game profile ON: {exe} detected"));
            *cur = Some(GameSession { exe, prev_plan, prev_razer_mode: prev_mode });
            drop(cur);
            if gp.fan_curve_in_game {
                apply_fan_mode(app, px);
            }
        }
        (Some(sess), None) => {
            if let Some(p) = &sess.prev_plan {
                let _ = system::set_plan(p);
            }
            if let (Some(ec), Some(m)) = (&app.ec, sess.prev_razer_mode) {
                let _ = ec.set_power_mode(m);
            }
            log(px, format!("Game profile OFF: {} closed, settings restored", sess.exe));
            *cur = None;
            drop(cur);
            if gp.fan_curve_in_game {
                apply_fan_mode(app, px);
            }
        }
        _ => {}
    }
}

fn spawn_background(app: Arc<App>, px: Proxy) {
    thread::spawn(move || {
        let mut tick: u64 = 0;
        let mut last_purge = Instant::now() - Duration::from_secs(600);
        loop {
            let visible = app.visible.load(Ordering::Relaxed);
            if visible {
                emit(&px, "telemetry", telemetry(&app));
            }
            fan_tick(&app, &px, tick % 3 == 0);
            if tick % 2 == 0 {
                game_tick(&app, &px);
            }
            if tick % 4 == 0 {
                let ms = app.settings.lock().unwrap().memory.clone();
                if ms.auto_purge && last_purge.elapsed().as_secs() > 60 {
                    let (_, _, avail) = SysMonitor::memory();
                    let free = memory::standby_and_free_mb().map(|m| m.1).unwrap_or(avail);
                    if free < ms.threshold_mb as u64 {
                        if let Ok(mb) = memory::purge_standby() {
                            log(&px, format!("Memory: free RAM was low, released {mb} MB of standby cache"));
                        }
                        last_purge = Instant::now();
                    }
                }
            }
            if tick % 10 == 0 {
                if let Some(g) = app.mon.gpu() {
                    let _ = px.send_event(UserEvent::Tooltip(format!("FrameForge — GPU {}°C", g.temp_c)));
                }
            }
            tick += 1;
            thread::sleep(Duration::from_millis(if visible { 1500 } else { 3000 }));
        }
    });
}

// ------------------------------------------------------------------- IPC ----

fn tweak_progress(px: &Proxy) -> impl Fn(String) + '_ {
    move |m: String| log(px, m)
}

fn handle(app: &Arc<App>, px: &Proxy, msg: &Value) -> Result<Value, String> {
    let cmd = msg["cmd"].as_str().unwrap_or("");
    let ec = app.ec.as_ref();
    let save = |f: &dyn Fn(&mut Settings)| {
        let mut s = app.settings.lock().unwrap();
        f(&mut s);
        s.save();
        s.clone()
    };

    match cmd {
        "init" => {
            let s = app.settings.lock().unwrap().clone();
            Ok(json!({
                "version": util::APP_VERSION,
                "settings": s,
                "razer": ec.and_then(|e| e.model()),
                "nvidia": app.nv.available() || app.mon.has_nvidia(),
                "fps_limit": app.nv.fps_limit(),
                "admin": is_admin(),
                "autostart": system::autostart_enabled(),
                "kb": ec.and_then(|e| e.keyboard_brightness()),
                "battery_care": ec.and_then(|e| e.battery_care()),
            }))
        }
        "telemetry" => Ok(telemetry(app)),
        "tweaks" => {
            if msg["scan"].as_bool().unwrap_or(false) {
                tweaks::refresh_appx();
            }
            Ok(json!(tweaks::list()))
        }
        "tweak_apply" => {
            if app.busy.swap(true, Ordering::SeqCst) {
                return Err("Another operation is still running".into());
            }
            let ids: Vec<String> = serde_json::from_value(msg["ids"].clone()).unwrap_or_default();
            let want_rp = app.settings.lock().unwrap().create_restore_point;
            if want_rp && !app.restore_point_done.load(Ordering::Relaxed) {
                log(px, "Creating a System Restore point first (this can take a minute)…");
                match tweaks::create_restore_point() {
                    Ok(_) => {
                        app.restore_point_done.store(true, Ordering::Relaxed);
                        log(px, "Restore point created")
                    }
                    Err(e) => log(px, format!("Restore point skipped: {e}")),
                }
            }
            let cat = tweaks::catalog();
            let mut failed = 0;
            for id in &ids {
                let title = cat.iter().find(|t| t.id == id).map(|t| t.title).unwrap_or(id);
                log(px, format!("Applying: {title}"));
                if let Err(e) = tweaks::apply(id, &tweak_progress(px)) {
                    failed += 1;
                    log(px, format!("  ⚠ {e}"));
                }
            }
            if ids.iter().any(|i| i.starts_with("debloat.")) {
                tweaks::refresh_appx();
            }
            app.busy.store(false, Ordering::SeqCst);
            log(px, format!("Done: {} applied, {} with errors", ids.len() - failed, failed));
            Ok(json!(tweaks::list()))
        }
        "tweak_undo" => {
            if app.busy.swap(true, Ordering::SeqCst) {
                return Err("Another operation is still running".into());
            }
            let id = msg["id"].as_str().unwrap_or("").to_string();
            log(px, format!("Undoing: {id}"));
            let r = tweaks::undo(&id, &tweak_progress(px));
            if id.starts_with("debloat.") {
                tweaks::refresh_appx();
            }
            app.busy.store(false, Ordering::SeqCst);
            match r {
                Ok(_) => log(px, "Undo complete"),
                Err(e) => log(px, format!("  ⚠ {e}")),
            }
            Ok(json!(tweaks::list()))
        }
        "revert_all" => {
            let ids = tweaks::applied_ids();
            log(px, format!("Reverting {} tweak(s)…", ids.len()));
            for id in ids {
                let _ = tweaks::undo(&id, &tweak_progress(px));
            }
            log(px, "Everything FrameForge changed has been reverted.");
            Ok(json!(tweaks::list()))
        }
        "purge_standby" => {
            let mb = memory::purge_standby()?;
            log(px, format!("Memory: released {mb} MB of standby cache to free RAM"));
            Ok(json!(mb))
        }
        "fan_set" => {
            let fs: settings::FanSettings = serde_json::from_value(msg["fan"].clone()).map_err(|e| e.to_string())?;
            save(&|s| s.fan = fs.clone());
            apply_fan_mode(app, px);
            Ok(json!(true))
        }
        "razer_power" => {
            let ec = ec.ok_or("No Razer Blade detected")?;
            let mode = msg["mode"].as_u64().unwrap_or(0) as u8;
            ec.set_power_mode(mode)?;
            save(&|s| s.razer_power_mode = Some(mode));
            log(px, format!("Performance mode: {}", razer_ec::mode_name(mode)));
            Ok(json!(ec.status()))
        }
        "razer_boost" => {
            let ec = ec.ok_or("No Razer Blade detected")?;
            let (c, g) = ec.set_boost(msg["cpu"].as_u64().unwrap_or(2) as u8, msg["gpu"].as_u64().unwrap_or(2) as u8)?;
            save(&|s| {
                s.cpu_boost = c;
                s.gpu_boost = g;
                s.razer_power_mode = Some(razer_ec::MODE_CUSTOM);
            });
            let names = ["Low", "Medium", "High", "Boost"];
            log(px, format!("Custom mode: CPU {} / GPU {}", names[c as usize], names[g as usize]));
            Ok(json!(ec.status()))
        }
        "kb_brightness" => {
            let ec = ec.ok_or("No Razer Blade detected")?;
            ec.set_keyboard_brightness(msg["v"].as_u64().unwrap_or(128).min(255) as u8)?;
            Ok(json!(true))
        }
        "battery_care" => {
            let ec = ec.ok_or("No Razer Blade detected")?;
            let on = msg["on"].as_bool().unwrap_or(false);
            ec.set_battery_care(on)?;
            log(px, format!("Battery Health Optimizer: {}", if on { "ON (charges to ~80%)" } else { "OFF" }));
            Ok(json!(on))
        }
        "nv_fps" => {
            let v = app.nv.set_fps_limit(msg["fps"].as_u64().unwrap_or(0) as u32)?;
            log(px, if v == 0 { "NVIDIA frame limiter: off".to_string() } else { format!("NVIDIA frame limiter: {v} FPS (all games)") });
            Ok(json!(v))
        }
        "plans" => Ok(json!(system::power_plans())),
        "plan_set" => {
            system::set_plan(msg["guid"].as_str().unwrap_or(""))?;
            Ok(json!(system::power_plans()))
        }
        "plan_add_ultimate" => {
            let g = system::add_ultimate_plan()?;
            log(px, "Ultimate Performance plan is available");
            Ok(json!({ "guid": g, "plans": system::power_plans() }))
        }
        "game_set" => {
            let gp: settings::GameProfile = serde_json::from_value(msg["game"].clone()).map_err(|e| e.to_string())?;
            save(&|s| s.game = gp.clone());
            log(px, if gp.enabled { "Game profile armed" } else { "Game profile disabled" });
            Ok(json!(true))
        }
        "memory_set" => {
            let m: settings::MemorySettings = serde_json::from_value(msg["memory"].clone()).map_err(|e| e.to_string())?;
            save(&|s| s.memory = m.clone());
            Ok(json!(true))
        }
        "settings_set" => {
            let v = &msg["settings"];
            if let Some(b) = v["start_with_windows"].as_bool() {
                system::set_autostart(b)?;
            }
            let s = save(&|s| {
                if let Ok(c) = serde_json::from_value::<CloseAction>(v["close_action"].clone()) {
                    s.close_action = c;
                }
                if let Some(b) = v["start_with_windows"].as_bool() {
                    s.start_with_windows = b;
                }
                if let Some(b) = v["start_minimized"].as_bool() {
                    s.start_minimized = b;
                }
                if let Some(b) = v["create_restore_point"].as_bool() {
                    s.create_restore_point = b;
                }
                if let Some(t) = v["theme"].as_str() {
                    s.theme = t.to_string();
                }
                if let Some(b) = v["first_run_done"].as_bool() {
                    s.first_run_done = b;
                }
            });
            Ok(json!(s))
        }
        "cod_list" => Ok(json!(system::cod_configs())),
        "cod_apply" => {
            let keys: Vec<String> = serde_json::from_value(msg["keys"].clone()).unwrap_or_default();
            let n = system::cod_apply(msg["path"].as_str().unwrap_or(""), &keys)?;
            log(px, format!("Call of Duty: {n} setting(s) changed, backup saved"));
            Ok(json!(system::cod_configs()))
        }
        "cod_restore" => {
            system::cod_restore(msg["path"].as_str().unwrap_or(""), msg["backup"].as_str().unwrap_or(""))?;
            log(px, "Call of Duty: config restored from backup");
            Ok(json!(system::cod_configs()))
        }
        "open" => {
            let what = msg["what"].as_str().unwrap_or("");
            match what {
                "logs" => open_external(&util::logs_dir().to_string_lossy()),
                "github" => open_external("https://github.com/AMOvx/FrameForge"),
                "restore" => open_external("rstrui.exe"),
                "throttlestop" => open_external("https://www.techpowerup.com/download/techpowerup-throttlestop/"),
                "afterburner" => open_external("https://www.msi.com/Landing/afterburner/graphics-cards"),
                _ => return Err("unknown target".into()),
            }
            Ok(json!(true))
        }
        "close_choice" => {
            let to_tray = msg["action"].as_str() == Some("tray");
            if msg["remember"].as_bool().unwrap_or(false) {
                save(&|s| s.close_action = if to_tray { CloseAction::Tray } else { CloseAction::Quit });
            }
            let _ = px.send_event(if to_tray { UserEvent::Hide } else { UserEvent::Quit });
            Ok(json!(true))
        }
        "hide" => {
            let _ = px.send_event(UserEvent::Hide);
            Ok(json!(true))
        }
        _ => Err(format!("unknown command {cmd}")),
    }
}

// ------------------------------------------------------------------ main ----

fn shutdown(app: &App) {
    if let Some(ec) = &app.ec {
        if app.settings.lock().map(|s| s.fan.mode != FanMode::Auto).unwrap_or(false) || app.game.lock().map(|g| g.is_some()).unwrap_or(false) {
            let _ = ec.set_fan_auto();
        }
    }
    if let Some(sess) = app.game.lock().ok().and_then(|mut g| g.take()) {
        if let Some(p) = sess.prev_plan {
            let _ = system::set_plan(&p);
        }
    }
    util::log_file("FrameForge exited");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::panic::set_hook(Box::new(|info| util::log_file(&format!("PANIC: {info}"))));

    if args.iter().any(|a| a == "--revert-all") {
        for id in tweaks::applied_ids() {
            let _ = tweaks::undo(&id, &|_| {});
        }
        let _ = system::set_autostart(false);
        if let Some(ec) = Some(RazerEc::new()) {
            let _ = ec.set_fan_auto();
        }
        return;
    }
    if !single_instance() {
        return;
    }
    util::log_file(&format!("FrameForge {} starting", util::APP_VERSION));

    let settings = Settings::load();
    let start_hidden = args.iter().any(|a| a == "--minimized") && settings.start_minimized;
    let ec = RazerEc::new();
    let ec = if ec.model().is_some() { Some(ec) } else { None };

    let app = Arc::new(App {
        ec,
        mon: SysMonitor::new(),
        nv: nvapi::NvApi::new(),
        settings: Mutex::new(settings),
        visible: AtomicBool::new(!start_hidden),
        curve: Mutex::new(fan::CurveState::default()),
        game: Mutex::new(None),
        busy: AtomicBool::new(false),
        restore_point_done: AtomicBool::new(false),
    });

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    listen_for_second_instance(proxy.clone());

    // ---- tray
    let menu = Menu::new();
    let m_open = MenuItem::new("Open FrameForge", true, None);
    let m_auto = MenuItem::new("Fans: automatic", app.ec.is_some(), None);
    let m_curve = MenuItem::new("Fans: custom curve", app.ec.is_some(), None);
    let m_max = MenuItem::new("Fans: maximum", app.ec.is_some(), None);
    let m_quit = MenuItem::new("Quit FrameForge", true, None);
    let _ = menu.append_items(&[&m_open, &PredefinedMenuItem::separator(), &m_auto, &m_curve, &m_max, &PredefinedMenuItem::separator(), &m_quit]);
    let ids = (m_open.id().clone(), m_auto.id().clone(), m_curve.id().clone(), m_max.id().clone(), m_quit.id().clone());

    let mut tb = TrayIconBuilder::new().with_menu(Box::new(menu)).with_menu_on_left_click(false).with_tooltip("FrameForge");
    if let Ok(i) = TrayIco::from_resource(1, None) {
        tb = tb.with_icon(i);
    }
    let tray = tb.build().ok();

    {
        let px = proxy.clone();
        let app = Arc::clone(&app);
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            let (open, auto, curve, max, quit) = &ids;
            let set_mode = |m: FanMode, rpm: Option<u32>| {
                {
                    let mut s = app.settings.lock().unwrap();
                    s.fan.mode = m;
                    if let Some(r) = rpm {
                        s.fan.fixed_rpm = r;
                    }
                    s.save();
                }
                let (a, p) = (Arc::clone(&app), px.clone());
                thread::spawn(move || apply_fan_mode(&a, &p));
            };
            if e.id == *open {
                let _ = px.send_event(UserEvent::Show);
            } else if e.id == *quit {
                let _ = px.send_event(UserEvent::Quit);
            } else if e.id == *auto {
                set_mode(FanMode::Auto, None);
            } else if e.id == *curve {
                set_mode(FanMode::Curve, None);
            } else if e.id == *max {
                let max = app.ec.as_ref().and_then(|e| e.model()).map(|m| m.max_rpm).unwrap_or(5000);
                set_mode(FanMode::Fixed, Some(max));
            }
        }));
    }
    {
        let px = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                let _ = px.send_event(UserEvent::Show);
            }
        }));
    }

    // ---- window (icon from the exe's own resource → no more white icon)
    let icon_big = WinIcon::from_resource(1, None).ok();
    let window = WindowBuilder::new()
        .with_title("FrameForge")
        .with_inner_size(LogicalSize::new(1180.0, 780.0))
        .with_min_inner_size(LogicalSize::new(940.0, 620.0))
        .with_visible(!start_hidden)
        .with_window_icon(icon_big.clone())
        .with_taskbar_icon(icon_big)
        .build(&event_loop)
        .expect("window");

    let mut ctx = wry::WebContext::new(Some(util::data_dir().join("WebView2")));
    let ipc_app = Arc::clone(&app);
    let ipc_px = proxy.clone();
    let webview = WebViewBuilder::with_web_context(&mut ctx)
        .with_html(INDEX_HTML)
        .with_background_color((13, 15, 20, 255))
        .with_ipc_handler(move |req| {
            let body = req.body().to_string();
            let app = Arc::clone(&ipc_app);
            let px = ipc_px.clone();
            thread::spawn(move || {
                let Ok(msg) = serde_json::from_str::<Value>(&body) else { return };
                let id = msg["id"].clone();
                let reply = match handle(&app, &px, &msg) {
                    Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                    Err(e) => json!({ "id": id, "ok": false, "error": e }),
                };
                emit(&px, "reply", reply);
            });
        })
        .build(&window)
        .expect("WebView2 runtime is required");

    // Restore saved state on start.
    {
        let (a, p) = (Arc::clone(&app), proxy.clone());
        thread::spawn(move || {
            let (mode, pm) = {
                let s = a.settings.lock().unwrap();
                (s.fan.mode.clone(), s.razer_power_mode)
            };
            if let (Some(ec), Some(m)) = (&a.ec, pm) {
                let _ = ec.set_power_mode(m);
            }
            if mode != FanMode::Auto {
                apply_fan_mode(&a, &p);
            }
        });
    }
    spawn_background(Arc::clone(&app), proxy.clone());

    let la = Arc::clone(&app);
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let set_visible = |v: bool| {
            la.visible.store(v, Ordering::Relaxed);
            let _ = webview.evaluate_script(&format!("window.ff && window.ff.on('visible', {v});"));
        };
        match event {
            Event::UserEvent(UserEvent::Js(s)) => {
                let _ = webview.evaluate_script(&s);
            }
            Event::UserEvent(UserEvent::Show) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                set_visible(true);
            }
            Event::UserEvent(UserEvent::Hide) => {
                window.set_visible(false);
                set_visible(false);
            }
            Event::UserEvent(UserEvent::Tooltip(t)) => {
                if let Some(tr) = &tray {
                    let _ = tr.set_tooltip(Some(t));
                }
            }
            Event::UserEvent(UserEvent::Quit) => {
                shutdown(&la);
                *flow = ControlFlow::Exit;
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                let action = la.settings.lock().unwrap().close_action.clone();
                match action {
                    CloseAction::Tray => {
                        window.set_visible(false);
                        set_visible(false);
                    }
                    CloseAction::Quit => {
                        shutdown(&la);
                        *flow = ControlFlow::Exit;
                    }
                    CloseAction::Ask => {
                        let _ = webview.evaluate_script("window.ff && window.ff.on('close_prompt', null);");
                    }
                }
            }
            Event::WindowEvent { event: WindowEvent::Resized(sz), .. } => {
                // Minimised windows report 0×0: stop telemetry/animations until restored.
                set_visible(sz.width > 0 && sz.height > 0);
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod diag {
    /// Read-only hardware/state report: `FF_NO_MANIFEST=1 cargo test diag -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn diag() {
        crate::tweaks::refresh_appx();
        for t in crate::tweaks::list() {
            println!("{:<26} {:<12} {}", t.id, t.status, t.title);
        }
        let ec = crate::razer_ec::RazerEc::new();
        println!("model: {:?}", ec.model());
        println!("ec: {:?}", ec.status());
        println!("kb: {:?} battery_care: {:?}", ec.keyboard_brightness(), ec.battery_care());
        let m = crate::sysinfo::SysMonitor::new();
        std::thread::sleep(std::time::Duration::from_millis(800));
        println!("sys: {:?}", m.snapshot());
        println!("standby/free: {:?}", crate::memory::standby_and_free_mb());
        println!("nv fps limit: {}", crate::nvapi::NvApi::new().fps_limit());
        for c in crate::system::cod_configs() {
            println!("cod {} {} changes: {:?}", c.game, c.gpu, c.changes.iter().map(|x| format!("{}:{}->{}", x.key, x.current, x.target)).collect::<Vec<_>>());
        }
        println!("plans: {:?}", crate::system::power_plans());
    }
}
