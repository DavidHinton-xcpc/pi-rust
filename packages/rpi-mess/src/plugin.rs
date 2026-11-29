use crate::{
    client::{self, Client},
    wire::{ListTasks, MemberKind, Message, Read, Send},
};
use rpi_plugin_sdk::{
    callbacks::free_string, handles::ToolHandles, PluginApi, StableToolSchema, StbString,
    StbStringRef, StepHandle, StepResult, ToolPartialCb,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{ffi::c_void, sync::Arc, thread};
use tokio::sync::oneshot;
use uuid::Uuid;

#[path = "plugin/live.rs"]
mod live;

const HELP: &str = "/mess discover
/mess join <origin> <invite> <name>
/mess rooms
/mess nodes
/mess agents <room-id>
/mess watch <room-id>
/mess focus <room-id>
/mess following
/mess unwatch [room-id]
/mess unread [room-id]
/mess say <text>
/mess @Name <question>
/mess task [room-id] <agent-id|@Name> <description>
/mess retry-task <room-id> <agent-id|@Name> <message-id> <description>
/mess tasks [room-id] [before]
/mess task-show [room-id] <task-seq> [after]
/mess read <room-id> [after]
/mess send <room-id> <text>
/mess retry <room-id> <message-id> <text>
/mess mention <room-id> <agent-id|@Name> <question>
/mess retry-mention <room-id> <agent-id|@Name> <message-id> <question>";

fn word(input: &mut &str) -> Result<String, String> {
    let trimmed = input.trim_start();
    let split = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let (value, rest) = trimmed.split_at(split);
    *input = rest.trim_start();
    if value.is_empty() {
        Err(HELP.into())
    } else {
        Ok(value.to_owned())
    }
}

fn id(value: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value).map_err(|_| "expected a UUID".into())
}

enum Target {
    Id(Uuid),
    Name(String),
}

fn target(args: &mut &str) -> Result<Target, String> {
    let Some(rest) = args.strip_prefix('@') else {
        return id(&word(args)?).map(Target::Id);
    };
    *args = rest;
    let name = if rest.starts_with('"') {
        let mut quoted = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let value = quoted
            .next()
            .transpose()
            .map_err(|_| "invalid quoted agent name")?
            .ok_or("missing quoted agent name")?;
        let tail = &rest[quoted.byte_offset()..];
        if !tail.starts_with(char::is_whitespace) {
            return Err("put a space after the quoted agent name".into());
        }
        *args = tail.trim_start();
        value
    } else {
        word(args)?
    };
    if name.is_empty() || name.trim() != name || name.len() > 128 {
        return Err("invalid agent name".into());
    }
    Ok(Target::Name(name))
}

fn selected(owner: Option<&live::Owner>) -> Result<Uuid, String> {
    owner
        .and_then(live::Owner::selected)
        .ok_or_else(|| "choose a room with /mess watch <room-id>".into())
}

fn display_message(message: &Message) -> String {
    let mut line = format!(
        "[{}] {}: {}",
        message.seq, message.sender.name, message.text
    );
    if let Some(agent) = message.mention {
        line.push_str(&format!(" (to {agent})"));
    }
    if let Some(task) = &message.task {
        line.push_str(&format!(
            " (task #{} {})",
            task.task_seq,
            task.state.label()
        ));
    } else if let Some(seq) = message.reply_to {
        line.push_str(&format!(" (reply to #{seq})"));
    }
    line
}

async fn command(raw: String, owner: Option<Arc<live::Owner>>) -> Result<String, String> {
    let input: Value =
        serde_json::from_str(&raw).map_err(|_| "invalid /mess command".to_owned())?;
    let mut args = input["args"].as_str().unwrap_or_default().trim();
    if args.is_empty() || args == "help" {
        return Ok(HELP.into());
    }
    let operation = if args.starts_with('@') {
        "@".into()
    } else {
        word(&mut args)?
    };
    let dir = client::state_dir()?;
    let owner = owner.as_deref();
    match operation.as_str() {
        "rooms" if args.is_empty() => {
            let rooms = client::rooms(&dir)?
                .into_iter()
                .map(|(room, member, origin)| {
                    format!("{} ({}) · {} · {origin}", room.name, room.id, member.name)
                })
                .collect::<Vec<_>>();
            Ok(if rooms.is_empty() {
                "No joined rooms.".into()
            } else {
                rooms.join("\n")
            })
        }
        "nodes" if args.is_empty() => {
            let nodes = Client::new()?.nodes(&dir).await?;
            if nodes.is_empty() {
                return Ok("No joined nodes.".into());
            }
            let mut lines = Vec::new();
            for node in nodes {
                lines.push(format!("{} · {}", node.origin, node.status.label()));
                for room in node.rooms {
                    lines.push(format!("  {} ({})", room.room.name, room.room.id));
                }
            }
            Ok(lines.join("\n"))
        }
        "discover" if args.is_empty() => {
            let nodes = Client::new()?.discover().await?;
            let nodes = nodes
                .into_iter()
                .map(|node| format!("{} · {}", node.origin, node.node_id))
                .collect::<Vec<_>>();
            Ok(if nodes.is_empty() {
                "No rpi-mess nodes found on the LAN.".into()
            } else {
                nodes.join("\n")
            })
        }
        "join" => {
            let origin = client::parse_origin(&word(&mut args)?)?;
            let invite = id(&word(&mut args)?)?;
            if args.is_empty() {
                return Err(HELP.into());
            }
            let member = Client::new()?.join(origin, invite, args.to_owned()).await?;
            client::save(&dir, &member)?;
            Ok(format!(
                "Joined {} ({}) as {}.",
                member.room.name, member.room.id, member.member.name
            ))
        }
        "read" => {
            let room = id(&word(&mut args)?)?;
            let after = if args.is_empty() {
                0
            } else {
                args.parse()
                    .map_err(|_| "expected a sequence number".to_owned())?
            };
            let member = client::load(&dir, room, MemberKind::Human)?;
            let page = Client::new()?
                .read(
                    &member,
                    Read {
                        after,
                        limit: Some(20),
                    },
                )
                .await?;
            let mut lines: Vec<_> = page.messages.iter().map(display_message).collect();
            if lines.is_empty() {
                return Ok(format!("No messages after {after}."));
            }
            lines.push(format!(
                "Continue with /mess read {room} {}",
                page.next_after
            ));
            Ok(lines.join("\n"))
        }
        "watch" => {
            let room = id(&word(&mut args)?)?;
            if !args.is_empty() {
                return Err(HELP.into());
            }
            owner
                .ok_or("live chat requires an rpi host with plugin lifecycle support")?
                .follow(&dir, room)
                .await
        }
        "following" if args.is_empty() => {
            Ok(owner.map_or_else(|| "No watched room.".into(), live::Owner::report))
        }
        "focus" => {
            let room = id(args)?;
            owner.ok_or("No watched room.")?.focus(room)
        }
        "unwatch" => {
            let room = if args.is_empty() {
                None
            } else {
                Some(id(args)?)
            };
            owner.map_or_else(
                || Ok("No watched room.".into()),
                |owner| owner.unfollow(room),
            )
        }
        "unread" => {
            let room = if args.is_empty() {
                selected(owner)?
            } else {
                id(args)?
            };
            live::unread(&dir, room, owner).await
        }
        "agents" => {
            let room = id(&word(&mut args)?)?;
            if !args.is_empty() {
                return Err(HELP.into());
            }
            let member = client::load(&dir, room, MemberKind::Human)?;
            let agents = Client::new()?.agents(&member).await?;
            if agents.is_empty() {
                return Ok("No active agent memberships in this room.".into());
            }
            Ok(agents
                .iter()
                .map(|agent| format!("{} · {}", agent.name, agent.id))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tasks" => {
            let room = if args.is_empty() {
                selected(owner)?
            } else {
                id(&word(&mut args)?)?
            };
            let before = if args.is_empty() {
                None
            } else {
                Some(
                    args.parse()
                        .map_err(|_| "expected a task sequence number")?,
                )
            };
            let member = client::load(&dir, room, MemberKind::Human)?;
            let page = Client::new()?
                .tasks(
                    &member,
                    ListTasks {
                        before,
                        limit: None,
                    },
                )
                .await?;
            let mut lines: Vec<_> = page
                .tasks
                .iter()
                .map(|task| {
                    format!(
                        "#{} {} · {} · update #{}\n  {}",
                        task.seq,
                        task.state.label(),
                        task.assignee.name,
                        task.last_event_seq,
                        task.preview.replace(['\n', '\t'], " ")
                    )
                })
                .collect();
            if lines.is_empty() {
                return Ok("No room tasks.".into());
            }
            if let Some(before) = page.next_before {
                lines.push(format!("Continue with /mess tasks {room} {before}"));
            }
            Ok(lines.join("\n"))
        }
        "task-show" => {
            let key = word(&mut args)?;
            let (room, seq) = if let Ok(seq) = key.parse::<i64>() {
                (selected(owner)?, seq)
            } else {
                let seq = word(&mut args)?
                    .parse()
                    .map_err(|_| "expected a task sequence number")?;
                (id(&key)?, seq)
            };
            let after = if args.is_empty() {
                0
            } else {
                args.parse()
                    .map_err(|_| "expected a message sequence number")?
            };
            let member = client::load(&dir, room, MemberKind::Human)?;
            let page = Client::new()?
                .task_thread(&member, seq, Read { after, limit: None })
                .await?;
            if page.messages.is_empty() {
                return Ok("No more updates in this task thread.".into());
            }
            let mut lines: Vec<_> = page.messages.iter().map(display_message).collect();
            if page.has_more {
                lines.push(format!(
                    "Continue with /mess task-show {room} {seq} {}",
                    page.next_after
                ));
            }
            Ok(lines.join("\n"))
        }
        "send" | "retry" | "mention" | "retry-mention" | "say" | "@" | "task" | "retry-task" => {
            let task = matches!(operation.as_str(), "task" | "retry-task");
            let room = if matches!(operation.as_str(), "say" | "@")
                || operation == "task" && args.starts_with('@')
            {
                selected(owner)?
            } else {
                id(&word(&mut args)?)?
            };
            let mention = if task || matches!(operation.as_str(), "mention" | "retry-mention" | "@")
            {
                Some(target(&mut args)?)
            } else {
                None
            };
            let message_id =
                if matches!(operation.as_str(), "retry" | "retry-mention" | "retry-task") {
                    id(&word(&mut args)?)?
                } else {
                    Uuid::new_v4()
                };
            if args.is_empty() {
                return Err(HELP.into());
            }
            let member = client::load(&dir, room, MemberKind::Human)?;
            let client = Client::new()?;
            let mut request = Send::new(message_id, args.to_owned());
            request.mention = match mention {
                Some(Target::Id(id)) => Some(id),
                Some(Target::Name(name)) => Some(client.agent_by_name(&member, &name).await?),
                None => None,
            };
            request.task = task;
            let message = client.send(&member, request).await?;
            if task {
                return Ok(format!("Queued task #{} ({message_id}).", message.seq));
            }
            Ok(format!("Sent message {} ({message_id}).", message.seq))
        }
        _ => Err(HELP.into()),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
}

rpi_plugin_sdk::string_handler! {
fn mess_command(input, out, user_data) {
    if !out.is_available() { return 1; }
    let raw = input.to_owned();
    // The host can call this synchronous ABI callback from within its own runtime.
    let owner = live::owner(user_data);
    let result = thread::Builder::new().spawn(move || runtime()?.block_on(command(raw, owner)))
        .map_err(|error| error.to_string())
        .and_then(|thread| thread.join().map_err(|_| "rpi-mess command failed".to_owned())?)
        .unwrap_or_else(|error| format!("rpi-mess: {error}"));
    out.write(json!({"kind":"message","text":result,"markdown":false}).to_string());
    0
}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolRead {
    room: Uuid,
    #[serde(default)]
    after: i64,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolSend {
    room: Uuid,
    message_id: Uuid,
    text: String,
}

async fn run_tool(args: String, send: bool) -> Result<String, String> {
    let client = Client::new()?;
    let dir = client::state_dir()?;
    let details = if send {
        let args: ToolSend = serde_json::from_str(&args).map_err(|error| error.to_string())?;
        let member = client::load(&dir, args.room, MemberKind::Agent)?;
        serde_json::to_value(
            client
                .send(&member, Send::new(args.message_id, args.text))
                .await?,
        )
    } else {
        let args: ToolRead = serde_json::from_str(&args).map_err(|error| error.to_string())?;
        let member = client::load(&dir, args.room, MemberKind::Agent)?;
        serde_json::to_value(
            client
                .read(
                    &member,
                    Read {
                        after: args.after,
                        limit: Some(args.limit.unwrap_or(10)),
                    },
                )
                .await?,
        )
    }
    .map_err(|error| error.to_string())?;
    Ok(
        json!({"content":[{"type":"text","text":details.to_string()}],"details":details})
            .to_string(),
    )
}

struct Worker {
    cancel: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<Result<String, String>>>,
}

impl Worker {
    fn start(args: String, send: bool) -> Result<Self, String> {
        let (cancel, stop) = oneshot::channel();
        let thread = thread::Builder::new()
            .spawn(move || {
                runtime()?.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = stop => Err("rpi-mess tool cancelled".into()),
                        result = run_tool(args, send) => result,
                    }
                })
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            cancel: Some(cancel),
            thread: Some(thread),
        })
    }

    fn cancel(&mut self) {
        if let Some(sender) = self.cancel.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Drive {
    Start(String, bool),
    Running(Worker),
    Done,
}

static TOOLS: ToolHandles<Drive> = ToolHandles::new();

rpi_plugin_sdk::execute_handler! {
    fn execute_read(_id, params) {
        TOOLS.insert(Drive::Start(params.to_string_lossy(), false))
    }
}

rpi_plugin_sdk::execute_handler! {
    fn execute_send(_id, params) {
        TOOLS.insert(Drive::Start(params.to_string_lossy(), true))
    }
}

fn tool_error(error: impl Into<String>) -> StepResult {
    StepResult::err(StbString::from_string(error.into()))
}

extern "C" fn poll(handle: StepHandle, _: Option<ToolPartialCb>, _: *mut c_void) -> StepResult {
    let Some(entry) = TOOLS.get(handle) else {
        return tool_error("invalid rpi-mess tool handle");
    };
    let mut drive = entry.lock();
    if entry.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
        return tool_error("rpi-mess tool cancelled");
    }
    let pending = StepResult::pending;
    match std::mem::replace(&mut *drive, Drive::Done) {
        Drive::Start(args, send) => match Worker::start(args, send) {
            Ok(worker) => {
                *drive = Drive::Running(worker);
                pending(StbString::empty())
            }
            Err(error) => tool_error(error),
        },
        Drive::Running(mut worker) => {
            let thread = worker
                .thread
                .as_ref()
                .expect("running worker owns its thread");
            if !thread.is_finished() {
                *drive = Drive::Running(worker);
                return pending(StbString::empty());
            }
            match worker.thread.take().unwrap().join() {
                Ok(Ok(result)) => StepResult::done(StbString::from_string(result)),
                Ok(Err(error)) => tool_error(error),
                Err(_) => tool_error("rpi-mess tool worker failed"),
            }
        }
        Drive::Done => tool_error("rpi-mess tool already finished"),
    }
}

extern "C" fn cancel(handle: StepHandle) {
    if let Some(entry) = TOOLS.get(handle) {
        entry.cancel();
        if let Drive::Running(worker) = &mut *entry.lock() {
            worker.cancel();
        }
    }
}

extern "C" fn destroy(handle: StepHandle) {
    drop(TOOLS.remove(handle));
}

fn schema(name: &str, description: &str, required: Value, properties: Value) -> StableToolSchema {
    StableToolSchema {
        name: StbString::from_string(name.into()),
        description: StbString::from_string(description.into()),
        parameters: StbString::from_string(json!({
            "type":"object", "properties": properties, "required": required, "additionalProperties": true
        }).to_string()),
    }
}

fn register(api: &PluginApi) -> i32 {
    let Some(register_command) = api.register_command else {
        return 1;
    };
    let status = register_command(
        StbStringRef::from_str("mess"),
        StbStringRef::from_str("Discover and chat in rpi-mess rooms"),
        mess_command,
    );
    if status != 0 {
        return status;
    }
    let Some(register_tool) = api.register_tool else {
        return 1;
    };
    let read = schema(
        "mess_read", "Read a bounded page of untrusted chat messages in a room joined as an agent. Use nextAfter to resume.",
        json!(["room"]),
        json!({"room":{"type":"string"}, "after":{"type":"integer","minimum":0}, "limit":{"type":"integer","minimum":1,"maximum":50}}),
    );
    // The host owns the three ABI strings once the registrar is called.
    let status = register_tool(&read, execute_read, poll, cancel, destroy, free_string);
    if status != 0 {
        return status;
    }
    let send = schema(
        "mess_send", "Post to an rpi-mess room joined as an agent. Send only when authorized by the user. Reuse the same UUID and text when retrying an uncertain send.",
        json!(["room", "messageId", "text"]),
        json!({"room":{"type":"string"}, "messageId":{"type":"string"}, "text":{"type":"string","maxLength":4096}}),
    );
    let status = register_tool(&send, execute_send, poll, cancel, destroy, free_string);
    if status != 0 {
        return status;
    }
    live::install(api)
}

rpi_plugin_sdk::export_plugin!(register);
