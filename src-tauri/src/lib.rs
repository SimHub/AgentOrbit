mod tray_icons;

use agentorbit_core::{
    budget_quip, default_config_path, discover_default_agents, estimate_cost,
    evaluate_daily_budget, evaluate_session_budget, load_config_from, now_epoch_secs,
    save_config_to, scan_agents_with_config, snap_to_grid, watch_paths_for, AgentRunState,
    AgentSnapshot, BudgetSeverity, DiscoveredAgents, OrbitConfig, OrbitWatcher,
    SessionBudgetStatus, TaskStepStatus,
};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tray_icons::{render_status_icons, summarize_tray_badges, TrayTaskBadge};

const TRAY_ID: &str = "agentorbit-tray";
const RECENTLY_DONE_WINDOW_SECS: i64 = 300;
const WATCHER_DEBOUNCE: Duration = Duration::from_millis(1000);
const ACTIVE_FALLBACK_POLL: Duration = Duration::from_secs(4);
const IDLE_FALLBACK_POLL: Duration = Duration::from_secs(15);

static ACTIVE_SINCE: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
static RECENTLY_DONE: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
static SCAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static LAST_TRAY_TITLE: OnceLock<Mutex<String>> = OnceLock::new();
static LAST_TRAY_ICON_KEY: OnceLock<Mutex<String>> = OnceLock::new();
static LAST_TRAY_TOOLTIP: OnceLock<Mutex<String>> = OnceLock::new();
static LAST_TRAY_MENU_KEY: OnceLock<Mutex<String>> = OnceLock::new();
static TRAY_TASK_PATHS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn active_since_map() -> &'static Mutex<HashMap<String, i64>> {
    ACTIVE_SINCE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn recently_done_map() -> &'static Mutex<HashMap<String, i64>> {
    RECENTLY_DONE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tray_task_paths_map() -> &'static Mutex<HashMap<String, String>> {
    TRAY_TASK_PATHS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_recently_done(snap: &AgentSnapshot, now: i64) -> bool {
    if snap.state.is_active_or_waiting() {
        return false;
    }
    if let Ok(map) = recently_done_map().lock() {
        if map
            .get(&snap.id())
            .is_some_and(|ts| now - *ts <= RECENTLY_DONE_WINDOW_SECS)
        {
            return true;
        }
    }
    let all_done = !snap.task_steps.is_empty()
        && snap
            .task_steps
            .iter()
            .all(|st| matches!(st.status, TaskStepStatus::Done | TaskStepStatus::Skipped));
    all_done
        && snap
            .last_updated_epoch
            .is_some_and(|ts| now - ts <= RECENTLY_DONE_WINDOW_SECS)
}

fn resolve_is_de(config: &OrbitConfig) -> bool {
    match config.lang.as_str() {
        "en" => false,
        "de" => true,
        _ => std::env::var("LANG")
            .map(|l| l.to_lowercase().starts_with("de"))
            .unwrap_or(true),
    }
}

fn format_compact_duration(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    }
}

struct InFlightGuard;

impl InFlightGuard {
    fn try_acquire() -> Option<Self> {
        SCAN_IN_FLIGHT
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        SCAN_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EnrichedSnapshot {
    pub snapshot: AgentSnapshot,
    pub cost_display: Option<String>,
    pub cost_usd: Option<f64>,
    pub session_budget: Option<SessionBudgetStatus>,
}

fn collect_enriched() -> (OrbitConfig, Vec<std::path::PathBuf>, Vec<EnrichedSnapshot>) {
    let config = load_config_from(&default_config_path());
    let (discovered, mut snapshots) = scan_agents_with_config(&config, 8);
    let paths = watch_paths_for(&discovered);
    let now = now_epoch_secs();

    if let Ok(mut map) = active_since_map().lock() {
        for snap in &mut snapshots {
            let id = snap.id();
            if snap.state.is_active_or_waiting() {
                let started = *map
                    .entry(id)
                    .or_insert_with(|| snap.active_since_epoch.unwrap_or(now));
                snap.active_since_epoch = Some(started);
            } else {
                map.remove(&id);
                snap.active_since_epoch = None;
            }
        }
    }

    let enriched = snapshots
        .into_iter()
        .map(|snapshot| {
            let est = estimate_cost(&snapshot.usage, &snapshot.model_name);
            let cost_usd = est.as_ref().map(|c| c.amount_usd);
            let cost_display = if config.show_cost_estimate {
                est.map(|c| c.formatted())
            } else {
                None
            };
            let session_budget = evaluate_session_budget(&snapshot, &config, now);
            EnrichedSnapshot {
                snapshot,
                cost_display,
                cost_usd,
                session_budget,
            }
        })
        .collect();
    (config, paths, enriched)
}

#[tauri::command]
fn get_app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
fn get_config() -> OrbitConfig {
    load_config_from(&default_config_path())
}

#[tauri::command]
fn get_discovered_agents() -> DiscoveredAgents {
    discover_default_agents()
}

#[tauri::command]
fn save_config(app: AppHandle, config: OrbitConfig) -> Result<(), String> {
    save_config_to(&default_config_path(), &config).map_err(|e| e.to_string())?;
    let _ = sync_autostart(config.launch_at_login);
    sync_shortcuts(&app, &config);

    let (cfg, _, items) = collect_enriched();
    update_tray_badge(&app, &cfg, &items);
    let _ = app.emit("agentorbit://snapshots", &items);
    Ok(())
}

#[tauri::command]
fn scan_sessions() -> Vec<EnrichedSnapshot> {
    let (_, _, enriched) = collect_enriched();
    enriched
}

#[tauri::command]
fn resize_hud(app: AppHandle, width: f64, height: f64) {
    if let Some(win) = app.get_webview_window("hud") {
        let w = width.clamp(240.0, 1280.0);
        let h = height.clamp(110.0, 920.0);
        let _ = win.set_size(LogicalSize::new(w, h));
    }
}

#[tauri::command]
fn snap_hud_to_grid(app: AppHandle) {
    let config = load_config_from(&default_config_path());
    if !config.snap_grid_enabled {
        return;
    }
    let Some(win) = app.get_webview_window("hud") else {
        return;
    };
    let (Ok(pos), Ok(size), Ok(Some(monitor))) =
        (win.outer_position(), win.outer_size(), win.current_monitor())
    else {
        return;
    };
    let m_pos = monitor.position();
    let m_size = monitor.size();
    let scale = monitor.scale_factor();
    let grid = (24.0 * scale).round() as i32;
    let margin = (12.0 * scale).round() as i32;

    let (nx, ny) = snap_to_grid(
        pos.x,
        pos.y,
        size.width as i32,
        size.height as i32,
        m_pos.x,
        m_pos.y,
        m_size.width as i32,
        m_size.height as i32,
        grid,
        margin,
    );
    let _ = win.set_position(PhysicalPosition::new(nx, ny));
}

#[tauri::command]
fn set_hud_visible(app: AppHandle, visible: bool) {
    if let Some(win) = app.get_webview_window("hud") {
        if visible {
            let _ = win.show();
            let _ = win.set_focus();
            let (cfg, _, items) = collect_enriched();
            update_tray_badge(&app, &cfg, &items);
            let _ = app.emit("agentorbit://snapshots", &items);
        } else {
            let _ = win.hide();
        }
    }
}

#[tauri::command]
fn toggle_hud_visibility(app: AppHandle) {
    if let Some(win) = app.get_webview_window("hud") {
        let currently_visible = win.is_visible().unwrap_or(false);
        set_hud_visible(app, !currently_visible);
    }
}

#[tauri::command]
fn open_project(path: String, target: Option<String>) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Empty project path".to_string());
    }
    let config = load_config_from(&default_config_path());
    let editor = target
        .unwrap_or(config.preferred_launcher)
        .trim()
        .to_lowercase();

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        match editor.as_str() {
            "vscode" | "code" => {
                cmd.args(["-a", "Visual Studio Code", &path]);
            }
            "cursor" => {
                cmd.args(["-a", "Cursor", &path]);
            }
            "antigravity" => {
                cmd.args(["-a", "Antigravity", &path]);
            }
            "terminal" => {
                cmd.args(["-a", "Terminal", &path]);
            }
            "finder" => {
                cmd.args(["-a", "Finder", &path]);
            }
            _ => {
                cmd.arg(&path);
            }
        }
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        let bin = match editor.as_str() {
            "vscode" | "code" => "code",
            "cursor" => "cursor",
            _ => "xdg-open",
        };
        Command::new(bin)
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        match editor.as_str() {
            "vscode" | "code" => {
                Command::new("code")
                    .arg(&path)
                    .spawn()
                    .map_err(|e| e.to_string())?;
            }
            "cursor" => {
                Command::new("cursor")
                    .arg(&path)
                    .spawn()
                    .map_err(|e| e.to_string())?;
            }
            _ => {
                Command::new("cmd")
                    .args(["/C", "start", "", &path])
                    .spawn()
                    .map_err(|e| e.to_string())?;
            }
        }
        return Ok(());
    }

    #[allow(unreachable_code)]
    Ok(())
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") {
        return Err("Only https:// URLs are allowed".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

fn parse_shortcut(spec: &str) -> Option<Shortcut> {
    // Strip optional `|<DisplayLabel>` suffix used to preserve active keyboard layout labels (e.g. QWERTZ Y/Z)
    let raw_spec = spec.split('|').next().unwrap_or(spec);
    let trimmed = raw_spec.trim().to_lowercase();
    if trimmed.is_empty() || trimmed == "off" {
        return None;
    }

    let mut mods = Modifiers::empty();
    let mut key_code: Option<Code> = None;

    for token in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match token {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "alt" | "opt" | "option" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "cmd" | "meta" | "super" => mods |= Modifiers::SUPER,
            other => {
                let normalized = other
                    .strip_prefix("key")
                    .or_else(|| other.strip_prefix("digit"))
                    .unwrap_or(other);
                key_code = parse_key_code(normalized);
            }
        }
    }

    let code = key_code?;
    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Some(Shortcut::new(opt_mods, code))
}

fn parse_key_code(key: &str) -> Option<Code> {
    match key {
        "space" => Some(Code::Space),
        "a" => Some(Code::KeyA),
        "b" => Some(Code::KeyB),
        "c" => Some(Code::KeyC),
        "d" => Some(Code::KeyD),
        "e" => Some(Code::KeyE),
        "f" => Some(Code::KeyF),
        "g" => Some(Code::KeyG),
        "h" => Some(Code::KeyH),
        "i" => Some(Code::KeyI),
        "j" => Some(Code::KeyJ),
        "k" => Some(Code::KeyK),
        "l" => Some(Code::KeyL),
        "m" => Some(Code::KeyM),
        "n" => Some(Code::KeyN),
        "o" => Some(Code::KeyO),
        "p" => Some(Code::KeyP),
        "q" => Some(Code::KeyQ),
        "r" => Some(Code::KeyR),
        "s" => Some(Code::KeyS),
        "t" => Some(Code::KeyT),
        "u" => Some(Code::KeyU),
        "v" => Some(Code::KeyV),
        "w" => Some(Code::KeyW),
        "x" => Some(Code::KeyX),
        "y" => Some(Code::KeyY),
        "z" => Some(Code::KeyZ),
        "0" => Some(Code::Digit0),
        "1" => Some(Code::Digit1),
        "2" => Some(Code::Digit2),
        "3" => Some(Code::Digit3),
        "4" => Some(Code::Digit4),
        "5" => Some(Code::Digit5),
        "6" => Some(Code::Digit6),
        "7" => Some(Code::Digit7),
        "8" => Some(Code::Digit8),
        "9" => Some(Code::Digit9),
        "f1" => Some(Code::F1),
        "f2" => Some(Code::F2),
        "f3" => Some(Code::F3),
        "f4" => Some(Code::F4),
        "f5" => Some(Code::F5),
        "f6" => Some(Code::F6),
        "f7" => Some(Code::F7),
        "f8" => Some(Code::F8),
        "f9" => Some(Code::F9),
        "f10" => Some(Code::F10),
        "f11" => Some(Code::F11),
        "f12" => Some(Code::F12),
        _ => None,
    }
}

fn sync_shortcuts(app: &AppHandle, config: &OrbitConfig) {
    let _ = app.global_shortcut().unregister_all();
    let mut registered = Vec::new();
    for spec in [
        &config.hotkey_hud,
        &config.hotkey_density,
        &config.hotkey_active,
        &config.hotkey_mini,
    ] {
        if let Some(sc) = parse_shortcut(spec) {
            if !registered.contains(&sc) {
                let _ = app.global_shortcut().register(sc);
                registered.push(sc);
            }
        }
    }
}

fn sync_autostart(enabled: bool) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let exe_str = exe.to_string_lossy();

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let plist_path = std::path::PathBuf::from(home)
                .join("Library/LaunchAgents/dev.agentorbit.v2.plist");
            if enabled {
                if let Some(parent) = plist_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let plist = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.agentorbit.v2</string>
  <key>ProgramArguments</key><array><string>{exe_str}</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#
                );
                fs::write(plist_path, plist)?;
            } else if plist_path.exists() {
                let _ = fs::remove_file(plist_path);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let desktop_path =
                std::path::PathBuf::from(home).join(".config/autostart/agentorbit.desktop");
            if enabled {
                if let Some(parent) = desktop_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let content = format!(
                    "[Desktop Entry]\nType=Application\nName=AgentOrbit\nExec={exe_str}\nX-GNOME-Autostart-enabled=true\n"
                );
                fs::write(desktop_path, content)?;
            } else if desktop_path.exists() {
                let _ = fs::remove_file(desktop_path);
            }
        }
    }

    let _ = exe_str;
    Ok(())
}

fn set_tray_title_if_changed(tray: &tauri::tray::TrayIcon, title: String) {
    let last = LAST_TRAY_TITLE.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut prev) = last.lock() {
        if *prev == title {
            return;
        }
        *prev = title.clone();
    }
    let _ = tray.set_title(Some(title));
}

fn set_tray_tooltip_if_changed(tray: &tauri::tray::TrayIcon, tooltip: String) {
    let last = LAST_TRAY_TOOLTIP.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut prev) = last.lock() {
        if *prev == tooltip {
            return;
        }
        *prev = tooltip.clone();
    }
    let _ = tray.set_tooltip(Some(tooltip));
}

fn build_tray_tooltip(config: &OrbitConfig, items: &[EnrichedSnapshot], now: i64) -> String {
    let is_de = resolve_is_de(config);
    let mut lines = Vec::new();
    lines.push("AgentOrbit".to_string());

    let mut highlighted: Vec<(&AgentSnapshot, Option<TrayTaskBadge>)> = items
        .iter()
        .filter_map(|i| {
            let badge = TrayTaskBadge::from_state(i.snapshot.state, is_recently_done(&i.snapshot, now));
            badge.map(|b| (&i.snapshot, Some(b)))
        })
        .collect();
    highlighted.sort_by_key(|(_, b)| *b);

    if highlighted.is_empty() {
        lines.push(
            if is_de {
                "Bereit - keine aktiven Tasks"
            } else {
                "Ready - no active tasks"
            }
            .to_string(),
        );
        return lines.join("\n");
    }

    for (snap, badge) in highlighted.iter().take(6) {
        let tag = match (badge, is_de) {
            (Some(TrayTaskBadge::NeedsInput), true) => "[Eingabe]",
            (Some(TrayTaskBadge::NeedsInput), false) => "[Input]",
            (Some(TrayTaskBadge::Running), true) => "[Aktiv]",
            (Some(TrayTaskBadge::Running), false) => "[Active]",
            (Some(TrayTaskBadge::RecentlyDone), true) => "[Fertig]",
            (Some(TrayTaskBadge::RecentlyDone), false) => "[Done]",
            _ => "[Idle]",
        };
        let reason = snap
            .interaction_reason
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .map(|r| format!(" - {r}"))
            .unwrap_or_default();
        let runtime = snap
            .active_since_epoch
            .map(|st| format!(" ({})", format_compact_duration(now - st)))
            .unwrap_or_default();
        lines.push(format!(
            "{tag} {} ({}){}{}",
            snap.project_name, snap.agent_label, reason, runtime
        ));
    }

    if highlighted.len() > 6 {
        let extra = highlighted.len() - 6;
        lines.push(if is_de {
            format!("+{extra} weitere")
        } else {
            format!("+{extra} more")
        });
    }

    lines.join("\n")
}

fn update_tray_menu_if_changed(
    app: &AppHandle,
    tray: &tauri::tray::TrayIcon,
    config: &OrbitConfig,
    items: &[EnrichedSnapshot],
    now: i64,
) {
    let is_de = resolve_is_de(config);

    let mut ranked: Vec<(&AgentSnapshot, u8)> = items
        .iter()
        .map(|i| {
            let s = &i.snapshot;
            let prio = if s.state == AgentRunState::NeedsInput {
                0
            } else if s.state == AgentRunState::Running {
                1
            } else if is_recently_done(s, now) {
                2
            } else {
                3
            };
            (s, prio)
        })
        .collect();
    ranked.sort_by_key(|(_, prio)| *prio);

    let active_like: Vec<(&AgentSnapshot, u8)> =
        ranked.iter().copied().filter(|(_, p)| *p < 3).take(6).collect();
    let display_tasks: Vec<(&AgentSnapshot, u8)> = if !active_like.is_empty() {
        active_like
    } else {
        ranked.into_iter().take(4).collect()
    };

    let mut entries: Vec<(String, String, Option<String>)> = Vec::new();
    for (idx, (snap, prio)) in display_tasks.iter().enumerate() {
        let tag = match (prio, is_de) {
            (0, true) => "[Eingabe]",
            (0, false) => "[Input]",
            (1, true) => "[Aktiv]",
            (1, false) => "[Active]",
            (2, true) => "[Fertig]",
            (2, false) => "[Done]",
            (_, _) => "[Idle]",
        };
        let label = format!("{tag} {} - {}", snap.project_name, snap.agent_label);
        entries.push((format!("task:{idx}"), label, snap.project_path.clone()));
    }

    let menu_key = format!(
        "de={is_de}|bar={}|items={:?}",
        config.menu_bar_only,
        entries
            .iter()
            .map(|(id, lbl, p)| (id.as_str(), lbl.as_str(), p.as_deref()))
            .collect::<Vec<_>>()
    );
    let last_menu = LAST_TRAY_MENU_KEY.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut prev) = last_menu.lock() {
        if *prev == menu_key {
            return;
        }
        *prev = menu_key;
    }

    if let Ok(mut path_map) = tray_task_paths_map().lock() {
        path_map.clear();
        for (id, _, path) in &entries {
            if let Some(p) = path {
                path_map.insert(id.clone(), p.clone());
            }
        }
    }

    let Ok(menu) = Menu::new(app) else {
        return;
    };

    if entries.is_empty() {
        let empty_lbl = if is_de {
            "Keine aktiven Sessions"
        } else {
            "No active sessions"
        };
        if let Ok(empty_item) = MenuItem::with_id(app, "empty", empty_lbl, false, None::<&str>) {
            let _ = menu.append(&empty_item);
        }
    } else {
        for (id, label, path) in &entries {
            if let Ok(item) = MenuItem::with_id(app, id, label, path.is_some(), None::<&str>) {
                let _ = menu.append(&item);
            }
        }
    }

    if let Ok(sep) = PredefinedMenuItem::separator(app) {
        let _ = menu.append(&sep);
    }

    let toggle_lbl = if is_de {
        "HUD ein-/ausblenden"
    } else {
        "Show / Hide HUD"
    };
    let bar_lbl = if is_de {
        "Nur Menüleiste (Status-Icons)"
    } else {
        "Menu Bar Only (Status Icons)"
    };
    let refresh_lbl = if is_de {
        "Aktualisieren"
    } else {
        "Refresh Now"
    };
    let quit_lbl = if is_de {
        "AgentOrbit beenden"
    } else {
        "Quit AgentOrbit"
    };

    if let Ok(toggle_item) = MenuItem::with_id(app, "toggle", toggle_lbl, true, None::<&str>) {
        let _ = menu.append(&toggle_item);
    }
    if let Ok(bar_item) =
        CheckMenuItem::with_id(app, "bar_only", bar_lbl, true, config.menu_bar_only, None::<&str>)
    {
        let _ = menu.append(&bar_item);
    }
    if let Ok(refresh_item) = MenuItem::with_id(app, "refresh", refresh_lbl, true, None::<&str>) {
        let _ = menu.append(&refresh_item);
    }
    if let Ok(sep2) = PredefinedMenuItem::separator(app) {
        let _ = menu.append(&sep2);
    }
    if let Ok(quit_item) = MenuItem::with_id(app, "quit", quit_lbl, true, None::<&str>) {
        let _ = menu.append(&quit_item);
    }

    let _ = tray.set_menu(Some(menu));
}

fn update_tray_badge(app: &AppHandle, config: &OrbitConfig, items: &[EnrichedSnapshot]) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let now = now_epoch_secs();
    if let Ok(mut done_map) = recently_done_map().lock() {
        done_map.retain(|_, ts| now - *ts <= RECENTLY_DONE_WINDOW_SECS);
    }

    let tooltip = build_tray_tooltip(config, items, now);
    set_tray_tooltip_if_changed(&tray, tooltip);
    update_tray_menu_if_changed(app, &tray, config, items, now);

    let use_status_icons = config.menu_bar_only || config.tray_style == "status_icons";
    if use_status_icons {
        let badges: Vec<TrayTaskBadge> = items
            .iter()
            .filter_map(|i| {
                TrayTaskBadge::from_state(i.snapshot.state, is_recently_done(&i.snapshot, now))
            })
            .collect();
        let summary = summarize_tray_badges(badges);
        let icon_key = format!("status:{:?}:{}", summary.visible, summary.overflow);
        let last_key = LAST_TRAY_ICON_KEY.get_or_init(|| Mutex::new(String::new()));
        let needs_icon_update = last_key
            .lock()
            .map(|mut prev| {
                if *prev == icon_key {
                    false
                } else {
                    *prev = icon_key;
                    true
                }
            })
            .unwrap_or(true);

        if needs_icon_update {
            let rendered = render_status_icons(&summary);
            let _ = tray.set_icon(Some(rendered.image));
            let _ = tray.set_icon_as_template(rendered.is_template);
            set_tray_title_if_changed(&tray, rendered.overflow_title);
        } else {
            let overflow_title = if summary.overflow > 0 {
                format!("+{}", summary.overflow)
            } else {
                String::new()
            };
            set_tray_title_if_changed(&tray, overflow_title);
        }
        return;
    }

    // Restore standard static app icon when switching away from colored status icons
    let last_key = LAST_TRAY_ICON_KEY.get_or_init(|| Mutex::new(String::new()));
    let needs_default_restore = last_key
        .lock()
        .map(|mut prev| {
            if *prev == "default" {
                false
            } else {
                *prev = "default".to_string();
                true
            }
        })
        .unwrap_or(false);
    if needs_default_restore {
        if let Some(icon) = app.default_window_icon() {
            let _ = tray.set_icon(Some(icon.clone()));
            let _ = tray.set_icon_as_template(false);
        }
    }

    let waiting = items
        .iter()
        .filter(|i| i.snapshot.state == AgentRunState::NeedsInput)
        .count();
    let running = items
        .iter()
        .filter(|i| i.snapshot.state == AgentRunState::Running)
        .count();

    if config.tray_style == "icon" {
        let title = if waiting > 0 {
            format!("! {waiting}")
        } else if running > 0 {
            format!("● {running}")
        } else {
            String::new()
        };
        set_tray_title_if_changed(&tray, title);
        return;
    }

    let primary = items
        .iter()
        .find(|i| i.snapshot.state.is_active_or_waiting())
        .or_else(|| items.first());

    let title = match primary {
        Some(item) => {
            let s = &item.snapshot;
            let prefix = if waiting > 0 {
                format!("!{waiting} ")
            } else if running > 1 {
                format!("●{running} ")
            } else if running == 1 {
                "● ".to_string()
            } else {
                String::new()
            };
            if config.tray_style == "project_model" {
                format!("{prefix}{} · {}", s.project_name, s.model_name)
            } else {
                format!("{prefix}{}", s.project_name)
            }
        }
        None => String::new(),
    };
    set_tray_title_if_changed(&tray, title);
}

fn spawn_background_watcher(app: AppHandle) {
    thread::spawn(move || {
        let (init_cfg, watch_paths, initial) = collect_enriched();
        let mut prev_states: HashMap<String, (AgentRunState, Option<i64>)> = initial
            .iter()
            .map(|i| (i.snapshot.id(), (i.snapshot.state, i.snapshot.active_since_epoch)))
            .collect();
        let mut has_active = initial
            .iter()
            .any(|i| i.snapshot.state.is_active_or_waiting());
        let mut last_payload_json = serde_json::to_string(&initial).unwrap_or_default();
        let mut last_scan_at = Instant::now();
        let init_snaps: Vec<AgentSnapshot> = initial.iter().map(|i| i.snapshot.clone()).collect();
        let mut prev_budget_severity =
            evaluate_daily_budget(&init_snaps, &init_cfg, now_epoch_secs()).severity;

        update_tray_badge(&app, &init_cfg, &initial);
        let _ = app.emit("agentorbit://snapshots", &initial);

        let mut watcher = OrbitWatcher::start(&watch_paths, WATCHER_DEBOUNCE).ok();

        loop {
            let poll_interval = if has_active {
                ACTIVE_FALLBACK_POLL
            } else {
                IDLE_FALLBACK_POLL
            };

            let fs_changed = match watcher.as_mut() {
                Some(w) => w.wait_for_change(poll_interval),
                None => {
                    thread::sleep(poll_interval);
                    true
                }
            };

            // When completely idle and no filesystem change occurred, only run a
            // lightweight stat-cached rescan at the idle fallback cadence.
            if !fs_changed && !has_active && last_scan_at.elapsed() < IDLE_FALLBACK_POLL {
                continue;
            }

            // In-flight guard: never stack concurrent scans.
            let Some(_guard) = InFlightGuard::try_acquire() else {
                thread::sleep(Duration::from_millis(250));
                continue;
            };

            let (config, _, current) = collect_enriched();
            last_scan_at = Instant::now();
            let now = now_epoch_secs();
            for item in &current {
                let s = &item.snapshot;
                let id = s.id();
                if s.state.is_active_or_waiting() {
                    if let Ok(mut done_map) = recently_done_map().lock() {
                        done_map.remove(&id);
                    }
                }
                if let Some((old_state, old_started)) = prev_states.get(&id) {
                    if *old_state == AgentRunState::Running && s.state == AgentRunState::Idle {
                        if let Ok(mut done_map) = recently_done_map().lock() {
                            done_map.insert(id.clone(), now);
                        }
                    }
                    if config.notify_on_needs_input
                        && *old_state != AgentRunState::NeedsInput
                        && s.state == AgentRunState::NeedsInput
                    {
                        let body = format!(
                            "{} ({}) wartet auf Eingabe",
                            s.project_name, s.agent_label
                        );
                        let _ = app
                            .notification()
                            .builder()
                            .title("AgentOrbit: Eingabe nötig")
                            .body(body)
                            .show();
                    } else if config.notify_on_completion
                        && *old_state == AgentRunState::Running
                        && s.state == AgentRunState::Idle
                    {
                        let ran_secs = old_started.map(|st| (now - st).max(0)).unwrap_or(0);
                        if ran_secs >= 3 {
                            let body = format!(
                                "{} ({}) ist fertig ({ran_secs}s)",
                                s.project_name, s.agent_label
                            );
                            let mut builder = app
                                .notification()
                                .builder()
                                .title("AgentOrbit: Fertig")
                                .body(body);
                            if config.notify_sound {
                                builder = builder.sound("default");
                            }
                            let _ = builder.show();
                        }
                    }
                }
                prev_states.insert(id, (s.state, s.active_since_epoch));
            }

            if let Ok(mut done_map) = recently_done_map().lock() {
                done_map.retain(|_, ts| now - *ts <= RECENTLY_DONE_WINDOW_SECS);
            }
            has_active = current
                .iter()
                .any(|i| i.snapshot.state.is_active_or_waiting() || is_recently_done(&i.snapshot, now));

            if config.budget_alarm_mode != "off" {
                let raw_snaps: Vec<AgentSnapshot> =
                    current.iter().map(|i| i.snapshot.clone()).collect();
                let daily = evaluate_daily_budget(&raw_snaps, &config, now);
                if daily.severity > prev_budget_severity
                    && matches!(
                        daily.severity,
                        BudgetSeverity::Hot | BudgetSeverity::Meltdown
                    )
                {
                    let is_de = config.lang != "en";
                    let quip = budget_quip(daily.severity, is_de, daily.peak_percent as usize);
                    let title = if daily.severity == BudgetSeverity::Meltdown {
                        if is_de {
                            "AgentOrbit: Token-Budget-Alarm!"
                        } else {
                            "AgentOrbit: Token Budget Meltdown!"
                        }
                    } else if is_de {
                        "AgentOrbit: Budget bei 90%+"
                    } else {
                        "AgentOrbit: Budget at 90%+"
                    };
                    let body = format!("{quip} ({}%)", daily.peak_percent);
                    let mut builder = app.notification().builder().title(title).body(body);
                    if config.notify_sound {
                        builder = builder.sound("default");
                    }
                    let _ = builder.show();
                }
                prev_budget_severity = daily.severity;
            }

            update_tray_badge(&app, &config, &current);
            let payload_json = serde_json::to_string(&current).unwrap_or_default();
            if payload_json != last_payload_json {
                last_payload_json = payload_json;
                let _ = app.emit("agentorbit://snapshots", &current);
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let cfg = load_config_from(&default_config_path());
                    if parse_shortcut(&cfg.hotkey_hud).as_ref() == Some(shortcut) {
                        toggle_hud_visibility(app.clone());
                    } else if parse_shortcut(&cfg.hotkey_density).as_ref() == Some(shortcut) {
                        let _ = app.emit("agentorbit://cycle-density", ());
                    } else if parse_shortcut(&cfg.hotkey_active).as_ref() == Some(shortcut) {
                        if let Some(win) = app.get_webview_window("hud") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                        let _ = app.emit("agentorbit://filter-active", ());
                    } else if parse_shortcut(&cfg.hotkey_mini).as_ref() == Some(shortcut) {
                        if let Some(win) = app.get_webview_window("hud") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                        let _ = app.emit("agentorbit://toggle-mini", ());
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let cfg = load_config_from(&default_config_path());
            let is_de = resolve_is_de(&cfg);
            let toggle_item = MenuItem::with_id(
                app,
                "toggle",
                if is_de {
                    "HUD ein-/ausblenden"
                } else {
                    "Show / Hide HUD"
                },
                true,
                None::<&str>,
            )?;
            let bar_item = CheckMenuItem::with_id(
                app,
                "bar_only",
                if is_de {
                    "Nur Menüleiste (Status-Icons)"
                } else {
                    "Menu Bar Only (Status Icons)"
                },
                true,
                cfg.menu_bar_only,
                None::<&str>,
            )?;
            let refresh_item = MenuItem::with_id(
                app,
                "refresh",
                if is_de { "Aktualisieren" } else { "Refresh Now" },
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(
                app,
                "quit",
                if is_de {
                    "AgentOrbit beenden"
                } else {
                    "Quit AgentOrbit"
                },
                true,
                None::<&str>,
            )?;
            let menu = Menu::with_items(app, &[&toggle_item, &bar_item, &refresh_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id(TRAY_ID)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("AgentOrbit")
                .on_menu_event(|app, event| {
                    let id = event.id.as_ref();
                    if id.starts_with("task:") {
                        let target_path = tray_task_paths_map()
                            .lock()
                            .ok()
                            .and_then(|map| map.get(id).cloned());
                        if let Some(path) = target_path {
                            let _ = open_project(path, None);
                        }
                        return;
                    }
                    match id {
                        "toggle" => toggle_hud_visibility(app.clone()),
                        "bar_only" => {
                            let mut next_cfg = load_config_from(&default_config_path());
                            next_cfg.menu_bar_only = !next_cfg.menu_bar_only;
                            if next_cfg.menu_bar_only {
                                next_cfg.tray_style = "status_icons".to_string();
                            }
                            let _ = save_config_to(&default_config_path(), &next_cfg);
                            set_hud_visible(app.clone(), !next_cfg.menu_bar_only);
                            let (_, _, items) = collect_enriched();
                            update_tray_badge(app, &next_cfg, &items);
                            let _ = app.emit("agentorbit://config-updated", &next_cfg);
                        }
                        "refresh" => {
                            let (cfg, _, items) = collect_enriched();
                            update_tray_badge(app, &cfg, &items);
                            let _ = app.emit("agentorbit://snapshots", &items);
                        }
                        "quit" => app.exit(0),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_hud_visibility(tray.app_handle().clone());
                    }
                });

            if cfg.menu_bar_only || cfg.tray_style == "status_icons" {
                let initial_idle = render_status_icons(&summarize_tray_badges(Vec::new()));
                tray_builder = tray_builder
                    .icon(initial_idle.image)
                    .icon_as_template(initial_idle.is_template);
            } else if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            tray_builder.build(app)?;

            sync_shortcuts(app.handle(), &cfg);
            if !cfg.menu_bar_only {
                if let Some(win) = app.get_webview_window("hud") {
                    let _ = win.show();
                }
            }

            spawn_background_watcher(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_app_version,
            get_config,
            get_discovered_agents,
            save_config,
            scan_sessions,
            resize_hud,
            snap_hud_to_grid,
            set_hud_visible,
            toggle_hud_visibility,
            open_project,
            open_external_url
        ])
        .build(tauri::generate_context!())
        .expect("error while building AgentOrbit")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                set_hud_visible(app.clone(), true);
            }
            let _ = (app, event);
        });
}
