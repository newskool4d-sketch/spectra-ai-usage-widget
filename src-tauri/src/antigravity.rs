//! Official Antigravity CLI status-line integration.
//! https://antigravity.google/docs/cli/statusline
//! No credentials, process inspection, private RPC, conversation data or raw payloads
//! are read or retained. Only supported quota fractions, reset times and plan tier
//! cross the status-line boundary. The app also runs agy usage --json when connected.

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::provider_usage::{self, ProviderActionResult, ProviderQuotaWindow, ProviderUsageSnapshot};

pub const BRIDGE_FLAG: &str = "--antigravity-statusline-bridge";
/// 값은 CLI가 실행될 때만 들어온다. 짧게 잡으면 CLI를 쓰지 않는 동안 항상 갱신 필요로 보이므로
/// 초기화 시각이 지나거나 Claude와 같은 하루가 지날 때만 오래된 값으로 본다.
pub(crate) const FRESH_SECS: u64 = 24 * 60 * 60;
#[cfg(windows)]
const WINDOWS_COMMAND_PREFIX: &str = "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand ";
#[cfg(windows)]
const WINDOWS_SCRIPT_PREFIX: &str = "$ProgressPreference = 'SilentlyContinue'; $OutputEncoding = [Text.UTF8Encoding]::new($false); [Console]::InputEncoding = $OutputEncoding; [Console]::OutputEncoding = $OutputEncoding; $payload = [Console]::In.ReadToEnd(); $payload | & '";

#[cfg(windows)]
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        output.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        output.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        output.push(if chunk.len() > 1 { ALPHABET[((value >> 6) & 63) as usize] as char } else { '=' });
        output.push(if chunk.len() > 2 { ALPHABET[(value & 63) as usize] as char } else { '=' });
    }
    output
}

#[cfg(windows)]
fn decoded_command_script(command: &str) -> Option<String> {
    let encoded = command.strip_prefix(WINDOWS_COMMAND_PREFIX)?;
    if encoded.len() % 4 != 0 || encoded.len() > 32768 { return None; }
    let mut bytes = Vec::with_capacity(encoded.len() / 4 * 3);
    let digit = |ch: u8| match ch {
        b'A'..=b'Z' => Some(ch - b'A'), b'a'..=b'z' => Some(ch - b'a' + 26),
        b'0'..=b'9' => Some(ch - b'0' + 52), b'+' => Some(62), b'/' => Some(63), _ => None,
    };
    for (index, chunk) in encoded.as_bytes().chunks_exact(4).enumerate() {
        let a = digit(chunk[0])?; let b = digit(chunk[1])?;
        let last = (index + 1) * 4 == encoded.len();
        if chunk[2] == b'=' && (chunk[3] != b'=' || !last) { return None; }
        if chunk[3] == b'=' && !last { return None; }
        let c = if chunk[2] == b'=' { 0 } else { digit(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { digit(chunk[3])? };
        bytes.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' { bytes.push((b << 4) | (c >> 2)); }
        if chunk[3] != b'=' { bytes.push((c << 6) | d); }
    }
    if bytes.len() % 2 != 0 { return None; }
    String::from_utf16(&bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>()).ok()
}

fn bridge_command(executable: &Path) -> Result<String, String> {
    let executable = executable.to_str().filter(|path| !path.contains(['\0', '\n', '\r']))
        .ok_or("antigravity-executable-path-invalid")?;
    #[cfg(windows)]
    {
        // Go's os/exec quoting of cmd /c cannot preserve a leading quoted executable.
        // Keep the outer command free of quotes; the UTF-16 PowerShell script owns
        // path quoting and explicitly forwards UTF-8 stdin, never credentials.
        let script = format!("{WINDOWS_SCRIPT_PREFIX}{}' {BRIDGE_FLAG}; exit $LASTEXITCODE", executable.replace('\'', "''"));
        let utf16 = script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        Ok(format!("{WINDOWS_COMMAND_PREFIX}{}", base64_encode(&utf16)))
    }
    #[cfg(not(windows))]
    { Ok(format!("'{}' {BRIDGE_FLAG}", executable.replace('\'', "'\"'\"'"))) }
}

fn is_bridge_command(command: &str) -> bool {
    if command.contains(BRIDGE_FLAG) { return true; }
    #[cfg(windows)]
    { return decoded_command_script(command).is_some_and(|script| script.starts_with(WINDOWS_SCRIPT_PREFIX)
        && script.ends_with(&format!("' {BRIDGE_FLAG}; exit $LASTEXITCODE"))); }
    #[cfg(not(windows))]
    { false }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Quota {
    group: String,
    period: String,
    remaining: f64,
    resets_at: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Cache {
    captured_at: u64,
    plan: Option<String>,
    quotas: Vec<Quota>,
}

#[derive(Default, Deserialize, Serialize)]
struct BridgeConfig {
    previous_status_line: Option<Value>,
}

fn settings_path() -> Option<PathBuf> {
    env::var_os("SPECTRA_ANTIGRAVITY_SETTINGS").map(PathBuf::from).or_else(|| {
        provider_usage::provider_home_dir()
            .map(|home| home.join(".gemini").join("antigravity-cli").join("settings.json"))
    })
}

fn cache_path() -> Option<PathBuf> {
    provider_usage::app_data_dir().map(|dir| dir.join("antigravity-usage.json"))
}

fn config_path() -> Option<PathBuf> {
    provider_usage::app_data_dir().map(|dir| dir.join("antigravity-statusline-bridge.json"))
}

fn runtime_available() -> bool {
    #[cfg(windows)]
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        if PathBuf::from(local).join("agy").join("bin").join("agy.exe").is_file() { return true; }
    }
    provider_usage::command_available("agy")
}

fn our_statusline(settings: &Value) -> bool {
    settings.get("statusLine").and_then(|line| line.get("command")).and_then(Value::as_str)
        .is_some_and(is_bridge_command)
}

fn enabled_statusline(settings: &Value) -> bool {
    our_statusline(settings)
        && settings.pointer("/statusLine/enabled").and_then(Value::as_bool) != Some(false)
}

fn previous_command(line: Option<&Value>) -> Option<&str> {
    let line = line?;
    if line.get("enabled").and_then(Value::as_bool) == Some(false) { return None; }
    line.get("command").and_then(Value::as_str).filter(|command| !command.trim().is_empty() && !is_bridge_command(command))
}

fn expand_command_home(command: &str, home: &str) -> Option<String> {
    let (prefix, quote) = match command.as_bytes().first().copied() {
        Some(b'"') => (1, Some('"')),
        Some(b'\'') if !cfg!(windows) => (1, Some('\'')),
        _ => (0, None),
    };
    let candidate = &command[prefix..];
    if !candidate.starts_with('~') || !candidate[1..].chars().next().map_or(true, |ch| ch == '/' || ch == '\\' || Some(ch) == quote) {
        return Some(command.to_string());
    }
    let end = if let Some(quote) = quote { candidate.find(quote)? }
        else { candidate.find(|ch: char| ch.is_whitespace() || "|&;<>".contains(ch)).unwrap_or(candidate.len()) };
    let expanded = format!("{}{}", home.trim_end_matches(['/', '\\']), &candidate[1..end]);
    if expanded.contains(['\n', '\r', '\0']) { return None; }
    #[cfg(windows)]
    let executable = {
        // cmd expands percent variables even inside quotes. Do not reinterpret an
        // unusual home directory as shell syntax; fail closed instead.
        if expanded.contains(['"', '%', '!']) { return None; }
        format!("\"{expanded}\"")
    };
    #[cfg(not(windows))]
    let executable = format!("'{}'", expanded.replace('\'', "'\"'\"'"));
    let tail = prefix + end + usize::from(quote.is_some());
    Some(format!("{executable}{}", &command[tail..]))
}

/// 작업표시줄·트레이의 AG 요약 값은 Gemini 모델군만 본다. 다른 모델군은 상세 표시에만 남긴다.
pub(crate) fn is_summary_window(window: &ProviderQuotaWindow) -> bool {
    window.model_group_id.as_deref() == Some("gemini")
}

/// 공급자가 정한 버킷 식별자만 모델군 ID로 받는다. 자유 형식 문자열은 저장·표시하지 않는다.
fn valid_group_id(id: &str) -> bool {
    (1..=40).contains(&id.len()) && !id.starts_with(['-', '.']) && !id.ends_with(['-', '.'])
        && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.'))
}

/// 알려진 모델군은 CLI /usage 표기를 쓰고, 새로 생긴 모델군은 식별자를 다듬어 그대로 보여 준다.
fn group_label(group: &str) -> String {
    match group {
        "gemini" => "Gemini".into(),
        "claude-gpt" => "Claude · GPT".into(),
        "gemini-4-argon" => "Gemini 4 Argon".into(),
        _ => group.split('-').filter(|word| !word.is_empty()).map(|word| match word {
            "gpt" => "GPT".to_string(),
            _ => { let mut chars = word.chars(); chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default() }
        }).collect::<Vec<_>>().join(" "),
    }
}

// Bucket identifiers are public provider metadata, not model display names. The alias
// table only merges known spellings; a model group the provider adds or renames passes
// through under its own identifier so it does not silently disappear. Unknown durations
// stay unavailable; never invent a percentage for remaining_amount.
fn bucket_parts(bucket: &str) -> Option<(String, &'static str)> {
    let normalized = bucket.to_ascii_lowercase().replace('_', "-");
    let (prefix, period) = [
        ("-weekly", "weekly"), ("-7d", "weekly"), ("-seven-day", "weekly"),
        ("-five-hour", "rolling"), ("-five-hours", "rolling"), ("-5-hour", "rolling"),
        ("-5-hours", "rolling"), ("-5h", "rolling"), ("-rolling", "rolling"),
    ].into_iter().find_map(|(suffix, period)| normalized.strip_suffix(suffix).map(|prefix| (prefix, period)))?;
    let group = match prefix {
        "gemini" | "gemini-models" => "gemini",
        "claude" | "gpt" | "claude-gpt" | "claude-and-gpt" | "claude-gpt-models" | "3p" => "claude-gpt",
        "gemini-4-argon" | "gemini-argon" | "argon" | "gemini-argon-wtu" => "gemini-4-argon",
        other if valid_group_id(other) => other,
        _ => return None,
    };
    Some((group.to_string(), period))
}

fn extract_cache(input: &Value, now: u64) -> Option<Cache> {
    if input.get("product").and_then(Value::as_str) != Some("antigravity") { return None; }
    let buckets = input.get("quota")?.as_object()?;
    let mut quotas = Vec::<Quota>::new();
    for (bucket, value) in buckets {
        let Some((group, period)) = bucket_parts(bucket) else { continue; };
        if value.get("disabled").and_then(Value::as_bool) == Some(true) { continue; }
        let Some(fraction) = value.get("remaining_fraction").and_then(Value::as_f64)
            .filter(|fraction| fraction.is_finite() && (0.0..=1.0).contains(fraction)) else { continue; };
        let resets_at = value.get("reset_time").and_then(Value::as_str)
            .and_then(provider_usage::parse_rfc3339_seconds)
            .or_else(|| value.get("reset_in_seconds").and_then(Value::as_u64)
                .filter(|seconds| *seconds <= 8 * 24 * 60 * 60).and_then(|seconds| now.checked_add(seconds)));
        if let Some(existing) = quotas.iter_mut().find(|quota| quota.group == group && quota.period == period) {
            // If an upstream alias is emitted alongside the main bucket, retain the
            // most restrictive value rather than silently overstating the remaining quota.
            if fraction * 100.0 < existing.remaining {
                existing.remaining = fraction * 100.0;
                existing.resets_at = resets_at;
            }
        } else {
            quotas.push(Quota { group, period: period.into(), remaining: fraction * 100.0, resets_at });
        }
    }
    if quotas.is_empty() { return None; }
    let plan = input.get("plan_tier").and_then(Value::as_str).and_then(|tier| match tier.to_ascii_lowercase().as_str() {
        "pro" | "google ai pro" => Some("Google AI Pro"),
        "ultra" | "google ai ultra" => Some("Google AI Ultra"),
        "free" => Some("Antigravity Free"),
        _ => None,
    }).map(str::to_string);
    Some(Cache { captured_at: now, plan, quotas })
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path.parent().ok_or("antigravity-path-invalid")?;
    fs::create_dir_all(parent).map_err(|_| "antigravity-write-failed")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temporary = path.with_extension(format!("{}.{}.tmp", std::process::id(), nonce));
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(|_| "antigravity-write-failed")?;
        let bytes = serde_json::to_vec_pretty(value).map_err(|_| "antigravity-json-failed")?;
        file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| "antigravity-write-failed")?;
        drop(file);
        fs::rename(&temporary, path).map_err(|_| "antigravity-write-failed")?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result.map_err(str::to_string)
}

fn install_at(settings_path: &Path, backup_path: &Path, executable: &Path) -> Result<(), String> {
    let mut settings = if settings_path.exists() { provider_usage::read_json(settings_path)? } else { json!({}) };
    let command = bridge_command(executable)?;
    if our_statusline(&settings) {
        // Never overwrite the original backup on reinstall. A disabled bridge is
        // explicitly re-enabled only when the user requests installation again.
        provider_usage::read_json(backup_path).and_then(|value| serde_json::from_value::<BridgeConfig>(value)
            .map_err(|_| "antigravity-backup-invalid".to_string()))?;
        settings["statusLine"]["enabled"] = Value::Bool(true);
        settings["statusLine"]["command"] = json!(command);
        return write_json_atomic(settings_path, &settings);
    }
    let object = settings.as_object_mut().ok_or("antigravity-settings-invalid")?;
    let previous = object.get("statusLine").cloned();
    if previous.as_ref().is_some_and(|value| !value.is_object()) { return Err("antigravity-statusline-invalid".into()); }
    if previous.as_ref().and_then(|value| value.get("type")).and_then(Value::as_str).is_some_and(|kind| kind != "command") {
        return Err("antigravity-statusline-type-unsupported".into());
    }
    write_json_atomic(backup_path, &serde_json::to_value(BridgeConfig { previous_status_line: previous.clone() })
        .map_err(|_| "antigravity-backup-invalid")?)?;
    let has_custom = previous_command(previous.as_ref()).is_some();
    let mut line = previous.unwrap_or_else(|| json!({}));
    line["type"] = json!("command");
    line["command"] = json!(command);
    line["enabled"] = Value::Bool(true);
    // A disabled custom command falls back to the CLI's default status line.
    // Keep that default visible while the quota-only bridge is enabled.
    if !has_custom { line["stack_with_default"] = Value::Bool(true); }
    object.insert("statusLine".into(), line);
    write_json_atomic(settings_path, &settings)
}

fn remove_at(settings_path: &Path, backup_path: &Path) -> Result<(), String> {
    let mut settings = provider_usage::read_json(settings_path)?;
    if !our_statusline(&settings) { return Err("antigravity-bridge-not-active".into()); }
    let config: BridgeConfig = serde_json::from_value(provider_usage::read_json(backup_path)?).map_err(|_| "antigravity-backup-invalid")?;
    let object = settings.as_object_mut().ok_or("antigravity-settings-invalid")?;
    if let Some(previous) = config.previous_status_line { object.insert("statusLine".into(), previous); }
    else { object.remove("statusLine"); }
    write_json_atomic(settings_path, &settings)
}

fn action(success: bool, installed: bool) -> ProviderActionResult {
    ProviderActionResult {
        provider_id: "antigravity".into(),
        status: if !success { "not-available" } else if installed { "bridge-installed" } else { "bridge-removed" }.into(),
        message: if !success { "Antigravity CLI의 기존 설정을 보존하며 사용량 연결을 변경하지 못했습니다." }
            else if installed { "Antigravity CLI 사용량 연결을 설정했습니다. 앱에서 자동으로 사용량을 확인합니다. 기존 상태선 출력은 보존됩니다." }
            else { "Antigravity 사용량 연결을 해제하고 이전 상태선 설정을 복원했습니다." }.into(),
    }
}

pub fn install_bridge() -> ProviderActionResult {
    let result = settings_path().zip(config_path()).zip(env::current_exe().ok())
        .ok_or_else(|| "antigravity-path-unavailable".to_string())
        .and_then(|((settings, backup), executable)| install_at(&settings, &backup, &executable));
    action(result.is_ok(), true)
}

pub fn remove_bridge() -> ProviderActionResult {
    let result = settings_path().zip(config_path()).ok_or_else(|| "antigravity-path-unavailable".to_string())
        .and_then(|(settings, backup)| remove_at(&settings, &backup));
    action(result.is_ok(), false)
}

fn snapshot_at(cache: Option<Cache>, runtime: bool, bridge: bool, now: u64) -> ProviderUsageSnapshot {
    let mut result = ProviderUsageSnapshot {
        provider_id: "antigravity".into(), runtime_available: runtime,
        auth_state: "unknown".into(), connection_state: if runtime { "waiting-for-usage" } else { "not-installed" }.into(),
        auth_method: Some("provider-delegated".into()), plan_type: None, source: None,
        last_synced_at: None, bridge_installed: bridge, windows: Vec::new(), live_failure: None,
        message: if !runtime { "Antigravity CLI(agy)를 찾지 못했습니다." }
            else if !bridge { "자동 갱신을 사용하려면 사용량 연결을 설정하세요." }
            else { "모델군별 한도를 확인하고 있습니다." }.into(),
    };
    if !runtime || !bridge { return result; }
    let Some(cache) = cache.filter(|cache| cache.captured_at <= now && cache.captured_at > 0) else { return result; };
    for quota in &cache.quotas {
        if !valid_group_id(&quota.group) { continue; }
        if !quota.remaining.is_finite() || !(0.0..=100.0).contains(&quota.remaining) { continue; }
        let (label, duration) = match quota.period.as_str() { "rolling" => ("5시간 한도", 300), "weekly" => ("주간 한도", 10080), _ => continue };
        result.windows.push(ProviderQuotaWindow {
            id: quota.period.clone(), model_group_id: Some(quota.group.clone()), model_group_label: Some(group_label(&quota.group)),
            label: label.into(), used_percent: 100.0 - quota.remaining, remaining_percent: quota.remaining,
            resets_at: quota.resets_at, window_duration_mins: Some(duration),
        });
    }
    if result.windows.is_empty() { return result; }
    let stale = now.saturating_sub(cache.captured_at) > FRESH_SECS
        || result.windows.iter().any(|window| window.resets_at.is_some_and(|reset| reset <= now));
    result.auth_state = "signed-in".into();
    result.connection_state = if stale { "stale" } else { "connected" }.into();
    result.plan_type = cache.plan;
    result.source = Some("antigravity-statusline".into());
    result.last_synced_at = Some(cache.captured_at);
    result.message = if stale { "Antigravity CLI의 마지막 수신값입니다. 새로고침으로 다시 확인하세요." }
        else { "Antigravity CLI에서 사용량을 확인했습니다." }.into();
    result
}

// Keep the two writers independent. A CLI session may deliver a status line
// while the background process is still querying the same account.
fn usage_path() -> Option<PathBuf> {
    provider_usage::app_data_dir().map(|dir| dir.join("antigravity-cli-usage.json"))
}

fn read_cache(path: Option<PathBuf>, now: u64) -> Option<Cache> {
    let cache: Cache = serde_json::from_value(provider_usage::read_json(&path?).ok()?).ok()?;
    (cache.captured_at > 0 && cache.captured_at <= now && !cache.quotas.is_empty()).then_some(cache)
}

fn connected() -> bool {
    settings_path().and_then(|path| provider_usage::read_json(&path).ok())
        .is_some_and(|settings| enabled_statusline(&settings))
}

fn newest(status: Option<Cache>, usage: Option<Cache>) -> (Option<Cache>, bool) {
    if usage.as_ref().is_some_and(|a| status.as_ref().map_or(true, |b| a.captured_at >= b.captured_at)) {
        (usage, true)
    } else {
        (status, false)
    }
}

pub fn snapshot() -> ProviderUsageSnapshot {
    let now = provider_usage::unix_now();
    let (cache, direct) = newest(read_cache(cache_path(), now), read_cache(usage_path(), now));
    let mut result = snapshot_at(cache, runtime_available(), connected(), now);
    if direct && !result.windows.is_empty() {
        result.source = Some("antigravity-usage".into());
    }
    result
}

// Read only the structured command payload, never the human-readable response,
// account metadata, conversation id or token counters.
fn parse_usage(bytes: &[u8], now: u64) -> Option<Cache> {
    let json: Value = serde_json::from_slice(bytes).ok()?;
    let groups = json.pointer("/command/data/groups")?.as_array()?;
    let mut buckets = serde_json::Map::new();
    for group in groups {
        let Some(items) = group.get("buckets").and_then(Value::as_array) else { continue };
        for item in items {
            let Some(id) = item.get("id").and_then(Value::as_str) else { continue };
            let Some((_, period)) = bucket_parts(id) else { continue };
            if item.get("disabled").and_then(Value::as_bool) == Some(true) { continue; }
            if let Some(window) = item.get("window").and_then(Value::as_str) {
                if !matches!((period, window), ("weekly", "weekly" | "7d") | ("rolling", "5h" | "rolling")) {
                    continue;
                }
            }
            let Some(fraction) = item.get("remaining_fraction").and_then(Value::as_f64)
                .filter(|v| (0.0..=1.0).contains(v)) else { continue };
            if let Some(reset) = item.get("reset_time").filter(|v| !v.is_null()) {
                let Some(epoch) = reset.as_str().and_then(provider_usage::parse_rfc3339_seconds) else { continue };
                if epoch <= now { continue; }
            }
            if buckets.get(id).and_then(|v: &Value| v["remaining_fraction"].as_f64())
                .is_some_and(|old| old <= fraction) { continue; }
            buckets.insert(id.to_string(), json!({
                "remaining_fraction": fraction,
                "reset_time": item.get("reset_time"),
                "reset_in_seconds": item.get("reset_in_seconds")
            }));
        }
    }
    extract_cache(&json!({"product": "antigravity", "quota": buckets}), now)
}

fn collect_usage() -> Result<(), &'static str> {
    let path = usage_path().ok_or("agy-path")?;
    let dir = path.parent().ok_or("agy-path")?;
    fs::create_dir_all(dir).map_err(|_| "agy-path")?;
    let bytes = provider_usage::agy_usage(dir)?;
    let now = provider_usage::unix_now();
    let mut cache = parse_usage(&bytes, now).ok_or("agy-format")?;
    // No plan field in usage JSON. Preserve the sanitized plan from the bridge.
    if let Some(status) = read_cache(cache_path(), now) {
        cache.plan = status.plan;
    }
    if !connected() { return Ok(()); }
    write_json_atomic(&path, &serde_json::to_value(cache).map_err(|_| "agy-format")?)
        .map_err(|_| "agy-write")
}

#[derive(Default)]
pub(crate) struct Lookup {
    completed: Option<std::time::Instant>,
    failure: Option<(u64, &'static str)>,
}

impl Lookup {
    // Called inside spawn_blocking. Serialize cache reads with active lookups so
    // focus/30s UI polls can neither start an extra CLI nor publish older data.
    pub(crate) fn refresh(&mut self, live: bool, requested: std::time::Instant) -> ProviderUsageSnapshot {
        self.refresh_with(live, requested, snapshot, collect_usage)
    }

    fn refresh_with(&mut self, live: bool, requested: std::time::Instant,
        read: impl Fn() -> ProviderUsageSnapshot,
        collect: impl FnOnce() -> Result<(), &'static str>,
    ) -> ProviderUsageSnapshot {
        let mut result = read();
        if !result.runtime_available || !result.bridge_installed {
            self.failure = None;
            return result;
        }
        if live && !self.completed.is_some_and(|done| done >= requested) {
            let outcome = collect();
            self.completed = Some(std::time::Instant::now());
            self.failure = outcome.err().map(|reason| (provider_usage::unix_now(), reason));
            result = read();
        }
        if let Some((failed, reason)) = self.failure {
            if result.last_synced_at.is_some_and(|at| at > failed) {
                self.failure = None;
            } else if result.bridge_installed && result.runtime_available {
                result.live_failure = Some(reason.into());
                result.connection_state = if result.windows.is_empty() { "error" } else { "stale" }.into();
                result.message = "사용량 확인 지연 · agy 버전과 로그인 상태를 확인하세요. 이전 값은 초기화 전까지만 표시됩니다.".into();
            }
        }
        result
    }
}

pub fn run_statusline_bridge() -> bool {
    if env::args_os().nth(1).as_deref() != Some(&OsString::from(BRIDGE_FLAG)) { return false; }
    let Some(input) = provider_usage::read_statusline_input(std::io::stdin()) else { return true; };
    if let Some(cache) = serde_json::from_slice::<Value>(&input).ok().as_ref()
        .and_then(|value| extract_cache(value, provider_usage::unix_now())) {
        if let Some(path) = cache_path() {
            if let Ok(value) = serde_json::to_value(cache) { let _ = write_json_atomic(&path, &value); }
        }
    }
    // Forward only to the exact command the user already configured; nothing from
    // the payload can become a shell command. Do not retain the raw stdin anywhere.
    if let Some(config) = config_path().and_then(|path| provider_usage::read_json(&path).ok())
        .and_then(|value| serde_json::from_value::<BridgeConfig>(value).ok()) {
        if let Some(command) = previous_command(config.previous_status_line.as_ref()) {
            let home = provider_usage::provider_home_dir();
            let expanded = match home.as_deref().and_then(Path::to_str) { Some(home) => expand_command_home(command, home), None => Some(command.to_string()) };
            if let Some(output) = expanded.as_deref().and_then(|command| provider_usage::run_previous_statusline(command, &input)) {
                println!("{output}");
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_preserves_capture_and_cache_polls_and_concurrent_requests_do_not_relaunch() {
        let mut lookup = Lookup::default();
        let old = || snapshot_at(Some(Cache {
            captured_at: 1000, plan: None,
            quotas: vec![Quota { group: "gemini".into(), period: "weekly".into(), remaining: 82.0, resets_at: Some(1300) }],
        }), true, true, 1100);
        let start = std::time::Instant::now();
        let failure = lookup.refresh_with(true, start, old, || Err("agy-command"));
        assert_eq!(failure.connection_state, "stale");
        assert_eq!(failure.last_synced_at, Some(1000));
        assert_eq!(crate::taskbar_strip::provider_remaining(&failure, 1150), Some(82));
        assert_eq!(crate::taskbar_strip::provider_remaining(&failure, 1300), None);
        for live in [true, false] {
            assert!(lookup.refresh_with(live, start, old, || panic!("duplicate query")).live_failure.is_some());
        }
        let after = std::time::Instant::now() + std::time::Duration::from_secs(1);
        assert!(lookup.refresh_with(false, after, old, || panic!("passive query")).live_failure.is_some());
        assert!(lookup.refresh_with(true, after, old, || Ok(())).live_failure.is_none());
        let off = || snapshot_at(None, true, false, 1100);
        assert!(!lookup.refresh_with(true, after, off, || panic!("disabled")).bridge_installed);
    }

    #[test]
    fn usage_json_accepts_real_bucket_shapes_and_retains_only_quota() {
        let payload = json!({"conversation_id":"PRIVATE","response":"PRIVATE","command":{"data":{"groups":[
            {"buckets":[
                {"id":"gemini-5h","window":"5h","remaining_fraction":1.0,"reset_time":"2030-12-15T08:59:43Z"},
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9695,"reset_time":"2030-12-20T11:36:00Z"}
            ]},
            {"buckets":[
                {"id":"3p-5h","window":"5h","remaining_fraction":0.15},
                {"id":"new-model-weekly","window":"weekly","remaining_fraction":0.2},
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.01,"disabled":true},
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.02,"reset_time":"2020-01-01T00:00:00Z"}
            ]}
        ]}}});
        let now = 1_794_000_000;
        let cache = parse_usage(&serde_json::to_vec(&payload).unwrap(), now).unwrap();
        assert_eq!(cache.quotas.len(), 4);
        assert!(!serde_json::to_string(&cache).unwrap().contains("PRIVATE"));
        let mut snapshot = snapshot_at(Some(cache), true, true, now);
        snapshot.source = Some("antigravity-usage".into());
        assert!(snapshot.windows.iter().any(|w| w.model_group_id.as_deref() == Some("new-model")));
        assert_eq!(crate::taskbar_strip::provider_remaining(&snapshot, now), Some(97));
        assert_eq!(crate::taskbar_strip::provider_remaining(&snapshot, 2_000_000_000), None);
    }

    #[test]
    fn rejects_unusable_usage_instead_of_overwriting_valid_values() {
        for data in [b"not-json".as_slice(), b"{}", br#"{"command":{"data":{"groups":[{"buckets":[
            {"id":"gemini-5h","window":"weekly","remaining_fraction":0.12},
            {"id":"gemini-5h","remaining_fraction":1.1},
            {"id":"gemini-5h","remaining_amount":12},
            {"id":"gemini-5h","remaining_fraction":0.1,"reset_time":"invalid"}
        ]}]}}}"#] {
            assert!(parse_usage(data, 1000).is_none());
        }
    }

    #[test]
    fn later_status_line_wins_and_older_status_line_cannot_roll_back_usage() {
        let make = |t| Some(Cache { captured_at: t, plan: None, quotas: vec![] });
        assert!(newest(make(2), make(3)).1);
        assert!(!newest(make(4), make(3)).1);
        assert!(newest(None, make(3)).1);
        assert!(!newest(make(4), None).1);
    }



    fn payload() -> Value {
        json!({"product":"antigravity", "plan_tier":"Pro", "email":"PRIVATE_EMAIL", "conversation_title":"PRIVATE_TITLE", "cwd":"PRIVATE_PATH", "quota": {
            "gemini-weekly":{"remaining_fraction":0.9,"reset_in_seconds":600},
            "gemini-five-hour":{"remaining_fraction":0.5,"reset_in_seconds":300},
            "claude-gpt-weekly":{"remaining_fraction":1.0},
            "gemini-4-argon-weekly":{"remaining_fraction":0.83}
        }})
    }

    #[test]
    fn only_allowlisted_quota_and_plan_fields_are_persisted() {
        let cache = extract_cache(&payload(), 1000).unwrap();
        assert_eq!(cache.quotas.len(), 4);
        assert_eq!(cache.plan.as_deref(), Some("Google AI Pro"));
        let encoded = serde_json::to_string(&cache).unwrap();
        for forbidden in ["PRIVATE", "email", "title", "cwd", "token", "conversation"] { assert!(!encoded.contains(forbidden)); }
        assert_eq!(cache.quotas.iter().find(|q| q.group == "gemini" && q.period == "rolling").unwrap().resets_at, Some(1300));
    }

    #[test]
    fn documented_fields_and_observed_cli_bucket_ids_produce_all_five_windows() {
        // Bucket identifiers were checked against the CLI /usage model-group labels.
        // Values below are synthetic; no live statusline payload is retained.
        let input = json!({"product":"antigravity","plan_tier":"Pro","quota": {
            "3p-5h":{"remaining_fraction":0.65,"reset_time":"2026-11-03T00:00:00Z","reset_in_seconds":600},
            "3p-weekly":{"remaining_fraction":0.72,"reset_time":"2026-11-05T00:00:00Z","reset_in_seconds":3600},
            "gemini-5h":{"remaining_fraction":0.8,"reset_time":"2026-11-03T00:00:00Z","reset_in_seconds":600},
            "gemini-argon-wtu-weekly":{"remaining_fraction":0.7,"reset_time":"2026-11-05T00:00:00Z","reset_in_seconds":3600},
            "gemini-weekly":{"remaining_fraction":0.9,"reset_time":"2026-11-05T00:00:00Z","reset_in_seconds":3600}
        }});
        let cache = extract_cache(&input, 1000).unwrap();
        assert_eq!(cache.quotas.len(), 5);
        assert_eq!(cache.quotas.iter().filter(|quota| quota.group == "gemini").count(), 2);
        assert_eq!(cache.quotas.iter().filter(|quota| quota.group == "claude-gpt").count(), 2);
        assert_eq!(cache.quotas.iter().filter(|quota| quota.group == "gemini-4-argon" && quota.period == "weekly").count(), 1);
        assert!(cache.quotas.iter().all(|quota| quota.resets_at.is_some()));
    }

    #[test]
    fn invalid_disabled_unknown_and_amount_only_buckets_do_not_become_percentages() {
        let p = json!({"product":"antigravity","quota": {
            "gemini-weekly":{"remaining_fraction":1.1}, "gemini-five-hour":{"remaining_fraction":0.8,"disabled":true},
            "gemini-4-argon-weekly":{"remaining_amount":83}, "Private Title@x-weekly":{"remaining_fraction":1.0},
            "new-model-monthly":{"remaining_fraction":1.0}
        }});
        assert!(extract_cache(&p, 1000).is_none());
        let mut wrong = payload(); wrong["product"] = json!("other");
        assert!(extract_cache(&wrong, 1000).is_none());
    }

    #[test]
    fn renamed_or_new_model_groups_pass_through_to_the_detail_view() {
        let input = json!({"product":"antigravity","quota": {
            "gemini_5_neon-weekly":{"remaining_fraction":0.4}, "gemini-5-neon-5h":{"remaining_fraction":0.6},
            "gpt-next-weekly":{"remaining_fraction":0.2}
        }});
        let cache = extract_cache(&input, 1000).unwrap();
        assert_eq!(cache.quotas.len(), 3);
        let snapshot = snapshot_at(Some(cache), true, true, 1100);
        let labels = snapshot.windows.iter().map(|w| (w.model_group_id.as_deref().unwrap(), w.model_group_label.as_deref().unwrap())).collect::<Vec<_>>();
        assert!(labels.contains(&("gemini-5-neon", "Gemini 5 Neon")));
        assert!(labels.contains(&("gpt-next", "GPT Next")));
        // 새 모델군은 상세 표시에만 나오고, 요약 값은 여전히 Gemini 모델군만 따른다.
        assert!(!snapshot.windows.iter().any(is_summary_window));
    }

    #[test]
    fn capture_age_and_reset_boundaries_preserve_stale_semantics() {
        let cache = extract_cache(&payload(), 1000).unwrap();
        let fresh = snapshot_at(Some(cache.clone()), true, true, 1100);
        assert_eq!(fresh.connection_state, "connected");
        assert_eq!(fresh.windows.len(), 4);
        assert_eq!(fresh.source.as_deref(), Some("antigravity-statusline"));
        assert_eq!(snapshot_at(Some(cache.clone()), true, true, 1300).connection_state, "stale");
        assert_eq!(snapshot_at(Some(cache.clone()), true, true, 900).connection_state, "waiting-for-usage");
        assert!(snapshot_at(Some(cache), true, false, 1100).windows.is_empty());
        assert_eq!(snapshot_at(None, false, false, 1000).connection_state, "not-installed");
    }

    #[test]
    fn cached_values_stay_current_for_a_day_until_a_reset_passes() {
        let mut cache = extract_cache(&payload(), 1000).unwrap();
        cache.quotas.iter_mut().for_each(|quota| quota.resets_at = None);
        assert_eq!(snapshot_at(Some(cache.clone()), true, true, 1000 + 300).connection_state, "connected");
        assert_eq!(snapshot_at(Some(cache.clone()), true, true, 1000 + FRESH_SECS).connection_state, "connected");
        assert_eq!(snapshot_at(Some(cache), true, true, 1000 + FRESH_SECS + 1).connection_state, "stale");
    }

    #[test]
    fn existing_command_and_settings_are_restored_after_repeated_install() {
        let dir = env::temp_dir().join(format!("spectra-antigravity-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json"); let backup = dir.join("backup.json");
        let original = json!({"unrelated":17,"statusLine":{"command":"echo original","padding":2,"stack_with_default":false,"enabled":false}});
        write_json_atomic(&settings, &original).unwrap();
        install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).unwrap();
        install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).unwrap();
        let current = provider_usage::read_json(&settings).unwrap();
        assert!(enabled_statusline(&current));
        assert_eq!(current["statusLine"]["stack_with_default"], true);
        assert_eq!(current["statusLine"]["padding"], 2);
        remove_at(&settings, &backup).unwrap();
        assert_eq!(provider_usage::read_json(&settings).unwrap(), original);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removal_does_not_overwrite_a_new_user_command() {
        let dir = env::temp_dir().join(format!("spectra-antigravity-{}", uuid::Uuid::new_v4()));
        let settings = dir.join("settings.json"); let backup = dir.join("backup.json");
        install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).unwrap();
        let replacement = json!({"statusLine":{"command":"echo new"}});
        write_json_atomic(&settings, &replacement).unwrap();
        assert!(remove_at(&settings, &backup).is_err());
        assert_eq!(provider_usage::read_json(&settings).unwrap(), replacement);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_statusline_is_kept_and_malformed_settings_are_not_replaced() {
        let dir = env::temp_dir().join(format!("spectra-antigravity-{}", uuid::Uuid::new_v4()));
        let settings = dir.join("settings.json"); let backup = dir.join("backup.json");
        install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).unwrap();
        assert_eq!(provider_usage::read_json(&settings).unwrap()["statusLine"]["stack_with_default"], true);
        remove_at(&settings, &backup).unwrap();
        assert_eq!(provider_usage::read_json(&settings).unwrap(), json!({}));
        fs::write(&settings, "{broken").unwrap();
        assert!(install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).is_err());
        assert_eq!(fs::read_to_string(&settings).unwrap(), "{broken");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn disabled_previous_command_never_reaches_the_execution_branch() {
        let disabled = json!({"command":"echo must-not-run","enabled":false,"stack_with_default":false});
        let mut executions = 0;
        if previous_command(Some(&disabled)).is_some() { executions += 1; }
        assert_eq!(executions, 0);
        assert_eq!(previous_command(Some(&json!({"command":"echo enabled","enabled":true}))), Some("echo enabled"));
        assert_eq!(previous_command(Some(&json!({"command":"echo implicit"}))), Some("echo implicit"));
        assert_eq!(previous_command(Some(&json!({"command":"  "}))), None);
    }

    #[test]
    fn enabled_custom_command_retains_its_default_stacking_preference() {
        let dir = env::temp_dir().join(format!("spectra-antigravity-{}", uuid::Uuid::new_v4()));
        let settings = dir.join("settings.json"); let backup = dir.join("backup.json");
        let original = json!({"statusLine":{"command":"echo active","enabled":true,"stack_with_default":false}});
        write_json_atomic(&settings, &original).unwrap();
        install_at(&settings, &backup, Path::new("C:/Apps/SPECTRA.exe")).unwrap();
        assert_eq!(provider_usage::read_json(&settings).unwrap()["statusLine"]["stack_with_default"], false);
        let config: BridgeConfig = serde_json::from_value(provider_usage::read_json(&backup).unwrap()).unwrap();
        assert_eq!(previous_command(config.previous_status_line.as_ref()), Some("echo active"));
        remove_at(&settings, &backup).unwrap();
        assert_eq!(provider_usage::read_json(&settings).unwrap(), original);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leading_tilde_expands_only_the_executable_and_preserves_arguments() {
        let home = "C:/Users/테스트 사용자";
        #[cfg(windows)]
        let executable = "\"C:/Users/테스트 사용자/.gemini/status.cmd\"";
        #[cfg(not(windows))]
        let executable = "'C:/Users/테스트 사용자/.gemini/status.cmd'";
        assert_eq!(expand_command_home("~/.gemini/status.cmd --mode slim", home), Some(format!("{executable} --mode slim")));
        assert_eq!(expand_command_home("\"~/.gemini/status.cmd\" --mode slim", home), Some(format!("{executable} --mode slim")));
        assert_eq!(expand_command_home("echo ~/unchanged", home), Some("echo ~/unchanged".into()));
        assert_eq!(expand_command_home("~another-user/status.cmd", home), Some("~another-user/status.cmd".into()));
        assert_eq!(expand_command_home("\"~/unterminated", home), None);
    }

    #[cfg(windows)]
    #[test]
    fn encoded_bridge_is_recognized_and_preserves_an_escaped_unicode_path() {
        let command = bridge_command(Path::new("C:/Users/한글 사용자's App/SPECTRA.exe")).unwrap();
        assert!(!command.contains('"'));
        assert!(command.starts_with(WINDOWS_COMMAND_PREFIX));
        let script = decoded_command_script(&command).unwrap();
        assert!(script.contains("'C:/Users/한글 사용자''s App/SPECTRA.exe'"));
        assert!(is_bridge_command(&command));
        assert_eq!(previous_command(Some(&json!({"command":command}))), None, "a saved bridge cannot chain recursively");
        assert!(!is_bridge_command("powershell.exe -EncodedCommand unrelated"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_bridge_quotes_a_macos_bundle_path_and_preserves_utf8_stdin() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        let dir = env::temp_dir().join(format!("spectra 한글 user's $(printf BAD) {}", uuid::Uuid::new_v4()));
        let binary_dir = dir.join("SPECTRA.app/Contents/MacOS");
        fs::create_dir_all(&binary_dir).unwrap();
        let executable = binary_dir.join("spectra-native");
        fs::write(&executable, b"#!/bin/sh\ncat\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let command = bridge_command(&executable).unwrap();
        assert!(is_bridge_command(&command));
        let mut child = Command::new("/bin/sh").args(["-c", &command])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let input = json!({"product":"antigravity", "fixture":"한글 보존", "quota":{"gemini-weekly":{"remaining_fraction":0.73}}});
        child.stdin.take().unwrap().write_all(&serde_json::to_vec(&input).unwrap()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap(), input);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cmd_encoded_wrapper_preserves_utf8_stdin_with_spaces_and_korean_path() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let dir = env::temp_dir().join(format!("spectra 한글 wrapper {}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let executable = dir.join("한글 user's input.cmd");
        fs::write(&executable, b"@echo off\r\nfindstr /R .\r\n").unwrap();
        let command = bridge_command(&executable).unwrap();
        let mut child = Command::new("cmd.exe").args(["/D", "/S", "/C", &command])
            .creation_flags(0x0800_0000).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        let input = json!({"product":"antigravity","plan_tier":"Pro","fixture":"한글 보존","quota":{"gemini-weekly":{"remaining_fraction":0.73}}});
        child.stdin.take().unwrap().write_all(&serde_json::to_vec(&input).unwrap()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "wrapper failed: {}", String::from_utf8_lossy(&output.stderr));
        assert!(output.stderr.is_empty(), "wrapper must not emit module-loading progress or errors");
        assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap(), input);
        fs::remove_dir_all(&dir).unwrap();
    }
}
