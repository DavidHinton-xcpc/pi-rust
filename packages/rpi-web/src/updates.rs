//! Update discovery and installation endpoints for the web UI.
//!
//! The native CLI owns release checking and installation. This module only
//! exposes those operations to the browser, stores the web-only proxy setting
//! in the shared `settings.json`, and keeps short-lived task state for an
//! install that runs in the background.

use axum::{
    extract::{Query, State},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use uuid::Uuid;

use crate::server::AppConfig;

const CHECK_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const LOCAL_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LOG_CHARS: usize = 8_000;
/// Finished tasks stay queryable for this long so a page that polls slowly
/// still observes the outcome, then the map stops growing.
const TASK_RETENTION_MS: u64 = 10 * 60 * 1000;
const MAX_TASKS: usize = 32;

#[derive(Clone)]
pub(crate) struct UpdateState {
    config: Arc<AppConfig>,
    settings_path: Result<PathBuf, String>,
    cache: Arc<Mutex<Option<Arc<UpdateInventory>>>>,
    tasks: Arc<Mutex<HashMap<String, UpdateTask>>>,
    /// One install at a time: `rpi update` replaces a running binary and the
    /// extension installer rewrites the installed cdylib, so a second
    /// concurrent invocation would race the first on the same files.
    installing: Arc<Mutex<bool>>,
    /// One check at a time. Two tabs opening together, or a "Check now" during
    /// the startup check, would otherwise each spawn a network-bound CLI.
    checking: Arc<tokio::sync::Mutex<()>>,
    /// Cached `rpi updates` support from the first successful probe. A native CLI
    /// without that subcommand does not fail — the argument falls through to
    /// the prompt path and runs a model turn — so every check must know
    /// whether the subcommand exists *before* invoking it.
    inventory_support: Arc<Mutex<Option<bool>>>,
}

struct UpdateInventory {
    response: Value,
    proxy: Option<String>,
    expires_at: Instant,
}

impl UpdateInventory {
    fn is_fresh_for(&self, proxy: Option<&str>) -> bool {
        self.proxy.as_deref() == proxy && Instant::now() < self.expires_at
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateTask {
    state: &'static str,
    target: String,
    message: String,
    log: String,
    restart_required: bool,
    /// Unix ms when the task reached a terminal state; `None` while running.
    #[serde(skip)]
    finished_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CheckQuery {
    /// The Web client sends `?force=1`, while an API caller may send `true`.
    /// serde's `bool` accepts only `true`/`false`, so both spellings are read
    /// here instead of rejecting the refresh outright.
    #[serde(default, deserialize_with = "query_flag")]
    force: bool,
}

fn query_flag<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    ))
}

#[derive(Debug, Deserialize)]
struct ProxyRequest {
    /// Empty or absent clears the saved proxy.
    proxy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InstallRequest {
    target: String,
}

#[derive(Debug, Deserialize)]
struct StatusQuery {
    task_id: String,
}

pub(crate) fn routes(config: Arc<AppConfig>) -> Router {
    let state = Arc::new(UpdateState {
        config,
        settings_path: settings_path(),
        cache: Arc::new(Mutex::new(None)),
        tasks: Arc::new(Mutex::new(HashMap::new())),
        installing: Arc::new(Mutex::new(false)),
        checking: Arc::new(tokio::sync::Mutex::new(())),
        inventory_support: Arc::new(Mutex::new(None)),
    });
    Router::new()
        .route("/api/v1/updates/check", get(check))
        .route("/api/v1/updates/proxy", post(set_proxy))
        .route("/api/v1/updates/install", post(install))
        .route("/api/v1/updates/status", get(status))
        .with_state(state)
}

async fn check(
    State(state): State<Arc<UpdateState>>,
    Query(query): Query<CheckQuery>,
) -> Json<Value> {
    let observed = remembered_inventory(&state);
    if !query.force {
        if let Some(inventory) = &observed {
            let proxy = saved_proxy(&state).await;
            if inventory.is_fresh_for(proxy.as_deref()) {
                return Json(inventory.response.clone());
            }
        }
    }

    let checking = Arc::clone(&state.checking).lock_owned().await;
    // The setting may have changed while this request was queued.
    let proxy = saved_proxy(&state).await;
    let cached = remembered_inventory(&state);
    // A force request can share a refresh completed while it was waiting.
    // Queueing alone does not make the same cached inventory a new result.
    if let Some(inventory) = cached.as_ref().filter(|entry| {
        entry.is_fresh_for(proxy.as_deref())
            && (!query.force
                || observed
                    .as_ref()
                    .is_none_or(|observed| !Arc::ptr_eq(observed, entry)))
    }) {
        return Json(inventory.response.clone());
    }
    // Keep the gate until the CLI finishes and its result is cached, even
    // when the client disconnects while waiting for that result.
    let refresh_state = Arc::clone(&state);
    let refresh = tokio::spawn(async move {
        let _checking = checking;
        refresh_inventory(&refresh_state, cached.as_deref(), proxy).await
    });
    match refresh.await {
        Ok(response) => Json(response),
        Err(error) => {
            let cached = remembered_inventory(&state);
            let proxy = saved_proxy(&state).await;
            Json(unavailable_response(
                cached.as_deref(),
                proxy.as_deref(),
                format!("Update inventory task failed: {error}"),
            ))
        }
    }
}

async fn refresh_inventory(
    state: &UpdateState,
    cached: Option<&UpdateInventory>,
    proxy: Option<String>,
) -> Value {
    // Never invoke an unknown subcommand: this CLI sends unrecognized
    // arguments to the prompt path, which spends a model turn per call.
    let support_error = match inventory_supported(state).await {
        Ok(true) => None,
        Ok(false) => Some(
            "This rpi build has no `rpi updates` command; install a newer native rpi to check for updates."
                .into(),
        ),
        Err(error) => Some(error),
    };
    if let Some(error) = support_error {
        return unavailable_response(cached, proxy.as_deref(), error);
    }
    let refresh = run_cli_json(
        state,
        &["updates", "refresh", "--json"],
        proxy.as_deref(),
        REFRESH_TIMEOUT,
    )
    .await;
    let (inventory, mut error) = match refresh {
        Ok(value) => (Some(value), None),
        Err(message) => {
            let fallback = run_cli_json(
                state,
                &["updates", "check", "--json"],
                proxy.as_deref(),
                LOCAL_CHECK_TIMEOUT,
            )
            .await;
            match fallback {
                Ok(value) => (
                    Some(value),
                    Some(format!("Could not refresh update information: {message}")),
                ),
                Err(cached_error) => {
                    return unavailable_response(
                        cached,
                        proxy.as_deref(),
                        format!("{message}; cached check also failed: {cached_error}"),
                    );
                }
            }
        }
    };
    let mut response = inventory.unwrap_or_else(|| json!({}));
    normalize_inventory(&mut response);
    if let Some(object) = response.as_object_mut() {
        object.insert("checkedAt".into(), json!(now_ms()));
        if let Some(message) = error.take() {
            object.insert("error".into(), json!(message));
        }
        object.insert("proxyConfigured".into(), json!(proxy.is_some()));
        object.insert("proxy".into(), json!(proxy));
    }
    remember_inventory(state, &response, proxy);
    response
}

/// Guarantee the shape the Web client reads.
///
/// A CLI that implements only part of the inventory, or any other JSON object
/// on stdout, would otherwise reach the browser without `host` or
/// `extensions`, and the settings panel reads both.
fn normalize_inventory(value: &mut Value) {
    if !value.is_object() {
        *value = json!({});
    }
    let object = value
        .as_object_mut()
        .expect("normalize_inventory guarantees an object");
    if !object.get("host").is_some_and(Value::is_object) {
        object.insert(
            "host".into(),
            json!({ "name": "rpi", "current": "", "updatable": false }),
        );
    }
    if !object.get("extensions").is_some_and(Value::is_array) {
        object.insert("extensions".into(), json!([]));
    }
}

async fn set_proxy(
    State(state): State<Arc<UpdateState>>,
    Json(request): Json<ProxyRequest>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let proxy = request
        .proxy
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if let Some(value) = &proxy {
        if let Err(message) = validate_proxy(value) {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": message })),
            ));
        }
    }
    if let Err(message) = write_saved_proxy(&state, proxy.as_deref()) {
        return Err((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": message })),
        ));
    }
    Ok(Json(json!({
        "proxy": proxy,
        "proxyConfigured": proxy.is_some(),
    })))
}

async fn install(
    State(state): State<Arc<UpdateState>>,
    Json(request): Json<InstallRequest>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let args: &[&str] = match request.target.as_str() {
        "host" => &["update"],
        "extension" => &["extension", "update", "rpi-web"],
        other => {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("unsupported update target `{other}`") })),
            ))
        }
    };
    {
        let mut installing = state.installing.lock().expect("update install gate");
        if *installing {
            return Err((
                axum::http::StatusCode::CONFLICT,
                Json(json!({ "error": "an update is already running" })),
            ));
        }
        *installing = true;
    }
    let task_id = Uuid::new_v4().to_string();
    {
        let mut tasks = state.tasks.lock().expect("update task store poisoned");
        evict_tasks(&mut tasks);
        tasks.insert(
            task_id.clone(),
            UpdateTask {
                state: "running",
                target: request.target.clone(),
                message: "更新正在运行…".into(),
                log: String::new(),
                restart_required: false,
                finished_at: None,
            },
        );
    }
    let runtime = state.clone();
    let owned_args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
    let owned_id = task_id.clone();
    tokio::spawn(async move {
        let proxy = saved_proxy(&runtime).await;
        let output = run_cli_command(&runtime, &owned_args, proxy.as_deref()).await;
        let (state_name, message, log) = match output {
            Ok(output) if output.status.success() => (
                "succeeded",
                "更新已完成，请重启 rpi 宿主后生效。".to_owned(),
                combined_log(&output.stdout, &output.stderr),
            ),
            Ok(output) => (
                "failed",
                format!("更新失败，退出码 {}", output.status),
                combined_log(&output.stdout, &output.stderr),
            ),
            Err(message) => ("failed", message, String::new()),
        };
        if let Some(task) = runtime
            .tasks
            .lock()
            .expect("update task store poisoned")
            .get_mut(&owned_id)
        {
            task.state = state_name;
            task.message = message;
            task.log = log;
            task.restart_required = state_name == "succeeded";
            task.finished_at = Some(now_ms());
        }
        // Release the gate before the next install may start.
        *runtime.installing.lock().expect("update install gate") = false;
    });
    Ok(Json(json!({ "taskId": task_id })))
}

async fn status(
    State(state): State<Arc<UpdateState>>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let task = state
        .tasks
        .lock()
        .expect("update task store poisoned")
        .get(&query.task_id)
        .cloned();
    match task {
        Some(task) => Ok(Json(
            serde_json::to_value(task).unwrap_or_else(|_| json!({})),
        )),
        None => Err((
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown update task" })),
        )),
    }
}

/// Bound the task map: drop expired finished tasks, then the oldest finished
/// ones if an unusual burst still exceeds the cap. Running tasks are never
/// removed, so a caller that already holds an id keeps its status.
fn evict_tasks(tasks: &mut HashMap<String, UpdateTask>) {
    let now = now_ms();
    tasks.retain(|_, task| match task.finished_at {
        Some(finished) => now.saturating_sub(finished) < TASK_RETENTION_MS,
        None => true,
    });
    if tasks.len() < MAX_TASKS {
        return;
    }
    let mut finished: Vec<(u64, String)> = tasks
        .iter()
        .filter_map(|(id, task)| task.finished_at.map(|at| (at, id.clone())))
        .collect();
    finished.sort();
    for (_, id) in finished
        .into_iter()
        .take(tasks.len().saturating_sub(MAX_TASKS) + 1)
    {
        tasks.remove(&id);
    }
}

fn remembered_inventory(state: &UpdateState) -> Option<Arc<UpdateInventory>> {
    state.cache.lock().expect("update cache poisoned").clone()
}

fn remember_inventory(state: &UpdateState, value: &Value, proxy: Option<String>) {
    let inventory = Arc::new(UpdateInventory {
        response: value.clone(),
        proxy,
        expires_at: Instant::now() + CHECK_CACHE_TTL,
    });
    *state.cache.lock().expect("update cache poisoned") = Some(inventory);
}

fn unavailable_response(
    stale: Option<&UpdateInventory>,
    proxy: Option<&str>,
    error: String,
) -> Value {
    let mut response = stale.map_or_else(|| json!({}), |inventory| inventory.response.clone());
    normalize_inventory(&mut response);
    if let Some(object) = response.as_object_mut() {
        object.insert("error".into(), json!(error));
        object.insert("proxyConfigured".into(), json!(proxy.is_some()));
        object.insert("proxy".into(), json!(proxy));
    }
    response
}

/// Probe the native binary's static help for `rpi updates`.
///
/// Cache the result of a successful help command for the lifetime of the
/// service. Execution failures can recover on the next check.
async fn inventory_supported(state: &UpdateState) -> Result<bool, String> {
    if let Some(known) = *state
        .inventory_support
        .lock()
        .expect("update support cache")
    {
        return Ok(known);
    }
    let mut command = cli_command(state, None);
    command.arg("--help");
    let output = bounded_cli_output(&mut command, LOCAL_CHECK_TIMEOUT)
        .await
        .map_err(|error| format!("Could not run `rpi --help`: {error}"))?;
    if !output.status.success() {
        return Err(format!("`rpi --help` exited with {}", output.status));
    }
    let supported = help_lists_updates(&String::from_utf8_lossy(&output.stdout));
    *state
        .inventory_support
        .lock()
        .expect("update support cache") = Some(supported);
    Ok(supported)
}

/// Whether a `rpi --help` dump advertises the `updates` subcommand.
///
/// The name is matched as a whole word: `update` alone must not count, and
/// the historical `rpi update` line must not be mistaken for it.
fn help_lists_updates(help: &str) -> bool {
    help.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|word| word == "updates")
    })
}

/// Run an inventory command and require a JSON object.
///
/// A native CLI without the `updates` subcommand does not fail: the argument
/// falls through to the prompt path, which answers with prose and exit 0. An
/// object check is therefore the only honest support test — anything else is
/// reported as an unsupported binary instead of surfacing model text as an
/// update inventory.
async fn run_cli_json(
    state: &UpdateState,
    args: &[&str],
    proxy: Option<&str>,
    limit: Duration,
) -> Result<Value, String> {
    let mut command = cli_command(state, proxy);
    command.args(args);
    let output = bounded_cli_output(&mut command, limit)
        .await
        .map_err(|error| format!("could not run `rpi {}`: {error}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("`rpi {}` exited with {}", args.join(" "), output.status)
        } else {
            stderr
        });
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        format!(
            "`rpi {}` did not return JSON; this rpi build has no update inventory ({error})",
            args.join(" ")
        )
    })?;
    if !value.is_object() {
        return Err(format!(
            "`rpi {}` did not return a JSON object; this rpi build has no update inventory",
            args.join(" ")
        ));
    }
    Ok(value)
}

async fn run_cli_command(
    state: &UpdateState,
    args: &[String],
    proxy: Option<&str>,
) -> Result<Output, String> {
    cli_command(state, proxy)
        .args(args)
        .output()
        .await
        .map_err(|error| format!("could not run `rpi {}`: {error}", args.join(" ")))
}

fn cli_command(state: &UpdateState, proxy: Option<&str>) -> Command {
    let mut command = Command::new(&state.config.rpi_bin);
    command.current_dir(&state.config.project);
    if let Some(proxy) = proxy {
        // An explicit shell proxy wins, matching the native CLI's own rule.
        for key in ["HTTP_PROXY", "HTTPS_PROXY"] {
            if std::env::var_os(key).is_none() {
                command.env(key, proxy);
            }
        }
    }
    command
}

async fn bounded_cli_output(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout_pipe = child.stdout.take().expect("piped CLI stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped CLI stderr");

    let error = match timeout(limit, async {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (status, _, _) = tokio::try_join!(
            child.wait(),
            stdout_pipe.read_to_end(&mut stdout),
            stderr_pipe.read_to_end(&mut stderr),
        )?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
    .await
    {
        Ok(Ok(output)) => return Ok(output),
        Ok(Err(error)) => error,
        Err(_) => io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timed out after {} seconds", limit.as_secs()),
        ),
    };

    // Reap the CLI before the caller can release the single-refresh lock.
    child.kill().await.map_err(|stop_error| {
        io::Error::other(format!("{error}; could not stop the CLI: {stop_error}"))
    })?;
    Err(error)
}

fn combined_log(stdout: &[u8], stderr: &[u8]) -> String {
    let mut log = String::new();
    for bytes in [stdout, stderr] {
        let text = String::from_utf8_lossy(bytes);
        if text.trim().is_empty() {
            continue;
        }
        if !log.is_empty() {
            log.push('\n');
        }
        log.push_str(text.trim());
    }
    if log.chars().count() > MAX_LOG_CHARS {
        log = log.chars().take(MAX_LOG_CHARS).collect();
        log.push_str("\n… output truncated");
    }
    log
}

fn agent_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(crate::config::AGENT_DIR_ENV) {
        return Some(PathBuf::from(dir));
    }
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE")
    } else {
        std::env::var_os("HOME")
    }?;
    Some(PathBuf::from(home).join(".rpi").join("agent"))
}

fn settings_path() -> Result<PathBuf, String> {
    agent_dir()
        .map(|dir| dir.join("settings.json"))
        .ok_or_else(|| "could not resolve the rpi agent directory".to_owned())
}

async fn saved_proxy(state: &UpdateState) -> Option<String> {
    let path = state.settings_path.as_ref().ok()?;
    let text = tokio::fs::read_to_string(path).await.ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("httpProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn write_saved_proxy(state: &UpdateState, proxy: Option<&str>) -> Result<(), String> {
    let path = state.settings_path.as_ref().map_err(Clone::clone)?;
    let mut value = match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => json!({}),
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("cannot parse {}: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("{} must contain a JSON object", path.display()))?;
    match proxy {
        Some(proxy) => {
            object.insert("httpProxy".into(), json!(proxy));
        }
        None => {
            object.remove("httpProxy");
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|error| format!("cannot serialize settings: {error}"))?;
    write_atomically(path, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// Replace `path` without ever leaving a truncated settings file.
///
/// The native CLI reads this file at startup; a plain `fs::write` that is
/// interrupted, or that races the CLI's own save, would hand it half a JSON
/// document. Write a sibling temp file, then rename over the target.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    let temp = path.with_file_name(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // The native file is private; keep the replacement private too.
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        use std::io::Write as _;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

fn validate_proxy(value: &str) -> Result<(), String> {
    let (scheme, rest) = value
        .split_once("://")
        .ok_or_else(|| "代理地址需要包含 http:// 或 https://".to_owned())?;
    if !matches!(scheme, "http" | "https") {
        return Err("仅支持 http:// 或 https:// 代理地址".into());
    }
    if rest.is_empty() || rest.starts_with('/') {
        return Err("代理地址缺少主机名".into());
    }
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err("请填写代理监听地址，不要填写订阅链接".into());
    }
    // The native CLI exports this value as HTTP_PROXY/HTTPS_PROXY, so control
    // characters or whitespace would corrupt the child environment.
    if rest
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '@' || c == '\\')
    {
        return Err("代理地址包含非法字符".into());
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{normalize_inventory, validate_proxy, write_atomically};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn proxy_validation_accepts_http_and_https_and_rejects_subscription_urls() {
        assert!(validate_proxy("http://127.0.0.1:7890").is_ok());
        assert!(validate_proxy("https://proxy.example.com").is_ok());
        assert!(validate_proxy("socks5://127.0.0.1:1080").is_err());
        assert!(validate_proxy("https://example.com/sub.yaml").is_err());
        assert!(validate_proxy("127.0.0.1:7890").is_err());
        // A subscription link often carries a query string too.
        assert!(validate_proxy("https://example.com/api?token=1").is_err());
        // Credential-bearing URLs and control characters must not reach the
        // child process environment as HTTP_PROXY.
        assert!(validate_proxy("http://user:pass@proxy:8080").is_err());
        assert!(validate_proxy("http://proxy:8080\nHTTPS_PROXY=x").is_err());
    }

    fn state_with(bin: std::path::PathBuf) -> Arc<super::UpdateState> {
        let settings_path = bin.with_extension("settings.json");
        Arc::new(super::UpdateState {
            settings_path: Ok(settings_path),
            config: Arc::new(crate::server::AppConfig {
                rpi_bin: bin,
                ..Default::default()
            }),
            cache: Arc::new(std::sync::Mutex::new(None)),
            tasks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            installing: Arc::new(std::sync::Mutex::new(false)),
            checking: Arc::new(tokio::sync::Mutex::new(())),
            inventory_support: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    #[test]
    fn only_the_updates_subcommand_counts_as_inventory_support() {
        // 0.31.0: the historical singular command is present, the inventory is not.
        assert!(!super::help_lists_updates(
            "Subcommands:\n  update                       Update the rpi CLI\n  extension update [name]        Update extensions\n"
        ));
        // A binary with the inventory lists it as its own subcommand.
        assert!(super::help_lists_updates(
            "Subcommands:\n  update                       Update the rpi CLI\n  updates check --json          Report update state\n"
        ));
        // Flags must not be read as the subcommand name.
        assert!(!super::help_lists_updates("  --updates check\n"));
        assert!(!super::help_lists_updates(""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_binary_without_the_updates_subcommand_is_detected_before_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("rpi-probe-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let write = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // 0.31.0 lists `update` but not `updates`; passing `updates check` to it
        // reaches the prompt path and spends a model turn.
        let old = write(
            "rpi-old",
            "#!/bin/sh\nprintf 'Subcommands:\\n  update  Update the rpi CLI\\n'\n",
        );
        let old_state = state_with(old.clone());
        assert!(!super::inventory_supported(&old_state).await.unwrap());
        std::fs::remove_file(old).unwrap();
        // A successful help probe can be reused.
        assert!(!super::inventory_supported(&old_state).await.unwrap());

        let new = write(
            "rpi-new",
            "#!/bin/sh\nprintf 'Subcommands:\\n  updates check --json  Report update state\\n'\n",
        );
        assert!(super::inventory_supported(&state_with(new)).await.unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_cli_output_is_bounded_and_the_command_can_be_retried() {
        let mut stalled = super::Command::new("sh");
        stalled.args(["-c", "exec sleep 60"]);
        let limit = super::Duration::from_millis(100);
        let error = super::timeout(
            super::Duration::from_secs(3),
            super::bounded_cli_output(&mut stalled, limit),
        )
        .await
        .expect("the timed-out command was not reaped")
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);

        let mut ready = super::Command::new("sh");
        ready.args(["-c", "printf ready; printf diagnostic >&2"]);
        let output = super::bounded_cli_output(&mut ready, super::Duration::from_secs(3))
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ready");
        assert_eq!(output.stderr, b"diagnostic");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_check_recovers_after_help_probe_failures() {
        use axum::extract::{Query, State};
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rpi-probe-retry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let cli = root.join("rpi");
        let calls = root.join("rpi.calls");
        let state = state_with(cli.clone());
        let check = || super::check(State(state.clone()), Query(super::CheckQuery { force: true }));

        let missing = check().await.0;

        std::fs::write(
            &cli,
            r#"#!/bin/sh
if [ "$1" = --help ]; then
    printf 'Subcommands:\n  updates check --json  Report update state\n'
    if [ ! -f "$0.ready" ]; then exit 3; fi
    exit 0
fi
printf 'inventory\n' >> "$0.calls"
printf '%s\n' '{"host":{"name":"rpi","latest":"recovered"},"extensions":[]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let failed = check().await.0;
        let ran_before_ready = calls.exists();
        std::fs::write(root.join("rpi.ready"), "").unwrap();
        let recovered = check().await.0;
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(recovered["host"]["latest"], "recovered", "{recovered}");
        assert!(
            missing["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Could not run `rpi --help`"),
            "{missing}"
        );
        assert!(
            failed["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with("`rpi --help` exited with"),
            "{failed}"
        );
        assert!(!ran_before_ready);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forced_checks_refresh_and_coalesce_while_queued() {
        use std::future::Future;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rpi-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let cli = root.join("rpi");
        let calls = root.join("rpi.calls");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
test "$1" = updates && test "$2" = refresh && test "$3" = --json || exit 1
printf 'refresh\n' >> "$0.calls"
printf '%s\n' '{"host":{"name":"rpi","latest":"fresh"},"extensions":[]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = state_with(cli);
        *state.inventory_support.lock().unwrap() = Some(true);
        super::remember_inventory(
            &state,
            &json!({"checkedAt":super::now_ms(),"host":{"latest":"cached"},"extensions":[]}),
            None,
        );

        let cached = super::check(
            super::State(state.clone()),
            super::Query(super::CheckQuery { force: false }),
        )
        .await;
        assert_eq!(cached.0["host"]["latest"], "cached");
        let locked = state.checking.lock().await;
        let mut first = Box::pin(super::check(
            super::State(state.clone()),
            super::Query(super::CheckQuery { force: true }),
        ));
        let mut second = Box::pin(super::check(
            super::State(state.clone()),
            super::Query(super::CheckQuery { force: true }),
        ));
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(locked);
        let (first, second) = tokio::join!(first, second);
        let invocations = std::fs::read_to_string(&calls).unwrap_or_default();
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(first.0["host"]["latest"], "fresh");
        assert_eq!(second.0["host"]["latest"], "fresh");
        assert_eq!(invocations.lines().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_request_does_not_release_a_running_refresh() {
        use std::future::Future;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rpi-refresh-drop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let cli = root.join("rpi");
        let calls = root.join("rpi.calls");
        let release = root.join("rpi.release");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
test "$1" = updates && test "$2" = refresh || exit 1
printf 'refresh\n' >> "$0.calls"
attempts=0
while ! test -e "$0.release"; do
    attempts=$((attempts + 1))
    test "$attempts" -lt 300 || exit 1
    sleep .01
done
printf '%s\n' '{"host":{"latest":"fresh"},"extensions":[]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = state_with(cli);
        *state.inventory_support.lock().unwrap() = Some(true);
        let check = || {
            super::check(
                super::State(state.clone()),
                super::Query(super::CheckQuery { force: true }),
            )
        };
        let first = tokio::spawn(check());
        tokio::time::timeout(super::Duration::from_secs(2), async {
            while !calls.is_file() {
                tokio::time::sleep(super::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let gate_stayed_locked = state.checking.try_lock().is_err();

        let mut second = Box::pin(check());
        std::future::poll_fn(|cx| {
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        std::fs::write(&release, "").unwrap();
        let response = second.await.0;
        let invocations = std::fs::read_to_string(&calls).unwrap();
        std::fs::remove_dir_all(root).unwrap();

        assert!(
            gate_stayed_locked,
            "dropping the request unlocked a running refresh"
        );
        assert_eq!(response["host"]["latest"], "fresh");
        assert_eq!(invocations.lines().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_check_after_proxy_save_does_not_share_the_older_refresh() {
        use std::future::Future;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rpi-proxy-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let cli = root.join("rpi");
        let started = root.join("rpi.started");
        let release = root.join("rpi.release");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
test "$1" = updates && test "$2" = refresh || exit 1
if ! test -e "$0.started"; then
    touch "$0.started"
    attempts=0
    while ! test -e "$0.release"; do
        attempts=$((attempts + 1))
        test "$attempts" -lt 300 || exit 1
        sleep .01
    done
    version=first
else
    version=second
fi
printf '{"host":{"latest":"%s"},"extensions":[]}\n' "$version"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = state_with(cli);
        *state.inventory_support.lock().unwrap() = Some(true);
        let save = |proxy: &str| {
            super::set_proxy(
                super::State(state.clone()),
                super::Json(super::ProxyRequest {
                    proxy: Some(proxy.to_owned()),
                }),
            )
        };
        let saved = save("http://127.0.0.1:31111").await.unwrap();
        assert_eq!(saved.0["proxy"], "http://127.0.0.1:31111");

        let first = tokio::spawn(super::check(
            super::State(state.clone()),
            super::Query(super::CheckQuery { force: true }),
        ));
        tokio::time::timeout(super::Duration::from_secs(2), async {
            while !started.is_file() {
                tokio::time::sleep(super::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let saved = save("http://127.0.0.1:31112").await.unwrap();
        assert_eq!(saved.0["proxy"], "http://127.0.0.1:31112");
        let mut second = Box::pin(super::check(
            super::State(state.clone()),
            super::Query(super::CheckQuery { force: true }),
        ));
        std::future::poll_fn(|cx| {
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        std::fs::write(&release, "").unwrap();
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap().0;
        let second = second.0;
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(first["host"]["latest"], "first");
        assert_eq!(first["proxy"], "http://127.0.0.1:31111");
        assert_eq!(second["host"]["latest"], "second");
        assert_eq!(second["proxy"], "http://127.0.0.1:31112");
    }

    #[tokio::test]
    async fn an_expired_inventory_can_still_be_used_when_refresh_is_unavailable() {
        let state = state_with(std::path::PathBuf::new());
        *state.inventory_support.lock().unwrap() = Some(false);
        *state.cache.lock().unwrap() = Some(Arc::new(super::UpdateInventory {
            response: json!({"checkedAt":1,"host":{"latest":"last known"},"extensions":[]}),
            proxy: None,
            expires_at: super::Instant::now(),
        }));
        let response = super::check(
            super::State(state),
            super::Query(super::CheckQuery { force: false }),
        )
        .await;
        assert_eq!(response.0["host"]["latest"], "last known");
        assert!(response.0["error"].is_string());
    }

    #[test]
    fn force_is_parsed_from_the_query_string_the_client_sends() {
        use axum::extract::Query;
        // The client asks for a forced refresh with `?force=1`, while a bare
        // `/updates/check` must stay a cached read.
        let forced: Query<super::CheckQuery> = Query::try_from_uri(&"/?force=1".parse().unwrap())
            .expect("the client's force flag must parse");
        assert!(forced.0.force);
        let cached: Query<super::CheckQuery> = Query::try_from_uri(&"/".parse().unwrap()).unwrap();
        assert!(!cached.0.force);
    }

    #[test]
    fn a_partial_inventory_still_answers_with_the_fields_the_client_reads() {
        // An older CLI that answers `{}`, or any JSON object without the
        // inventory fields, must not reach the panel with a missing `host`.
        for mut value in [
            json!({}),
            json!({"host": null}),
            json!({"extensions": "no"}),
        ] {
            normalize_inventory(&mut value);
            assert!(value["host"].is_object(), "{value}");
            assert!(value["extensions"].is_array(), "{value}");
            assert_eq!(value["host"]["updatable"], false, "{value}");
        }
        // A well-formed inventory keeps every value the CLI reported.
        let mut value = json!({
            "host": {"name": "rpi", "current": "0.31.0", "latest": "0.32.0", "updatable": true},
            "extensions": [{"name": "rpi-web", "current": "0.1.95", "updatable": true}]
        });
        normalize_inventory(&mut value);
        assert_eq!(value["host"]["latest"], "0.32.0");
        assert_eq!(value["extensions"][0]["name"], "rpi-web");
    }

    #[test]
    fn atomic_settings_write_replaces_the_target_and_leaves_no_temp_file() {
        let root =
            std::env::temp_dir().join(format!("rpi-web-updates-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        std::fs::write(&path, b"{\"theme\":\"dark\"}").unwrap();
        write_atomically(&path, b"{\"theme\":\"light\"}").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"theme\":\"light\"}"
        );
        let names: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["settings.json".to_string()]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn combined_log_skips_empty_streams_and_truncates_long_output() {
        let log = super::combined_log(b"stdout\n", b"stderr\n");
        assert!(log.contains("stdout"));
        assert!(log.contains("stderr"));
        let long = vec![b'x'; 9_000];
        let log = super::combined_log(&long, &[]);
        assert!(log.contains("output truncated"));
        assert!(log.chars().count() < 9_000);
    }
}
