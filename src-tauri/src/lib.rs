#[cfg(feature = "native-oauth")]
mod credential_vault;
mod desktop_shell;
#[cfg(any(target_os = "macos", test))]
mod macos_menu;
#[cfg(feature = "native-oauth")]
mod oauth_callback;
#[cfg(feature = "native-oauth")]
mod provider_connection;
mod provider_usage;
mod antigravity;
mod usage_history;
mod standby;
#[cfg(any(target_os = "windows", test))]
mod taskbar_strip;
#[cfg(target_os = "windows")]
mod taskbar_window;
mod tray_badge;
#[cfg(any(target_os = "windows", target_os = "macos", test))]
mod usage_refresh;

#[cfg(feature = "native-oauth")]
use std::io::{Read, Write};
#[cfg(feature = "native-oauth")]
use std::net::TcpListener;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
#[cfg(feature = "native-oauth")]
use tauri::Runtime;
#[cfg(feature = "native-oauth")]
use tauri_plugin_deep_link::DeepLinkExt;
#[cfg(feature = "native-oauth")]
use url::Url;

#[derive(Default)]
pub struct AppState {
    #[cfg(feature = "native-oauth")]
    pending_oauth: Mutex<Option<oauth_callback::PendingOAuth>>,
    #[cfg(feature = "native-oauth")]
    loopback_listener: Mutex<Option<TcpListener>>,
    agy_lookup: Mutex<antigravity::Lookup>,
    pub(crate) ui: Mutex<standby::UiPrefs>,
    pub(crate) window_mode: Mutex<desktop_shell::WindowMode>,
    pub(crate) last_snapshots: Mutex<Vec<provider_usage::ProviderUsageSnapshot>>,
    pub(crate) history: Mutex<Vec<usage_history::UsageHistoryPoint>>,
    pub(crate) recreating: std::sync::atomic::AtomicBool,
    pub(crate) snapshot_requests: Mutex<std::collections::HashMap<String, u64>>,
    #[cfg(target_os = "windows")]
    pub(crate) strip: Mutex<Option<taskbar_window::StripHandle>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) strip_refresh_started: std::sync::atomic::AtomicBool,
}

impl AppState {
    fn with_prefs(prefs: standby::UiPrefs) -> Self {
        Self { ui: Mutex::new(prefs), history: Mutex::new(usage_history::load()), ..Self::default() }
    }

    pub(crate) fn boot_state(&self, mode: desktop_shell::WindowMode) -> standby::BootState {
        let prefs = self.ui.lock().map(|p| p.clone()).unwrap_or_default();
        let snapshots = self.last_snapshots.lock().map(|s| s.clone()).unwrap_or_default();
        standby::BootState { platform: std::env::consts::OS, theme: prefs.theme, solid: prefs.solid, standby: prefs.standby, strip: prefs.strip, mode: mode.slug(), snapshots }
    }

    /// Stores the newest snapshot for its provider and returns what was stored. A failed lookup
    /// keeps the previous verified windows (`provider_usage::keep_last_good`), so the strip,
    /// the tray badge, the WebView event and the command result all see the same value.
    pub(crate) fn remember_snapshot(
        &self,
        snapshot: provider_usage::ProviderUsageSnapshot,
    ) -> provider_usage::ProviderUsageSnapshot {
        let Ok(mut list) = self.last_snapshots.lock() else { return snapshot };
        let previous = list
            .iter()
            .position(|s| s.provider_id == snapshot.provider_id)
            .map(|index| list.remove(index));
        let stored = provider_usage::keep_last_good(previous.as_ref(), snapshot);
        list.push(stored.clone());
        stored
    }

    /// The value a superseded request reports without storing it. The connect flow still reads
    /// its `authState`, so a slow CLI must not look signed-out there either.
    pub(crate) fn with_last_good(
        &self,
        snapshot: provider_usage::ProviderUsageSnapshot,
    ) -> provider_usage::ProviderUsageSnapshot {
        let previous = self
            .last_snapshots
            .lock()
            .ok()
            .and_then(|list| list.iter().find(|s| s.provider_id == snapshot.provider_id).cloned());
        provider_usage::keep_last_good(previous.as_ref(), snapshot)
    }

    /// Numbers a snapshot request for one provider; only the newest number stays current.
    pub(crate) fn begin_snapshot_request(&self, provider_id: &str) -> u64 {
        match self.snapshot_requests.lock() {
            Ok(mut requests) => {
                let ticket = requests.get(provider_id).copied().unwrap_or(0) + 1;
                requests.insert(provider_id.to_string(), ticket);
                ticket
            }
            Err(_) => 0,
        }
    }

    pub(crate) fn snapshot_request_is_current(&self, provider_id: &str, ticket: u64) -> bool {
        self.snapshot_requests
            .lock()
            .map(|requests| requests.get(provider_id).copied() == Some(ticket))
            .unwrap_or(true)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialStatus {
    provider_id: String,
    available: bool,
    present: bool,
}

#[cfg(feature = "native-oauth")]
fn process_callback_urls<R: Runtime + 'static>(app: &AppHandle<R>, urls: Vec<url::Url>) {
    for url in urls {
        let result = {
            let state = app.state::<AppState>();
            oauth_callback::take_exchange(&state.pending_oauth, &url)
        };

        match result {
            Ok(exchange) => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    match oauth_callback::exchange_and_store(exchange).await {
                        Ok(event) => {
                            let _ = app_handle.emit("oauth-callback", event);
                        }
                        Err(error) => {
                            let _ = app_handle.emit(
                                "oauth-callback-rejected",
                                oauth_callback::OAuthCallbackRejected {
                                    reason: error.safe_code(),
                                },
                            );
                        }
                    }
                });
            }
            Err(error) => {
                let _ = app.emit(
                    "oauth-callback-rejected",
                    oauth_callback::OAuthCallbackRejected {
                        reason: error.safe_code(),
                    },
                );
            }
        }
    }
}

#[cfg(feature = "native-oauth")]
fn spawn_loopback_listener<R: Runtime + 'static>(app: AppHandle<R>, listener: TcpListener) {
    let _ = std::thread::Builder::new()
        .name("spectra-oauth-loopback".to_string())
        .spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };

            let mut buffer = [0_u8; 8 * 1024];
            let Ok(read) = stream.read(&mut buffer) else {
                return;
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let target = request
                .lines()
                .next()
                .and_then(|line| {
                    let mut parts = line.split_whitespace();
                    (parts.next() == Some("GET")).then(|| parts.next().unwrap_or_default())
                })
                .unwrap_or_default();
            if target.is_empty() || !target.starts_with(oauth_callback::CALLBACK_PATH) {
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }

            let Ok(callback_url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            };
            let body = "SPECTRA 로그인 완료. 이 창을 닫아도 됩니다.";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            process_callback_urls(&app, vec![callback_url]);
        });
}

#[cfg(feature = "native-oauth")]
#[tauri::command]
fn oauth_prepare(
    app: AppHandle,
    provider_id: String,
    state: State<'_, AppState>,
) -> Result<oauth_callback::OAuthPrepareResult, String> {
    let result =
        oauth_callback::prepare(&state.pending_oauth, &state.loopback_listener, provider_id)?;
    if result.callback_mode == "loopback" {
        let listener = state
            .loopback_listener
            .lock()
            .map_err(|_| "oauth loopback state unavailable".to_string())?
            .take();
        if let Some(listener) = listener {
            spawn_loopback_listener(app, listener);
        }
    }
    Ok(result)
}

#[cfg(not(feature = "native-oauth"))]
#[tauri::command]
fn oauth_prepare(provider_id: String) -> Result<serde_json::Value, String> {
    let _ = provider_id;
    // Marker consumed by src/integrations/oauth-messages.ts (describePrepareFailure).
    Err("native-oauth-disabled".to_string())
}

#[cfg(feature = "native-oauth")]
#[tauri::command]
fn credential_status(provider_id: String) -> Result<CredentialStatus, String> {
    match credential_vault::exists(&provider_id) {
        Ok(present) => Ok(CredentialStatus {
            provider_id,
            available: true,
            present,
        }),
        Err(credential_vault::VaultError::UnsupportedPlatform) => Ok(CredentialStatus {
            provider_id,
            available: false,
            present: false,
        }),
        Err(_) => Err("credential vault unavailable".to_string()),
    }
}

#[cfg(not(feature = "native-oauth"))]
#[tauri::command]
fn credential_status(provider_id: String) -> Result<CredentialStatus, String> {
    Ok(CredentialStatus { provider_id, available: false, present: false })
}

#[cfg(feature = "native-oauth")]
#[tauri::command]
fn credential_remove(provider_id: String) -> Result<(), String> {
    credential_vault::remove(&provider_id).map_err(|_| "credential removal failed".to_string())
}

#[cfg(not(feature = "native-oauth"))]
#[tauri::command]
fn credential_remove(provider_id: String) -> Result<(), String> {
    let _ = provider_id;
    Ok(())
}
/// Event carrying a fresh `ProviderUsageSnapshot` to the WebView. It also fires for
/// command-initiated lookups; the frontend applies whichever snapshot arrives last.
pub(crate) const PROVIDER_USAGE_EVENT: &str = "provider-usage-updated";

/// Shared by the `provider_usage_snapshot` command and the native refresh loop.
pub(crate) async fn refresh_provider(
    app: AppHandle,
    provider_id: String,
    live_ag: bool,
) -> Result<provider_usage::ProviderUsageSnapshot, String> {
    let ticket = app.state::<AppState>().begin_snapshot_request(&provider_id);
    let worker_provider_id = provider_id.clone();
    let handle = app.clone();
    let requested = std::time::Instant::now();
    let snapshot = tauri::async_runtime::spawn_blocking(move || {
        if worker_provider_id == "antigravity" {
            let state = handle.state::<AppState>();
            let mut lookup = state.agy_lookup.lock().unwrap_or_else(|err| err.into_inner());
            lookup.refresh(live_ag, requested)
        } else {
            provider_usage::snapshot(&worker_provider_id)
        }
    })
        .await
        .map_err(|_| "provider usage worker failed".to_string())?;
    // A newer request for the same provider may have finished first; the standby cache, the
    // tray badge, the strip and the WebView follow the newest request only. Either way the
    // caller receives the snapshot after `keep_last_good`, never the raw failed lookup.
    let state = app.state::<AppState>();
    if !state.snapshot_request_is_current(&provider_id, ticket) {
        return Ok(state.with_last_good(snapshot));
    }
    let snapshot = state.remember_snapshot(snapshot);
    if let Ok(mut history) = state.history.lock() {
        if usage_history::record(&mut history, &snapshot, provider_usage::unix_now()) && usage_history::save(&history).is_err() {
            eprintln!("spectra: quota history could not be saved");
        }
    }
    desktop_shell::update_tray_badge(&app);
    desktop_shell::update_taskbar_strip(&app);
    if let Err(error) = app.emit(PROVIDER_USAGE_EVENT, &snapshot) {
        eprintln!("spectra: provider usage event was not delivered: {error}");
    }
    Ok(snapshot)
}

#[tauri::command]
async fn provider_usage_snapshot(
    app: AppHandle,
    provider_id: String,
    cache_only: Option<bool>,
) -> Result<provider_usage::ProviderUsageSnapshot, String> {
    refresh_provider(app, provider_id, !cache_only.unwrap_or(false)).await
}

#[tauri::command]
fn get_usage_history(state: State<'_, AppState>) -> Result<Vec<usage_history::UsageHistoryPoint>, String> {
    let mut history = state.history.lock().map_err(|_| "quota history unavailable".to_string())?;
    usage_history::prune(&mut history, provider_usage::unix_now());
    Ok(history.clone())
}

#[tauri::command]
fn set_window_mode(app: AppHandle, mode: String) -> Result<(), String> {
    let mode = match mode.as_str() {
        "mini" => desktop_shell::WindowMode::Mini,
        "dashboard" => desktop_shell::WindowMode::Dashboard,
        _ => return Err("invalid window mode".into()),
    };
    desktop_shell::show_main_window(&app, mode).map_err(|_| "window mode could not be changed".into())
}

#[tauri::command]
fn set_window_pinned(app: AppHandle, pinned: bool) -> Result<bool, String> {
    let window = app.get_webview_window(desktop_shell::MAIN_WINDOW_LABEL).ok_or("main window unavailable")?;
    window.set_always_on_top(pinned).map_err(|_| "window pin could not be changed")?;
    Ok(pinned)
}

#[tauri::command]
fn provider_start_login(provider_id: String) -> provider_usage::ProviderActionResult {
    provider_usage::start_login(&provider_id)
}

#[tauri::command]
fn provider_install_bridge(provider_id: String) -> provider_usage::ProviderActionResult {
    provider_usage::install_bridge(&provider_id)
}

#[tauri::command]
fn provider_remove_bridge(provider_id: String) -> provider_usage::ProviderActionResult {
    provider_usage::remove_bridge(&provider_id)
}

fn locked_prefs<'a>(state: &'a State<'_, AppState>) -> Result<std::sync::MutexGuard<'a, standby::UiPrefs>, String> {
    state.ui.lock().map_err(|_| "ui preferences unavailable".to_string())
}

#[tauri::command]
fn get_ui_prefs(state: State<'_, AppState>) -> Result<standby::UiPrefs, String> {
    locked_prefs(&state).map(|prefs| prefs.clone())
}

fn apply_prefs(
    state: &State<'_, AppState>,
    update: impl FnOnce(&mut standby::UiPrefs),
) -> Result<standby::UiPrefs, String> {
    let updated = {
        let mut prefs = locked_prefs(state)?;
        update(&mut prefs);
        prefs.clone()
    };
    // The change takes effect immediately; persistence is best-effort so a disk
    // error never blocks theme or standby for the running session.
    if let Err(error) = standby::save_prefs(&updated) {
        eprintln!("spectra: ui preferences were not saved: {error}");
    }
    Ok(updated)
}

#[tauri::command]
fn set_ui_prefs(theme: String, solid: bool, _app: AppHandle, state: State<'_, AppState>) -> Result<standby::UiPrefs, String> {
    let prefs = apply_prefs(&state, |prefs| {
        prefs.theme = standby::normalize_theme(&theme).to_string();
        prefs.solid = solid;
    })?;
    #[cfg(target_os = "macos")]
    desktop_shell::apply_window_theme(&_app);
    Ok(prefs)
}

#[tauri::command]
fn set_standby(enabled: bool, state: State<'_, AppState>) -> Result<standby::UiPrefs, String> {
    apply_prefs(&state, |prefs| prefs.standby = enabled)
}

#[tauri::command]
fn set_strip(enabled: bool, app: AppHandle, state: State<'_, AppState>) -> Result<standby::UiPrefs, String> {
    let prefs = apply_prefs(&state, |prefs| prefs.strip = enabled)?;
    desktop_shell::update_taskbar_strip(&app);
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if enabled {
        desktop_shell::ensure_usage_refresh_loop(&app, false);
    }
    Ok(prefs)
}

// The Windows scheduler and the single-instance callback both include argv[0].
// Only a dedicated login invocation may suppress the mini window.
fn taskbar_only(args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> bool {
    let mut args = args.into_iter().skip(1);
    cfg!(target_os = "windows")
        && args.next().is_some_and(|arg| arg.as_ref() == "--taskbar-only")
        && args.next().is_none()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build());

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !taskbar_only(args) {
                let _ = desktop_shell::show_main_window(app, desktop_shell::WindowMode::Mini);
            }
        }));
    }

    let app = builder
        .on_window_event(|window, event| {
            if window.label() != desktop_shell::MAIN_WINDOW_LABEL {
                return;
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let standby = window
                    .app_handle()
                    .state::<AppState>()
                    .ui
                    .lock()
                    .map(|prefs| prefs.standby)
                    .unwrap_or(false);
                if let Some(webview) = window.app_handle().get_webview_window(desktop_shell::MAIN_WINDOW_LABEL) {
                    let _ = desktop_shell::dismiss(&webview, standby);
                }
            }
        })
        .manage(AppState::with_prefs(standby::load_prefs()))
        .invoke_handler(tauri::generate_handler![
            oauth_prepare,
            credential_status,
            credential_remove,
            provider_usage_snapshot,
            get_usage_history,
            set_window_mode,
            set_window_pinned,
            provider_start_login,
            provider_install_bridge,
            provider_remove_bridge,
            get_ui_prefs,
            set_ui_prefs,
            set_standby,
            set_strip
        ])
        .setup(|app| {
            desktop_shell::install(app)?;
            let login = taskbar_only(std::env::args_os());
            if !login {
                if let Err(error) = desktop_shell::create_initial_window(app.handle(), desktop_shell::WindowMode::Mini) {
                    // The tray remains available even if the first show fails.
                    eprintln!("spectra: main window could not be shown at startup: {error}");
                }
            }
            desktop_shell::update_taskbar_strip(app.handle());
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            if app.state::<AppState>().ui.lock().map(|prefs| prefs.strip).unwrap_or(false) {
                desktop_shell::ensure_usage_refresh_loop(app.handle(), login);
            }

            #[cfg(feature = "native-oauth")]
            {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                app.deep_link().register_all()?;

                let app_handle = app.handle().clone();
                if let Some(urls) = app.deep_link().get_current()? {
                    process_callback_urls(&app_handle, urls);
                }

                let event_app = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    process_callback_urls(&event_app, event.urls());
                });
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building SPECTRA native shell");

    app.run(|_app, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { has_visible_windows: false, .. } = event {
            let _ = desktop_shell::show_main_window(_app, desktop_shell::WindowMode::Mini);
        }
        if let tauri::RunEvent::ExitRequested { ref api, code: None, .. } = event {
            api.prevent_exit();
        }
        #[cfg(target_os = "windows")]
        if let tauri::RunEvent::Exit = event {
            if let Ok(mut slot) = _app.state::<AppState>().strip.lock() {
                if let Some(handle) = slot.take() {
                    handle.shutdown();
                }
            }
        }
    });
}

pub fn run_cli_mode() -> bool {
    provider_usage::run_statusline_bridge() || antigravity::run_statusline_bridge() || provider_usage::run_provider_snapshot_cli()
}

#[cfg(test)]
mod app_state_tests {
    use super::*;

    #[test]
    fn taskbar_only_is_exclusive_to_windows_login() {
        assert_eq!(taskbar_only(["SPECTRA.exe", "--taskbar-only"]), cfg!(target_os = "windows"));
        assert!(!taskbar_only(["SPECTRA.exe"]));
        assert!(!taskbar_only(["SPECTRA.exe", "spectra://open"]));
        assert!(!taskbar_only(["SPECTRA.exe", "--taskbar-only", "spectra://open"]));
        assert!(!taskbar_only(["SPECTRA.exe", "--taskbar-only-extra"]));
    }

    fn make_snapshot(provider_id: &str, message: &str) -> provider_usage::ProviderUsageSnapshot {
        provider_usage::ProviderUsageSnapshot {
            provider_id: provider_id.to_string(),
            runtime_available: true,
            auth_state: "authenticated".to_string(),
            connection_state: "connected".to_string(),
            auth_method: Some("oauth".to_string()),
            plan_type: Some("pro".to_string()),
            source: Some("bridge".to_string()),
            last_synced_at: Some(0),
            bridge_installed: true,
            windows: Vec::new(),
            message: message.to_string(),
            live_failure: None,
        }
    }

    #[test]
    fn remember_snapshot_replaces_same_provider_with_newer_payload() {
        let state = AppState::default();
        state.remember_snapshot(make_snapshot("codex", "first sync"));
        state.remember_snapshot(make_snapshot("codex", "second sync"));

        let snapshots = state.last_snapshots.lock().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].message, "second sync");
    }

    fn usage_window(remaining: f64) -> provider_usage::ProviderQuotaWindow {
        provider_usage::ProviderQuotaWindow {
            id: "weekly".to_string(),
            label: "주간 한도".to_string(),
            used_percent: 100.0 - remaining,
            remaining_percent: remaining,
            resets_at: None,
            window_duration_mins: Some(10_080),
            model_group_id: None,
            model_group_label: None,
        }
    }

    fn failed_lookup() -> provider_usage::ProviderUsageSnapshot {
        provider_usage::ProviderUsageSnapshot {
            auth_state: "unknown".to_string(),
            connection_state: "error".to_string(),
            source: None,
            last_synced_at: None,
            live_failure: Some("codex-app-server-timeout".to_string()),
            ..make_snapshot("codex", "Codex App Server 응답이 없어 이번 확인을 마치지 못했습니다.")
        }
    }

    #[test]
    fn remember_snapshot_stores_and_returns_the_same_last_good_value() {
        let state = AppState::default();
        state.remember_snapshot(provider_usage::ProviderUsageSnapshot { windows: vec![usage_window(55.0)], ..make_snapshot("codex", "synced") });

        let returned = state.remember_snapshot(failed_lookup());
        let stored = state.last_snapshots.lock().unwrap()[0].clone();
        assert_eq!(serde_json::to_value(&returned).unwrap(), serde_json::to_value(&stored).unwrap(),
            "the strip, the badge, the WebView event and the command result must agree");
        assert_eq!(returned.connection_state, "stale");
        assert_eq!(returned.windows[0].remaining_percent, 55.0);
        assert_eq!(returned.live_failure.as_deref(), Some("codex-app-server-timeout"));
        assert_eq!(state.last_snapshots.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_superseded_request_reports_the_last_good_value_without_storing_it() {
        let state = AppState::default();
        state.remember_snapshot(provider_usage::ProviderUsageSnapshot { windows: vec![usage_window(55.0)], ..make_snapshot("codex", "synced") });

        let reported = state.with_last_good(failed_lookup());
        assert_eq!(reported.connection_state, "stale");
        assert_eq!(reported.auth_state, "authenticated");
        let stored = state.last_snapshots.lock().unwrap()[0].clone();
        assert_eq!(stored.connection_state, "connected", "only the newest request may store");
    }

    #[test]
    fn boot_state_carries_mode_prefs_and_snapshots() {
        let state = AppState::default();
        *state.ui.lock().unwrap() = standby::UiPrefs {
            theme: "light".to_string(),
            solid: true,
            standby: true,
            strip: true,
        };
        state.remember_snapshot(make_snapshot("codex", "codex snapshot"));

        let boot = state.boot_state(desktop_shell::WindowMode::Dashboard);

        assert_eq!(boot.mode, "dashboard");
        assert_eq!(boot.theme, "light");
        assert!(boot.solid);
        assert!(boot.standby);
        assert!(boot.strip);
        assert_eq!(boot.snapshots.len(), 1);
        assert_eq!(boot.snapshots[0].provider_id, "codex");
    }

    #[test]
    fn snapshot_requests_are_numbered_per_provider() {
        let state = AppState::default();
        assert_eq!(state.begin_snapshot_request("codex"), 1);
        assert_eq!(state.begin_snapshot_request("codex"), 2);
        assert_eq!(state.begin_snapshot_request("claude"), 1);
    }

    #[test]
    fn superseded_snapshot_request_is_not_current() {
        let state = AppState::default();
        let first = state.begin_snapshot_request("codex");
        let second = state.begin_snapshot_request("codex");
        assert!(!state.snapshot_request_is_current("codex", first));
        assert!(state.snapshot_request_is_current("codex", second));
        assert!(!state.snapshot_request_is_current("claude", 1));
    }
}

#[cfg(all(test, not(feature = "native-oauth")))]
mod tests {
    use super::*;

    #[test]
    fn disabled_oauth_prepare_reports_marker() {
        assert_eq!(oauth_prepare("codex".to_string()).unwrap_err(), "native-oauth-disabled");
    }

    #[cfg(not(feature = "native-oauth"))]
    #[test]
    fn disabled_credential_status_reports_unavailable() {
        let status = credential_status("codex".to_string()).expect("stub never fails");
        assert_eq!(status.provider_id, "codex");
        assert!(!status.available);
        assert!(!status.present);
    }

    #[cfg(not(feature = "native-oauth"))]
    #[test]
    fn disabled_credential_remove_is_a_noop() {
        assert!(credential_remove("claude".to_string()).is_ok());
    }
}
