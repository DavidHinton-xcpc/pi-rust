use super::*;
use crate::oauth::tests::{server, server_with_status, Request};

fn device_response() -> Value {
    json!({
        "device_code": "private-device-code",
        "user_code": "ABCD-EFGH",
        "verification_uri": "/console/auth/device",
        "expires_in": 600,
        "interval": 5,
    })
}

fn check_request(request: Request, expected: Value) {
    assert_eq!(request.content_type, JSON);
    assert_eq!(
        serde_json::from_str::<Value>(&request.body).unwrap(),
        expected
    );
}

#[test]
fn device_login_uses_rpi_identity_and_only_displays_the_user_code() {
    let pending = Mutex::new(None);
    let (endpoint, worker) = server(|request| {
        check_request(
            request,
            json!({"client_id": "rpi", "supports_org_scope": true}),
        );
        device_response()
    });
    let result = begin(&pending, &endpoint).unwrap();
    assert_eq!(result["kind"], "interaction");
    assert_eq!(
        result["payload"]["display"]["url"],
        "https://opencode.ai/console/auth/device"
    );
    assert!(result.to_string().contains("ABCD-EFGH"));
    assert!(!result.to_string().contains("private-device-code"));
    worker.join().unwrap();
    let mut response = device_response();
    response["verification_uri_complete"] = json!("https://example.test/other");
    assert!(DeviceLogin::from_response(&response, Instant::now()).is_err());
}

#[test]
fn poll_respects_interval_resumes_and_refreshes_rotated_credentials() {
    let now = Instant::now();
    let pending = Mutex::new(Some(
        DeviceLogin::from_response(&device_response(), now).unwrap(),
    ));
    assert!(exchange(&pending, "WXYZ-1234", "unused").is_err());
    assert_eq!(
        exchange(&pending, "abcd-efgh", "unused").unwrap()["kind"],
        "interaction"
    );
    let (url, worker) = server_with_status("400 Bad Request", |request| {
        check_request(
            request,
            json!({"client_id": "rpi", "grant_type": DEVICE_GRANT, "device_code": "private-device-code"}),
        );
        json!({"error": "slow_down", "message": "secret-fixture"})
    });
    pending.lock().unwrap().as_mut().unwrap().next_poll = now;
    let result = exchange(&pending, "ABCD-EFGH", &url).unwrap();
    assert_eq!(result["kind"], "interaction");
    assert!(!result.to_string().contains("secret-fixture"));
    assert_eq!(
        pending.lock().unwrap().as_ref().unwrap().interval,
        Duration::from_secs(10)
    );
    worker.join().unwrap();

    let (url, worker) = server(|request| {
        check_request(
            request,
            json!({"client_id": "rpi", "grant_type": DEVICE_GRANT, "device_code": "private-device-code"}),
        );
        json!({"access_token": "issued-access", "refresh_token": "issued-refresh", "expires_in": 3600})
    });
    pending.lock().unwrap().as_mut().unwrap().next_poll = now;
    let result = exchange(&pending, "ABCD-EFGH", &url).unwrap();
    assert_eq!(result["payload"]["access"], "issued-access");
    assert!(pending.lock().unwrap().is_none());
    worker.join().unwrap();

    let (url, worker) = server(|request| {
        check_request(
            request,
            json!({"client_id": "rpi", "grant_type": "refresh_token", "refresh_token": "issued-refresh"}),
        );
        json!({"access_token": "next-access", "refresh_token": "next-refresh", "expires_in": 3600})
    });
    let updated = refresh(&result["payload"], &url).unwrap();
    assert_eq!(updated["payload"]["access"], "next-access");
    assert_eq!(updated["payload"]["refresh"], "next-refresh");
    assert!(updated["payload"]["expires_at"].as_i64().unwrap() > 0);
    worker.join().unwrap();
}
