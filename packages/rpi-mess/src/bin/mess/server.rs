use super::store::{Error, Store};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use rpi_mess::wire::{self, ClaimTask, FinishTask, Join, ListTasks, Read, Send as SendMessage};
use rpi_node_core::{
    NodeDiscoveryDocument, NodeIdentity, NodeManifest, NodeRole, NodeTransport, ProtocolBinding,
    DISCOVERY_PATH,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::{watch, Semaphore};
use url::Url;
use uuid::Uuid;

#[derive(Clone)]
struct App {
    store: Arc<Store>,
    shutdown: watch::Receiver<bool>,
    streams: Arc<Semaphore>,
    operations: Arc<Semaphore>,
}

struct HttpError(StatusCode, &'static str);

impl From<Error> for HttpError {
    fn from(error: Error) -> Self {
        match error {
            Error::Input(message) => Self(StatusCode::BAD_REQUEST, message),
            Error::Denied => Self(
                StatusCode::UNAUTHORIZED,
                "valid room credentials or invitation required",
            ),
            Error::Missing => Self(StatusCode::NOT_FOUND, "room or member not found"),
            Error::Conflict => Self(
                StatusCode::CONFLICT,
                "message ID was already used with a different payload",
            ),
            Error::CursorConflict => Self(StatusCode::CONFLICT, wire::DIVERGED_CURSOR),
            Error::Database(error) => {
                eprintln!("rpi-mess storage: {error}");
                Self(StatusCode::SERVICE_UNAVAILABLE, "room storage unavailable")
            }
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl App {
    async fn database<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, HttpError> {
        let permit = self
            .operations
            .clone()
            .try_acquire_owned()
            .map_err(|_| HttpError(StatusCode::SERVICE_UNAVAILABLE, "room service busy"))?;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation(&store)
        })
        .await
        .map_err(|_| HttpError(StatusCode::SERVICE_UNAVAILABLE, "room storage unavailable"))?
        .map_err(HttpError::from)
    }
}

pub fn document(identity: &NodeIdentity, origin: &Url) -> NodeDiscoveryDocument {
    let bindings = vec![ProtocolBinding {
        protocol: wire::PROTOCOL.into(),
        version: wire::VERSION.into(),
        transport: NodeTransport::http(origin.origin().ascii_serialization()),
        descriptor: None,
    }];
    let manifest = NodeManifest {
        extension_id: wire::PROTOCOL.into(),
        extension_version: env!("CARGO_PKG_VERSION").into(),
        protocol: rpi_node_core::PROTOCOL.into(),
        protocol_version: rpi_node_core::VERSION,
        roles: vec![NodeRole::Coordinator],
        bindings: Vec::new(),
        capabilities: Vec::new(),
    };
    NodeDiscoveryDocument::from_manifest(identity, manifest, bindings)
}

pub fn discovery(document: Arc<NodeDiscoveryDocument>) -> Router {
    Router::new().route(
        DISCOVERY_PATH,
        get(move || {
            let document = document.clone();
            async move {
                (
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(document.as_ref()),
                )
                    .into_response()
            }
        }),
    )
}

pub fn router(
    store: Arc<Store>,
    document: Arc<NodeDiscoveryDocument>,
    shutdown: watch::Receiver<bool>,
) -> Router {
    let app = App {
        store,
        shutdown,
        streams: Arc::new(Semaphore::new(64)),
        operations: Arc::new(Semaphore::new(32)),
    };
    let api = Router::new()
        .route("/join", post(join))
        .route("/rooms/{room}/agents", get(agents))
        .route("/rooms/{room}/messages", get(read).post(send))
        .route("/rooms/{room}/tasks", get(tasks))
        .route("/rooms/{room}/tasks/claim", post(claim_task))
        .route("/rooms/{room}/tasks/{seq}", get(task_thread))
        .route("/rooms/{room}/tasks/{seq}/finish", post(finish_task))
        .route("/rooms/{room}/events", get(events))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .with_state(app);
    discovery(document).nest(wire::API, api)
}

fn reject_browser(headers: &HeaderMap) -> Result<(), HttpError> {
    if headers.contains_key(header::ORIGIN) {
        return Err(HttpError(
            StatusCode::FORBIDDEN,
            "browser origins are disabled",
        ));
    }
    Ok(())
}

fn bearer(headers: &HeaderMap) -> Result<Uuid, HttpError> {
    reject_browser(headers)?;
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(HttpError(
            StatusCode::UNAUTHORIZED,
            "valid room credentials required",
        ))
}

async fn join(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<Join>,
) -> Result<impl IntoResponse, HttpError> {
    reject_browser(&headers)?;
    let joined = app.database(move |store| store.join(request)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(joined)))
}

async fn agents(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    Query(query): Query<AgentQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let agents = app
        .database(move |store| store.agents(room, token, query.name.as_deref()))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(agents)))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentQuery {
    name: Option<String>,
}

async fn tasks(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    Query(query): Query<ListTasks>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let result = app
        .database(move |store| store.list_tasks(room, token, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn claim_task(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<ClaimTask>,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let result = app
        .database(move |store| store.claim_task(room, token, request))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn task_thread(
    State(app): State<App>,
    Path((room, seq)): Path<(Uuid, i64)>,
    Query(query): Query<Read>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let result = app
        .database(move |store| store.task_thread(room, token, seq, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn finish_task(
    State(app): State<App>,
    Path((room, seq)): Path<(Uuid, i64)>,
    headers: HeaderMap,
    Json(request): Json<FinishTask>,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let result = app
        .database(move |store| store.finish_task(room, token, seq, request))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn send(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<SendMessage>,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let message = app
        .database(move |store| store.send(room, token, request))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(message)))
}

async fn read(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    Query(request): Query<Read>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let anchor = after_id(&headers)?;
    let page = app
        .database(move |store| store.read_anchored(room, token, request, anchor))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)))
}

fn after_id(headers: &HeaderMap) -> Result<Option<Uuid>, HttpError> {
    headers
        .get(wire::AFTER_ID_HEADER)
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or(HttpError(
                    StatusCode::BAD_REQUEST,
                    "invalid room cursor message ID",
                ))
        })
        .transpose()
}

async fn events(
    State(app): State<App>,
    Path(room): Path<Uuid>,
    Query(request): Query<Read>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, HttpError> {
    let token = bearer(&headers)?;
    let mut after = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or(HttpError(StatusCode::BAD_REQUEST, "invalid Last-Event-ID"))?,
        None => request.after,
    };
    let permit = app
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| HttpError(StatusCode::SERVICE_UNAVAILABLE, "too many active streams"))?;
    let anchor = after_id(&headers)?;
    let initial = app
        .database(move |store| {
            store.read_anchored(
                room,
                token,
                Read {
                    after,
                    limit: Some(1),
                },
                anchor,
            )
        })
        .await?;

    if initial.latest.is_some_and(|latest| after > latest) {
        return Err(HttpError::from(Error::CursorConflict));
    }
    let mut shutdown = app.shutdown.clone();
    let stream = async_stream::stream! {
        let _permit = permit;
        while !*shutdown.borrow() {
            let result = tokio::select! {
                _ = shutdown.changed() => break,
                result = app.database(move |store| store.read(room, token, Read { after, limit: Some(1) })) => result,
            };
            match result {
                Ok(page) => {
                    if let Some(message) = page.messages.into_iter().next() {
                        after = message.seq;
                        yield Event::default().event("message").id(after.to_string()).json_data(message);
                        continue;
                    }
                }
                Err(error) => {
                    let name = if error.0 == StatusCode::UNAUTHORIZED { "access_revoked" } else { "stream_error" };
                    yield Ok(Event::default().event(name).data(error.1));
                    break;
                }
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
        }
    };
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(3))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use futures_util::StreamExt;
    use rpi_mess::wire::{Joined, MemberKind, Message, Page, Room};
    use serde::de::DeserializeOwned;
    use serde_json::Value;
    use tower::ServiceExt;

    fn app(store: Arc<Store>) -> (Router, watch::Sender<bool>, NodeIdentity) {
        let identity = store.identity().unwrap();
        let node = document(&identity, &"http://127.0.0.1:17839".parse().unwrap());
        node.validate().unwrap();
        let (shutdown, receiver) = watch::channel(false);
        (router(store, Arc::new(node), receiver), shutdown, identity)
    }

    async fn request(
        router: &Router,
        method: &str,
        path: &str,
        token: Option<Uuid>,
        body: Value,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn decode<T: DeserializeOwned>(response: Response) -> T {
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 512 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn join_member(
        router: &Router,
        store: &Store,
        room: &Room,
        name: &str,
        kind: MemberKind,
    ) -> Joined {
        let invite = store.invite(room.id, kind, 3600).unwrap();
        let body = json!({"invite": invite, "name": name});
        let path = format!("{}/join", wire::API);
        let joined: Joined = decode(request(router, "POST", &path, None, body.clone()).await).await;
        assert_eq!(joined.member.kind, kind);
        assert_eq!(
            request(router, "POST", &path, None, body).await.status(),
            StatusCode::UNAUTHORIZED
        );
        joined
    }

    #[tokio::test]
    async fn three_members_share_persisted_order_and_reconnect_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rooms.sqlite3");
        let store = Arc::new(Store::open(&db).unwrap());
        let room = store.create("开发群").unwrap();
        let unrelated = store.create("private room").unwrap();
        let (router, _shutdown, first_identity) = app(store.clone());

        let alice = join_member(&router, &store, &room, "Alice", MemberKind::Human).await;
        let bob = join_member(&router, &store, &room, "Bob", MemberKind::Human).await;
        let carol = join_member(&router, &store, &room, "Carol", MemberKind::Agent).await;
        let doc: NodeDiscoveryDocument =
            decode(request(&router, "GET", DISCOVERY_PATH, None, Value::Null).await).await;
        assert_eq!(doc.node_id, first_identity.node_id);
        assert_eq!(doc.bindings[0].protocol.as_str(), wire::PROTOCOL);
        assert_eq!(
            request(
                &discovery(Arc::new(doc)),
                "POST",
                "/mess/v1/join",
                None,
                json!({})
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );

        let path = format!("{}/rooms/{}/messages", wire::API, room.id);
        let other_path = format!("{}/rooms/{}/messages", wire::API, unrelated.id);
        assert_eq!(
            request(&router, "GET", &other_path, Some(bob.token), Value::Null)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let id = Uuid::new_v4();
        let hello = json!({"messageId": id, "text": "你好"});
        for _ in 0..2 {
            let message: Message =
                decode(request(&router, "POST", &path, Some(alice.token), hello.clone()).await)
                    .await;
            assert_eq!(message.seq, 1);
            assert_eq!(message.sender.id, alice.member.id);
        }
        assert_eq!(
            request(
                &router,
                "POST",
                &path,
                Some(alice.token),
                json!({"messageId": id, "text":"different"})
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let second: Message = decode(
            request(
                &router,
                "POST",
                &path,
                Some(carol.token),
                json!({"messageId": Uuid::new_v4(), "text":"second"}),
            )
            .await,
        )
        .await;
        assert_eq!(second.seq, 2);

        for token in [alice.token, bob.token, carol.token] {
            let page: Page = decode(
                request(
                    &router,
                    "GET",
                    &format!("{path}?limit=1"),
                    Some(token),
                    Value::Null,
                )
                .await,
            )
            .await;
            assert!(page.has_more);
            assert_eq!(page.next_after, 1);
            assert_eq!(page.messages[0].text, "你好");
        }
        drop(router);
        drop(store);

        let (router, _shutdown, restarted) = app(Arc::new(Store::open(&db).unwrap()));
        assert_eq!(restarted.node_id, first_identity.node_id);
        assert_ne!(restarted.owner_epoch, first_identity.owner_epoch);
        let events = format!("{}/rooms/{}/events?after=0", wire::API, room.id);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(events)
                    .header(header::AUTHORIZATION, format!("Bearer {}", bob.token))
                    .header("last-event-id", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let next = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&next).contains("id: 2"));

        let third: Message = decode(
            request(
                &router,
                "POST",
                &path,
                Some(alice.token),
                json!({"messageId": Uuid::new_v4(), "text":"third"}),
            )
            .await,
        )
        .await;
        assert_eq!(third.seq, 3);
        let next = tokio::time::timeout(Duration::from_secs(3), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&next).contains("id: 3"));

        let admin = Store::open(&db).unwrap();
        admin.revoke(room.id, bob.member.id).unwrap();
        let next = tokio::time::timeout(Duration::from_secs(3), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&next).contains("event: access_revoked"));
        assert!(body.next().await.is_none());
        assert_eq!(
            request(&router, "GET", &path, Some(bob.token), Value::Null)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &router,
                "POST",
                &path,
                Some(bob.token),
                json!({"messageId": Uuid::new_v4(), "text":"denied"})
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(admin.members(room.id).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn mentions_and_replies_are_scoped_to_the_addressed_agent() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.sqlite3");
        // An existing database has messages without a link table.
        let legacy = rusqlite::Connection::open(&db).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE messages (
                room TEXT NOT NULL, seq INTEGER NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL,
                text TEXT NOT NULL, sent_at INTEGER NOT NULL,
                PRIMARY KEY(room, seq), UNIQUE(room, sender, id)
            );",
            )
            .unwrap();
        drop(legacy);
        let store = Arc::new(Store::open(&db).unwrap());
        let (router, _shutdown, _) = app(store.clone());
        let room = store.create("room").unwrap();
        let other = store.create("other").unwrap();
        let alice = join_member(&router, &store, &room, "Alice", MemberKind::Human).await;
        let bot = join_member(&router, &store, &room, "Bot", MemberKind::Agent).await;
        let other_bot = join_member(&router, &store, &room, "Other bot", MemberKind::Agent).await;
        let outside = join_member(&router, &store, &other, "Outside", MemberKind::Agent).await;
        let path = format!("{}/rooms/{}/messages", wire::API, room.id);
        let agents = format!("{}/rooms/{}/agents", wire::API, room.id);
        let active: Vec<rpi_mess::wire::Member> =
            decode(request(&router, "GET", &agents, Some(alice.token), Value::Null).await).await;
        assert_eq!(
            active.iter().map(|member| member.id).collect::<Vec<_>>(),
            [bot.member.id, other_bot.member.id]
        );
        let mention =
            |target| json!({"messageId": Uuid::new_v4(), "text": "Question", "mention": target});
        for (token, target) in [
            (alice.token, outside.member.id),
            (alice.token, alice.member.id),
            (bot.token, other_bot.member.id),
        ] {
            assert_eq!(
                request(&router, "POST", &path, Some(token), mention(target))
                    .await
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let trigger: Message = decode(
            request(
                &router,
                "POST",
                &path,
                Some(alice.token),
                mention(bot.member.id),
            )
            .await,
        )
        .await;
        assert_eq!(trigger.mention, Some(bot.member.id));
        let reply =
            |text| json!({"messageId": Uuid::new_v4(), "text": text, "replyTo": trigger.seq});
        for token in [alice.token, other_bot.token] {
            assert_eq!(
                request(&router, "POST", &path, Some(token), reply("forged"))
                    .await
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        for text in ["first reply", "duplicate with a new ID"] {
            let sent: Message =
                decode(request(&router, "POST", &path, Some(bot.token), reply(text)).await).await;
            assert_eq!(sent.seq, trigger.seq + 1);
            assert_eq!(sent.reply_to, Some(trigger.seq));
            assert_eq!(sent.text, "first reply");
        }
        let page: Page =
            decode(request(&router, "GET", &path, Some(alice.token), Value::Null).await).await;
        assert_eq!(page.latest, Some(2));
        assert_eq!(page.messages.len(), 2);
        store.revoke(room.id, bot.member.id).unwrap();
        assert_eq!(
            request(
                &router,
                "POST",
                &path,
                Some(alice.token),
                mention(bot.member.id)
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn task_claims_publish_thread_events_and_fence_replaced_attempts() {
        use rpi_mess::wire::{TaskPage, TaskState};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tasks.sqlite3");
        let store = Arc::new(Store::open(&db).unwrap());
        let (router, _shutdown, _) = app(store.clone());
        let room = store.create("tasks").unwrap();
        let human = join_member(&router, &store, &room, "Alice", MemberKind::Human).await;
        let agent = join_member(&router, &store, &room, "Bot", MemberKind::Agent).await;
        let alternate = join_member(&router, &store, &room, "Other bot", MemberKind::Agent).await;
        let base = format!("{}/rooms/{}", wire::API, room.id);
        let messages = format!("{base}/messages");
        let tasks = format!("{base}/tasks");
        let claim = format!("{tasks}/claim");
        let task_body = json!({"messageId": Uuid::new_v4(), "text":"Summarize this paragraph",
                               "mention":agent.member.id, "task": true});
        let mut root_seq = 0;
        for _ in 0..2 {
            let root: Message = decode(
                request(
                    &router,
                    "POST",
                    &messages,
                    Some(human.token),
                    task_body.clone(),
                )
                .await,
            )
            .await;
            root_seq = root.seq;
            assert_eq!(root_seq, 1);
            assert_eq!(root.task.unwrap().state, TaskState::Queued);
        }
        let task_page: TaskPage =
            decode(request(&router, "GET", &tasks, Some(human.token), Value::Null).await).await;
        assert_eq!(task_page.tasks.len(), 1);
        assert_eq!(task_page.tasks[0].state, TaskState::Queued);
        assert_eq!(task_page.tasks[0].last_event_seq, root_seq);
        let early_reply =
            json!({"messageId": Uuid::new_v4(),"text":"invalid direct reply","replyTo":root_seq});
        assert_eq!(
            request(&router, "POST", &messages, Some(agent.token), early_reply)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        let first = Uuid::new_v4();
        let fetch_first = json!({"attemptId": first});
        assert_eq!(
            request(
                &router,
                "POST",
                &claim,
                Some(human.token),
                fetch_first.clone()
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let empty: Option<Message> = decode(
            request(
                &router,
                "POST",
                &claim,
                Some(alternate.token),
                json!({"attemptId":Uuid::new_v4()}),
            )
            .await,
        )
        .await;
        assert!(empty.is_none());
        for _ in 0..2 {
            let claimed: Option<Message> = decode(
                request(
                    &router,
                    "POST",
                    &claim,
                    Some(agent.token),
                    fetch_first.clone(),
                )
                .await,
            )
            .await;
            assert_eq!(claimed.unwrap().seq, root_seq);
        }
        let second = Uuid::new_v4();
        let fetch_second = json!({"attemptId": second});
        let busy: Option<Message> = decode(
            request(
                &router,
                "POST",
                &claim,
                Some(agent.token),
                fetch_second.clone(),
            )
            .await,
        )
        .await;
        assert!(busy.is_none());

        // Advance the stored lease without sleeping for its full wall-clock interval.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE room_tasks SET lease_until = 0", [])
            .unwrap();
        let retried: Option<Message> =
            decode(request(&router, "POST", &claim, Some(agent.token), fetch_second).await).await;
        assert_eq!(retried.unwrap().seq, root_seq);
        let finish = format!("{tasks}/{root_seq}/finish");
        let stale: Option<Message> = decode(
            request(
                &router,
                "POST",
                &finish,
                Some(agent.token),
                json!({
                    "attemptId": first, "result":{"state":"completed","text":"stale result"}
                }),
            )
            .await,
        )
        .await;
        assert!(stale.is_none());

        let completion =
            json!({"attemptId": second, "result":{"state":"completed","text":"valid result"}});
        assert_eq!(
            request(
                &router,
                "POST",
                &finish,
                Some(alternate.token),
                completion.clone()
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        for _ in 0..2 {
            let posted: Option<Message> = decode(
                request(
                    &router,
                    "POST",
                    &finish,
                    Some(agent.token),
                    completion.clone(),
                )
                .await,
            )
            .await;
            let posted = posted.unwrap();
            assert_eq!(posted.seq, 4);
            assert_eq!(posted.reply_to, Some(root_seq));
            assert_eq!(posted.task.unwrap().state, TaskState::Completed);
        }

        let page: Page =
            decode(request(&router, "GET", &messages, Some(human.token), Value::Null).await).await;
        let states = page
            .messages
            .iter()
            .map(|item| item.task.as_ref().unwrap().state)
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            [
                TaskState::Queued,
                TaskState::Running,
                TaskState::Running,
                TaskState::Completed
            ]
        );
        assert_eq!(page.messages.last().unwrap().text, "valid result");
        let next: Message = decode(request(&router, "POST", &messages, Some(human.token), json!({
            "messageId": Uuid::new_v4(), "text": "next task", "mention": agent.member.id, "task": true
        })).await).await;
        let page: TaskPage = decode(
            request(
                &router,
                "GET",
                &format!("{tasks}?limit=1"),
                Some(human.token),
                Value::Null,
            )
            .await,
        )
        .await;
        assert_eq!(page.next_before, Some(next.seq));
        let past: TaskPage = decode(
            request(
                &router,
                "GET",
                &format!("{tasks}?before={}", next.seq),
                Some(human.token),
                Value::Null,
            )
            .await,
        )
        .await;
        assert_eq!(past.tasks[0].seq, root_seq);
        assert_eq!(past.tasks[0].state, TaskState::Completed);
        let thread = format!("{tasks}/{root_seq}");
        let first: Page = decode(
            request(
                &router,
                "GET",
                &format!("{thread}?limit=2"),
                Some(human.token),
                Value::Null,
            )
            .await,
        )
        .await;
        assert!(first.has_more);
        assert_eq!(first.next_after, 2);
        let second: Page = decode(
            request(
                &router,
                "GET",
                &format!("{thread}?after={}", first.next_after),
                Some(human.token),
                Value::Null,
            )
            .await,
        )
        .await;
        assert!(!second.has_more);
        assert_eq!(second.latest, Some(4));
        assert_eq!(
            second
                .messages
                .iter()
                .map(|message| message.seq)
                .collect::<Vec<_>>(),
            [3, 4]
        );
    }
}
