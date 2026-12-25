use tauri::menu::MenuBuilder;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, LogicalSize, Manager, Runtime, Size, WebviewWindow};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::image::Image;

pub(crate) const MAIN_WINDOW_LABEL: &str = "main";

const MENU_OPEN_MINI: &str = "open-mini";
const MENU_OPEN_DASHBOARD: &str = "open-dashboard";
const MENU_HIDE: &str = "hide";
const MENU_QUIT: &str = "quit";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum WindowMode {
    #[default]
    Mini,
    Dashboard,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowProfile {
    pub(crate) width: f64,
    pub(crate) height: f64,
    pub(crate) always_on_top: bool,
}

impl WindowMode {
    pub(crate) fn profile(self) -> WindowProfile {
        match self {
            Self::Mini => WindowProfile {
                width: 430.0,
                height: 720.0,
                always_on_top: true,
            },
            Self::Dashboard => WindowProfile {
                width: 1280.0,
                height: 860.0,
                always_on_top: false,
            },
        }
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Mini => "mini",
            Self::Dashboard => "dashboard",
        }
    }
}

fn mode_script(mode: WindowMode) -> String {
    let slug = mode.slug();
    format!("window.__SPECTRA_MODE__='{slug}';window.dispatchEvent(new CustomEvent('spectra-mode',{{detail:'{slug}'}}));")
}

fn stored_mode<R: Runtime>(app: &AppHandle<R>) -> WindowMode {
    app.state::<crate::AppState>().window_mode.lock().map(|mode| *mode).unwrap_or_default()
}

fn store_mode<R: Runtime>(app: &AppHandle<R>, mode: WindowMode) {
    if let Ok(mut slot) = app.state::<crate::AppState>().window_mode.lock() {
        *slot = mode;
    }
}

fn standby_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.state::<crate::AppState>().ui.lock().map(|prefs| prefs.standby).unwrap_or(false)
}

pub(crate) fn dismiss<R: Runtime>(window: &WebviewWindow<R>, standby: bool) -> tauri::Result<()> {
    match crate::standby::close_action(standby) {
        crate::standby::CloseAction::Hide => window.hide(),
        crate::standby::CloseAction::Destroy => window.destroy(),
    }
}

fn present<R: Runtime>(window: &WebviewWindow<R>, mode: WindowMode) -> tauri::Result<()> {
    let profile = mode.profile();
    window.set_size(Size::Logical(LogicalSize::new(profile.width, profile.height)))?;
    window.set_always_on_top(profile.always_on_top)?;

    if window.is_minimized()? {
        window.unminimize()?;
    }

    #[cfg(target_os = "macos")]
    {
        apply_window_theme(window.app_handle());
        let positioned = mode == WindowMode::Mini && position_below_menu_bar(window, profile).unwrap_or_else(|error| {
            eprintln!("spectra: menu bar positioning unavailable: {error}");
            false
        });
        if !positioned {
            center_for_profile(window, profile)?;
        }
    }
    #[cfg(not(target_os = "macos"))]
    window.center()?;
    window.show()?;
    window.set_focus()?;
    window.eval(&mode_script(mode))
}

#[cfg(target_os = "macos")]
pub(crate) fn apply_window_theme<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let theme = app.state::<crate::AppState>().ui.lock()
            .map(|prefs| crate::standby::native_theme(&prefs.theme))
            .unwrap_or(tauri::Theme::Dark);
        let _ = window.set_theme(Some(theme));
    }
}

#[cfg(target_os = "macos")]
fn position_below_menu_bar<R: Runtime>(window: &WebviewWindow<R>, target: WindowProfile) -> tauri::Result<bool> {
    use crate::macos_menu::{logical_anchor, ScreenRect};
    let app = window.app_handle();
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return Ok(false) };
    let Some(rect) = tray.rect()? else { return Ok(false) };
    // tray-icon returns physical coordinates, while macOS monitor_from_point expects
    // logical points. Match physical monitor rectangles, rejecting mixed-DPI ambiguity.
    let point = rect.position.to_physical::<f64>(1.0);
    let size = rect.size.to_physical::<f64>(1.0);
    let monitors = app.available_monitors()?;
    let bounds = monitors.iter().map(|monitor| (
        ScreenRect { x: monitor.position().x as f64, y: monitor.position().y as f64, width: monitor.size().width as f64, height: monitor.size().height as f64 },
        monitor.scale_factor(),
    )).collect::<Vec<_>>();
    let Some((index, anchor)) = logical_anchor(ScreenRect { x: point.x, y: point.y, width: size.width, height: size.height }, &bounds) else { return Ok(false) };
    position_on_monitor(window, target, &monitors[index], Some(anchor))?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn center_for_profile<R: Runtime>(window: &WebviewWindow<R>, target: WindowProfile) -> tauri::Result<()> {
    let monitor = window.current_monitor()?.or(window.primary_monitor()?);
    match monitor {
        Some(monitor) => position_on_monitor(window, target, &monitor, None),
        None => window.center(),
    }
}

#[cfg(target_os = "macos")]
fn position_on_monitor<R: Runtime>(
    window: &WebviewWindow<R>, target: WindowProfile, monitor: &tauri::Monitor,
    anchor: Option<crate::macos_menu::ScreenRect>,
) -> tauri::Result<()> {
    use crate::macos_menu::{anchored_position, ScreenRect};
    let scale = monitor.scale_factor();
    let work = monitor.work_area();
    let work_position = work.position.to_logical::<f64>(scale);
    let work_size = work.size.to_logical::<f64>(scale);
    let current_scale = window.scale_factor()?;
    let outer = window.outer_size()?.to_logical::<f64>(current_scale);
    let inner = window.inner_size()?.to_logical::<f64>(current_scale);
    // Cocoa applies set_size asynchronously. Use the requested mini profile, not the
    // still-visible dashboard size, and read current geometry only for decorations.
    let frame_width = (outer.width - inner.width).max(0.0);
    let frame_height = (outer.height - inner.height).max(0.0);
    let width = target.width.min((work_size.width - frame_width).max(1.0));
    let height = target.height.min((work_size.height - frame_height).max(1.0));
    window.set_min_size(Some(LogicalSize::new(380.0_f64.min(width), 600.0_f64.min(height))))?;
    window.set_size(LogicalSize::new(width, height))?;
    let work = ScreenRect { x: work_position.x, y: work_position.y, width: work_size.width, height: work_size.height };
    let (x, y) = match anchor {
        Some(anchor) => anchored_position(anchor, work, width + frame_width, height + frame_height, 6.0),
        None => ((work.x + (work.width - width - frame_width) / 2.0).round() as i32,
                 (work.y + (work.height - height - frame_height) / 2.0).round() as i32),
    };
    // Using logical coordinates avoids Tao dividing by the previous monitor's scale.
    window.set_position(tauri::LogicalPosition::new(x, y))
}

fn recreate_and_present<R: Runtime>(app: &AppHandle<R>, mode: WindowMode) -> tauri::Result<()> {
    let started = std::time::Instant::now();
    let boot = app.state::<crate::AppState>().boot_state(mode);
    let window = crate::standby::create_main_window(app, mode, &boot)?;
    present(&window, mode)?;
    crate::standby::log_timing("show_main_window", started.elapsed());
    Ok(())
}

/// Creates and shows the main window synchronously. Only for the `setup` hook, which runs
/// before the event loop; event callbacks must use `show_main_window`, which defers creation.
pub(crate) fn create_initial_window<R: Runtime>(app: &AppHandle<R>, mode: WindowMode) -> tauri::Result<()> {
    store_mode(app, mode);
    recreate_and_present(app, mode)
}

/// Claims the single recreation slot; `false` means a recreation is already in flight.
fn try_begin_recreate(flag: &AtomicBool) -> bool {
    flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
}

/// Releases the recreation slot when dropped, on every exit path of the worker.
struct RecreateGuard<'a>(&'a AtomicBool);

impl Drop for RecreateGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn show_main_window<R: Runtime>(
    app: &AppHandle<R>,
    mode: WindowMode,
) -> tauri::Result<()> {
    store_mode(app, mode);
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let started = std::time::Instant::now();
        present(&window, mode)?;
        crate::standby::log_timing("show_main_window", started.elapsed());
        return Ok(());
    }

    // On Windows, building a webview inside a synchronous event handler (tray click, tray
    // menu, single-instance callback) can deadlock — a documented `WebviewWindowBuilder`
    // known issue — so the recreation runs on a worker thread and this callback returns first.
    // Only one recreation may be in flight: Tauri checks the label in `prepare_window` but
    // registers the window only after it is built, so two concurrent builders would both
    // succeed and leave an unreachable duplicate window behind.
    if !try_begin_recreate(&app.state::<crate::AppState>().recreating) {
        return Ok(());
    }
    let worker = app.clone();
    let spawned = std::thread::Builder::new()
        .name("spectra-window-recreate".to_string())
        .spawn(move || {
            let state = worker.state::<crate::AppState>();
            let _release = RecreateGuard(&state.recreating);
            let mode = stored_mode(&worker);
            let result = match worker.get_webview_window(MAIN_WINDOW_LABEL) {
                Some(window) => {
                    let started = std::time::Instant::now();
                    present(&window, mode)
                        .map(|()| crate::standby::log_timing("show_main_window", started.elapsed()))
                }
                None => recreate_and_present(&worker, mode),
            };
            if let Err(error) = result {
                eprintln!("spectra: main window could not be recreated: {error}");
            }
        });
    if let Err(error) = spawned {
        app.state::<crate::AppState>().recreating.store(false, Ordering::Release);
        return Err(error.into());
    }
    Ok(())
}

fn hide_main_window<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        dismiss(&window, standby_enabled(app))?;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn toggle_main_window<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return show_main_window(app, stored_mode(app));
    };

    if window.is_visible()? && !window.is_minimized()? {
        dismiss(&window, standby_enabled(app))
    } else {
        show_main_window(app, stored_mode(app))
    }
}

#[cfg(target_os = "macos")]
fn toggle_main_window<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    if stored_mode(app) == WindowMode::Mini {
        if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
            if window.is_visible()? && !window.is_minimized()? {
                return dismiss(&window, standby_enabled(app));
            }
        }
    }
    show_main_window(app, WindowMode::Mini)
}

pub(crate) fn install<R: Runtime>(app: &mut App<R>) -> tauri::Result<()> {
    let menu = MenuBuilder::new(app)
        .text(MENU_OPEN_MINI, "미니 창 열기")
        .text(MENU_OPEN_DASHBOARD, "대시보드 열기")
        .separator()
        .text(MENU_HIDE, "숨기기")
        .separator()
        .text(MENU_QUIT, "SPECTRA 종료")
        .build()?;

    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip(TRAY_TOOLTIP)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN_MINI => {
                let _ = show_main_window(app, WindowMode::Mini);
            }
            MENU_OPEN_DASHBOARD => {
                let _ = show_main_window(app, WindowMode::Dashboard);
            }
            MENU_HIDE => {
                let _ = hide_main_window(app);
            }
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = toggle_main_window(tray.app_handle());
            }
        });

    #[cfg(target_os = "macos")]
    {
        tray = tray.icon(Image::new_owned(crate::macos_menu::template_icon(), crate::macos_menu::ICON_SIZE, crate::macos_menu::ICON_SIZE))
            .icon_as_template(true);
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(icon) = app.default_window_icon().cloned() {
        tray = tray.icon(icon);
    }

    let _ = tray.build(app)?;
    Ok(())
}

const TRAY_ID: &str = "spectra-main";
const TRAY_TOOLTIP: &str = "SPECTRA · 개인 요금제 사용 현황";

#[cfg(not(target_os = "macos"))]
pub(crate) fn update_tray_badge<R: Runtime>(app: &AppHandle<R>) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let snapshots = app
        .state::<crate::AppState>()
        .last_snapshots
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default();
    match crate::tray_badge::min_remaining_percent(&snapshots, crate::provider_usage::unix_now()) {
        Some((provider_id, percent)) => {
            let image = Image::new_owned(crate::tray_badge::render(percent), crate::tray_badge::BADGE_SIZE, crate::tray_badge::BADGE_SIZE);
            let _ = tray.set_icon(Some(image));
            let _ = tray.set_tooltip(Some(format!("{TRAY_TOOLTIP} · 최소 잔여 {percent}% ({provider_id})")));
        }
        None => {
            let _ = tray.set_icon(app.default_window_icon().cloned());
            let _ = tray.set_tooltip(Some(TRAY_TOOLTIP));
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn update_tray_badge<R: Runtime>(app: &AppHandle<R>) {
    let current = app.clone();
    // Reconcile from current state on the main thread, so an earlier provider callback
    // cannot restore the title after a newer preference toggle has turned it off.
    let _ = app.run_on_main_thread(move || {
        let Some(tray) = current.tray_by_id(TRAY_ID) else { return };
        let state = current.state::<crate::AppState>();
        let enabled = state.ui.lock().map(|prefs| prefs.strip).unwrap_or(true);
        let snapshots = state.last_snapshots.lock().map(|list| list.clone()).unwrap_or_default();
        let model = crate::macos_menu::build_model(&snapshots, crate::provider_usage::unix_now());
        // Keep the template icon installed; AppKit renders it for the system appearance.
        let _ = tray.set_title(Some(if enabled { model.title.as_str() } else { "" }));
        let _ = tray.set_tooltip(Some(model.tooltip));
    });
}

/// Uses only the latest cached snapshots. Closing the WebView leaves this native window alive.
#[cfg(target_os = "windows")]
pub(crate) fn update_taskbar_strip<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<crate::AppState>();
    // Serialize reconciliation before reading preferences: an older snapshot callback must
    // not recreate a strip after a newer toggle has disabled it.
    let Ok(mut slot) = state.strip.lock() else { return };
    let enabled = state.ui.lock().map(|prefs| prefs.strip).unwrap_or(false);
    if !enabled {
        if let Some(handle) = slot.take() {
            handle.shutdown();
        }
        return;
    }
    let snapshots = state.last_snapshots.lock().map(|list| list.clone()).unwrap_or_default();
    let model = crate::taskbar_strip::build_model(&snapshots, crate::taskbar_window::current_theme());
    if let Some(handle) = slot.as_ref() {
        // None hides a running strip when both providers become unavailable.
        handle.update(model);
    } else if let Some(model) = model {
        let click_app = app.clone();
        match crate::taskbar_window::spawn(model, Box::new(move || {
            let _ = toggle_main_window(&click_app);
        })) {
            Ok(handle) => *slot = Some(handle),
            Err(error) => eprintln!("spectra: taskbar strip is unavailable: {error}"),
        }
    }
}

/// Periodic provider refresh while the strip is visible: two-minute cadence, the Claude reset
/// boundary, an immediate retry when Claude Code rewrites its credentials, exponential backoff
/// on failures, including an OAuth token that stays expired (spec 2026-09-18 §2-3).
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) fn ensure_usage_refresh_loop(app: &AppHandle, taskbar_start: bool) {
    let state = app.state::<crate::AppState>();
    if !state.ui.lock().map(|prefs| prefs.strip).unwrap_or(false) {
        return;
    }
    if state
        .strip_refresh_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let worker = app.clone();
    let spawned = std::thread::Builder::new()
        .name("spectra-usage-refresh".to_string())
        .spawn(move || {
            let mut scheduler = crate::usage_refresh::Scheduler::at_start(unix_now(), taskbar_start);
            let mut refresh_now = taskbar_start;
            let mut ag_pending: Option<(u64, std::sync::mpsc::Receiver<crate::usage_refresh::Outcome>)> = None;
            loop {
                if !refresh_now {
                    std::thread::sleep(crate::usage_refresh::TICK);
                }
                refresh_now = false;
                let state = worker.state::<crate::AppState>();
                let enabled = state.ui.lock().map(|prefs| prefs.strip).unwrap_or(false);
                let snapshots = state.last_snapshots.lock().map(|list| list.clone()).unwrap_or_default();
                let now = unix_now();
                if enabled {
                    // Age/reset labels must advance even with no new response; this performs no lookup.
                    update_taskbar_strip(&worker);
                }
                use crate::usage_refresh::{Outcome, Provider};
                if let Some((attempt, receiver)) = &ag_pending {
                    let finished = match receiver.try_recv() {
                        Ok(outcome) => Some(outcome),
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Outcome::Failed),
                        Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    };
                    if let Some(outcome) = finished {
                        scheduler.record(Provider::Antigravity, *attempt, outcome);
                        ag_pending = None;
                    }
                }
                let ag = snapshots.iter().find(|s| s.provider_id == "antigravity");
                let ag_reset_at = ag.into_iter().flat_map(|s| &s.windows)
                    .filter_map(|w| w.resets_at).filter(|at| *at <= now).max();
                let due = scheduler.plan(crate::usage_refresh::Inputs {
                    ag_reset_at,
                    now,
                    strip_enabled: enabled,
                    claude_reset_due: claude_reset_due(&snapshots, now),
                    credentials_modified: crate::provider_usage::claude_credentials_modified(),
                });
                // Keep Claude and Codex sequential. AG runs off the timer thread
                // so its 20s deadline cannot block subsequent ticks.
                for provider in due {
                    let started = std::time::Instant::now();
                    if provider == Provider::Antigravity {
                        if ag_pending.is_some() { continue; }
                        let (tx, rx) = std::sync::mpsc::channel();
                        ag_pending = Some((unix_now(), rx));
                        let app = worker.clone();
                        tauri::async_runtime::spawn(async move {
                            let result = crate::refresh_provider(app, provider.id().to_string(), true).await;
                            let outcome = result.as_ref().map(crate::usage_refresh::outcome_for).unwrap_or(Outcome::Failed);
                            crate::standby::log_timing(&format!("usage_refresh:antigravity:{}", outcome.label()), started.elapsed());
                            let _ = tx.send(outcome);
                        });
                        continue;
                    }
                    let result = tauri::async_runtime::block_on(crate::refresh_provider(worker.clone(), provider.id().to_string(), true));
                    let outcome = match &result {
                        Ok(snapshot) => crate::usage_refresh::outcome_for(snapshot),
                        Err(error) => {
                            eprintln!("spectra: scheduled {} refresh failed: {error}", provider.id());
                            crate::usage_refresh::Outcome::Failed
                        }
                    };
                    scheduler.record(provider, unix_now(), outcome);
                    crate::standby::log_timing(&format!("usage_refresh:{}:{}", provider.id(), outcome.label()), started.elapsed());
                }
            }
        });
    if let Err(error) = spawned {
        state.strip_refresh_started.store(false, Ordering::Release);
        eprintln!("spectra: usage refresh loop is unavailable: {error}");
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn claude_reset_due(snapshots: &[crate::provider_usage::ProviderUsageSnapshot], now: u64) -> bool {
    snapshots
        .iter()
        .find(|snapshot| snapshot.provider_id == "claude")
        .is_some_and(|snapshot| snapshot.windows.iter().any(|window| window.resets_at.is_some_and(|reset| reset <= now)))
}

#[cfg(target_os = "macos")]
pub(crate) fn update_taskbar_strip<R: Runtime>(app: &AppHandle<R>) {
    update_tray_badge(app);
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(crate) fn update_taskbar_strip<R: Runtime>(_app: &AppHandle<R>) {}

#[cfg(test)]
mod tests {
    use super::{mode_script, try_begin_recreate, RecreateGuard, WindowMode, MENU_HIDE, MENU_OPEN_DASHBOARD, MENU_OPEN_MINI, MENU_QUIT};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn window_mode_slug_matches_frontend_contract() {
        assert_eq!(WindowMode::Mini.slug(), "mini");
        assert_eq!(WindowMode::Dashboard.slug(), "dashboard");
    }

    #[test]
    fn window_mode_defaults_to_mini() {
        assert_eq!(WindowMode::default(), WindowMode::Mini);
    }

    #[test]
    fn mode_script_sets_global_and_dispatches_event() {
        assert_eq!(mode_script(WindowMode::Mini), "window.__SPECTRA_MODE__='mini';window.dispatchEvent(new CustomEvent('spectra-mode',{detail:'mini'}));");
        assert_eq!(mode_script(WindowMode::Dashboard), "window.__SPECTRA_MODE__='dashboard';window.dispatchEvent(new CustomEvent('spectra-mode',{detail:'dashboard'}));");
    }

    #[test]
    fn mini_profile_is_compact_and_pinned() {
        let profile = WindowMode::Mini.profile();
        assert_eq!(profile.width, 430.0);
        assert_eq!(profile.height, 720.0);
        assert!(profile.always_on_top);
    }

    #[test]
    fn dashboard_profile_restores_full_workspace() {
        let profile = WindowMode::Dashboard.profile();
        assert_eq!(profile.width, 1280.0);
        assert_eq!(profile.height, 860.0);
        assert!(!profile.always_on_top);
    }

    #[test]
    fn tray_menu_ids_are_stable() {
        assert_eq!(
            [MENU_OPEN_MINI, MENU_OPEN_DASHBOARD, MENU_HIDE, MENU_QUIT],
            ["open-mini", "open-dashboard", "hide", "quit"]
        );
    }

    #[test]
    fn recreate_slot_is_exclusive_until_the_guard_drops() {
        let flag = AtomicBool::new(false);
        assert!(try_begin_recreate(&flag));
        assert!(!try_begin_recreate(&flag));
        drop(RecreateGuard(&flag));
        assert!(try_begin_recreate(&flag));
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn claude_reset_refresh_starts_only_after_a_window_reset() {
        let snapshot = crate::provider_usage::ProviderUsageSnapshot {
            provider_id: "claude".into(),
            runtime_available: true,
            auth_state: "signed-in".into(),
            connection_state: "connected".into(),
            auth_method: None,
            plan_type: None,
            source: Some("claude-usage-api".into()),
            last_synced_at: Some(100),
            bridge_installed: false,
            windows: vec![crate::provider_usage::ProviderQuotaWindow {
                id: "rolling".into(),
                label: "5시간 한도".into(),
                used_percent: 20.0,
                remaining_percent: 80.0,
                resets_at: Some(120),
                window_duration_mins: Some(300),
                model_group_id: None,
                model_group_label: None,
            }],
            message: String::new(),
            live_failure: None,
        };
        assert!(!super::claude_reset_due(&[snapshot.clone()], 119));
        assert!(super::claude_reset_due(&[snapshot], 120));
    }
}
