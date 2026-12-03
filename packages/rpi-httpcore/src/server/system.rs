use super::AppState;
use crate::security::{self, RequestAuthorization};
use axum::{
    extract::{Extension, Json, State},
    http::StatusCode,
    response::IntoResponse,
};
use rpi_extcore::protocol;
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({"ok":true,"service":state.service_name,"protocol":"rpi"}))
}
pub(super) async fn capabilities(State(state): State<AppState>) -> Json<Value> {
    let mut value = protocol::capabilities();
    // Clients cannot infer this from the command list, and the idle timeout is
    // measured server-side only: browser-local typing is invisible to it. A
    // client that knows the value can keep the selected session alive instead
    // of waiting for the retirement to surface as a 404.
    // The installed build identifies itself; older clients simply ignore it.
    if let Some(version) = state.service_version {
        value["version"] = json!(version);
    }
    // The native host has no version in its `ready` frame, so the service
    // probes the configured binary once (bounded, cached) and reports it here.
    // A missing or older host just omits the field.
    if let Some(version) = state.backend.host_version().await {
        value["hostVersion"] = json!(version);
    }
    value["sessionIdleTimeoutSeconds"] = match state.session_idle_timeout_seconds {
        Some(seconds) => json!(seconds),
        None => Value::Null,
    };
    // Naming is decided server-side, so the page cannot toggle it directly:
    // reporting the live values lets Settings describe and retune the running
    // service without a restart.
    let (auto_name, naming_model) = state.backend.naming_settings().await;
    value["autoName"] = json!(auto_name);
    value["namingModel"] = match naming_model {
        Some((provider, model)) => json!(format!("{provider}/{model}")),
        None => Value::Null,
    };
    Json(value)
}

/// One documented write for both naming preferences, persisted beside the
/// project config so they survive a service restart.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamingSettingsRequest {
    enabled: Option<bool>,
    /// `null` follows the session model; `"provider/model"` pins one.
    model: Option<Option<String>>,
}

/// Merge the two naming preferences into `<project>/.rpi/web.json`, keeping
/// every other key (a caller's other settings must not be dropped).
fn persist_naming_web_json(
    state: &AppState,
    enabled: bool,
    model: Option<(String, String)>,
) -> Result<(), String> {
    use std::io::Write;
    let dir = state.backend.config.project.join(".rpi");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join("web.json");
    let mut value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    if !value.is_object() {
        return Err("the existing web.json is not a JSON object".to_string());
    }
    value["autoName"] = json!(enabled);
    value["namingModel"] = match model {
        Some((provider, model)) => json!(format!("{provider}/{model}")),
        None => Value::Null,
    };
    let bytes = serde_json::to_vec_pretty(&value).map_err(|error| error.to_string())?;
    let temp = path.with_extension("json.tmp");
    {
        let mut file = std::fs::File::create(&temp).map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
    }
    std::fs::rename(&temp, &path).map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) async fn put_naming_settings(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Json(request): Json<NamingSettingsRequest>,
) -> axum::response::Response {
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    let (current_enabled, current_model) = state.backend.naming_settings().await;
    let enabled = request.enabled.unwrap_or(current_enabled);
    // Validate the override first, so a malformed value never reaches the
    // naming child or the registry write.
    let model = match request.model {
        None => Ok(current_model),
        Some(None) => Ok(None),
        Some(Some(text)) => {
            let text = text.trim();
            crate::config::split_provider_model(text)
                .map(Some)
                .ok_or_else(|| invalid_naming_model_response())
        }
    };
    let model = match model {
        Ok(model) => model,
        Err(response) => return response,
    };
    // The service mutation is spawned rather than awaited here: it joins the
    // handler only for persistence, which the response below already reports.
    let backend = state.backend.clone();
    let live_model = model.clone();
    tokio::spawn(async move {
        if let Err(error) = backend.set_naming_settings(enabled, live_model).await {
            eprintln!("rpi-httpcore: cannot apply the naming settings: {error}");
        }
    });
    if let Err(error) = persist_naming_web_json(&state, enabled, model.clone()) {
        return internal_error_response("cannot persist the naming settings");
    }
    (
        StatusCode::OK,
        Json(json!({
            "enabled": enabled,
            "namingModel": match model {
                Some((provider, model)) => json!(format!("{provider}/{model}")),
                None => Value::Null,
            },
        })),
    )
        .into_response()
}

fn invalid_naming_model_response() -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":"namingModel must be provider/model or null"})),
    )
        .into_response()
}

fn internal_error_response(reason: &str) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": reason})),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TtsRequest {
    text: String,
    voice: Option<String>,
}

pub(super) async fn tts(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Json(request): Json<TtsRequest>,
) -> axum::response::Response {
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    let text = request.text.trim().to_string();
    let voice = request
        .voice
        .unwrap_or_else(|| "zh-CN-XiaoxiaoNeural".to_string());
    if text.is_empty() || text.chars().count() > 12_000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid TTS text"})),
        )
            .into_response();
    }
    if voice.is_empty()
        || voice.len() > 96
        || !voice
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid TTS voice"})),
        )
            .into_response();
    }
    let result = tokio::task::spawn_blocking(move || rpi_tts::synthesize(&text, &voice)).await;
    match result {
        Ok(Ok(audio)) => (
            [
                (axum::http::header::CONTENT_TYPE, "audio/mpeg"),
                (axum::http::header::CACHE_CONTROL, "no-store"),
            ],
            audio,
        )
            .into_response(),
        Ok(Err(error)) => {
            // The synthesizer's reason is the only clue when a chunk fails;
            // the spoken text and voice stay out of the log.
            eprintln!("rpi-web: TTS synthesis failed: {error}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":"TTS synthesis failed"})),
            )
                .into_response()
        }
        Err(_error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"TTS worker failed"})),
        )
            .into_response(),
    }
}

pub(super) fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/health", axum::routing::get(health))
        .route("/api/v1/capabilities", axum::routing::get(capabilities))
        .route(
            "/api/v1/naming-settings",
            axum::routing::post(put_naming_settings),
        )
        .route("/api/v1/tts", axum::routing::post(tts))
}
