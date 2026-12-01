use crate::wire::{
    self, ClaimTask, FinishTask, Join, Joined, ListTasks, Member, MemberKind, Message, Page, Read,
    Room, Send, TaskPage,
};
use eventsource_stream::Eventsource;
use futures_util::{stream, StreamExt};
use reqwest::{RequestBuilder, Response};
use rpi_node_core::{NodeDiscoveryDocument, NodeTransportKind, DISCOVERY_PATH};
use rpi_node_discovery::{DiscoveryProvider, MdnsDiscoveryProvider, MDNS_SERVICE_TYPE};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};
use url::{Host, Url};
use uuid::Uuid;

const BODY_LIMIT: usize = 1536 * 1024;
const DEADLINE: Duration = Duration::from_secs(8);

pub struct Client(reqwest::Client);

pub(crate) enum WatchError {
    Revoked,
    Diverged,
    Retry(String),
    Terminal(String),
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Revoked => f.write_str("room access was revoked"),
            Self::Diverged => f.write_str(wire::DIVERGED_CURSOR),
            Self::Retry(error) | Self::Terminal(error) => f.write_str(error),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct Membership {
    pub origin: Url,
    pub room: Room,
    pub member: Member,
    token: Uuid,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovered {
    pub node_id: String,
    pub origin: Url,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownNode {
    pub origin: Url,
    pub status: NodeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub rooms: Vec<NodeRoom>,
}

#[derive(Serialize)]
pub struct NodeRoom {
    pub room: Room,
    pub memberships: Vec<Member>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Online,
    Unreachable,
    Incompatible,
    Unchecked,
}

impl NodeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Unreachable => "unreachable",
            Self::Incompatible => "incompatible",
            Self::Unchecked => "unchecked",
        }
    }
}

pub fn parse_origin(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "invalid server origin".to_owned())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || url.host().is_none()
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
    {
        return Err(
            "expected a server origin without credentials, query, fragment, or path".into(),
        );
    }
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err("server origin must use HTTPS or a literal loopback HTTP address".into());
    }
    Ok(url)
}

fn url(origin: &Url, path: &str) -> Url {
    let mut url = origin.clone();
    url.set_path(path);
    url
}

async fn response(request: RequestBuilder) -> Result<Response, String> {
    let response = request
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "rpi-mess server returned HTTP {}",
            response.status().as_u16()
        ));
    }
    Ok(response)
}

async fn json<T: DeserializeOwned>(request: RequestBuilder, limit: usize) -> Result<T, String> {
    decode_json(response(request.timeout(DEADLINE)).await?, limit).await
}

async fn decode_json<T: DeserializeOwned>(
    mut response: Response,
    limit: usize,
) -> Result<T, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?
    {
        if body.len() + chunk.len() > limit {
            return Err("rpi-mess response exceeds its size limit".into());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|error| format!("invalid rpi-mess response: {error}"))
}

fn chat_binding(doc: &NodeDiscoveryDocument) -> Option<&rpi_node_core::ProtocolBinding> {
    doc.bindings.iter().find(|binding| {
        binding.protocol.as_str() == wire::PROTOCOL
            && binding.version == wire::VERSION
            && binding.transport.kind == NodeTransportKind::Http
    })
}

impl Client {
    pub fn new() -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .read_timeout(DEADLINE)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(path) = std::env::var_os("RPI_MESS_CA_FILE") {
            const LIMIT: u64 = 64 * 1024;
            let mut bytes = Vec::new();
            File::open(path)
                .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
                .map_err(|error| format!("read RPI_MESS_CA_FILE: {error}"))?;
            if bytes.len() as u64 > LIMIT {
                return Err("RPI_MESS_CA_FILE exceeds 64 KiB".into());
            }
            let certificates = reqwest::Certificate::from_pem_bundle(&bytes)
                .map_err(|error| format!("invalid RPI_MESS_CA_FILE: {error}"))?;
            if certificates.is_empty() {
                return Err("RPI_MESS_CA_FILE contains no certificates".into());
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        builder.build().map(Self).map_err(|error| error.to_string())
    }

    pub async fn join(
        &self,
        origin: Url,
        invite: Uuid,
        name: String,
    ) -> Result<Membership, String> {
        let origin = parse_origin(origin.as_str())?;
        let request = self
            .0
            .post(url(&origin, &format!("{}/join", wire::API)))
            .json(&Join { invite, name });
        let joined: Joined = json(request, 8 * 1024).await?;
        Ok(Membership {
            origin,
            room: joined.room,
            member: joined.member,
            token: joined.token,
        })
    }

    fn request(
        &self,
        method: reqwest::Method,
        member: &Membership,
        endpoint: &str,
    ) -> Result<RequestBuilder, String> {
        let origin = parse_origin(member.origin.as_str())?;
        let path = format!("{}/rooms/{}/{}", wire::API, member.room.id, endpoint);
        Ok(self
            .0
            .request(method, url(&origin, &path))
            .bearer_auth(member.token.to_string()))
    }

    pub async fn read(&self, member: &Membership, params: Read) -> Result<Page, String> {
        self.read_anchored(member, params, None).await
    }

    pub async fn read_anchored(
        &self,
        member: &Membership,
        params: Read,
        anchor: Option<Uuid>,
    ) -> Result<Page, String> {
        let mut request = self
            .request(reqwest::Method::GET, member, "messages")?
            .query(&params)
            .timeout(DEADLINE);
        if let Some(anchor) = anchor {
            request = request.header(wire::AFTER_ID_HEADER, anchor.to_string());
        }
        let response = request
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if response.status() == reqwest::StatusCode::CONFLICT {
            return Err(wire::DIVERGED_CURSOR.into());
        }
        if !response.status().is_success() {
            return Err(format!(
                "rpi-mess server returned HTTP {}",
                response.status().as_u16()
            ));
        }
        decode_json(response, BODY_LIMIT).await
    }

    pub async fn agents(&self, member: &Membership) -> Result<Vec<Member>, String> {
        let request = self.request(reqwest::Method::GET, member, "agents")?;
        json(request, 64 * 1024).await
    }

    pub async fn agent_by_name(&self, member: &Membership, name: &str) -> Result<Uuid, String> {
        let request = self
            .request(reqwest::Method::GET, member, "agents")?
            .query(&[("name", name)]);
        let agents: Vec<Member> = json(request, 64 * 1024).await?;
        match agents.as_slice() {
            [agent] if agent.name == name && agent.kind == MemberKind::Agent => Ok(agent.id),
            [] => Err(format!("no agent named {name:?} in this room")),
            _ => Err(format!(
                "agent name {name:?} is ambiguous; use /mess agents and specify the member ID"
            )),
        }
    }

    pub async fn send(&self, member: &Membership, params: Send) -> Result<Message, String> {
        let request = self
            .request(reqwest::Method::POST, member, "messages")?
            .json(&params);
        json(request, 32 * 1024)
            .await
            .map_err(|error| format!("{error} (message ID {})", params.message_id))
    }

    pub async fn tasks(&self, member: &Membership, query: ListTasks) -> Result<TaskPage, String> {
        let request = self
            .request(reqwest::Method::GET, member, "tasks")?
            .query(&query);
        json(request, BODY_LIMIT).await
    }

    pub async fn task_thread(
        &self,
        member: &Membership,
        seq: i64,
        query: Read,
    ) -> Result<Page, String> {
        let request = self
            .request(reqwest::Method::GET, member, &format!("tasks/{seq}"))?
            .query(&query);
        json(request, BODY_LIMIT).await
    }

    pub async fn claim_task(
        &self,
        member: &Membership,
        attempt_id: Uuid,
    ) -> Result<Option<Message>, String> {
        let request = self
            .request(reqwest::Method::POST, member, "tasks/claim")?
            .json(&ClaimTask { attempt_id });
        let response = request
            .timeout(DEADLINE)
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None); // Workers can still answer ordinary mentions on older hosts.
        }
        if !response.status().is_success() {
            return Err(format!(
                "rpi-mess task claim returned HTTP {}",
                response.status().as_u16()
            ));
        }
        decode_json(response, 32 * 1024).await
    }

    pub async fn finish_task(
        &self,
        member: &Membership,
        seq: i64,
        request: &FinishTask,
    ) -> Result<Option<Message>, String> {
        let request = self
            .request(
                reqwest::Method::POST,
                member,
                &format!("tasks/{seq}/finish"),
            )?
            .json(request);
        json(request, 32 * 1024).await
    }

    pub async fn watch(
        &self,
        member: &Membership,
        after: i64,
        anchor: Option<Uuid>,
        on_message: impl FnMut(Message) -> Result<(), String>,
    ) -> Result<(), String> {
        self.watch_once(member, after, anchor, || {}, on_message)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn nodes(&self, dir: &Path) -> Result<Vec<KnownNode>, String> {
        let mut grouped: BTreeMap<Url, BTreeMap<Uuid, NodeRoom>> = BTreeMap::new();
        for (room, member, origin) in rooms(dir)? {
            let origin = parse_origin(origin.as_str())?;
            grouped
                .entry(origin)
                .or_default()
                .entry(room.id)
                .or_insert_with(|| NodeRoom {
                    room,
                    memberships: Vec::new(),
                })
                .memberships
                .push(member);
        }
        let mut nodes: Vec<_> = grouped
            .into_iter()
            .map(|(origin, rooms)| {
                let mut rooms: Vec<_> = rooms.into_values().collect();
                rooms.sort_by(|a, b| (&a.room.name, a.room.id).cmp(&(&b.room.name, b.room.id)));
                KnownNode {
                    origin,
                    rooms,
                    status: NodeStatus::Unchecked,
                    node_id: None,
                }
            })
            .collect();
        let origins: Vec<_> = nodes.iter().map(|node| node.origin.clone()).collect();
        let mut probes = stream::iter(origins.into_iter().enumerate())
            .map(|(index, origin)| async move { (index, self.probe(&origin).await) })
            .buffer_unordered(16);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some((index, (status, node_id)))) =
            tokio::time::timeout_at(deadline, probes.next()).await
        {
            nodes[index].status = status;
            nodes[index].node_id = node_id;
        }
        Ok(nodes)
    }

    async fn probe(&self, origin: &Url) -> (NodeStatus, Option<String>) {
        let request = self
            .0
            .get(url(origin, DISCOVERY_PATH))
            .timeout(Duration::from_secs(2));
        let Ok(response) = request.send().await else {
            return (NodeStatus::Unreachable, None);
        };
        if response.status().is_server_error() {
            return (NodeStatus::Unreachable, None);
        }
        if !response.status().is_success() {
            return (NodeStatus::Incompatible, None);
        }
        let Ok(doc) = decode_json::<NodeDiscoveryDocument>(response, 64 * 1024).await else {
            return (NodeStatus::Incompatible, None);
        };
        let compatible = doc.validate().is_ok()
            && chat_binding(&doc)
                .and_then(|binding| binding.transport.origin.as_deref())
                .and_then(|origin| parse_origin(origin).ok())
                .is_some();
        if compatible {
            (NodeStatus::Online, Some(doc.node_id))
        } else {
            (NodeStatus::Incompatible, None)
        }
    }

    pub(crate) async fn watch_once(
        &self,
        member: &Membership,
        mut after: i64,
        anchor: Option<Uuid>,
        on_open: impl FnOnce(),
        mut on_message: impl FnMut(Message) -> Result<(), String>,
    ) -> Result<(), WatchError> {
        let mut request = self
            .request(reqwest::Method::GET, member, "events")
            .map_err(WatchError::Terminal)?
            .query(&Read { after, limit: None });
        if let Some(anchor) = anchor {
            request = request.header(wire::AFTER_ID_HEADER, anchor.to_string());
        }
        let response = request
            .send()
            .await
            .map_err(|error| WatchError::Retry(error.without_url().to_string()))?;
        match response.status().as_u16() {
            401 | 403 => return Err(WatchError::Revoked),
            409 => return Err(WatchError::Diverged),
            code @ (408 | 429 | 500..=599) => {
                return Err(WatchError::Retry(format!(
                    "room stream returned HTTP {code}"
                )))
            }
            code if !response.status().is_success() => {
                return Err(WatchError::Terminal(format!(
                    "room stream returned HTTP {code}"
                )))
            }
            _ => {}
        }
        on_open();
        let bytes = response.bytes_stream();
        // Bound bytes accumulated by the SSE decoder between complete frames.
        let mut frame_bytes = 0;
        let mut previous_lf = false;
        let mut stream = bytes
            .map(move |chunk| {
                let chunk = chunk.map_err(|error| error.without_url().to_string())?;
                for byte in &chunk {
                    frame_bytes += 1;
                    if frame_bytes > 32 * 1024 {
                        return Err("rpi-mess event exceeds its size limit".to_owned());
                    }
                    match byte {
                        b'\n' if previous_lf => frame_bytes = 0,
                        b'\r' => continue,
                        _ => {}
                    }
                    previous_lf = *byte == b'\n';
                }
                Ok(chunk)
            })
            .eventsource();
        while let Some(event) = stream.next().await {
            let event = event.map_err(|error| WatchError::Retry(error.to_string()))?;
            match event.event.as_str() {
                "message" => {
                    let message: Message = serde_json::from_str(&event.data)
                        .map_err(|error| WatchError::Terminal(error.to_string()))?;
                    if after.checked_add(1) != Some(message.seq)
                        || event.id.parse::<i64>().ok() != Some(message.seq)
                    {
                        return Err(WatchError::Retry("room event sequence has a gap".into()));
                    }
                    after = message.seq;
                    on_message(message).map_err(WatchError::Terminal)?;
                }
                "access_revoked" => return Err(WatchError::Revoked),
                "stream_error" => return Err(WatchError::Retry("room stream interrupted".into())),
                _ => {}
            }
        }
        Ok(())
    }

    pub async fn discover(&self) -> Result<Vec<Discovered>, String> {
        let mdns = MdnsDiscoveryProvider::new().map_err(|error| error.to_string())?;
        let observations = mdns
            .discover(MDNS_SERVICE_TYPE)
            .await
            .map_err(|error| error.to_string())?;
        let mut probes = stream::iter(
            observations
                .into_iter()
                .take(rpi_node_core::MAX_DISCOVERY_OBSERVATIONS),
        )
        .map(|observation| async move {
            let locator = Url::parse(observation.transport?.origin.as_deref()?).ok()?;
            let identity = observation.identity?;
            let request = self
                .0
                .get(url(&locator, DISCOVERY_PATH))
                .timeout(Duration::from_secs(1));
            let doc: NodeDiscoveryDocument =
                tokio::time::timeout(Duration::from_secs(1), json(request, 64 * 1024))
                    .await
                    .ok()?
                    .ok()?;
            doc.validate().ok()?;
            if identity.node_id != doc.node_id || identity.owner_epoch != doc.owner_epoch {
                return None;
            }
            let binding = chat_binding(&doc)?;
            let origin = parse_origin(binding.transport.origin.as_deref()?).ok()?;
            if origin.scheme() != "https" {
                return None;
            }
            Some(Discovered {
                node_id: doc.node_id,
                origin,
            })
        })
        .buffer_unordered(16);
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        while let Some(item) = probes.next().await {
            if let Some(item) = item {
                if seen.insert(item.node_id.clone()) {
                    found.push(item);
                }
            }
        }
        found.sort_by(|a, b| a.origin.as_str().cmp(b.origin.as_str()));
        Ok(found)
    }
}

pub fn state_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("RPI_MESS_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|path| PathBuf::from(path).join(".rpi").join("mess"))
        .ok_or_else(|| "set RPI_MESS_STATE_DIR to a private local directory".to_owned())
}

pub fn load(dir: &Path, room: Uuid, kind: MemberKind) -> Result<Membership, String> {
    let member: Membership = serde_json::from_slice(
        &fs::read(membership_path(dir, room, kind))
            .map_err(|error| format!("read room membership: {error}"))?,
    )
    .map_err(|error| format!("invalid room membership: {error}"))?;
    if member.room.id != room || member.member.kind != kind {
        return Err("room membership identity mismatch".into());
    }
    Ok(member)
}

fn membership_path(dir: &Path, room: Uuid, kind: MemberKind) -> PathBuf {
    let suffix = match kind {
        MemberKind::Human => "human",
        MemberKind::Agent => "agent",
    };
    dir.join("rooms").join(format!("{room}.{suffix}.json"))
}

pub fn save(dir: &Path, member: &Membership) -> Result<(), String> {
    let path = membership_path(dir, member.room.id, member.member.kind);
    write_state(&path, member).map_err(|error| format!("save room membership: {error}"))
}

pub fn write_state(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let dir = path.parent().ok_or("missing state directory")?;
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut file, value).map_err(|error| error.to_string())?;
    file.flush()
        .and_then(|()| file.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    file.persist(path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

pub fn rooms(dir: &Path) -> Result<Vec<(Room, Member, Url)>, String> {
    let entries = match fs::read_dir(dir.join("rooms")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("list room memberships: {error}")),
    };
    let mut rooms = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let filename = entry.file_name();
        let Some((id, suffix)) = filename
            .to_str()
            .and_then(|filename| filename.split_once('.'))
        else {
            continue;
        };
        let Ok(room) = Uuid::parse_str(id) else {
            continue;
        };
        let kind = match suffix {
            "human.json" => MemberKind::Human,
            "agent.json" => MemberKind::Agent,
            _ => continue,
        };
        let member = load(dir, room, kind)?;
        rooms.push((member.room, member.member, member.origin));
    }
    rooms.sort_by(|a, b| (&a.0.name, a.0.id, a.1.id).cmp(&(&b.0.name, b.0.id, b.1.id)));
    Ok(rooms)
}
