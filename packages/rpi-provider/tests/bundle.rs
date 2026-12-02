//! One DLL must register and route every provider without sharing credentials.
use rpi_ai::{
    types::{Content, Message, UserMessage},
    Context, Provider, SimpleStreamOptions,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn load() -> (rpi_extensions::ExtensionSession, Vec<Arc<dyn Provider>>) {
    let filename = format!(
        "{}rpi_provider{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let executable = std::env::current_exe().unwrap();
    let library = executable
        .ancestors()
        .flat_map(|directory| {
            [
                directory.join(&filename),
                directory.join("deps").join(&filename),
            ]
        })
        .find(|path| path.is_file())
        .expect("first cargo build -p rpi-provider");
    let session = rpi_extensions::load_session_mixed(
        &[],
        &[library],
        Arc::new(rpi_extensions::NullDiagnostics),
        None,
    );
    let providers = rpi_extensions::PluggableProvider::from_session(
        &session,
        tokio::runtime::Handle::current(),
    );
    (session, providers)
}

#[tokio::test]
async fn one_library_declares_all_provider_catalogs_and_auth_policies() {
    let (session, providers) = load();
    let snapshot = session.snapshot().expect("bundle loaded");
    assert_eq!(providers.len(), 7);
    assert_eq!(snapshot.providers().len(), 7);
    let oauth = rpi_extensions::list_oauth_providers(snapshot);
    let mut oauth_ids: Vec<_> = oauth.iter().map(|provider| provider.id.as_str()).collect();
    oauth_ids.sort_unstable();
    assert_eq!(
        oauth_ids,
        [
            "antigravity",
            "openai",
            "openai-codex",
            "opencode-go",
            "openrouter"
        ]
    );
    // Native OpenAI Responses supplies its own provider and catalog.
    assert!(snapshot.provider_manifest("openai").is_none());
    // Antigravity authenticates through its OAuth flow only; it declares no API-key variable.
    for (id, env, auth) in [
        ("deepseek", Some("DEEPSEEK_API_KEY"), true),
        ("openrouter", Some("OPENROUTER_API_KEY"), true),
        ("opencode-go", Some("OPENCODE_API_KEY"), true),
        ("llama-cpp", Some("LLAMA_CPP_API_KEY"), false),
        ("proxy", Some("PROXY_API_KEY"), false),
        ("antigravity", None, true),
        ("openai-codex", None, true),
    ] {
        let manifest = snapshot
            .provider_manifest(id)
            .expect("manifest in same plugin");
        assert_eq!(manifest.api_key_env.as_deref(), env);
        assert_eq!(manifest.requires_auth, auth);
        assert!(!manifest.models.is_empty());
        assert!(manifest
            .models
            .iter()
            .all(|model| model.provider == id && model.headers.is_none()));
        assert!(snapshot
            .providers()
            .iter()
            .any(|provider| provider.provider_id == id && provider.stream_fn.is_some()));
        assert!(providers.iter().any(|provider| provider.id() == id));
    }
    let go = snapshot.provider_manifest("opencode-go").unwrap();
    assert_eq!(go.models.len(), 33);
    assert_eq!(go.models[0].id, "kimi-k3");
    assert!(go.models.iter().all(|model| {
        model.api == rpi_ai::Api::OpenaiCompletions
            && model.base_url == "https://opencode.ai/inference/go/openai/v1"
    }));
}

#[tokio::test]
async fn providers_command_lists_the_bundle_and_host_openai_integration() {
    use rpi_plugin_sdk::{stb_take, StbString, StbStringRef};

    let (session, _) = load();
    let snapshot = session.snapshot().expect("bundle loaded");
    let command = snapshot
        .commands()
        .iter()
        .find(|command| command.name == "providers")
        .expect("/providers registered");
    let mut out = StbString::empty();
    let input = StbStringRef::from_str(r#"{"command":"/providers","args":""}"#);
    let status = (command.handler)(input, &mut out, command.user_data);
    assert_eq!(status, 0);
    let text = stb_take!(out, Some(rpi_extensions::host_free_string));
    let result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["kind"], "message");
    assert_eq!(result["markdown"], true);
    let table = result["text"].as_str().unwrap();
    let rows: Vec<_> = table
        .lines()
        .filter(|line| line.starts_with("| `"))
        .collect();
    assert_eq!(rows.len(), snapshot.providers().len() + 1);
    for provider in snapshot.providers() {
        let prefix = format!("| `{}` | ", provider.provider_id);
        let suffix = format!(" | `{}` |", provider.api_style);
        assert!(
            rows.iter().any(|row| {
                row.strip_prefix(&prefix)
                    .and_then(|row| row.strip_suffix(&suffix))
                    .is_some_and(|company| !company.is_empty())
            }),
            "missing provider row for {}",
            provider.provider_id
        );
    }
    assert!(rows.contains(&"| `openai` | OpenAI | `openai-responses` |"));
    assert!(table.contains("ChatGPT browser sign-in"));
}

#[tokio::test]
async fn oauth_attempt_is_bound_to_its_library_registration() {
    use rpi_extensions::request_oauth;
    use serde_json::json;

    let (first, _) = load();
    let (second, _) = load();
    let first = first.snapshot_arc().expect("first bundle loaded");
    let second = second.snapshot_arc().expect("second bundle loaded");
    let agent = tempfile::tempdir().unwrap();
    let previous = std::env::var_os("RPI_CODING_AGENT_DIR");
    std::env::set_var("RPI_CODING_AGENT_DIR", agent.path());
    let begin = request_oauth(&first, "openai", "begin", json!({}));
    if let Some(previous) = previous {
        std::env::set_var("RPI_CODING_AGENT_DIR", previous);
    } else {
        std::env::remove_var("RPI_CODING_AGENT_DIR");
    }
    assert_eq!(begin.unwrap()["kind"], "interaction");

    // A fabricated state guarantees exchange uses no network, even if state is shared.
    let error = request_oauth(
        &second,
        "openai",
        "exchange",
        json!({"value": "http://127.0.0.1:1455/auth/callback?code=fixture&state=invalid&client_id=fixture"}),
    )
    .unwrap_err();
    assert!(error.to_string().contains("Start a new OAuth login first"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_requests_use_each_providers_own_factory_and_credentials() {
    let (_session, providers) = load();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut seen = vec![];
        for _ in 0..5 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![];
            let end = loop {
                let mut bytes = [0; 4096];
                let count = socket.read(&mut bytes).await.unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&bytes[..count]);
                if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break end;
                    }
                }
            };
            let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let body: serde_json::Value = serde_json::from_slice(&request[end + 4..]).unwrap();
            let id = match body["model"].as_str().unwrap() {
                "deepseek-v4-pro" => "deepseek",
                "openrouter/auto" => "openrouter",
                "kimi-k3" => "opencode-go",
                "local" => "llama-cpp",
                "default" => "proxy",
                other => panic!("unexpected model {other}"),
            };
            assert!(headers.starts_with("post /v1/chat/completions "));
            assert!(headers.contains(&format!("authorization: bearer fixture-{id}")));
            for (name, expected) in [
                ("authorization", format!("bearer fixture-{id}")),
                ("x-provider-fixture", id.to_string()),
            ] {
                let values: Vec<_> = headers
                    .lines()
                    .filter_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case(name).then(|| value.trim())
                    })
                    .collect();
                assert_eq!(values, [expected.as_str()], "{id}: {name}");
            }
            assert!(!headers.contains("stale-"));
            assert_eq!(
                headers.contains("x-title: request title"),
                id == "openrouter"
            );
            if id == "openrouter" {
                assert!(headers.contains("http-referer: https://fixture.invalid/"));
                assert!(!headers.contains("x-title: rpi"));
                assert!(!headers.contains("x-title: fixture title"));
            }
            if id == "deepseek" {
                assert_eq!(body["thinking"]["type"], "disabled");
            }
            if id == "opencode-go" {
                assert!(headers.contains("x-opencode-session: bundle-session"));
                assert!(headers.contains("user-agent: rpi-provider/"));
                assert_eq!(body["max_tokens"], 128);
                assert!(body.get("store").is_none());
            } else {
                assert!(!headers.contains("x-opencode-session:"));
            }
            assert!(!seen.contains(&id));
            seen.push(id);
            let chunk = serde_json::json!({"choices":[{"index":0,"delta":{"content":id},"finish_reason":"stop"}]});
            let reply = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).as_bytes()).await.unwrap();
        }
    });
    let mut requests = vec![];
    // Antigravity and Codex have separate fixtures for their streaming protocols.
    for provider in providers.into_iter().filter(|provider| {
        !matches!(
            provider.id(),
            rpi_provider::antigravity::PROVIDER_ID | rpi_provider::codex::PROVIDER_ID
        )
    }) {
        let mut model = provider.models()[0].clone();
        model.base_url = base.clone();
        model.headers = Some(std::collections::BTreeMap::from([
            ("X-Provider-Fixture".into(), "model-default".into()),
            ("Authorization".into(), "Bearer stale-model".into()),
        ]));
        if provider.id() == "openrouter" {
            let headers = model.headers.as_mut().unwrap();
            headers.insert("x-title".into(), "Fixture title".into());
            headers.insert("http-referer".into(), "https://fixture.invalid/".into());
        }
        requests.push(tokio::spawn(async move {
            let mut headers = std::collections::BTreeMap::from([
                ("x-provider-fixture".into(), provider.id().to_string()),
                ("aUtHoRiZaTiOn".into(), "Bearer stale-request".into()),
            ]);
            if provider.id() == "openrouter" {
                headers.insert("X-Title".into(), "Request title".into());
            }
            let options = SimpleStreamOptions {
                api_key: Some(format!("fixture-{}", provider.id())),
                headers: Some(headers),
                session_id: Some("bundle-session".into()),
                max_tokens: Some(128),
                max_retries: Some(0),
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            };
            let context = Context::new(vec![Message::User(UserMessage::new("hello", 0))]);
            let mut stream = provider.stream_simple(&model, &context, &options).await;
            let mut terminals = 0;
            while let Some(event) = stream.next().await {
                if event.is_terminal() {
                    terminals += 1;
                }
            }
            let result = stream.result().await.unwrap();
            assert_eq!(result.stop_reason, rpi_ai::StopReason::Stop);
            assert_eq!(result.provider, provider.id());
            assert_eq!(Content::text_only(&result.content, ""), provider.id());
            assert_eq!(terminals, 1);
        }));
    }
    for request in requests {
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .unwrap()
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
