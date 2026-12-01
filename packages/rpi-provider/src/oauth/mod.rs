//! OAuth registrations for providers with an existing inference path.
mod openai;
mod opencode_go;
mod openrouter;
#[cfg(test)]
mod tests;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rpi_plugin_sdk::{callbacks::free_string, StbStringRef};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    sync::Mutex,
    time::{Duration, Instant},
};

const LOGIN_TTL: Duration = Duration::from_secs(10 * 60);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct State {
    openai: Mutex<Option<openai::Pending>>,
    openrouter: Mutex<Option<Login>>,
    opencode_go: Mutex<Option<opencode_go::DeviceLogin>>,
}

static REGISTRATIONS: crate::registration::Registrations<State> =
    crate::registration::Registrations::new();

extern "C" fn begin_shutdown(data: *mut c_void) {
    rpi_plugin_sdk::guard_or((), || REGISTRATIONS.begin_shutdown(data));
}

extern "C" fn finish_shutdown(data: *mut c_void) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        REGISTRATIONS.finish_shutdown(data);
        0
    })
}

pub(crate) fn register(api: &rpi_plugin_sdk::PluginApi) -> i32 {
    let Some(register_oauth) = api.register_oauth_provider else {
        return 0;
    };
    let data = match REGISTRATIONS.attach(api, begin_shutdown, finish_shutdown) {
        Ok(data) => data,
        Err(status) => return status,
    };
    for manifest in [
        json!({"id": "openai", "displayName": "OpenAI (ChatGPT subscription)",
               "loginLabel": "Sign in with ChatGPT", "supportsPkce": true, "isSubscription": true}),
        json!({"id": "openrouter", "displayName": "OpenRouter", "loginLabel": "Sign in with OpenRouter",
               "supportsPkce": true}),
        json!({"id": crate::opencode_go::PROVIDER_ID, "displayName": "OpenCode Go",
               "loginLabel": "Sign in with OpenCode Console", "isSubscription": true}),
    ] {
        let manifest = manifest.to_string();
        let status = register_oauth(
            StbStringRef::from_str(&manifest),
            oauth_request,
            free_string,
            data,
        );
        if status != 0 {
            return status;
        }
    }
    0
}

rpi_plugin_sdk::string_handler! {
    fn oauth_request(request, out, user_data) {
        if !out.is_available() {
            return 2;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = REGISTRATIONS.state(user_data)?;
            let request: Value = serde_json::from_str(request)
                .map_err(|_| "Invalid OAuth request".to_owned())?;
            let input = &request["input"];
            let action = request["action"].as_str().unwrap_or_default();
            match request["providerId"].as_str() {
                Some("openai") => openai::action(&state.openai, action, input),
                Some("openrouter") => openrouter::action(&state.openrouter, action, input),
                Some(crate::opencode_go::PROVIDER_ID) => {
                    opencode_go::action(&state.opencode_go, action, input)
                }
                _ => Err("Unknown OAuth provider".into()),
            }
        }));
        let (status, body) = match result {
            Ok(Ok(body)) => (0, body),
            Ok(Err(message)) => (1, envelope("error", json!({"message": message}))),
            Err(_) => (
                1,
                envelope("error", json!({"message": "OAuth callback failed"})),
            ),
        };
        out.write(body.to_string());
        status
    }
}

fn random_value() -> Result<String, String> {
    let mut bytes = [0; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("OAuth entropy unavailable: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

struct Login {
    verifier: String,
    issued: Instant,
}

impl Login {
    fn new() -> Result<Self, String> {
        Ok(Self {
            verifier: random_value()?,
            issued: Instant::now(),
        })
    }

    fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()))
    }
}

/// A manual login has one active prompt per provider. Validate the pasted input before
/// consuming it. Once exchanged, the verifier is never reused even if the exchange fails.
fn take_login<T>(
    pending: &Mutex<Option<T>>,
    login: impl Fn(&T) -> &Login,
    validate: impl FnOnce(&T) -> Result<(), String>,
) -> Result<T, String> {
    let mut pending = pending
        .lock()
        .map_err(|_| "OAuth login state unavailable")?;
    if pending
        .as_ref()
        .is_some_and(|attempt| login(attempt).issued.elapsed() >= LOGIN_TTL)
    {
        pending.take();
    }
    let attempt = pending.as_ref().ok_or("Start a new OAuth login first")?;
    validate(attempt)?;
    pending
        .take()
        .ok_or_else(|| "Start a new OAuth login first".into())
}

fn envelope(kind: &str, payload: Value) -> Value {
    json!({"version": 1, "kind": kind, "payload": payload})
}

fn interaction(title: &str, url: &url::Url, instructions: &str) -> Value {
    envelope(
        "interaction",
        json!({"display": {
            "title": title, "url": url.as_str(), "instructions": [instructions],
        }}),
    )
}

fn credential(access: &str, refresh: &str, expires_at: i64) -> Value {
    envelope(
        "credential",
        json!({"access": access, "refresh": refresh, "expires_at": expires_at}),
    )
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value[field]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("OAuth response is missing {field}"))
}

fn http_error(status: reqwest::StatusCode) -> String {
    format!("OAuth token request failed (HTTP {})", status.as_u16())
}

fn post_token(url: &str, content_type: &'static str, body: String) -> Result<Value, String> {
    let (status, payload) = post_oauth(url, content_type, body)?;
    if status.is_success() {
        Ok(payload)
    } else {
        Err(http_error(status))
    }
}

/// OAuth callbacks are synchronous. Run HTTP on its own thread so the callback works
/// both inside and outside the host's Tokio runtime. Never include response bodies in errors.
fn post_oauth(
    url: &str,
    content_type: &'static str,
    body: String,
) -> Result<(reqwest::StatusCode, Value), String> {
    let url = url.to_owned();
    std::thread::Builder::new()
        .name("rpi-provider-oauth".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "Could not start the OAuth HTTP runtime")?;
            runtime.block_on(async move {
                let client = rpi_ai::http::client_builder_for(&url, None, None)
                    .map_err(|_| "Could not configure the OAuth HTTP client")?
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|_| "Could not initialize the OAuth HTTP client")?;
                let mut response = client
                    .post(url)
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .timeout(TOKEN_TIMEOUT)
                    .body(body)
                    .send()
                    .await
                    .map_err(|_| "OAuth token request failed")?;
                let status = response.status();
                // OAuth device polling returns structured errors on 4xx responses.
                if !status.is_success() && !status.is_client_error() {
                    return Err(http_error(status));
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| "Could not read OAuth token response")?
                {
                    if chunk.len() > MAX_TOKEN_RESPONSE_BYTES - bytes.len() {
                        return Err("OAuth token response is too large".into());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if status.is_client_error() {
                    return Ok((
                        status,
                        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                    ));
                }
                let payload = serde_json::from_slice(&bytes)
                    .map_err(|_| "OAuth token response is invalid JSON")?;
                Ok((status, payload))
            })
        })
        .map_err(|_| "Could not start the OAuth HTTP worker")?
        .join()
        .map_err(|_| "The OAuth HTTP worker stopped".to_owned())?
}
