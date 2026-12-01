//! OpenRouter's headless PKCE flow exchanges the pasted code for an account API key.
use super::{credential, envelope, interaction, post_token, required_string, take_login, Login};
use serde_json::{json, Value};
use std::sync::Mutex;
use url::Url;

const AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
const TOKEN_URL: &str = "https://openrouter.ai/api/v1/auth/keys";

pub(super) fn action(
    pending: &Mutex<Option<Login>>,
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
        "refresh" => Err("OpenRouter issues an API key. Sign in again to create a new key.".into()),
        // The issued key cannot revoke itself. The host can still remove its local copy.
        "revoke" => Ok(envelope("success", json!({}))),
        _ => Err("Unknown OpenRouter OAuth action".into()),
    }
}

fn begin(pending: &Mutex<Option<Login>>) -> Result<Value, String> {
    let login = Login::new()?;
    let mut url = Url::parse(AUTHORIZE_URL).expect("static authorize URL");
    url.query_pairs_mut().extend_pairs([
        ("code_challenge", login.challenge().as_str()),
        ("code_challenge_method", "S256"),
        ("key_label", "rpi"),
    ]);
    *pending
        .lock()
        .map_err(|_| "OpenRouter OAuth login state unavailable")? = Some(login);
    Ok(interaction(
        "Sign in with OpenRouter",
        &url,
        "Open the URL and approve the new API key, then paste the authorization code shown by OpenRouter.",
    ))
}

fn exchange(code: &str, pending: &Mutex<Option<Login>>, token_url: &str) -> Result<Value, String> {
    let code = code.trim();
    if code.is_empty() || code.len() > 4096 || code.chars().any(char::is_whitespace) {
        return Err("Paste the authorization code shown by OpenRouter".into());
    }
    let login = take_login(pending, |login| login, |_| Ok(()))?;
    let response = post_token(
        token_url,
        "application/json",
        json!({
            "code": code,
            "code_verifier": login.verifier,
            "code_challenge_method": "S256",
        })
        .to_string(),
    )?;
    Ok(credential(required_string(&response, "key")?, "", 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchanges_headless_code_for_an_api_key_once() {
        let login = Login::new().unwrap();
        let verifier = login.verifier.clone();
        let pending = Mutex::new(Some(login));
        let (url, server) = super::super::tests::server(move |request| {
            assert_eq!(request.content_type, "application/json");
            assert_eq!(
                serde_json::from_str::<Value>(&request.body).unwrap(),
                json!({
                    "code": "headless-code", "code_verifier": verifier, "code_challenge_method": "S256",
                })
            );
            json!({"key": "issued-openrouter-key"})
        });
        assert!(exchange("", &pending, &url).is_err());
        assert_eq!(
            exchange(" headless-code ", &pending, &url).unwrap(),
            credential("issued-openrouter-key", "", 0)
        );
        assert!(exchange("headless-code", &pending, &url).is_err());
        server.join().unwrap();
    }
}
