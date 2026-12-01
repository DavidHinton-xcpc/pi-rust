use super::*;
use std::collections::HashMap;

fn pending() -> Pending {
    Pending {
        login: Login::new().unwrap(),
        state: "expected-state".into(),
    }
}

#[test]
fn device_id_is_shared_by_concurrent_logins_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let barrier = std::sync::Barrier::new(4);
    let ids = std::thread::scope(|scope| {
        let threads = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    device_id(path).unwrap()
                })
            })
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    let stored = device_id(path).unwrap();
    assert_eq!(stored.get_version_num(), 4);
    assert!(ids.into_iter().all(|id| id == stored));
}

#[test]
fn authorize_uses_dynamic_client_and_keeps_verifier_private() {
    let pending = pending();
    let device = Uuid::new_v4();
    let url = authorize_url(device, &pending, "nonce-value");
    let fields: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(url.path(), "/api/accounts/authorize");
    assert_eq!(fields["client_id"], "dynamic_agent_client");
    assert_eq!(fields["ext_agent_host_id"], format!("urn:uuid:{device}"));
    assert_eq!(fields["resource"], RESOURCE);
    assert_eq!(fields["scope"], SCOPE);
    assert_eq!(fields["redirect_uri"], REDIRECT_URI);
    assert_eq!(fields["state"], pending.state);
    assert_eq!(fields["nonce"], "nonce-value");
    assert_eq!(fields["code_challenge_method"], "S256");
    assert_eq!(fields["code_challenge"], pending.login.challenge());
    assert!(!url.as_str().contains(&pending.login.verifier));
}

#[test]
fn login_and_refresh_send_the_issued_client_id_and_keep_rotation() {
    let pending = pending();
    let verifier = pending.login.verifier.clone();
    let pending = Mutex::new(Some(pending));
    let (url, server) = super::super::tests::server(move |request| {
        assert_eq!(request.content_type, FORM);
        let fields: HashMap<_, _> = form_urlencoded::parse(request.body.as_bytes()).collect();
        assert_eq!(fields["grant_type"], "authorization_code");
        assert_eq!(fields["client_id"], "issued-client");
        assert_eq!(fields["code"], "login+code");
        assert_eq!(fields["code_verifier"], verifier);
        assert_eq!(fields["redirect_uri"], REDIRECT_URI);
        assert_eq!(fields["resource"], RESOURCE);
        json!({"id_token": "id", "access_token": "fresh-access", "refresh_token": "first\"refresh", "scope": DIRECT_SCOPE, "expires_in": 3600})
    });
    let valid =
        format!("{REDIRECT_URI}?code=login%2Bcode&state=expected-state&client_id=issued-client");
    let codex_callback = valid.replace("127.0.0.1", "localhost");
    assert!(exchange(&codex_callback, &pending, &url)
        .unwrap_err()
        .contains("OpenAI Codex callback address"));
    assert!(exchange(&format!("{REDIRECT_URI}?"), &pending, &url)
        .unwrap_err()
        .contains("including the parameters after ?"));
    for invalid in [
        valid.replace("expected-state", "other-state"),
        valid.replace("&client_id=issued-client", ""),
        format!("{valid}&client_id=duplicate"),
    ] {
        assert!(exchange(&invalid, &pending, &url).is_err());
    }
    let result = exchange(&valid, &pending, &url).unwrap();
    assert_eq!(result["payload"]["access"], "fresh-access");
    assert!(result["payload"]["expires_at"].as_i64().unwrap() > 0);
    assert!(exchange(&valid, &pending, &url).is_err());
    server.join().unwrap();

    let (url, server) = super::super::tests::server(|request| {
        let fields: HashMap<_, _> = form_urlencoded::parse(request.body.as_bytes()).collect();
        assert_eq!(fields["grant_type"], "refresh_token");
        assert_eq!(fields["client_id"], "issued-client");
        assert_eq!(fields["refresh_token"], "first\"refresh");
        assert_eq!(fields["resource"], RESOURCE);
        json!({"access_token": "rotated-access", "refresh_token": "rotated-refresh", "scope": DIRECT_SCOPE, "expires_in": 3600})
    });
    let rotated = refresh(&result["payload"], &url).unwrap();
    assert_eq!(rotated["payload"]["access"], "rotated-access");
    let packed: Refresh<'_> =
        serde_json::from_str(rotated["payload"]["refresh"].as_str().unwrap()).unwrap();
    assert_eq!(packed.client_id, "issued-client");
    assert_eq!(packed.refresh_token, "rotated-refresh");
    server.join().unwrap();
}

#[test]
fn rejects_grants_without_direct_responses_scope() {
    let token = json!({"access_token": "token", "refresh_token": "refresh", "scope": "openid", "expires_in": 3600});
    assert!(token_credential(&token, "issued-client")
        .unwrap_err()
        .contains("direct Responses API"));
}
