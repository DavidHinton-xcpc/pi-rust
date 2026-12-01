//! Sign in with ChatGPT for the native OpenAI Responses provider.
use super::{
    credential, envelope, interaction, post_token, random_value, required_string, take_login, Login,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use url::{form_urlencoded, Url};
use uuid::Uuid;

const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const RESOURCE: &str = "https://api.openai.com/v1";
const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const FORM: &str = "application/x-www-form-urlencoded";
const DEVICE_ID_FILE: &str = "openai-chatgpt-device-id";

pub(super) struct Pending {
    login: Login,
    state: String,
}

pub(super) fn action(
    pending: &Mutex<Option<Pending>>,
    action: &str,
    input: &Value,
) -> Result<Value, String> {
    match action {
        "begin" => begin(pending),
        "exchange" => exchange(
            input["value"].as_str().unwrap_or_default(),
            pending,
            TOKEN_URL,
        ),
        "refresh" => refresh(&input["credential"], TOKEN_URL),
        "revoke" => Ok(envelope("success", json!({}))),
        _ => Err("Unknown OpenAI OAuth action".into()),
    }
}

fn begin(pending: &Mutex<Option<Pending>>) -> Result<Value, String> {
    let device = device_id(&agent_dir()?).map_err(|error| format!("ChatGPT device ID: {error}"))?;
    let login = Pending {
        login: Login::new()?,
        state: random_value()?,
    };
    let url = authorize_url(device, &login, &random_value()?);
    *pending
        .lock()
        .map_err(|_| "OpenAI OAuth login state unavailable")? = Some(login);
    Ok(interaction(
        "Sign in with ChatGPT",
        &url,
        &format!(
            "Open the URL and sign in. The browser may show a connection error at {REDIRECT_URI}. Copy the full address including the query and paste it here.",
        ),
    ))
}

fn authorize_url(device: Uuid, pending: &Pending, nonce: &str) -> Url {
    let mut url = Url::parse(AUTHORIZE_URL).expect("static authorize URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", "dynamic_agent_client"),
        ("agent_name_hint", "rpi"),
        ("ext_agent_host_id", &format!("urn:uuid:{device}")),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT_URI),
        ("resource", RESOURCE),
        ("scope", SCOPE),
        ("state", &pending.state),
        ("code_challenge", &pending.login.challenge()),
        ("code_challenge_method", "S256"),
        ("nonce", nonce),
    ]);
    url
}

fn agent_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("RPI_CODING_AGENT_DIR") {
        let path = PathBuf::from(path);
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err("RPI_CODING_AGENT_DIR must be absolute".into())
        };
    }
    dirs::home_dir()
        .map(|home| home.join(".rpi").join("agent"))
        .ok_or_else(|| "Could not locate the rpi agent directory".into())
}

fn read_device_id(path: &Path) -> io::Result<Uuid> {
    Uuid::parse_str(fs::read_to_string(path)?.trim())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "stored device ID is not a UUID"))
}

fn device_id(dir: &Path) -> io::Result<Uuid> {
    let path = dir.join(DEVICE_ID_FILE);
    match read_device_id(&path) {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let dir = dir.to_owned();
    // tempfile seeds a thread-local RNG through std::thread::current(). Join the
    // worker so its thread-local destructors run before the host can unload the DLL.
    std::thread::Builder::new()
        .name("rpi-openai-device-id".into())
        .spawn(move || {
            fs::create_dir_all(&dir)?;
            let id = Uuid::new_v4();
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            writeln!(file, "{id}")?;
            match file.persist_noclobber(&path) {
                Ok(_) => Ok(id),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    read_device_id(&path)
                }
                Err(error) => Err(error.error),
            }
        })?
        .join()
        .map_err(|_| io::Error::other("device ID worker stopped"))?
}

struct Callback {
    code: String,
    state: String,
    client_id: String,
}

fn callback(pasted: &str) -> Result<Callback, String> {
    let url = Url::parse(pasted.trim()).map_err(|_| "Paste the full ChatGPT callback URL")?;
    let expected = Url::parse(REDIRECT_URI).expect("static callback URL");
    if url.host_str() == Some("localhost")
        && url.scheme() == expected.scheme()
        && url.port() == expected.port()
        && url.path() == expected.path()
    {
        return Err(format!(
            "This is the OpenAI Codex callback address. For provider openai, open the sign-in URL from this prompt and paste the full redirect to {REDIRECT_URI}."
        ));
    }
    if url.origin() != expected.origin()
        || url.path() != expected.path()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(format!("The ChatGPT callback must match {REDIRECT_URI}"));
    }
    if url.query_pairs().any(|(key, _)| key == "error") {
        return Err("ChatGPT authorization was declined or failed".into());
    }
    if url.query().is_none_or(str::is_empty) {
        return Err("Copy the full ChatGPT callback URL, including the parameters after ?.".into());
    }
    let field = |name| {
        let mut pairs = url.query_pairs().filter(|(key, _)| key == name);
        let (_, value) = pairs
            .next()
            .ok_or_else(|| format!("ChatGPT callback is missing {name}"))?;
        if value.trim().is_empty() || pairs.next().is_some() {
            return Err(format!("ChatGPT callback has invalid {name}"));
        }
        Ok(value.into_owned())
    };
    Ok(Callback {
        code: field("code")?,
        state: field("state")?,
        client_id: field("client_id")?,
    })
}

fn exchange(
    pasted: &str,
    pending: &Mutex<Option<Pending>>,
    token_url: &str,
) -> Result<Value, String> {
    let callback = callback(pasted)?;
    let pending = take_login(
        pending,
        |p| &p.login,
        |p| {
            if p.state != callback.state {
                return Err("ChatGPT OAuth state mismatch".into());
            }
            Ok(())
        },
    )?;
    let response = request_token(
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &callback.client_id),
            ("code", &callback.code),
            ("code_verifier", &pending.login.verifier),
            ("redirect_uri", REDIRECT_URI),
            ("resource", RESOURCE),
        ],
    )?;
    required_string(&response, "id_token")?;
    token_credential(&response, &callback.client_id)
}

// The host treats `refresh` as opaque and returns it on both login renewal paths.
#[derive(Deserialize, Serialize)]
struct Refresh<'a> {
    #[serde(borrow)]
    client_id: Cow<'a, str>,
    #[serde(borrow)]
    refresh_token: Cow<'a, str>,
}

fn refresh(stored: &Value, token_url: &str) -> Result<Value, String> {
    let packed = stored["refresh"].as_str().unwrap_or_default();
    let previous: Refresh<'_> = serde_json::from_str(packed)
        .map_err(|_| "Invalid ChatGPT refresh credential. Sign in again.")?;
    if previous.client_id.trim().is_empty() || previous.refresh_token.trim().is_empty() {
        return Err("Incomplete ChatGPT refresh credential. Sign in again.".into());
    }
    let response = request_token(
        token_url,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &previous.client_id),
            ("refresh_token", &previous.refresh_token),
            ("resource", RESOURCE),
        ],
    )?;
    token_credential(&response, &previous.client_id)
}

fn request_token(token_url: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish();
    post_token(token_url, FORM, body)
}

fn token_credential(response: &Value, client_id: &str) -> Result<Value, String> {
    let access = required_string(response, "access_token")?;
    let refresh_token = required_string(response, "refresh_token")?;
    if !required_string(response, "scope")?
        .split_ascii_whitespace()
        .any(|scope| scope == DIRECT_SCOPE)
    {
        return Err("ChatGPT authorization did not grant direct Responses API access".into());
    }
    let expires_in = response["expires_in"]
        .as_i64()
        .filter(|&seconds| seconds > 0)
        .ok_or("Invalid ChatGPT token lifetime")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Invalid system clock")?;
    let now = i64::try_from(now.as_secs()).map_err(|_| "Invalid system clock")?;
    let expires_at = now
        .checked_add(expires_in - 180.min(expires_in / 2))
        .ok_or("Invalid ChatGPT token lifetime")?;
    let refresh = serde_json::to_string(&Refresh {
        client_id: client_id.into(),
        refresh_token: refresh_token.into(),
    })
    .map_err(|_| "Could not encode the ChatGPT refresh credential")?;
    Ok(credential(access, &refresh, expires_at))
}

#[cfg(test)]
mod tests;
