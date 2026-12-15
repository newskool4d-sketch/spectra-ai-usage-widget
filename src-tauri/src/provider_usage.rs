use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

const CLAUDE_BRIDGE_FLAG: &str = "--claude-statusline-bridge";
const PROVIDER_SNAPSHOT_FLAG: &str = "--provider-snapshot";
const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const STATUSLINE_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
// `claude auth status` starts the whole Claude Code CLI: 3.5–5.5 s under load (2026-10-03).
// It now runs only without a subscription login in the credentials file, with an expired
// access token (the probe renews it), or after a 401/403.
const CLAUDE_AUTH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_COMMAND_OUTPUT_BYTES: u64 = 256 * 1024;
const MAX_CODEX_RPC_STREAM_BYTES: u64 = 2 * 1024 * 1024;
const MAX_JSON_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STATUSLINE_INPUT_BYTES: u64 = 1024 * 1024;
const MAX_STATUSLINE_OUTPUT_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderQuotaWindow {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_group_label: Option<String>,
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<u64>,
    pub window_duration_mins: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageSnapshot {
    pub provider_id: String,
    pub runtime_available: bool,
    pub auth_state: String,
    /// `"error"` is reserved for a lookup that failed by itself (a slow or crashed CLI, a
    /// failed App Server RPC) and says nothing about the account. Account outcomes use
    /// `signed-out`, `not-installed` or `waiting-for-usage`. `keep_last_good` and every
    /// "사용량 확인 지연" label (strip, tray, window, next-action chip) rely on this split.
    pub connection_state: String,
    pub auth_method: Option<String>,
    pub plan_type: Option<String>,
    pub source: Option<String>,
    /// Data capture time (epoch seconds), never the time of a failed refresh attempt.
    pub last_synced_at: Option<u64>,
    pub bridge_installed: bool,
    pub windows: Vec<ProviderQuotaWindow>,
    pub message: String,
    /// Machine-readable reason the newest lookup could not deliver fresh windows
    /// (`None` on success). Read by the refresh scheduler and the freshness labels.
    pub live_failure: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderActionResult {
    pub provider_id: String,
    pub status: String,
    pub message: String,
}

#[derive(Clone, Debug)]
enum CommandKind {
    Direct,
    Cmd,
    PowerShell,
}

#[derive(Clone, Debug)]
struct CommandSpec {
    path: PathBuf,
    kind: CommandKind,
}

impl CommandSpec {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = match self.kind {
            // Rust 1.77.2+ spawns .bat/.cmd through cmd.exe itself with safe quoting
            // (BatBadBut mitigation), so paths with spaces work. Wrapping in our own
            // `cmd.exe /S /C` stripped the quotes around such paths and broke them.
            CommandKind::Direct | CommandKind::Cmd => Command::new(&self.path),
            CommandKind::PowerShell => {
                let mut command = Command::new("powershell.exe");
                command
                    .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                    .arg(&self.path);
                command
            }
        };
        command.args(args);
        #[cfg(target_os = "macos")]
        if let Ok(path) = env::join_paths(command_directories()) {
            // Finder does not inherit the interactive shell PATH. npm-installed CLIs
            // also need their Node runtime to be discoverable by `/usr/bin/env node`.
            command.env("PATH", path);
        }
        hide_window(&mut command);
        command
    }
}

#[cfg(target_os = "windows")]
fn hide_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn hide_window(_command: &mut Command) {}

fn resolve_command(name: &str) -> Option<CommandSpec> {
    let directories = command_directories();

    #[cfg(target_os = "windows")]
    return resolve_windows_command(name, &directories);

    #[cfg(not(target_os = "windows"))]
    {
        resolve_unix_command(name, &directories)
    }
}

fn command_directories() -> Vec<PathBuf> {
    let directories = env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect()).unwrap_or_default();
    #[cfg(target_os = "macos")]
    return mac_command_directories(directories, provider_home_dir().as_deref());
    #[cfg(not(target_os = "macos"))]
    directories
}

/// Keep explicit PATH precedence, then cover native CLI and Homebrew installs without
/// executing shell startup files or changing the user's global environment.
#[cfg(any(target_os = "macos", test))]
fn mac_command_directories(mut directories: Vec<PathBuf>, home: Option<&Path>) -> Vec<PathBuf> {
    directories.retain(|path| path.is_absolute());
    let mut fallback = Vec::new();
    if let Some(home) = home.filter(|home| home.is_absolute()) {
        fallback.extend([home.join(".local/bin"), home.join(".npm-global/bin"), home.join(".volta/bin")]);
        fallback.extend(nvm_bin_directories(home));
    }
    fallback.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    for path in fallback {
        if !directories.contains(&path) { directories.push(path); }
    }
    directories
}

/// nvm is only activated by shell startup files, which Finder never runs, so its CLIs and
/// their Node runtime have to be listed explicitly. Newest version first, as a shell would pick.
#[cfg(any(target_os = "macos", test))]
fn nvm_bin_directories(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(home.join(".nvm/versions/node")) else { return Vec::new(); };
    let mut versions: Vec<(Vec<u64>, PathBuf)> = entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let version = name.to_str()?.strip_prefix('v')?.split('.')
            .map(|part| part.parse().ok()).collect::<Option<Vec<u64>>>()?;
        Some((version, entry.path().join("bin")))
    }).collect();
    versions.sort_by(|left, right| right.0.cmp(&left.0));
    versions.into_iter().map(|(_, bin)| bin).collect()
}

#[cfg(unix)]
fn resolve_unix_command(name: &str, directories: &[PathBuf]) -> Option<CommandSpec> {
    use std::os::unix::fs::PermissionsExt;
    directories.iter().find_map(|directory| {
        let path = directory.join(name);
        let metadata = fs::metadata(&path).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .then_some(CommandSpec { path, kind: CommandKind::Direct })
    })
}

pub(crate) fn command_available(name: &str) -> bool {
    resolve_command(name).is_some()
}

pub(crate) fn provider_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    #[cfg(not(target_os = "windows"))]
    let home = env::var_os("HOME");
    home.filter(|home| !home.is_empty()).map(PathBuf::from)
}

#[cfg(target_os = "windows")]
fn resolve_windows_command(name: &str, directories: &[PathBuf]) -> Option<CommandSpec> {
    let candidates = [
        (format!("{name}.exe"), CommandKind::Direct),
        (format!("{name}.cmd"), CommandKind::Cmd),
        (format!("{name}.bat"), CommandKind::Cmd),
        (format!("{name}.ps1"), CommandKind::PowerShell),
    ];
    for directory in directories {
        for (candidate, kind) in &candidates {
            let path = directory.join(candidate);
            if path.is_file() {
                return Some(CommandSpec {
                    path,
                    kind: kind.clone(),
                });
            }
        }
    }
    None
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unavailable_snapshot(provider_id: &str, message: &str) -> ProviderUsageSnapshot {
    ProviderUsageSnapshot {
        provider_id: provider_id.to_string(),
        runtime_available: false,
        auth_state: "unknown".to_string(),
        connection_state: "not-installed".to_string(),
        auth_method: None,
        plan_type: None,
        source: None,
        last_synced_at: None,
        bridge_installed: false,
        windows: Vec::new(),
        message: message.to_string(),
        live_failure: Some("runtime-unavailable".to_string()),
    }
}

struct CodexRpc {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
}

impl CodexRpc {
    fn start(spec: &CommandSpec) -> Result<Self, String> {
        let mut child = spec
            .command(&["app-server", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "codex-app-server-start-failed".to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "codex-app-server-stdin-unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "codex-app-server-stdout-unavailable".to_string())?;
        let (sender, messages) = mpsc::channel();
        std::thread::Builder::new()
            .name("spectra-codex-app-server-reader".to_string())
            .spawn(move || {
                for line in BufReader::new(stdout)
                    .take(MAX_CODEX_RPC_STREAM_BYTES)
                    .lines()
                    .map_while(Result::ok)
                {
                    if let Ok(message) = serde_json::from_str::<Value>(&line) {
                        if sender.send(message).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|_| "codex-app-server-reader-failed".to_string())?;

        let mut rpc = Self {
            child,
            stdin,
            messages,
        };
        rpc.write(&json!({
            "method": "initialize",
            "id": 1,
            "params": {
                "clientInfo": {
                    "name": "spectra_usage_widget",
                    "title": "SPECTRA AI Usage Widget",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))?;
        rpc.wait_for(1)?;
        rpc.write(&json!({ "method": "initialized", "params": {} }))?;
        Ok(rpc)
    }

    fn write(&mut self, value: &Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.stdin, value)
            .map_err(|_| "codex-app-server-write-failed".to_string())?;
        self.stdin
            .write_all(b"\n")
            .and_then(|_| self.stdin.flush())
            .map_err(|_| "codex-app-server-write-failed".to_string())
    }

    fn request(&mut self, id: u64, method: &str, params: Option<Value>) -> Result<Value, String> {
        let mut request = Map::new();
        request.insert("method".to_string(), Value::String(method.to_string()));
        request.insert("id".to_string(), Value::Number(id.into()));
        if let Some(params) = params {
            request.insert("params".to_string(), params);
        }
        self.write(&Value::Object(request))?;
        self.wait_for(id)
    }

    fn wait_for(&mut self, id: u64) -> Result<Value, String> {
        let deadline = std::time::Instant::now() + RPC_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err("codex-app-server-timeout".to_string());
            }
            let message = self
                .messages
                .recv_timeout(remaining)
                .map_err(|_| "codex-app-server-timeout".to_string())?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if message.get("error").is_some() {
                return Err("codex-app-server-request-failed".to_string());
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

impl Drop for CodexRpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn quota_label(duration_mins: Option<u64>, fallback: &str) -> String {
    let Some(minutes) = duration_mins else {
        return fallback.to_string();
    };
    if minutes >= 7 * 24 * 60 && minutes % (7 * 24 * 60) == 0 {
        let weeks = minutes / (7 * 24 * 60);
        return if weeks == 1 {
            "주간 한도".to_string()
        } else {
            format!("{weeks}주 한도")
        };
    }
    if minutes >= 60 && minutes % 60 == 0 {
        return format!("{}시간 한도", minutes / 60);
    }
    format!("{minutes}분 한도")
}

fn quota_window(value: &Value, fallback_id: &str, fallback_label: &str) -> Option<ProviderQuotaWindow> {
    let used_percent = value.get("usedPercent")?.as_f64()?.clamp(0.0, 100.0);
    let duration = value.get("windowDurationMins").and_then(Value::as_u64);
    // Codex's "primary"/"secondary" API fields don't reliably correspond to
    // short/long windows — a plan can expose a single, week-long window as
    // "primary". Derive the id from the actual duration (the same signal
    // quota_label already uses) so a truly weekly window always lands under
    // the "weekly" id, regardless of which field it arrived in.
    let id = match duration {
        Some(minutes) if minutes >= 7 * 24 * 60 => "weekly".to_string(),
        Some(_) => "rolling".to_string(),
        None => fallback_id.to_string(),
    };
    Some(ProviderQuotaWindow {
        id,
        model_group_id: None,
        model_group_label: None,
        label: quota_label(duration, fallback_label),
        used_percent,
        remaining_percent: (100.0 - used_percent).clamp(0.0, 100.0),
        resets_at: value.get("resetsAt").and_then(Value::as_u64),
        window_duration_mins: duration,
    })
}

fn parse_codex_windows(result: &Value) -> Vec<ProviderQuotaWindow> {
    let limits = result
        .get("rateLimits")
        .filter(|value| value.is_object())
        .or_else(|| {
            result
                .get("rateLimitsByLimitId")
                .and_then(|value| value.get("codex"))
        });
    let Some(limits) = limits else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    if let Some(primary) = limits
        .get("primary")
        .and_then(|value| quota_window(value, "rolling", "단기 한도"))
    {
        windows.push(primary);
    }
    if let Some(secondary) = limits
        .get("secondary")
        .and_then(|value| quota_window(value, "weekly", "주간 한도"))
    {
        windows.push(secondary);
    }
    windows
}

fn codex_snapshot() -> ProviderUsageSnapshot {
    let Some(spec) = resolve_command("codex") else {
        return unavailable_snapshot("codex", "Codex CLI를 찾지 못했습니다.");
    };
    let mut rpc = match CodexRpc::start(&spec) {
        Ok(rpc) => rpc,
        Err(reason) => {
            return ProviderUsageSnapshot {
                provider_id: "codex".to_string(),
                runtime_available: true,
                auth_state: "unknown".to_string(),
                connection_state: "error".to_string(),
                auth_method: None,
                plan_type: None,
                source: None,
                last_synced_at: None,
                bridge_installed: false,
                windows: Vec::new(),
                message: format!("Codex App Server를 시작하지 못했습니다. ({reason})"),
                live_failure: Some(reason),
            }
        }
    };
    let account_result =
        match rpc.request(2, "account/read", Some(json!({ "refreshToken": false }))) {
            Ok(result) => result,
            Err(reason) => {
                return ProviderUsageSnapshot {
                    provider_id: "codex".to_string(),
                    runtime_available: true,
                    auth_state: "unknown".to_string(),
                    connection_state: "error".to_string(),
                    auth_method: None,
                    plan_type: None,
                    source: None,
                    last_synced_at: None,
                    bridge_installed: false,
                    windows: Vec::new(),
                    message: format!("Codex App Server 응답이 없어 이번 확인을 마치지 못했습니다. ({reason})"),
                    live_failure: Some(reason),
                }
            }
        };
    let Some(account) = account_result
        .get("account")
        .filter(|value| !value.is_null())
    else {
        return ProviderUsageSnapshot {
            provider_id: "codex".to_string(),
            runtime_available: true,
            auth_state: "signed-out".to_string(),
            connection_state: "signed-out".to_string(),
            auth_method: None,
            plan_type: None,
            source: None,
            last_synced_at: None,
            bridge_installed: false,
            windows: Vec::new(),
            message: "ChatGPT 계정 로그인이 필요합니다.".to_string(),
            live_failure: Some("codex-signed-out".to_string()),
        };
    };
    let account_type = account
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let plan_type = account
        .get("planType")
        .and_then(Value::as_str)
        .map(str::to_string);
    let subscription_auth = matches!(
        account_type.as_str(),
        "chatgpt" | "chatgptAuthTokens" | "agentIdentity" | "personalAccessToken"
    );
    if !subscription_auth {
        return ProviderUsageSnapshot {
            provider_id: "codex".to_string(),
            runtime_available: true,
            auth_state: "signed-in".to_string(),
            connection_state: "waiting-for-usage".to_string(),
            auth_method: Some(account_type),
            plan_type,
            source: None,
            last_synced_at: None,
            bridge_installed: false,
            windows: Vec::new(),
            message: "API 키가 아닌 ChatGPT 요금제 로그인이 필요합니다.".to_string(),
            live_failure: Some("codex-api-key-auth".to_string()),
        };
    }

    let limits = match rpc.request(3, "account/rateLimits/read", None) {
        Ok(result) => result,
        Err(reason) => {
            return ProviderUsageSnapshot {
                provider_id: "codex".to_string(),
                runtime_available: true,
                auth_state: "signed-in".to_string(),
                connection_state: "error".to_string(),
                auth_method: Some(account_type),
                plan_type,
                source: Some("codex-app-server".to_string()),
                last_synced_at: None,
                bridge_installed: false,
                windows: Vec::new(),
                message: format!("Codex 요금제 한도를 가져오지 못했습니다. ({reason})"),
                live_failure: Some(reason),
            }
        }
    };
    let windows = parse_codex_windows(&limits);
    let connected = !windows.is_empty();
    ProviderUsageSnapshot {
        provider_id: "codex".to_string(),
        runtime_available: true,
        auth_state: "signed-in".to_string(),
        connection_state: if connected {
            "connected"
        } else {
            "waiting-for-usage"
        }
        .to_string(),
        auth_method: Some(account_type),
        plan_type,
        source: Some("codex-app-server".to_string()),
        last_synced_at: connected.then(unix_now),
        bridge_installed: false,
        windows,
        message: if connected {
            "Codex 공식 요금제 한도를 동기화했습니다."
        } else {
            "계정은 연결됐지만 표시할 한도 창이 없습니다."
        }
        .to_string(),
        live_failure: None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAuthStatus {
    logged_in: bool,
    auth_method: Option<String>,
    subscription_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ClaudeRateWindow {
    used_percentage: f64,
    resets_at: Option<u64>,
}

/// A limit the usage endpoint scopes to one model (`limits[].scope.model`), such as the
/// weekly Fable allowance. `window_id` is `"rolling"` (session, five hours) or `"weekly"`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
struct ClaudeScopedWindow {
    group_id: String,
    group_label: String,
    window_id: String,
    used_percentage: f64,
    resets_at: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ClaudeUsageCache {
    captured_at: u64,
    five_hour: Option<ClaudeRateWindow>,
    seven_day: Option<ClaudeRateWindow>,
    /// Only the direct lookup fills this. The status line input carries no per-model limits,
    /// so a bridge write leaves it empty instead of pairing old values with a new capture time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scoped: Vec<ClaudeScopedWindow>,
}

fn claude_cache_is_stale(cache: &ClaudeUsageCache, source_is_live: bool, now: u64) -> bool {
    // A failed direct lookup must not make a recent fallback look freshly checked.
    !source_is_live || cache.captured_at > now || now.saturating_sub(cache.captured_at) > 24 * 60 * 60
        // Per-model limits stay out of this: `claude_windows` drops an expired one instead, so
        // an add-on value can never mark the account-wide windows stale.
        || [&cache.five_hour, &cache.seven_day].into_iter().flatten()
            .any(|window| window.resets_at.is_some_and(|reset| reset <= now))
}

fn claude_bridge_cache_is_stale(cache: &ClaudeUsageCache, bridge_installed: bool, now: u64) -> bool {
    !bridge_installed || cache.captured_at > now || now.saturating_sub(cache.captured_at) > 300
        || [&cache.five_hour, &cache.seven_day].into_iter().flatten()
            .any(|window| window.resets_at.is_some_and(|reset| reset <= now))
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeBridgeConfig {
    previous_status_line: Option<Value>,
    previous_command: Option<String>,
}

pub(crate) fn app_data_dir() -> Option<PathBuf> {
    if let Some(path) = env::var_os("SPECTRA_DATA_DIR") {
        return Some(PathBuf::from(path));
    }
    #[cfg(target_os = "windows")]
    if let Some(path) = env::var_os("LOCALAPPDATA") {
        return Some(PathBuf::from(path).join("SPECTRA"));
    }
    #[cfg(target_os = "macos")]
    return provider_home_dir().map(|path| path.join("Library/Application Support/SPECTRA"));
    #[cfg(not(target_os = "macos"))]
    provider_home_dir().map(|path| path.join(".local/share/spectra"))
}

fn claude_settings_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("SPECTRA_CLAUDE_SETTINGS") {
        return Some(PathBuf::from(path));
    }
    provider_home_dir().map(|path| path.join(".claude").join("settings.json"))
}

fn claude_cache_path() -> Option<PathBuf> {
    app_data_dir().map(|path| path.join("claude-usage.json"))
}

fn claude_bridge_config_path() -> Option<PathBuf> {
    app_data_dir().map(|path| path.join("claude-statusline-bridge.json"))
}

// --- Claude direct usage lookup --------------------------------------------
// The statusline bridge only receives data while a terminal Claude Code
// session is rendering its status line. To let the refresh button fetch the
// current windows on demand, we read the OAuth access token Claude Code keeps
// (its credentials file, or on macOS its login Keychain item) and query
// Anthropic's usage endpoint. The token is read per request and never persisted
// or logged by SPECTRA.

const CLAUDE_CREDENTIALS_ENV: &str = "SPECTRA_CLAUDE_CREDENTIALS";
/// Generic-password service under which Claude Code keeps its macOS login (account: the
/// macOS user name). Claude Code writes it with `/usr/bin/security`, whose access list
/// therefore already trusts that tool: reading through it raises no Keychain prompt and
/// widens no access (checked on macOS 27.2, 2026-11-13).
#[cfg(target_os = "macos")]
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
#[cfg(target_os = "macos")]
const CLAUDE_KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_USAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Live lookup failure code for an expired Claude Code access token. The scheduler retries on
/// the failure backoff or as soon as the credentials file changes, and both freshness labels
/// turn it into "로그인 갱신 필요".
pub const CLAUDE_TOKEN_EXPIRED: &str = "claude-oauth-token-expired";

fn claude_credentials_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os(CLAUDE_CREDENTIALS_ENV) {
        return Some(PathBuf::from(path));
    }
    provider_home_dir().map(|path| path.join(".claude").join(".credentials.json"))
}

/// Modification stamp (unix milliseconds) of the file at `path`, `None` when unreadable.
pub(crate) fn modified_stamp(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis() as u64)
}

/// Claude Code rewrites its credentials file whenever a session refreshes the OAuth token;
/// the refresh loop watches this stamp to retry right away instead of waiting out a backoff.
pub(crate) fn claude_credentials_modified() -> Option<u64> {
    claude_credentials_path().and_then(|path| modified_stamp(&path))
}

fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `auth_method` that `claude auth status` reports for a Claude.ai subscription login.
const CLAUDE_SUBSCRIPTION_AUTH_METHOD: &str = "claude.ai";

/// The subscription login Claude Code keeps in its credentials file. When it is present it
/// already answers what `claude auth status` would (signed in through Claude.ai, plan
/// `subscriptionType`), so the per-cycle CLI probe is skipped (spec 2026-09-18 §2-7,
/// corrected 2026-10-03).
#[derive(Debug, PartialEq)]
struct ClaudeOAuth {
    /// Access token, or `Err(CLAUDE_TOKEN_EXPIRED)` once it has expired.
    token: Result<String, String>,
    subscription_type: Option<String>,
}

/// `Err` means no readable subscription login: the file or the `claudeAiOauth` entry is
/// missing (API key or signed out) or the file was caught mid-rewrite. The caller then asks
/// the CLI instead of concluding signed-out.
fn read_claude_oauth_at(path: &Path, now_ms: u64) -> Result<ClaudeOAuth, String> {
    parse_claude_oauth(&read_json(path)?, now_ms)
}

/// Reads the Claude Code login: on macOS from the Keychain first, elsewhere (or when
/// `SPECTRA_CLAUDE_CREDENTIALS` points at a file) from the credentials file.
fn read_claude_login(now_ms: u64) -> Result<ClaudeOAuth, String> {
    let from_file = || {
        claude_credentials_path()
            .ok_or_else(|| "claude-credentials-path-unavailable".to_string())
            .and_then(|path| read_claude_oauth_at(&path, now_ms))
    };
    if cfg!(target_os = "macos") && env::var_os(CLAUDE_CREDENTIALS_ENV).is_none() {
        return choose_macos_claude_login(read_claude_oauth_keychain(now_ms), from_file);
    }
    from_file()
}

/// Current Claude Code keeps the macOS login in the Keychain; a `~/.claude/.credentials.json`
/// there is usually a leftover from an older version that nothing refreshes any more. Prefer
/// the Keychain, and accept the file only while its token is still valid, so an expired
/// leftover can neither freeze the values nor hide the status line fallback.
fn choose_macos_claude_login(
    keychain: Result<ClaudeOAuth, String>,
    file: impl FnOnce() -> Result<ClaudeOAuth, String>,
) -> Result<ClaudeOAuth, String> {
    match keychain {
        Ok(login) => Ok(login),
        Err(reason) => match file() {
            Ok(login) if login.token.is_ok() => Ok(login),
            _ => Err(reason),
        },
    }
}

#[cfg(target_os = "macos")]
fn read_claude_oauth_keychain(now_ms: u64) -> Result<ClaudeOAuth, String> {
    let account = env::var("USER")
        .ok()
        .filter(|user| !user.trim().is_empty())
        .ok_or_else(|| "claude-keychain-missing".to_string())?;
    let mut command = Command::new("/usr/bin/security");
    command
        .args(["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE, "-a", account.as_str(), "-w"])
        .stdin(Stdio::null());
    // The secret only passes through this buffer; it is never written or logged.
    let output = output_with_timeout(&mut command, CLAUDE_KEYCHAIN_TIMEOUT, MAX_JSON_FILE_BYTES)
        .map_err(|_| "claude-keychain-unavailable".to_string())?;
    if !output.status.success() {
        return Err("claude-keychain-missing".to_string());
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| "json-invalid".to_string())?;
    parse_claude_oauth(&value, now_ms)
}

#[cfg(not(target_os = "macos"))]
fn read_claude_oauth_keychain(_now_ms: u64) -> Result<ClaudeOAuth, String> {
    Err("claude-keychain-missing".to_string())
}

fn parse_claude_oauth(value: &Value, now_ms: u64) -> Result<ClaudeOAuth, String> {
    let oauth = value
        .get("claudeAiOauth")
        .ok_or_else(|| "claude-oauth-token-missing".to_string())?;
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| "claude-oauth-token-missing".to_string())?;
    let expired = oauth
        .get("expiresAt")
        .and_then(Value::as_u64)
        .is_some_and(|expires_at| expires_at <= now_ms);
    Ok(ClaudeOAuth {
        token: if expired { Err(CLAUDE_TOKEN_EXPIRED.to_string()) } else { Ok(token.to_string()) },
        subscription_type: oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .filter(|plan| !plan.trim().is_empty())
            .map(str::to_string),
    })
}

/// Parses an RFC 3339 timestamp such as `2026-08-23T19:10:00Z`,
/// `2026-08-23T19:10:00.123Z` or `2026-08-24T04:10:00+09:00` into unix
/// seconds. Sub-second precision is dropped. Returns `None` on any syntax
/// error rather than guessing.
pub(crate) fn parse_rfc3339_seconds(input: &str) -> Option<u64> {
    let input = input.trim();
    if input.len() < 20 {
        return None;
    }
    let bytes = input.as_bytes();
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        input.get(range)?.parse::<i64>().ok()
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = &input[19..];
    if rest.starts_with('.') {
        let digits = rest[1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        rest = &rest[1 + digits..];
    }
    let offset_seconds: i64 = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first() {
                Some(b'+') => 1,
                Some(b'-') => -1,
                _ => return None,
            };
            let rest_bytes = rest.as_bytes();
            if rest_bytes.len() != 6 || rest_bytes[3] != b':' {
                return None;
            }
            let oh = rest.get(1..3)?.parse::<i64>().ok()?;
            let om = rest.get(4..6)?.parse::<i64>().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from civil (Howard Hinnant's algorithm), valid for the proleptic Gregorian calendar.
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds;
    u64::try_from(seconds).ok()
}

fn parse_claude_reset(value: &Value) -> Option<u64> {
    value.get("resets_at").and_then(|reset| {
        reset
            .as_u64()
            .or_else(|| reset.as_str().and_then(parse_rfc3339_seconds))
    })
}

fn parse_claude_usage_window(value: &Value) -> Option<ClaudeRateWindow> {
    let used = value.get("utilization")?.as_f64()?.clamp(0.0, 100.0);
    Some(ClaudeRateWindow {
        used_percentage: used,
        resets_at: parse_claude_reset(value),
    })
}

const MAX_CLAUDE_SCOPED_WINDOWS: usize = 8;
const MAX_CLAUDE_MODEL_NAME_CHARS: usize = 40;

/// Model group id for a display name: lowercase ASCII letters and digits, other runs become
/// one hyphen (`"Fable"` → `"fable"`). `None` when nothing usable remains or the result would
/// collide with the id the frontend gives un-grouped windows.
fn claude_model_group_id(display_name: &str) -> Option<String> {
    let mut id = String::new();
    for character in display_name.chars() {
        if character.is_ascii_alphanumeric() {
            id.push(character.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-');
    (!id.is_empty() && id != "default").then(|| id.to_string())
}

/// Per-model limits from the endpoint's `limits` array (observed 2026-11-10: `kind`
/// `weekly_scoped`, `group` `weekly`, `scope.model.display_name` `Fable`). The account-wide
/// entries of the same array repeat `five_hour`/`seven_day` and are skipped; so is every entry
/// whose `group` is neither `session` nor `weekly`, because its window length is unknown.
fn parse_claude_scoped_limits(body: &Value) -> Vec<ClaudeScopedWindow> {
    let mut scoped: Vec<ClaudeScopedWindow> = Vec::new();
    for limit in body.get("limits").and_then(Value::as_array).into_iter().flatten() {
        let Some(label) = limit.pointer("/scope/model/display_name").and_then(Value::as_str).map(str::trim) else { continue };
        if label.chars().count() > MAX_CLAUDE_MODEL_NAME_CHARS || label.contains(['@', '\\', '\n', '\r']) {
            continue;
        }
        let Some(group_id) = claude_model_group_id(label) else { continue };
        let window_id = match limit.get("group").and_then(Value::as_str) {
            Some("session") => "rolling",
            Some("weekly") => "weekly",
            _ => continue,
        };
        let Some(used) = limit.get("percent").and_then(Value::as_f64).filter(|percent| percent.is_finite()) else { continue };
        if scoped.iter().any(|window| window.group_id == group_id && window.window_id == window_id) {
            continue;
        }
        scoped.push(ClaudeScopedWindow {
            group_id,
            group_label: label.to_string(),
            window_id: window_id.to_string(),
            used_percentage: used.clamp(0.0, 100.0),
            resets_at: parse_claude_reset(limit),
        });
        if scoped.len() == MAX_CLAUDE_SCOPED_WINDOWS {
            break;
        }
    }
    scoped
}

fn parse_claude_usage_response(body: &Value, now: u64) -> Option<ClaudeUsageCache> {
    let five_hour = body.get("five_hour").and_then(parse_claude_usage_window);
    let seven_day = body.get("seven_day").and_then(parse_claude_usage_window);
    (five_hour.is_some() || seven_day.is_some()).then(|| ClaudeUsageCache {
        captured_at: now,
        five_hour,
        seven_day,
        scoped: parse_claude_scoped_limits(body),
    })
}

/// Snapshot window for one Claude limit. `window_id` is `"rolling"` (five hours) or `"weekly"`;
/// `group` is the `(id, label)` of a per-model limit and `None` for the account-wide ones.
fn claude_quota_window(window_id: &str, group: Option<(&str, &str)>, used_percentage: f64, resets_at: Option<u64>) -> ProviderQuotaWindow {
    let used = used_percentage.clamp(0.0, 100.0);
    let weekly = window_id == "weekly";
    ProviderQuotaWindow {
        id: if weekly { "weekly" } else { "rolling" }.to_string(),
        model_group_id: group.map(|(id, _)| id.to_string()),
        model_group_label: group.map(|(_, label)| label.to_string()),
        label: if weekly { "주간 한도" } else { "5시간 한도" }.to_string(),
        used_percent: used,
        remaining_percent: (100.0 - used).clamp(0.0, 100.0),
        resets_at,
        window_duration_mins: Some(if weekly { 7 * 24 * 60 } else { 5 * 60 }),
    }
}

/// Account-wide windows first, then the per-model ones: the strip, the tray badge and the
/// history keys of the first two stay exactly as before. A per-model limit whose window has
/// already reset is left out until a new lookup reports it; it is never shown as today's value
/// and never affects the freshness of the account-wide windows.
fn claude_windows(cache: &ClaudeUsageCache, now: u64) -> Vec<ProviderQuotaWindow> {
    let mut windows = Vec::new();
    if let Some(window) = &cache.five_hour {
        windows.push(claude_quota_window("rolling", None, window.used_percentage, window.resets_at));
    }
    if let Some(window) = &cache.seven_day {
        windows.push(claude_quota_window("weekly", None, window.used_percentage, window.resets_at));
    }
    // The cache file is user-writable; accept only the two window ids the snapshot knows.
    for window in cache.scoped.iter()
        .filter(|window| matches!(window.window_id.as_str(), "rolling" | "weekly"))
        .filter(|window| !window.resets_at.is_some_and(|reset| reset <= now))
        .take(MAX_CLAUDE_SCOPED_WINDOWS)
    {
        windows.push(claude_quota_window(
            &window.window_id,
            Some((&window.group_id, &window.group_label)),
            window.used_percentage,
            window.resets_at,
        ));
    }
    windows
}

fn fetch_claude_usage_live(token: &str) -> Result<ClaudeUsageCache, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("SPECTRA/", env!("CARGO_PKG_VERSION")))
        .timeout(CLAUDE_USAGE_TIMEOUT)
        .build()
        .map_err(|_| "claude-usage-client-failed".to_string())?;
    let body = tauri::async_runtime::block_on(async {
        let response = client
            .get(CLAUDE_USAGE_URL)
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|_| "claude-usage-network-failed".to_string())?;
        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err("claude-usage-unauthorized".to_string());
        }
        if !status.is_success() {
            return Err(format!("claude-usage-http-{}", status.as_u16()));
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| "claude-usage-invalid-json".to_string())
    })?;
    parse_claude_usage_response(&body, unix_now()).ok_or_else(|| "claude-usage-no-windows".to_string())
}

pub(crate) fn read_json(path: &Path) -> Result<Value, String> {
    if fs::metadata(path)
        .map_err(|_| "json-read-failed".to_string())?
        .len()
        > MAX_JSON_FILE_BYTES
    {
        return Err("json-too-large".to_string());
    }
    let content = fs::read_to_string(path).map_err(|_| "json-read-failed".to_string())?;
    serde_json::from_str(&content).map_err(|_| "json-invalid".to_string())
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "json-parent-missing".to_string())?;
    fs::create_dir_all(parent).map_err(|_| "json-parent-create-failed".to_string())?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|_| "json-encode-failed".to_string())?;
    fs::write(path, bytes).map_err(|_| "json-write-failed".to_string())
}

fn claude_bridge_installed_at(settings_path: &Path) -> bool {
    read_json(settings_path)
        .ok()
        .and_then(|value| {
            value
                .get("statusLine")
                .and_then(|status| status.get("command"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|command| command.contains(CLAUDE_BRIDGE_FLAG))
}

fn claude_bridge_installed() -> bool {
    claude_settings_path()
        .as_deref()
        .is_some_and(claude_bridge_installed_at)
}

/// Spawns `command` and waits at most `timeout` for it, capping stdout at
/// `max_stdout` bytes. Used for short provider CLI probes such as
/// `claude auth status`, which previously could hang the refresh forever.
fn output_with_timeout(command: &mut Command, timeout: Duration, max_stdout: u64) -> Result<Output, String> {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "provider-command-failed".to_string())?;
    wait_with_timeout(child, None, timeout, max_stdout)
}

#[cfg(target_os = "windows")]
mod command_pipe {
    use std::io::{self, Read};
    use std::os::windows::io::AsRawHandle;
    use std::process::{ChildStdin, ChildStdout};
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows_sys::Win32::System::Pipes::{PeekNamedPipe, SetNamedPipeHandleState, PIPE_NOWAIT};

    pub fn prepare(_stdout: &ChildStdout, stdin: Option<&ChildStdin>) -> io::Result<()> {
        if let Some(stdin) = stdin {
            // Anonymous pipes support this mode too. Only the parent's write handle changes;
            // a full pipe returns a short/zero write instead of blocking the deadline loop.
            let ok = unsafe {
                SetNamedPipeHandleState(stdin.as_raw_handle(), &PIPE_NOWAIT, std::ptr::null(), std::ptr::null())
            };
            if ok == 0 { return Err(io::Error::last_os_error()); }
        }
        Ok(())
    }

    pub fn read(stdout: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
        let mut available = 0;
        // This is the sole reader of this handle. Reading at most the available byte count
        // cannot wait for a descendant that inherited the other end of the pipe.
        let ok = unsafe {
            PeekNamedPipe(stdout.as_raw_handle(), std::ptr::null_mut(), 0,
                std::ptr::null_mut(), &mut available, std::ptr::null_mut())
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) { Ok(0) } else { Err(error) };
        }
        if available == 0 { return Err(io::ErrorKind::WouldBlock.into()); }
        let count = buffer.len().min(available as usize);
        stdout.read(&mut buffer[..count])
    }
}

#[cfg(unix)]
mod command_pipe {
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::process::{ChildStdin, ChildStdout};

    fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
        // The parent owns these pipe ends for the entire exchange; preserve other flags.
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        if flags == -1 { return Err(io::Error::last_os_error()); }
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn prepare(stdout: &ChildStdout, stdin: Option<&ChildStdin>) -> io::Result<()> {
        nonblocking(stdout)?;
        if let Some(stdin) = stdin { nonblocking(stdin)?; }
        Ok(())
    }

    pub fn read(stdout: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
        stdout.read(buffer)
    }
}

/// One deadline covers input delivery, process exit and output EOF, including inherited pipes.
/// Nonblocking I/O avoids both pipe-buffer deadlocks and abandoned reader/writer threads.
fn wait_with_timeout(mut child: Child, input: Option<&[u8]>, timeout: Duration, max_stdout: u64) -> Result<Output, String> {
    let deadline = Instant::now() + timeout;
    let result = (|| {
        let mut stdout = child.stdout.take().ok_or_else(|| "provider-command-failed".to_string())?;
        let mut stdin = if input.is_some() {
            Some(child.stdin.take().ok_or_else(|| "provider-command-failed".to_string())?)
        } else {
            None
        };
        command_pipe::prepare(&stdout, stdin.as_ref()).map_err(|_| "provider-command-failed".to_string())?;
        let input = input.unwrap_or_default();
        let mut sent = 0;
        let mut output = Vec::new();
        let mut buffer = [0_u8; 8192];
        let mut eof = false;
        let mut status = None;
        loop {
            if Instant::now() >= deadline {
                return Err("provider-command-timeout".to_string());
            }
            let mut progressed = false;
            if let Some(writer) = stdin.as_mut() {
                if sent < input.len() {
                    let end = input.len().min(sent + buffer.len());
                    match writer.write(&input[sent..end]) {
                        Ok(count) => { sent += count; progressed = count > 0; }
                        Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => {}
                        Err(_) => return Err("provider-command-failed".to_string()),
                    }
                }
                if sent == input.len() {
                    drop(stdin.take()); // Deliver EOF to commands which read stdin to completion.
                    progressed = true;
                }
            }
            if !eof {
                let limit = (max_stdout.saturating_sub(output.len() as u64).min(buffer.len() as u64 - 1) + 1) as usize;
                match command_pipe::read(&mut stdout, &mut buffer[..limit]) {
                    Ok(0) => { eof = true; progressed = true; }
                    Ok(count) => {
                        output.extend_from_slice(&buffer[..count]);
                        if output.len() as u64 > max_stdout {
                            return Err("provider-command-output-too-large".to_string());
                        }
                        progressed = true;
                    }
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => {}
                    Err(_) => return Err("provider-command-failed".to_string()),
                }
            }
            if status.is_none() {
                status = child.try_wait().map_err(|_| "provider-command-failed".to_string())?;
            }
            if let Some(status) = status {
                if stdin.is_some() { return Err("provider-command-failed".to_string()); }
                if eof { return Ok(Output { status, stdout: output, stderr: Vec::new() }); }
            }
            if !progressed {
                std::thread::sleep(Duration::from_millis(15).min(deadline.saturating_duration_since(Instant::now())));
            }
        }
    })();
    if result.is_err() {
        // Reap the direct child on every failure, including pipe setup and output-limit errors.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Non-interactive quota command only. Prefer the Windows installer location
/// even when the running desktop session has not picked up a new PATH.
pub(crate) fn agy_usage(dir: &Path) -> Result<Vec<u8>, &'static str> {
    #[cfg(windows)]
    let installed = env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .map(|p| p.join("agy").join("bin").join("agy.exe"))
        .filter(|p| p.is_absolute() && p.is_file())
        .map(|path| CommandSpec { path, kind: CommandKind::Direct });
    #[cfg(not(windows))]
    let installed: Option<CommandSpec> = None;
    let spec = installed.or_else(|| resolve_command("agy"))
        .filter(|s| s.path.is_absolute() && matches!(s.kind, CommandKind::Direct))
        .ok_or("agy-unavailable")?;
    let mut command = spec.command(&["usage", "--json"]);
    command.current_dir(dir).stdin(Stdio::null());
    let output = output_with_timeout(&mut command, Duration::from_secs(20), MAX_COMMAND_OUTPUT_BYTES)
        .map_err(|_| "agy-command")?;
    if !output.status.success() { return Err("agy-failed"); }
    Ok(output.stdout)
}

fn command_output(spec: &CommandSpec, args: &[&str]) -> Result<Output, String> {
    let mut command = spec.command(args);
    command.stdin(Stdio::null());
    output_with_timeout(&mut command, CLAUDE_AUTH_TIMEOUT, MAX_COMMAND_OUTPUT_BYTES)
}

fn claude_live_failure_hint(error: Option<&str>) -> Option<&'static str> {
    match error {
        Some(CLAUDE_TOKEN_EXPIRED) => {
            Some("Claude Code 로그인 갱신이 필요합니다. 토큰이 만료되어 자동 갱신을 다시 시도합니다. 계속되면 Claude Code를 한 번 실행해 주세요.")
        }
        Some("claude-usage-unauthorized") => {
            Some("Claude 사용량 조회를 위한 로그인이 필요합니다. 조회가 거부되어 Claude Code에서 다시 로그인해 주세요.")
        }
        Some("claude-usage-network-failed") => Some("Claude 사용량 서버에 연결하지 못했습니다."),
        Some("json-read-failed") | Some("claude-oauth-token-missing") => {
            Some("Claude Code 로그인 정보를 찾지 못해 상태선 캐시만 사용합니다.")
        }
        Some(_) => Some("Claude 사용량 직접 조회에 실패해 상태선 캐시만 사용합니다."),
        None => None,
    }
}

/// Runs `claude auth status`. `Err` when the CLI did not answer (spawn failure or timeout);
/// `Ok(None)` when it answered that no account is signed in.
fn probe_claude_auth(spec: &CommandSpec) -> Result<Option<ClaudeAuthStatus>, ()> {
    let output = command_output(spec, &["auth", "status"]).map_err(|_| ())?;
    Ok(serde_json::from_slice::<ClaudeAuthStatus>(&output.stdout)
        .ok()
        .filter(|status| status.logged_in && output.status.success()))
}

/// The CLI probe itself failed. This is a lookup failure, not an account state, so it is
/// `"error"` and `keep_last_good` keeps the last verified windows on screen.
fn claude_probe_failed_snapshot(bridge_installed: bool) -> ProviderUsageSnapshot {
    ProviderUsageSnapshot {
        provider_id: "claude".to_string(),
        runtime_available: true,
        auth_state: "unknown".to_string(),
        connection_state: "error".to_string(),
        auth_method: None,
        plan_type: None,
        source: None,
        last_synced_at: None,
        bridge_installed,
        windows: Vec::new(),
        message: "Claude Code 응답이 없어 이번 확인을 마치지 못했습니다. 잠시 뒤 다시 확인합니다.".to_string(),
        live_failure: Some("claude-auth-status-failed".to_string()),
    }
}

fn claude_signed_out_snapshot(bridge_installed: bool) -> ProviderUsageSnapshot {
    ProviderUsageSnapshot {
        provider_id: "claude".to_string(),
        runtime_available: true,
        auth_state: "signed-out".to_string(),
        connection_state: "signed-out".to_string(),
        auth_method: None,
        plan_type: None,
        source: None,
        last_synced_at: None,
        bridge_installed,
        windows: Vec::new(),
        message: "Claude Pro/Max 계정 로그인이 필요합니다.".to_string(),
        live_failure: Some("claude-signed-out".to_string()),
    }
}

fn claude_snapshot() -> ProviderUsageSnapshot {
    let Some(spec) = resolve_command("claude") else {
        return unavailable_snapshot("claude", "Claude Code를 찾지 못했습니다.");
    };
    let bridge_installed = claude_bridge_installed();

    // Prefer a direct lookup so the refresh button works even when no terminal
    // Claude Code session is rendering the status line. On success the result
    // is written to the same cache the statusline bridge uses, so both paths
    // stay consistent; on failure we fall back to whatever the bridge last
    // recorded and surface the reason.
    let login = read_claude_login(unix_now_millis());
    // On macOS the login comes from Claude Code's Keychain item, read per request and never
    // copied. Only the live lookup sees per-model limits (Fable); the status line carries the
    // account-wide windows alone. Without a readable login the status line stays primary.
    let bridge_is_primary = cfg!(target_os = "macos") && login.is_err();
    let (auth_method, plan_type, live_result) = match login {
        // The credentials file already says signed in through Claude.ai and names the plan,
        // so no CLI start is needed on this two-minute path.
        Ok(mut oauth) => {
            // The access token lasts eight hours and only a Claude Code process renews it.
            // When none has run, the file stays expired for hours and the values freeze, so
            // ask the CLI once: `claude auth status` rewrites the credentials with a fresh
            // token (about 1 s, verified 2026-10-29) and the live lookup continues on this
            // same pass. A CLI that does not answer retries on the scheduler's failure backoff
            // and keeps the cache fallback below.
            if oauth.token.as_ref().err().map(String::as_str) == Some(CLAUDE_TOKEN_EXPIRED) {
                match probe_claude_auth(&spec) {
                    Ok(None) => return claude_signed_out_snapshot(bridge_installed),
                    Ok(Some(_)) => {
                        if let Ok(refreshed) = read_claude_login(unix_now_millis()) {
                            oauth = refreshed;
                        }
                    }
                    Err(()) => {}
                }
            }
            let live_result = oauth.token.and_then(|token| fetch_claude_usage_live(&token));
            // A rejected token can mean the login ended elsewhere; only the CLI can tell.
            // A slow or failed probe keeps the cache fallback below.
            if live_result.as_ref().err().map(String::as_str) == Some("claude-usage-unauthorized")
                && matches!(probe_claude_auth(&spec), Ok(None))
            {
                return claude_signed_out_snapshot(bridge_installed);
            }
            (Some(CLAUDE_SUBSCRIPTION_AUTH_METHOD.to_string()), oauth.subscription_type, live_result)
        }
        // No readable subscription login (API key, signed out, or a file caught mid-rewrite):
        // the CLI decides, and the lookup falls back to the cache with this reason.
        Err(reason) => match probe_claude_auth(&spec) {
            Err(()) => return claude_probe_failed_snapshot(bridge_installed),
            Ok(None) => return claude_signed_out_snapshot(bridge_installed),
            Ok(Some(status)) => (status.auth_method, status.subscription_type, Err(reason)),
        },
    };
    let live_error = if bridge_is_primary { None } else { live_result.as_ref().err().cloned() };
    let source_is_live = live_result.is_ok();
    let cache = match live_result {
        Ok(fresh) => {
            if let (Some(path), Ok(value)) = (claude_cache_path(), serde_json::to_value(&fresh)) {
                let _ = write_json(&path, &value);
            }
            Some(fresh)
        }
        Err(_) => claude_cache_path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|content| serde_json::from_str::<ClaudeUsageCache>(&content).ok()),
    };
    let mut windows = Vec::new();
    let mut captured_at = None;
    let mut stale = false;
    if let Some(cache) = cache {
        captured_at = Some(cache.captured_at);
        let now = unix_now();
        stale = if bridge_is_primary {
            claude_bridge_cache_is_stale(&cache, bridge_installed, now)
        } else {
            claude_cache_is_stale(&cache, source_is_live, now)
        };
        windows = claude_windows(&cache, now);
    }
    let has_usage = !windows.is_empty();
    let connection_state = if has_usage && stale {
        "stale"
    } else if has_usage {
        "connected"
    } else {
        "waiting-for-usage"
    };
    let live_failure_hint = claude_live_failure_hint(live_error.as_deref());
    let mut message = if source_is_live {
        "Claude 공식 사용량을 직접 조회했습니다.".to_string()
    } else if !has_usage {
        match live_failure_hint {
            Some(hint) if bridge_installed => format!("{hint} 터미널 Claude Code에서 응답을 한 번 받으면 동기화됩니다."),
            Some(hint) => format!("{hint} 사용량 브리지를 설치하면 Claude Code 사용 시 자동 동기화됩니다."),
            None if !bridge_installed => "로그인은 확인됐습니다. 사용량 브리지를 설치하면 5시간·주간 한도를 표시합니다.".to_string(),
            None => "브리지 설치 완료. Claude Code에서 응답을 한 번 받은 뒤 동기화됩니다.".to_string(),
        }
    } else if stale {
        match live_failure_hint {
            Some(hint) => format!("{hint} 마지막 동기화 값을 표시합니다."),
            None => "마지막 Claude Code 활동 이후 한도 창이 갱신되지 않았습니다.".to_string(),
        }
    } else {
        "Claude Code 공식 상태선 한도를 동기화했습니다.".to_string()
    };
    if env::var_os("ANTHROPIC_API_KEY").is_some() {
        message.push_str(" ANTHROPIC_API_KEY가 구독 로그인보다 우선할 수 있습니다.");
    }
    ProviderUsageSnapshot {
        provider_id: "claude".to_string(),
        runtime_available: true,
        auth_state: "signed-in".to_string(),
        connection_state: connection_state.to_string(),
        auth_method,
        plan_type,
        source: has_usage.then(|| {
            if source_is_live {
                "claude-usage-api".to_string()
            } else {
                "claude-statusline".to_string()
            }
        }),
        last_synced_at: captured_at,
        bridge_installed,
        windows,
        message,
        live_failure: live_error,
    }
}

pub fn snapshot(provider_id: &str) -> ProviderUsageSnapshot {
    match provider_id {
        "antigravity" => crate::antigravity::snapshot(),
        "codex" => codex_snapshot(),
        "claude" => claude_snapshot(),
        _ => unavailable_snapshot(provider_id, "지원하지 않는 공급자입니다."),
    }
}

/// A lookup that failed by itself (`connection_state == "error"`) says nothing about the
/// account or the plan, so the last verified windows stay on screen as `stale` instead of
/// blanking the strip, the tray badge and the window. Account outcomes (signed-out,
/// not-installed, waiting-for-usage) still replace them. `live_failure` keeps the new code so
/// the refresh scheduler backs off, and `last_synced_at` keeps the capture time of the
/// carried windows across repeated failures.
pub(crate) fn keep_last_good(previous: Option<&ProviderUsageSnapshot>, fresh: ProviderUsageSnapshot) -> ProviderUsageSnapshot {
    if fresh.connection_state != "error" || !fresh.windows.is_empty() {
        return fresh;
    }
    let Some(previous) = previous.filter(|previous| previous.provider_id == fresh.provider_id && !previous.windows.is_empty()) else {
        return fresh;
    };
    let ProviderUsageSnapshot { provider_id, runtime_available, auth_state, auth_method, plan_type, bridge_installed, message, live_failure, .. } = fresh;
    ProviderUsageSnapshot {
        provider_id,
        runtime_available,
        auth_state: if auth_state == "unknown" { previous.auth_state.clone() } else { auth_state },
        connection_state: "stale".to_string(),
        auth_method: auth_method.or_else(|| previous.auth_method.clone()),
        plan_type: plan_type.or_else(|| previous.plan_type.clone()),
        source: previous.source.clone(),
        last_synced_at: previous.last_synced_at,
        bridge_installed,
        windows: previous.windows.clone(),
        message: format!("{message} 마지막 동기화 값을 표시합니다."),
        live_failure,
    }
}

/// A carried (`stale`) value whose window has already reset is not today's value: the strip,
/// the tray badge and the window show "—" for it until a new lookup succeeds. Fresh
/// (`connected`) values are refreshed at the reset boundary and stay as they are.
pub(crate) fn stale_window_reset_passed(snapshot: &ProviderUsageSnapshot, window: &ProviderQuotaWindow, now: u64) -> bool {
    snapshot.connection_state == "stale" && window.resets_at.is_some_and(|reset| reset <= now)
}

pub fn start_login(provider_id: &str) -> ProviderActionResult {
    if provider_id == "antigravity" {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-supported".to_string(),
            message: "Antigravity CLI(agy)에서 공식 로그인을 완료한 뒤 사용량 연결을 눌러 주세요.".to_string(),
        };
    }
    let (command_name, args): (&str, &[&str]) = match provider_id {
        "codex" => ("codex", &["login"]),
        "claude" => ("claude", &["auth", "login"]),
        _ => {
            return ProviderActionResult {
                provider_id: provider_id.to_string(),
                status: "not-supported".to_string(),
                message: "지원하지 않는 공급자입니다.".to_string(),
            }
        }
    };
    let Some(spec) = resolve_command(command_name) else {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-installed".to_string(),
            message: format!("{command_name} CLI를 찾지 못했습니다."),
        };
    };
    match spec
        .command(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "login-started".to_string(),
            message: "공식 브라우저 로그인을 시작했습니다. 완료되면 자동으로 다시 확인합니다."
                .to_string(),
        },
        Err(_) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-available".to_string(),
            message: "공식 로그인 프로세스를 시작하지 못했습니다.".to_string(),
        },
    }
}

fn claude_bridge_command(executable: &Path) -> Result<String, String> {
    let executable = executable.to_str().filter(|path| !path.contains(['\0', '\n', '\r']))
        .ok_or_else(|| "claude-executable-path-invalid".to_string())?;
    #[cfg(target_os = "windows")]
    { Ok(format!("\"{}\" {CLAUDE_BRIDGE_FLAG}", executable.replace('"', ""))) }
    #[cfg(not(target_os = "windows"))]
    { Ok(format!("'{}' {CLAUDE_BRIDGE_FLAG}", executable.replace('\'', "'\"'\"'"))) }
}

fn install_claude_bridge_at(
    settings_path: &Path,
    bridge_config_path: &Path,
    executable: &Path,
) -> Result<(), String> {
    let command = claude_bridge_command(executable)?;
    let mut settings = if settings_path.exists() {
        read_json(settings_path)?
    } else {
        Value::Object(Map::new())
    };
    let settings_object = settings
        .as_object_mut()
        .ok_or_else(|| "claude-settings-invalid".to_string())?;
    let previous = settings_object.get("statusLine").cloned();
    if previous
        .as_ref()
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .is_some_and(|command| command.contains(CLAUDE_BRIDGE_FLAG))
    {
        // Reconnecting after moving a macOS .app must update its absolute path while
        // preserving the original user status line stored in the first backup.
        let _: ClaudeBridgeConfig = serde_json::from_value(read_json(bridge_config_path)
            .map_err(|_| "claude-bridge-config-missing".to_string())?)
            .map_err(|_| "claude-bridge-config-invalid".to_string())?;
        settings_object.get_mut("statusLine").and_then(Value::as_object_mut)
            .ok_or_else(|| "claude-statusline-invalid".to_string())?
            .insert("command".to_string(), Value::String(command));
        return write_json(settings_path, &settings);
    }
    if previous
        .as_ref()
        .is_some_and(|value| value.get("type").and_then(Value::as_str) != Some("command"))
    {
        return Err("claude-statusline-type-unsupported".to_string());
    }
    let previous_command = previous
        .as_ref()
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let bridge_config = ClaudeBridgeConfig {
        previous_status_line: previous.clone(),
        previous_command,
    };
    write_json(
        bridge_config_path,
        &serde_json::to_value(bridge_config).map_err(|_| "bridge-config-invalid".to_string())?,
    )?;

    let mut status_line = previous
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    status_line.insert("type".to_string(), Value::String("command".to_string()));
    status_line.insert("command".to_string(), Value::String(command));
    settings_object.insert("statusLine".to_string(), Value::Object(status_line));
    write_json(settings_path, &settings)
}

fn remove_claude_bridge_at(settings_path: &Path, bridge_config_path: &Path) -> Result<(), String> {
    if !settings_path.exists() {
        return Ok(());
    }
    let mut settings = read_json(settings_path)?;
    let settings_object = settings
        .as_object_mut()
        .ok_or_else(|| "claude-settings-invalid".to_string())?;
    let active_bridge = settings_object
        .get("statusLine")
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .is_some_and(|command| command.contains(CLAUDE_BRIDGE_FLAG));
    if !active_bridge {
        return Err("claude-bridge-not-active".to_string());
    }
    let config = serde_json::from_value::<ClaudeBridgeConfig>(read_json(bridge_config_path)?)
        .map_err(|_| "claude-bridge-config-invalid".to_string())?;
    if let Some(previous) = config.previous_status_line {
        settings_object.insert("statusLine".to_string(), previous);
    } else {
        settings_object.remove("statusLine");
    }
    write_json(settings_path, &settings)
}

pub fn install_bridge(provider_id: &str) -> ProviderActionResult {
    if provider_id == "antigravity" { return crate::antigravity::install_bridge(); }
    if provider_id != "claude" {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-supported".to_string(),
            message: "이 공급자는 별도 사용량 브리지가 필요하지 않습니다.".to_string(),
        };
    }
    let Some(settings_path) = claude_settings_path() else {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-available".to_string(),
            message: "Claude 설정 경로를 찾지 못했습니다.".to_string(),
        };
    };
    let Some(config_path) = claude_bridge_config_path() else {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-available".to_string(),
            message: "SPECTRA 데이터 경로를 찾지 못했습니다.".to_string(),
        };
    };
    let executable = match env::current_exe() {
        Ok(path) => path,
        Err(_) => {
            return ProviderActionResult {
                provider_id: provider_id.to_string(),
                status: "not-available".to_string(),
                message: "SPECTRA 실행 경로를 확인하지 못했습니다.".to_string(),
            }
        }
    };
    match install_claude_bridge_at(&settings_path, &config_path, &executable) {
        Ok(()) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "bridge-installed".to_string(),
            message: "Claude 상태선 브리지를 설치했습니다. 기존 상태선 출력은 보존됩니다."
                .to_string(),
        },
        Err(_) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-available".to_string(),
            message: "Claude 설정을 보존하며 브리지를 설치하지 못했습니다.".to_string(),
        },
    }
}

pub fn remove_bridge(provider_id: &str) -> ProviderActionResult {
    if provider_id == "antigravity" { return crate::antigravity::remove_bridge(); }
    if provider_id != "claude" {
        return ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-supported".to_string(),
            message: "Codex 자격 증명은 공식 도구가 계속 관리합니다.".to_string(),
        };
    }
    let result = claude_settings_path()
        .zip(claude_bridge_config_path())
        .ok_or_else(|| "bridge-path-unavailable".to_string())
        .and_then(|(settings, config)| remove_claude_bridge_at(&settings, &config));
    match result {
        Ok(()) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "bridge-removed".to_string(),
            message: "Claude 브리지를 제거하고 이전 상태선 설정을 복원했습니다.".to_string(),
        },
        Err(_) => ProviderActionResult {
            provider_id: provider_id.to_string(),
            status: "not-available".to_string(),
            message: "Claude 상태선 설정을 복원하지 못했습니다.".to_string(),
        },
    }
}

fn extract_claude_cache(input: &Value) -> Option<ClaudeUsageCache> {
    let limits = input.get("rate_limits")?;
    let parse_window = |name: &str| -> Option<ClaudeRateWindow> {
        let value = limits.get(name)?;
        Some(ClaudeRateWindow {
            used_percentage: value.get("used_percentage")?.as_f64()?.clamp(0.0, 100.0),
            resets_at: value.get("resets_at").and_then(Value::as_u64),
        })
    };
    let five_hour = parse_window("five_hour");
    let seven_day = parse_window("seven_day");
    (five_hour.is_some() || seven_day.is_some()).then(|| ClaudeUsageCache {
        captured_at: unix_now(),
        five_hour,
        seven_day,
        scoped: Vec::new(),
    })
}

pub(crate) fn run_previous_statusline(command: &str, input: &[u8]) -> Option<String> {
    if command.contains(CLAUDE_BRIDGE_FLAG) || command.contains(crate::antigravity::BRIDGE_FLAG) {
        return None;
    }
    #[cfg(target_os = "windows")]
    let mut shell = {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/D", "/S", "/C", command]);
        shell
    };
    #[cfg(not(target_os = "windows"))]
    let mut shell = {
        let mut shell = Command::new("sh");
        shell.args(["-c", command]);
        shell
    };
    run_statusline_command(&mut shell, input)
}

fn run_statusline_command(command: &mut Command, input: &[u8]) -> Option<String> {
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let output = wait_with_timeout(child, Some(input), STATUSLINE_COMMAND_TIMEOUT, MAX_STATUSLINE_OUTPUT_BYTES).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
}

pub(crate) fn read_statusline_input(reader: impl Read) -> Option<Vec<u8>> {
    let mut input = Vec::new();
    reader
        .take(MAX_STATUSLINE_INPUT_BYTES + 1)
        .read_to_end(&mut input)
        .ok()?;
    (input.len() as u64 <= MAX_STATUSLINE_INPUT_BYTES).then_some(input)
}

pub fn run_statusline_bridge() -> bool {
    if env::args_os().nth(1).as_deref() != Some(&OsString::from(CLAUDE_BRIDGE_FLAG)) {
        return false;
    }
    let Some(input) = read_statusline_input(std::io::stdin()) else {
        println!("Claude");
        return true;
    };
    let parsed = serde_json::from_slice::<Value>(&input).ok();
    if let Some(cache) = parsed.as_ref().and_then(extract_claude_cache) {
        if let Some(path) = claude_cache_path() {
            if let Ok(value) = serde_json::to_value(cache) {
                let _ = write_json(&path, &value);
            }
        }
    }

    let bridge_config = claude_bridge_config_path()
        .and_then(|path| read_json(&path).ok())
        .and_then(|value| serde_json::from_value::<ClaudeBridgeConfig>(value).ok())
        .unwrap_or_default();
    if let Some(previous) = bridge_config
        .previous_command
        .as_deref()
        .and_then(|command| run_previous_statusline(command, &input))
        .filter(|output| !output.is_empty())
    {
        println!("{previous}");
        return true;
    }

    let cache = parsed.as_ref().and_then(extract_claude_cache);
    let mut parts = Vec::new();
    if let Some(window) = cache.as_ref().and_then(|cache| cache.five_hour.as_ref()) {
        parts.push(format!("5h {:.0}%", window.used_percentage));
    }
    if let Some(window) = cache.as_ref().and_then(|cache| cache.seven_day.as_ref()) {
        parts.push(format!("7d {:.0}%", window.used_percentage));
    }
    if parts.is_empty() {
        println!("Claude");
    } else {
        println!("Claude · {}", parts.join(" · "));
    }
    true
}

pub fn run_provider_snapshot_cli() -> bool {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(&OsString::from(PROVIDER_SNAPSHOT_FLAG)) {
        return false;
    }
    let provider_id = args
        .next()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string());
    let result = snapshot(&provider_id);
    if serde_json::to_writer_pretty(std::io::stdout(), &result).is_ok() {
        println!();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn temp_dir(name: &str) -> PathBuf {
        let path = env::temp_dir().join(format!("spectra-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn mac_finder_search_adds_native_and_homebrew_paths_without_shell_startup() {
        let home = temp_dir("mac-home");
        let explicit = home.join("explicit/bin");
        let native = home.join(".local/bin");
        let directories = mac_command_directories(vec![explicit.clone(), native.clone(), PathBuf::from("relative")], Some(&home));
        assert_eq!(&directories[..2], &[explicit, native.clone()]);
        assert_eq!(directories.iter().filter(|path| **path == native).count(), 1);
        assert!(!directories.contains(&PathBuf::from("relative")));
        for path in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            assert!(directories.contains(&PathBuf::from(path)));
        }
        assert!(mac_command_directories(Vec::new(), None).contains(&PathBuf::from("/usr/bin")));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mac_finder_search_finds_nvm_cli_with_newest_version_first() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_dir("mac-nvm");
        let nvm = home.join(".nvm/versions/node");
        for version in ["v9.0.0", "v24.2.0", "v24.14.1", "not-a-version"] {
            fs::create_dir_all(nvm.join(version).join("bin")).unwrap();
        }
        let explicit = home.join("explicit/bin");
        let directories = mac_command_directories(vec![explicit.clone()], Some(&home));
        assert_eq!(directories[0], explicit, "an explicit PATH keeps precedence");
        let nvm_order: Vec<_> = directories.iter().filter(|path| path.starts_with(&nvm)).cloned().collect();
        assert_eq!(nvm_order, ["v24.14.1", "v24.2.0", "v9.0.0"].map(|version| nvm.join(version).join("bin")));

        let codex = nvm.join("v24.2.0/bin/codex");
        fs::write(&codex, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_unix_command("codex", &directories).unwrap().path, codex);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn mac_claude_statusline_freshness_uses_capture_time_and_reset_boundary() {
        let mut cache = ClaudeUsageCache {
            captured_at: 1_000,
            five_hour: Some(ClaudeRateWindow { used_percentage: 20.0, resets_at: Some(2_000) }),
            seven_day: None,
            scoped: Vec::new(),
        };
        assert!(!claude_bridge_cache_is_stale(&cache, true, 1_300));
        assert!(claude_bridge_cache_is_stale(&cache, true, 1_301));
        assert!(claude_bridge_cache_is_stale(&cache, false, 1_100));
        assert!(claude_bridge_cache_is_stale(&cache, true, 999));
        cache.captured_at = 1_950;
        assert!(claude_bridge_cache_is_stale(&cache, true, 2_000));
        assert!(claude_cache_is_stale(&cache, false, 1_951), "failed direct lookups keep their original stale semantics");
    }

    #[cfg(unix)]
    #[test]
    fn unix_cli_lookup_skips_non_executables_and_follows_native_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temp_dir("unix-command-resolution");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("claude"), b"not executable").unwrap();
        fs::set_permissions(first.join("claude"), fs::Permissions::from_mode(0o644)).unwrap();
        let binary = root.join("native-cli");
        fs::write(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&binary, second.join("claude")).unwrap();
        let resolved = resolve_unix_command("claude", &[first, second.clone()]).unwrap();
        assert_eq!(resolved.path, second.join("claude"));
        assert!(resolved.command(&[]).status().unwrap().success());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_cli_child_receives_the_same_finder_fallback_search_path() {
        let spec = CommandSpec { path: PathBuf::from("/opt/homebrew/bin/codex"), kind: CommandKind::Direct };
        let command = spec.command(&["app-server"]);
        let child_path = command.get_envs().find(|(name, _)| *name == "PATH").and_then(|(_, value)| value).unwrap();
        let paths: Vec<_> = env::split_paths(child_path).collect();
        assert!(paths.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(paths.contains(&PathBuf::from("/usr/local/bin")));
    }

    #[cfg(unix)]
    #[test]
    fn unix_claude_bridge_preserves_unicode_spaces_and_shell_metacharacters() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("한글 user's $(printf BAD) `printf BAD`");
        let executable = root.join("spectra-native");
        fs::write(&executable, b"#!/bin/sh\nprintf '%s\\n' \"$1\"\ncat\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", &claude_bridge_command(&executable).unwrap()]);
        let output = run_statusline_command(&mut shell, "한글 입력".as_bytes()).unwrap();
        assert_eq!(output, format!("{CLAUDE_BRIDGE_FLAG}\n한글 입력"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn modified_stamp_tracks_rewrites_and_missing_files() {
        let dir = temp_dir("stamp");
        let path = dir.join("credentials.json");
        assert_eq!(modified_stamp(&path), None);
        fs::write(&path, b"{}").unwrap();
        let first = modified_stamp(&path).expect("a written file has a stamp");
        let later = SystemTime::now() + Duration::from_secs(5);
        fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert!(modified_stamp(&path).unwrap() > first);
    }

    #[test]
    fn unavailable_snapshot_reports_a_machine_readable_failure() {
        let snapshot = unavailable_snapshot("codex", "Codex CLI를 찾지 못했습니다.");
        assert_eq!(snapshot.live_failure.as_deref(), Some("runtime-unavailable"));
        assert_eq!(snapshot.connection_state, "not-installed");
        assert_eq!(CLAUDE_TOKEN_EXPIRED, "claude-oauth-token-expired");
    }

    #[test]
    fn parses_codex_primary_and_secondary_windows() {
        let result = json!({
            "rateLimits": {
                "primary": { "usedPercent": 25.0, "windowDurationMins": 300, "resetsAt": 1_800_000_000 },
                "secondary": { "usedPercent": 42.0, "windowDurationMins": 10_080, "resetsAt": 1_800_100_000 }
            }
        });
        let windows = parse_codex_windows(&result);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "5시간 한도");
        assert_eq!(windows[0].remaining_percent, 75.0);
        assert_eq!(windows[1].label, "주간 한도");
        assert_eq!(windows[1].remaining_percent, 58.0);
    }

    #[test]
    fn codex_window_id_follows_actual_duration_not_api_field_name() {
        // Some Codex plans expose only one window, under the "primary" field,
        // whose real cadence is weekly — not the 5-hour-ish window "rolling"
        // implies. The id must reflect the real duration so the frontend's
        // by-id lookup (rolling = short window, weekly = long window) stays
        // correct regardless of which API field the window arrived in.
        let result = json!({
            "rateLimits": {
                "primary": { "usedPercent": 49.0, "windowDurationMins": 10_080, "resetsAt": 1_787_224_998 }
            }
        });
        let windows = parse_codex_windows(&result);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "weekly");
        assert_eq!(windows[0].label, "주간 한도");
    }

    #[test]
    fn parses_rfc3339_timestamps_into_unix_seconds() {
        // 2026-08-23T19:10:00Z == 1787512200 (verified via python calendar.timegm)
        assert_eq!(parse_rfc3339_seconds("2026-08-23T19:10:00Z"), Some(1_787_512_200));
        assert_eq!(
            parse_rfc3339_seconds("2026-08-23T19:10:00.123456Z"),
            Some(1_787_512_200)
        );
        // Same instant expressed in KST (+09:00) must map to the same epoch.
        assert_eq!(
            parse_rfc3339_seconds("2026-08-24T04:10:00+09:00"),
            Some(1_787_512_200)
        );
        assert_eq!(parse_rfc3339_seconds("not a date"), None);
        assert_eq!(parse_rfc3339_seconds(""), None);
    }

    #[test]
    fn parses_claude_usage_api_response_into_cache() {
        let body = json!({
            "five_hour": { "utilization": 9.0, "resets_at": "2026-08-23T19:10:00Z" },
            "seven_day": { "utilization": 31.0, "resets_at": "2026-08-23T23:00:00Z" },
            "seven_day_opus": { "utilization": 2.0, "resets_at": "2026-08-23T23:00:00Z" }
        });
        let cache = parse_claude_usage_response(&body, 1_787_483_484).unwrap();
        assert_eq!(cache.captured_at, 1_787_483_484);
        let five = cache.five_hour.unwrap();
        assert_eq!(five.used_percentage, 9.0);
        assert_eq!(five.resets_at, Some(1_787_512_200));
        let seven = cache.seven_day.unwrap();
        assert_eq!(seven.used_percentage, 31.0);
        assert_eq!(seven.resets_at, Some(1_787_526_000));
    }

    #[test]
    fn claude_fallback_is_stale_even_before_reset_and_keeps_its_capture_time() {
        let mut cache = ClaudeUsageCache {
            captured_at: 1_000,
            five_hour: Some(ClaudeRateWindow { used_percentage: 20.0, resets_at: Some(1_200) }),
            seven_day: None,
            scoped: Vec::new(),
        };
        assert!(!claude_cache_is_stale(&cache, true, 1_100));
        assert!(claude_cache_is_stale(&cache, false, 1_100));
        assert_eq!(cache.captured_at, 1_000);
        assert!(claude_cache_is_stale(&cache, true, 1_200));
        cache.five_hour.as_mut().unwrap().resets_at = None;
        assert!(!claude_cache_is_stale(&cache, true, 1_000 + 86400));
        assert!(claude_cache_is_stale(&cache, true, 1_000 + 86401));
        assert!(claude_cache_is_stale(&cache, true, 999));
    }

    #[test]
    fn claude_usage_auth_failure_requires_action_even_if_cli_reported_signed_in() {
        let expired = claude_live_failure_hint(Some("claude-oauth-token-expired")).unwrap();
        assert!(expired.contains("로그인 갱신이 필요"));
        let unauthorized = claude_live_failure_hint(Some("claude-usage-unauthorized")).unwrap();
        assert!(unauthorized.contains("로그인이 필요"));
        assert!(unauthorized.contains("다시 로그인"));
        assert!(!claude_live_failure_hint(Some("claude-usage-network-failed")).unwrap().contains("로그인"));
        assert!(claude_live_failure_hint(None).is_none());
    }

    #[test]
    fn claude_usage_response_accepts_epoch_resets_and_clamps_utilization() {
        let body = json!({
            "five_hour": { "utilization": 140.0, "resets_at": 1_787_479_800 },
            "seven_day": { "utilization": -5.0 }
        });
        let cache = parse_claude_usage_response(&body, 1).unwrap();
        assert_eq!(cache.five_hour.as_ref().unwrap().used_percentage, 100.0);
        assert_eq!(cache.five_hour.unwrap().resets_at, Some(1_787_479_800));
        let seven = cache.seven_day.unwrap();
        assert_eq!(seven.used_percentage, 0.0);
        assert_eq!(seven.resets_at, None);
    }

    #[test]
    fn claude_usage_response_without_any_window_is_rejected() {
        assert!(parse_claude_usage_response(&json!({ "extra_usage": {} }), 1).is_none());
        assert!(parse_claude_usage_response(&json!("nope"), 1).is_none());
    }

    /// Shape observed from the usage endpoint on 2026-11-10 (Max plan), trimmed to the fields
    /// the parser reads plus a few it must ignore.
    fn claude_usage_sample() -> Value {
        json!({
            "five_hour": { "utilization": 19, "resets_at": "2026-11-10T04:20:00.015802+00:00", "limit_dollars": null },
            "seven_day": { "utilization": 26, "resets_at": "2026-11-15T14:00:00.015823+00:00", "locked_reason": null },
            "seven_day_opus": null,
            "extra_usage": { "is_enabled": false },
            "limits": [
                { "kind": "session", "group": "session", "percent": 19, "severity": "normal",
                  "resets_at": "2026-11-10T04:20:00.015802+00:00", "scope": null, "is_active": false },
                { "kind": "weekly_all", "group": "weekly", "percent": 26, "severity": "normal",
                  "resets_at": "2026-11-15T14:00:00.015823+00:00", "scope": null, "is_active": true },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 10, "severity": "normal",
                  "resets_at": "2026-11-15T14:00:00.015949+00:00",
                  "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null }, "is_active": false }
            ],
            "weekly_scoped_shares": [{ "limit_index": 2, "used_percent_of_weekly": 5, "allowance_percent_of_weekly": 50 }]
        })
    }

    #[test]
    fn claude_usage_response_adds_the_per_model_limit_after_the_account_wide_windows() {
        let now = 1_794_270_000;
        let cache = parse_claude_usage_response(&claude_usage_sample(), now).unwrap();
        assert_eq!(cache.scoped, vec![ClaudeScopedWindow {
            group_id: "fable".into(), group_label: "Fable".into(), window_id: "weekly".into(),
            used_percentage: 10.0, resets_at: Some(1_794_751_200),
        }]);

        let windows = claude_windows(&cache, now);
        let summary: Vec<_> = windows.iter()
            .map(|w| (w.id.as_str(), w.model_group_id.as_deref(), w.model_group_label.as_deref(), w.label.as_str(), w.remaining_percent, w.resets_at, w.window_duration_mins))
            .collect();
        assert_eq!(summary, vec![
            ("rolling", None, None, "5시간 한도", 81.0, Some(1_794_284_400), Some(300)),
            ("weekly", None, None, "주간 한도", 74.0, Some(1_794_751_200), Some(10_080)),
            ("weekly", Some("fable"), Some("Fable"), "주간 한도", 90.0, Some(1_794_751_200), Some(10_080)),
        ]);
        assert!(!claude_cache_is_stale(&cache, true, now));
    }

    #[test]
    fn claude_usage_response_without_per_model_limits_keeps_the_two_windows() {
        for limits in [json!(null), json!("nope"), json!([]), json!([{ "kind": "weekly_all", "group": "weekly", "percent": 26, "scope": null }])] {
            let mut body = claude_usage_sample();
            body["limits"] = limits;
            let cache = parse_claude_usage_response(&body, 1).unwrap();
            assert!(cache.scoped.is_empty());
            let windows = claude_windows(&cache, 1);
            assert_eq!(windows.iter().map(|w| (w.id.as_str(), w.model_group_id.is_none())).collect::<Vec<_>>(),
                vec![("rolling", true), ("weekly", true)]);
        }
        let mut body = claude_usage_sample();
        body.as_object_mut().unwrap().remove("limits");
        assert!(parse_claude_usage_response(&body, 1).unwrap().scoped.is_empty());
    }

    #[test]
    fn claude_per_model_limits_accept_a_session_window_and_reject_what_cannot_be_labelled() {
        let scoped = |name: Value, group: &str, percent: Value| json!({
            "kind": "x", "group": group, "percent": percent, "resets_at": 2_000,
            "scope": { "model": { "id": null, "display_name": name } }
        });
        let body = json!({ "limits": [
            scoped(json!("Fable"), "session", json!(140)),          // a five-hour per-model limit, clamped
            scoped(json!("Fable"), "weekly", json!(10.5)),
            scoped(json!("Fable"), "weekly", json!(99)),            // duplicate (group, window): first wins
            scoped(json!("Opus 5.5"), "weekly", json!(-3)),
            scoped(json!("Fable"), "monthly", json!(1)),            // unknown window length
            scoped(json!(""), "weekly", json!(1)),                  // no name
            scoped(json!("한글"), "weekly", json!(1)),              // no ASCII id
            scoped(json!("Default"), "weekly", json!(1)),           // reserved id of un-grouped windows
            scoped(json!("a@b"), "weekly", json!(1)),               // looks like an account
            scoped(json!("x".repeat(41)), "weekly", json!(1)),      // too long
            scoped(json!(7), "weekly", json!(1)),                   // name is not text
            scoped(json!("Sonnet"), "weekly", json!("12")),         // percent is not a number
            { "group": "weekly", "percent": 5, "scope": { "surface": "cowork", "model": null } }
        ] });
        let parsed = parse_claude_scoped_limits(&body);
        assert_eq!(parsed.iter().map(|w| (w.group_id.as_str(), w.group_label.as_str(), w.window_id.as_str(), w.used_percentage, w.resets_at)).collect::<Vec<_>>(), vec![
            ("fable", "Fable", "rolling", 100.0, Some(2_000)),
            ("fable", "Fable", "weekly", 10.5, Some(2_000)),
            ("opus-5-5", "Opus 5.5", "weekly", 0.0, Some(2_000)),
        ]);
        let cache = ClaudeUsageCache { captured_at: 1_000, five_hour: None, seven_day: None, scoped: parsed };
        let windows = claude_windows(&cache, 1_000);
        assert_eq!(windows[0].label, "5시간 한도");
        assert_eq!(windows[0].window_duration_mins, Some(300));
        assert_eq!(windows[0].model_group_id.as_deref(), Some("fable"));

        let many = json!({ "limits": (0..20).map(|index| scoped(json!(format!("Model {index}")), "weekly", json!(1))).collect::<Vec<_>>() });
        assert_eq!(parse_claude_scoped_limits(&many).len(), MAX_CLAUDE_SCOPED_WINDOWS);
    }

    #[test]
    fn expired_per_model_limit_is_dropped_without_marking_the_account_wide_windows_stale() {
        let mut cache = parse_claude_usage_response(&claude_usage_sample(), 1_794_270_000).unwrap();
        cache.scoped[0].resets_at = Some(1_794_270_100);
        let now = 1_794_270_100;
        assert!(!claude_cache_is_stale(&cache, true, now));
        assert_eq!(claude_windows(&cache, now).len(), 2);
        assert_eq!(claude_windows(&cache, now - 1).len(), 3);
        // A limit without a reset time stays; a cache edited to carry an unknown window id does not.
        cache.scoped[0].resets_at = None;
        assert_eq!(claude_windows(&cache, now).len(), 3);
        cache.scoped[0].window_id = "monthly".into();
        assert_eq!(claude_windows(&cache, now).len(), 2);
    }

    #[test]
    fn claude_cache_file_stays_compatible_with_and_without_per_model_limits() {
        // A cache written by v0.3.4 or by the status line bridge has no `scoped` key.
        let old: ClaudeUsageCache = serde_json::from_value(json!({
            "captured_at": 1_794_271_305u64,
            "five_hour": { "resets_at": 1_794_284_399u64, "used_percentage": 18.0 },
            "seven_day": { "resets_at": 1_794_751_199u64, "used_percentage": 26.0 }
        })).unwrap();
        assert!(old.scoped.is_empty());
        assert_eq!(claude_windows(&old, 1_794_271_305).len(), 2);
        assert!(serde_json::to_value(&old).unwrap().get("scoped").is_none());

        let bridge = extract_claude_cache(&json!({ "rate_limits": {
            "five_hour": { "used_percentage": 23.5, "resets_at": 1_800_000_000u64 } } })).unwrap();
        assert!(bridge.scoped.is_empty());

        let live = parse_claude_usage_response(&claude_usage_sample(), 1).unwrap();
        let round_trip: ClaudeUsageCache = serde_json::from_value(serde_json::to_value(&live).unwrap()).unwrap();
        assert_eq!(round_trip.scoped, live.scoped);
    }

    #[test]
    fn subscription_login_in_the_credentials_file_replaces_the_cli_probe() {
        let root = temp_dir("claude-oauth");
        let path = root.join(".credentials.json");
        let now_ms: u64 = 1_787_483_484_000;

        // Valid token: no probe, plan from the file.
        write_json(&path, &json!({ "claudeAiOauth": {
            "accessToken": "sk-ant-test", "expiresAt": now_ms + 600_000, "subscriptionType": "max" } })).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap(),
            ClaudeOAuth { token: Ok("sk-ant-test".into()), subscription_type: Some("max".into()) });

        // Expired token: still signed in (no probe), the token-expired path keeps the plan.
        write_json(&path, &json!({ "claudeAiOauth": {
            "accessToken": "sk-ant-old", "expiresAt": now_ms - 1, "subscriptionType": "pro" } })).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap(),
            ClaudeOAuth { token: Err(CLAUDE_TOKEN_EXPIRED.into()), subscription_type: Some("pro".into()) });

        // Older Claude Code without a plan field: the login still counts, the plan is unknown.
        write_json(&path, &json!({ "claudeAiOauth": { "accessToken": "sk-ant-test", "subscriptionType": " " } })).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap().subscription_type, None);

        // No readable subscription login: the caller asks the CLI instead of concluding signed-out.
        write_json(&path, &json!({ "mcpOAuth": {} })).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap_err(), "claude-oauth-token-missing");
        write_json(&path, &json!({ "claudeAiOauth": { "accessToken": "  " } })).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap_err(), "claude-oauth-token-missing");
        fs::write(&path, br#"{"claudeAiOauth":{"accessToken":"sk-ant-te"#).unwrap();
        assert_eq!(read_claude_oauth_at(&path, now_ms).unwrap_err(), "json-invalid", "a file caught mid-rewrite");
        assert_eq!(read_claude_oauth_at(&root.join("nope.json"), now_ms).unwrap_err(), "json-read-failed");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn macos_keychain_login_has_the_credentials_file_shape() {
        // Field names observed in the Keychain item on 2026-11-13 (values are fakes).
        let now_ms: u64 = 1_787_483_484_000;
        let item = json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-test", "refreshToken": "sk-ant-refresh", "expiresAt": now_ms + 600_000,
                "refreshTokenExpiresAt": now_ms + 9_000_000, "scopes": ["user:inference"],
                "subscriptionType": "max", "subscriptionTypeSource": "server", "rateLimitTier": "default"
            },
            "mcpOAuth": {}
        });
        assert_eq!(parse_claude_oauth(&item, now_ms).unwrap(),
            ClaudeOAuth { token: Ok("sk-ant-test".into()), subscription_type: Some("max".into()) });
    }

    #[test]
    fn macos_login_prefers_the_keychain_over_a_leftover_credentials_file() {
        let login = |token: Result<&str, &str>| ClaudeOAuth {
            token: token.map(str::to_string).map_err(str::to_string),
            subscription_type: Some("max".into()),
        };
        let unused = || -> Result<ClaudeOAuth, String> { panic!("the file must not be read") };

        // A Keychain login wins, even one whose token expired (the CLI probe renews it).
        assert_eq!(choose_macos_claude_login(Ok(login(Ok("keychain"))), unused).unwrap(), login(Ok("keychain")));
        assert_eq!(choose_macos_claude_login(Ok(login(Err(CLAUDE_TOKEN_EXPIRED))), unused).unwrap(),
            login(Err(CLAUDE_TOKEN_EXPIRED)));

        // Without a Keychain login, a file with a valid token still works.
        assert_eq!(choose_macos_claude_login(Err("claude-keychain-missing".into()), || Ok(login(Ok("file")))).unwrap(),
            login(Ok("file")));

        // An expired leftover file or no file keeps the Keychain reason, so the status line stays primary.
        assert_eq!(
            choose_macos_claude_login(Err("claude-keychain-missing".into()), || Ok(login(Err(CLAUDE_TOKEN_EXPIRED)))).unwrap_err(),
            "claude-keychain-missing");
        assert_eq!(
            choose_macos_claude_login(Err("claude-keychain-unavailable".into()), || Err("json-read-failed".into())).unwrap_err(),
            "claude-keychain-unavailable");
    }

    #[test]
    fn a_failed_probe_is_a_lookup_error_and_signed_out_is_an_account_state() {
        let failed = claude_probe_failed_snapshot(true);
        assert_eq!(failed.connection_state, "error", "keep_last_good must treat it as transient");
        assert_eq!(failed.live_failure.as_deref(), Some("claude-auth-status-failed"));
        assert!(failed.windows.is_empty());
        assert!(failed.bridge_installed);
        assert!(!failed.message.contains("계정"), "a slow CLI must not read as an account problem");
        let signed_out = claude_signed_out_snapshot(false);
        assert_eq!(signed_out.connection_state, "signed-out");
        assert_eq!(signed_out.live_failure.as_deref(), Some("claude-signed-out"));
    }

    fn snapshot_with(provider: &str, state: &str, windows: Vec<ProviderQuotaWindow>) -> ProviderUsageSnapshot {
        ProviderUsageSnapshot {
            provider_id: provider.into(),
            runtime_available: true,
            auth_state: "signed-in".into(),
            connection_state: state.into(),
            auth_method: Some("chatgpt".into()),
            plan_type: Some("plus".into()),
            source: Some("codex-app-server".into()),
            last_synced_at: Some(1_000),
            bridge_installed: false,
            windows,
            message: "Codex 공식 요금제 한도를 동기화했습니다.".into(),
            live_failure: None,
        }
    }

    fn quota(id: &str, remaining: f64, resets_at: Option<u64>) -> ProviderQuotaWindow {
        ProviderQuotaWindow {
            id: id.into(),
            model_group_id: None,
            model_group_label: None,
            label: id.into(),
            used_percent: 100.0 - remaining,
            remaining_percent: remaining,
            resets_at,
            window_duration_mins: None,
        }
    }

    fn lookup_failure(provider: &str, code: &str) -> ProviderUsageSnapshot {
        ProviderUsageSnapshot {
            auth_state: "unknown".into(),
            auth_method: None,
            plan_type: None,
            source: None,
            last_synced_at: None,
            message: "Codex App Server 응답이 없어 이번 확인을 마치지 못했습니다. (codex-app-server-timeout)".into(),
            live_failure: Some(code.into()),
            ..snapshot_with(provider, "error", Vec::new())
        }
    }

    #[test]
    fn a_failed_lookup_keeps_the_last_verified_windows_as_stale() {
        let good = snapshot_with("codex", "connected", vec![quota("rolling", 72.0, Some(5_000)), quota("weekly", 55.0, None)]);
        let merged = keep_last_good(Some(&good), lookup_failure("codex", "codex-app-server-timeout"));
        assert_eq!(merged.connection_state, "stale");
        assert_eq!(merged.windows.iter().map(|w| w.remaining_percent).collect::<Vec<_>>(), [72.0, 55.0]);
        assert_eq!(merged.last_synced_at, Some(1_000), "the age stays the capture time, not the failed attempt");
        assert_eq!(merged.source.as_deref(), Some("codex-app-server"));
        assert_eq!(merged.auth_state, "signed-in", "the connect flow must not start a login for a slow CLI");
        assert_eq!((merged.auth_method.as_deref(), merged.plan_type.as_deref()), (Some("chatgpt"), Some("plus")));
        assert_eq!(merged.live_failure.as_deref(), Some("codex-app-server-timeout"), "the scheduler still backs off");
        assert!(merged.message.ends_with("마지막 동기화 값을 표시합니다."));
        assert!(merged.message.contains("codex-app-server-timeout"));

        // Repeated failures keep the original capture time and never stack the suffix.
        let again = keep_last_good(Some(&merged), lookup_failure("codex", "codex-app-server-start-failed"));
        assert_eq!(again.last_synced_at, Some(1_000));
        assert_eq!(again.live_failure.as_deref(), Some("codex-app-server-start-failed"));
        assert_eq!(again.message.matches("마지막 동기화 값을 표시합니다.").count(), 1);

        // A Claude probe failure is the same kind of lookup error.
        let claude = ProviderUsageSnapshot { provider_id: "claude".into(), source: Some("claude-usage-api".into()), ..good.clone() };
        let merged = keep_last_good(Some(&claude), claude_probe_failed_snapshot(true));
        assert_eq!((merged.connection_state.as_str(), merged.windows.len()), ("stale", 2));
        assert_eq!(merged.live_failure.as_deref(), Some("claude-auth-status-failed"));
    }

    #[test]
    fn account_outcomes_and_missing_history_still_replace_the_snapshot() {
        let good = snapshot_with("codex", "connected", vec![quota("weekly", 55.0, None)]);
        for state in ["signed-out", "not-installed", "waiting-for-usage"] {
            let fresh = ProviderUsageSnapshot { live_failure: Some("codex-signed-out".into()), ..snapshot_with("codex", state, Vec::new()) };
            assert_eq!(keep_last_good(Some(&good), fresh).connection_state, state, "{state} is an account answer, not a lookup failure");
        }
        let failure = lookup_failure("codex", "codex-app-server-timeout");
        assert_eq!(keep_last_good(None, failure.clone()).connection_state, "error");
        let empty = snapshot_with("codex", "waiting-for-usage", Vec::new());
        assert_eq!(keep_last_good(Some(&empty), failure.clone()).connection_state, "error");
        let other_provider = ProviderUsageSnapshot { provider_id: "claude".into(), ..good.clone() };
        assert_eq!(keep_last_good(Some(&other_provider), failure).connection_state, "error");
        let success = snapshot_with("codex", "connected", vec![quota("weekly", 40.0, None)]);
        assert_eq!(keep_last_good(Some(&good), success.clone()).windows[0].remaining_percent, 40.0);
    }

    #[test]
    fn only_carried_windows_past_their_reset_are_outdated() {
        let window = quota("rolling", 9.0, Some(2_000));
        let stale = snapshot_with("claude", "stale", vec![window.clone()]);
        assert!(!stale_window_reset_passed(&stale, &window, 1_999));
        assert!(stale_window_reset_passed(&stale, &window, 2_000));
        let connected = snapshot_with("claude", "connected", vec![window.clone()]);
        assert!(!stale_window_reset_passed(&connected, &window, 2_000), "fresh values refresh at the boundary themselves");
        let unknown_reset = quota("weekly", 9.0, None);
        assert!(!stale_window_reset_passed(&stale, &unknown_reset, u64::MAX));
    }

    #[test]
    fn extracts_only_claude_rate_limit_fields() {
        let input = json!({
            "session_id": "private-session",
            "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": 1_800_000_000 },
                "seven_day": { "used_percentage": 41.2, "resets_at": 1_800_100_000 }
            }
        });
        let cache = extract_claude_cache(&input).unwrap();
        assert_eq!(cache.five_hour.unwrap().used_percentage, 23.5);
        assert_eq!(cache.seven_day.unwrap().used_percentage, 41.2);
    }

    #[test]
    fn bridge_install_and_remove_restore_existing_statusline() {
        let root = temp_dir("bridge-restore");
        let settings = root.join("settings.json");
        let bridge = root.join("bridge.json");
        let executable = root.join("spectra-native.exe");
        let original = json!({
            "statusLine": {
                "type": "command",
                "command": "existing-statusline",
                "padding": 2
            },
            "theme": "dark"
        });
        write_json(&settings, &original).unwrap();
        install_claude_bridge_at(&settings, &bridge, &executable).unwrap();
        let installed = read_json(&settings).unwrap();
        assert!(installed["statusLine"]["command"]
            .as_str()
            .unwrap()
            .contains(CLAUDE_BRIDGE_FLAG));
        assert_eq!(installed["statusLine"]["padding"], 2);

        remove_claude_bridge_at(&settings, &bridge).unwrap();
        assert_eq!(read_json(&settings).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconnecting_claude_after_app_move_rebinds_without_replacing_backup() {
        let root = temp_dir("bridge-rebind");
        let settings = root.join("settings.json");
        let bridge = root.join("bridge.json");
        let original = json!({"statusLine":{"type":"command","command":"original","padding":2}});
        write_json(&settings, &original).unwrap();
        install_claude_bridge_at(&settings, &bridge, &root.join("Downloads/SPECTRA.app/Contents/MacOS/spectra-native")).unwrap();
        let original_backup = read_json(&bridge).unwrap();
        let installed = root.join("Applications/SPECTRA.app/Contents/MacOS/spectra-native");
        install_claude_bridge_at(&settings, &bridge, &installed).unwrap();
        assert_eq!(read_json(&bridge).unwrap(), original_backup);
        assert_eq!(read_json(&settings).unwrap()["statusLine"]["command"], claude_bridge_command(&installed).unwrap());
        remove_claude_bridge_at(&settings, &bridge).unwrap();
        assert_eq!(read_json(&settings).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bridge_remove_does_not_overwrite_a_newer_user_statusline() {
        let root = temp_dir("bridge-user-change");
        let settings = root.join("settings.json");
        let bridge = root.join("bridge.json");
        let executable = root.join("spectra-native.exe");
        write_json(
            &settings,
            &json!({ "statusLine": { "type": "command", "command": "original" } }),
        )
        .unwrap();
        install_claude_bridge_at(&settings, &bridge, &executable).unwrap();
        write_json(
            &settings,
            &json!({ "statusLine": { "type": "command", "command": "new-user-command" } }),
        )
        .unwrap();

        assert!(remove_claude_bridge_at(&settings, &bridge).is_err());
        assert_eq!(
            read_json(&settings).unwrap()["statusLine"]["command"],
            "new-user-command"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn command_resolution_respects_path_directory_order() {
        let root = temp_dir("command-resolution");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("codex.cmd"), b"").unwrap();
        fs::write(second.join("codex.exe"), b"").unwrap();

        let resolved = resolve_windows_command("codex", &[first.clone(), second]).unwrap();
        assert_eq!(resolved.path, first.join("codex.cmd"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn statusline_input_is_bounded() {
        let accepted = vec![b'x'; MAX_STATUSLINE_INPUT_BYTES as usize];
        let rejected = vec![b'x'; MAX_STATUSLINE_INPUT_BYTES as usize + 1];
        assert!(read_statusline_input(std::io::Cursor::new(accepted)).is_some());
        assert!(read_statusline_input(std::io::Cursor::new(rejected)).is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cmd_scripts_run_directly_so_std_handles_quoting() {
        let spec = CommandSpec {
            path: PathBuf::from(r"C:\Program Files\Codex Tools\codex.cmd"),
            kind: CommandKind::Cmd,
        };
        let command = spec.command(&["app-server", "--stdio"]);
        assert_eq!(command.get_program(), spec.path.as_os_str());
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, [OsStr::new("app-server"), OsStr::new("--stdio")]);
    }

    #[test]
    fn command_io_fixture() {
        let Ok(mode) = env::var("SPECTRA_TEST_IO_MODE") else { return };
        match mode.as_str() {
            "hold-pipes" => std::thread::sleep(Duration::from_secs(4)),
            "inherit-stdout" => {
                let mut command = io_fixture_command("hold-pipes");
                command.stdin(Stdio::null());
                let _child = command.spawn().unwrap();
            }
            "duplex" => {
                // More than a pipe buffer: input must be sent while output is drained.
                std::io::stdout().write_all(&vec![b'o'; 32 * 1024]).unwrap();
                let mut input = Vec::new();
                std::io::stdin().read_to_end(&mut input).unwrap();
                println!("received={}", input.len());
            }
            _ => panic!("unknown I/O fixture mode"),
        }
        std::process::exit(0);
    }

    fn io_fixture_command(mode: &str) -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command.args(["--exact", "provider_usage::tests::command_io_fixture", "--nocapture"]);
        command.env("SPECTRA_TEST_IO_MODE", mode);
        hide_window(&mut command);
        command
    }

    #[test]
    fn output_with_timeout_bounds_inherited_stdout() {
        let mut child = io_fixture_command("inherit-stdout")
            .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        // The direct child is already gone; only its descendant holds stdout open.
        assert!(child.wait().unwrap().success());
        let started = Instant::now();
        let result = wait_with_timeout(child, None, Duration::from_millis(250), 1024);
        assert_eq!(result.unwrap_err(), "provider-command-timeout");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn previous_statusline_times_out_when_stdin_is_not_consumed() {
        let started = Instant::now();
        let output = run_statusline_command(
            &mut io_fixture_command("hold-pipes"),
            &vec![b'x'; MAX_STATUSLINE_INPUT_BYTES as usize],
        );
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_millis(3500), "stdin exceeded the two-second deadline: {:?}", started.elapsed());
    }

    #[test]
    fn previous_statusline_sends_input_while_draining_stdout() {
        let output = run_statusline_command(
            &mut io_fixture_command("duplex"),
            &vec![b'x'; MAX_STATUSLINE_INPUT_BYTES as usize],
        ).expect("large bidirectional traffic must finish before the deadline");
        assert!(output.contains(&"o".repeat(32 * 1024)));
        assert!(output.ends_with("received=1048576"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn output_with_timeout_kills_slow_child() {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 5"]);
        let started = Instant::now();
        let result = output_with_timeout(&mut command, Duration::from_millis(300), 1024);
        assert_eq!(result.unwrap_err(), "provider-command-timeout");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn output_with_timeout_returns_stdout() {
        let mut command = Command::new("cmd.exe");
        command.args(["/D", "/C", "echo spectra"]);
        let output = output_with_timeout(&mut command, Duration::from_secs(5), 1024).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "spectra");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn output_with_timeout_rejects_oversized_stdout() {
        let mut command = Command::new("cmd.exe");
        command.args(["/D", "/C", "echo 0123456789abcdef"]);
        let result = output_with_timeout(&mut command, Duration::from_secs(5), 4);
        assert_eq!(result.unwrap_err(), "provider-command-output-too-large");
    }
}
