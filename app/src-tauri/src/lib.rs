pub mod scheduler;

use std::sync::Mutex;
use std::time::Duration;

use agent_gc_core::engine::{Engine, Report};
use agent_gc_core::store::JournalEntry;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_positioner::{Position, WindowExt};

struct AppState {
    /// One engine operation at a time: they share Agent GC's data files.
    engine: Mutex<Engine>,
    report: Mutex<Option<Report>>,
}

impl AppState {
    fn publish(&self, app: &AppHandle, report: Report) -> Report {
        *scheduler::lock(&self.report) = Some(report.clone());
        let _ = app.emit("report-updated", &report);
        report
    }
    fn rescan(&self, app: &AppHandle) -> Report {
        let report = scheduler::lock(&self.engine).scan();
        self.publish(app, report)
    }
}

type CmdResult<T> = Result<T, String>;

#[tauri::command(async)]
fn get_report(app: AppHandle, state: State<AppState>) -> Report {
    let cached = scheduler::lock(&state.report).clone();
    cached.unwrap_or_else(|| state.rescan(&app))
}

#[tauri::command(async)]
fn rescan(app: AppHandle, state: State<AppState>) -> Report {
    state.rescan(&app)
}

#[tauri::command(async)]
fn set_enabled(
    app: AppHandle,
    state: State<AppState>,
    install_id: String,
    source_id: String,
    on: bool,
) -> CmdResult<Report> {
    scheduler::lock(&state.engine)
        .set_enabled(&install_id, &source_id, on)
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.rescan(&app))
}

/// Switch off every source of one installation not used in 30 days.
#[tauri::command(async)]
fn switch_off_unused(
    app: AppHandle,
    state: State<AppState>,
    install_id: String,
) -> CmdResult<Report> {
    let report = get_report(app.clone(), state.clone());
    let ids: Vec<String> = report
        .installs
        .iter()
        .find(|i| i.install.id == install_id)
        .map(|i| {
            i.sources
                .iter()
                .filter(|s| s.idle())
                .map(|s| s.id.clone())
                .collect()
        })
        .unwrap_or_default();
    let done = scheduler::lock(&state.engine).switch_off(&install_id, &ids);
    let report = state.rescan(&app);
    match done.errors.first() {
        None => Ok(report),
        Some(e) => Err(format!("could not switch off {}: {e}", done.errors.len())),
    }
}

#[tauri::command(async)]
fn confirm_auto_clean(app: AppHandle, state: State<AppState>) -> CmdResult<Report> {
    scheduler::lock(&state.engine)
        .confirm_auto_clean()
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.rescan(&app))
}

#[tauri::command(async)]
fn confirm_auto_switch_off(app: AppHandle, state: State<AppState>) -> CmdResult<Report> {
    scheduler::lock(&state.engine)
        .confirm_auto_switch_off()
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.rescan(&app))
}

#[tauri::command(async)]
fn terminate_session(
    app: AppHandle,
    state: State<AppState>,
    pid: u32,
    start_time: u64,
) -> CmdResult<Report> {
    scheduler::lock(&state.engine)
        .terminate_session(pid, start_time)
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.rescan(&app))
}

#[tauri::command(async)]
fn restore(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<Report> {
    scheduler::lock(&state.engine)
        .restore(&id)
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.rescan(&app))
}

#[tauri::command(async)]
fn journal_today(state: State<AppState>) -> Vec<JournalEntry> {
    let since = chrono_midnight();
    scheduler::lock(&state.engine).store.journal_since(since)
}

fn chrono_midnight() -> agent_gc_core::chrono::DateTime<agent_gc_core::chrono::Utc> {
    use agent_gc_core::chrono::{Local, TimeZone, Utc};
    Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|t| Local.from_local_datetime(&t).single())
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

/// Apps started at login get a bare PATH; MCP servers launched through
/// `npx`/`uvx` would then look broken. Borrow the login shell's PATH.
fn import_login_path() {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = std::process::Command::new(shell)
            .args(["-lic", "printf '__AGENTGC__%s__END__' \"$PATH\""])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let _ = tx.send(out);
    });
    if let Ok(Ok(out)) = rx.recv_timeout(Duration::from_secs(5)) {
        if let Some(path) = extract_marked(&String::from_utf8_lossy(&out.stdout)) {
            std::env::set_var("PATH", path);
        }
    }
}

fn extract_marked(output: &str) -> Option<String> {
    let start = output.rfind("__AGENTGC__")? + "__AGENTGC__".len();
    let end = output[start..].find("__END__")? + start;
    let path = &output[start..end];
    (!path.trim().is_empty()).then(|| path.to_string())
}

fn toggle_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
    } else {
        let _ = window.move_window(Position::TrayCenter);
        let _ = window.show();
        let _ = window.set_focus();
        let _ = app.emit("window-shown", ());
    }
}

pub fn run() {
    import_login_path();
    let engine = Engine::system().expect("Agent GC cannot open its data directory");

    tauri::Builder::default()
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(AppState {
            engine: Mutex::new(engine),
            report: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            get_report,
            rescan,
            set_enabled,
            switch_off_unused,
            confirm_auto_clean,
            confirm_auto_switch_off,
            terminate_session,
            restore,
            journal_today
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::Focused(false) = event {
                let _ = window.hide();
            }
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // Launch at login is on by default; afterwards the menu decides.
            let state = app.state::<AppState>();
            {
                let engine = scheduler::lock(&state.engine);
                let mut settings = engine.store.settings();
                // Dev builds must not register themselves as a login item.
                if !settings.autostart_set && !cfg!(debug_assertions) {
                    let _ = app.autolaunch().enable();
                    settings.autostart_set = true;
                    let _ = engine.store.save_settings(&settings);
                }
            }

            let open = MenuItem::with_id(app, "open", "Open", true, None::<&str>)?;
            let rescan = MenuItem::with_id(app, "rescan", "Rescan", true, None::<&str>)?;
            let login = CheckMenuItem::with_id(
                app,
                "login",
                "Launch at login",
                true,
                app.autolaunch().is_enabled().unwrap_or(false),
                None::<&str>,
            )?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &open,
                    &rescan,
                    &login,
                    &PredefinedMenuItem::separator(app)?,
                    &quit,
                ],
            )?;
            let login_item = login.clone();

            TrayIconBuilder::with_id("main")
                .icon_templated(tauri::image::Image::from_bytes(include_bytes!(
                    "../icons/tray-template.png"
                ))?)
                .tooltip("Agent GC")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => toggle_window(app),
                    "rescan" => {
                        let app = app.clone();
                        std::thread::spawn(move || {
                            app.state::<AppState>().rescan(&app);
                        });
                    }
                    "login" => {
                        let auto = app.autolaunch();
                        let on = auto.is_enabled().unwrap_or(false);
                        let _ = if on { auto.disable() } else { auto.enable() };
                        let _ = login_item.set_checked(auto.is_enabled().unwrap_or(!on));
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // For screenshots and debugging: open the window right away.
            if std::env::var_os("AGENT_GC_SHOW").is_some() {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.center();
                    let _ = w.show();
                }
            }

            // Live collector (unless the agent-gc service already collects).
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let state = handle.state::<AppState>();
                scheduler::collect_forever(&state.engine, &|| {
                    scheduler::safe("a scan", || state.rescan(&handle));
                });
            });
            // The report stays fresh even when nothing is collected.
            let handle = app.handle().clone();
            std::thread::spawn(move || loop {
                let state = handle.state::<AppState>();
                scheduler::safe("a scan", || state.rescan(&handle));
                std::thread::sleep(scheduler::SCAN_EVERY);
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Agent GC");
}

#[cfg(test)]
mod tests {
    use super::extract_marked;

    #[test]
    fn login_path_is_taken_between_markers() {
        let noisy = "zsh: some rc noise\n__AGENTGC__/opt/homebrew/bin:/usr/bin__END__";
        assert_eq!(
            extract_marked(noisy).as_deref(),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(extract_marked("no markers"), None);
        assert_eq!(extract_marked("__AGENTGC____END__"), None);
    }
}
