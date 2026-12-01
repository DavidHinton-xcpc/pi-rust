//! OpenCode Console device authorization with an rpi public client identity.
use super::{
    credential, envelope, http_error, interaction, post_oauth, post_token, required_string,
};
use serde_json::{json, Value};
use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

const CONSOLE_URL: &str = "https://opencode.ai/console/";
const DEVICE_URL: &str = "https://opencode.ai/console/auth/device/code";
const TOKEN_URL: &str = "https://opencode.ai/console/auth/device/token";
const CLIENT_ID: &str = "rpi";
const JSON: &str = "application/json";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const SLOW_DOWN: Duration = Duration::from_secs(5);

pub(super) struct DeviceLogin {
    device_code: String,
    user_code: String,
    url: Url,
    deadline: Instant,
    next_poll: Instant,
    interval: Duration,
}

pub(super) fn action(
    pending: &Mutex<Option<DeviceLogin>>,
    action: &str,
    input: &Value,
) -> Result<Value, String> {
    match action {
        "begin" => begin(pending, DEVICE_URL),
        "exchange" => exchange(
            pending,
            input["value"].as_str().unwrap_or_default(),
            TOKEN_URL,
        ),
        "refresh" => refresh(&input["credential"], TOKEN_URL),
        "revoke" => Ok(envelope("success", json!({}))),
        _ => Err("Unknown OpenCode Go OAuth action".into()),
    }
}

impl DeviceLogin {
    fn from_response(payload: &Value, now: Instant) -> Result<Self, String> {
        let link = payload["verification_uri_complete"]
            .as_str()
            .or_else(|| payload["verification_uri"].as_str())
            .ok_or("Missing OpenCode verification URL")?;
        let console = Url::parse(CONSOLE_URL).expect("static Console URL");
        let url = console
            .join(link)
            .map_err(|_| "Invalid OpenCode verification URL")?;
        if url.origin() != console.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("Invalid OpenCode verification URL".into());
        }
        let user_code = required_string(payload, "user_code")?;
        if user_code.len() > 32
            || !user_code
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("Invalid OpenCode verification code".into());
        }
        let expires = Duration::from_secs(lifetime(payload)?);
        let interval_seconds = match payload.get("interval") {
            None => 5,
            Some(value) => value
                .as_u64()
                .filter(|&seconds| seconds > 0)
                .ok_or("Invalid OpenCode device polling interval")?,
        };
        let interval = Duration::from_secs(interval_seconds).min(expires);
        let deadline = now
            .checked_add(expires)
            .ok_or("Invalid OpenCode device lifetime")?;
        Ok(Self {
            device_code: required_string(payload, "device_code")?.into(),
            user_code: user_code.into(),
            url,
            deadline,
            next_poll: now + interval,
            interval,
        })
    }

    fn prompt(&self, status: &str) -> Value {
        interaction(
            "Sign in to OpenCode Go",
            &self.url,
            &format!(
                "{status} Confirm code {} in Console, select a Go workspace, then paste the same code here.",
                self.user_code
            ),
        )
    }
}

fn begin(pending: &Mutex<Option<DeviceLogin>>, device_url: &str) -> Result<Value, String> {
    let payload = post_token(
        device_url,
        JSON,
        json!({
            "client_id": CLIENT_ID, "supports_org_scope": true,
        })
        .to_string(),
    )?;
    let login = DeviceLogin::from_response(&payload, Instant::now())?;
    let result = login.prompt("Open the URL in your browser.");
    *pending
        .lock()
        .map_err(|_| "OpenCode OAuth login state unavailable")? = Some(login);
    Ok(result)
}

/// The host waits for stdin before `exchange`. One eligible poll per submission keeps that
/// callback bounded. Unfinished approvals return another interaction with the same code.
fn exchange(
    pending: &Mutex<Option<DeviceLogin>>,
    user_code: &str,
    token_url: &str,
) -> Result<Value, String> {
    let mut pending = pending
        .lock()
        .map_err(|_| "OpenCode OAuth login state unavailable")?;
    let login = pending
        .as_mut()
        .ok_or("Start a new OpenCode Go sign-in first")?;
    if !login.user_code.eq_ignore_ascii_case(user_code.trim()) {
        return Err("Enter the OpenCode verification code shown for this sign-in".into());
    }
    let now = Instant::now();
    if now >= login.deadline {
        *pending = None;
        return Err("OpenCode Go sign-in code expired. Start sign-in again.".into());
    }
    if now < login.next_poll {
        return Ok(login.prompt("The next check is not due yet."));
    }
    let (status, payload) = post_oauth(
        token_url,
        JSON,
        json!({
            "client_id": CLIENT_ID, "grant_type": DEVICE_GRANT, "device_code": login.device_code,
        })
        .to_string(),
    )?;
    match payload["error"].as_str() {
        Some("authorization_pending" | "slow_down") => {
            if payload["error"] == "slow_down" {
                login.interval = login.interval.saturating_add(SLOW_DOWN);
            }
            let now = Instant::now();
            login.next_poll = now
                + login
                    .interval
                    .min(login.deadline.saturating_duration_since(now));
            Ok(login.prompt("Approval is pending. Wait a few seconds before checking again."))
        }
        error => {
            *pending = None;
            match error {
                Some("access_denied") => Err("OpenCode Go sign-in was denied".into()),
                Some("expired_token") => {
                    Err("OpenCode Go sign-in code expired. Start sign-in again.".into())
                }
                None if status.is_success() => token_credential(&payload),
                _ => Err(http_error(status)),
            }
        }
    }
}

fn refresh(stored: &Value, token_url: &str) -> Result<Value, String> {
    let refresh = required_string(stored, "refresh")?;
    let payload = post_token(
        token_url,
        JSON,
        json!({
            "client_id": CLIENT_ID, "grant_type": "refresh_token", "refresh_token": refresh,
        })
        .to_string(),
    )?;
    token_credential(&payload)
}

fn lifetime(payload: &Value) -> Result<u64, String> {
    payload["expires_in"]
        .as_u64()
        .filter(|&seconds| seconds > 0)
        .ok_or_else(|| "Invalid OpenCode token lifetime".into())
}

fn token_credential(payload: &Value) -> Result<Value, String> {
    let access = required_string(payload, "access_token")?;
    let refresh = required_string(payload, "refresh_token")?;
    let expires =
        i64::try_from(lifetime(payload)?).map_err(|_| "Invalid OpenCode token lifetime")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Invalid system clock")?;
    let now = i64::try_from(now.as_secs()).map_err(|_| "Invalid system clock")?;
    let expires_at = now
        .checked_add(expires - 300.min(expires / 2))
        .ok_or("Invalid OpenCode token lifetime")?;
    Ok(credential(access, refresh, expires_at))
}

#[cfg(test)]
mod tests;
