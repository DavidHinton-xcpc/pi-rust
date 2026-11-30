use crate::definition::{bound, Result};
use rpi_plugin_sdk::{FreeStringFn, RuntimeActionFn, RuntimeActionId};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_CATALOG: usize = 4096;
const PAGE_SIZE: usize = 128;

pub trait Runtime {
    fn call(&self, action: RuntimeActionId, args: Value) -> Result<Value>;
}

#[derive(Clone, Copy)]
pub struct RuntimeFns {
    pub action: RuntimeActionFn,
    pub free: FreeStringFn,
}

pub struct Invocation {
    functions: RuntimeFns,
    handle: usize,
    key: String,
    pub cwd: String,
    session_id: Option<String>,
}

impl Invocation {
    pub fn bind(functions: RuntimeFns, params: &Value) -> Result<Self> {
        let context = &params["__rpi"];
        let handle = context["runtimeHandle"]
            .as_u64()
            .and_then(|handle| usize::try_from(handle).ok())
            .filter(|handle| *handle != 0)
            .ok_or("workflow requires a live host tool invocation")?;
        let key = nonempty(&context["runtimeKey"])
            .ok_or("workflow requires host invocation authentication")?;
        let cwd = nonempty(&context["cwd"]).ok_or("workflow requires a host workspace")?;
        let session_id = nonempty(&context["sessionId"]).map(str::to_owned);
        Ok(Self {
            functions,
            handle,
            key: key.into(),
            cwd: cwd.into(),
            session_id,
        })
    }

    pub fn session_id(&self) -> Result<&str> {
        self.session_id
            .as_deref()
            .ok_or_else(|| "workflow execution and status require a session identity".into())
    }
}

impl Runtime for Invocation {
    fn call(&self, action: RuntimeActionId, mut args: Value) -> Result<Value> {
        let call = RuntimeCall {
            runtime_action: self.functions.action,
            free_string: self.functions.free,
            user_data: self.handle as *mut c_void,
        };
        args["__rpiRuntimeKey"] = json!(self.key);
        let encoded = args.to_string();
        if encoded.len() > MAX_FRAME_BYTES {
            return Err("host request exceeds 1 MiB".into());
        }
        let (status, text) = rpi_plugin_sdk::call_action!(call, action, &encoded);
        if text.len() > MAX_FRAME_BYTES {
            return Err("host response exceeds 1 MiB".into());
        }
        let parsed = serde_json::from_str::<Value>(&text);
        if status != 0 {
            let message = parsed
                .as_ref()
                .ok()
                .and_then(|reply| reply["error"].as_str())
                .unwrap_or("no diagnostic from host");
            return Err(format!(
                "host {action:?} failed ({status}): {}",
                bounded_text(&message.replace(&self.key, "[redacted]"), 512)
            ));
        }
        let mut reply = parsed.map_err(|_| format!("invalid host {action:?} response"))?;
        redact(&mut reply, &self.key);
        Ok(reply)
    }
}

struct RuntimeCall {
    runtime_action: RuntimeActionFn,
    free_string: FreeStringFn,
    user_data: *mut c_void,
}

fn redact(value: &mut Value, secret: &str) {
    match value {
        Value::String(text) => *text = text.replace(secret, "[redacted]"),
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, secret)),
        Value::Object(items) => {
            items.retain(|name, _| !name.contains(secret));
            items.values_mut().for_each(|item| redact(item, secret));
        }
        _ => {}
    }
}

pub fn bounded_text(text: &str, len: usize) -> &str {
    if text.len() <= len {
        return text;
    }
    let mut end = len;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

pub struct Budget<'a> {
    pub cancelled: &'a AtomicBool,
    pub deadline: Instant,
}

impl Budget<'_> {
    pub fn check(&self) -> Result<()> {
        self.remaining_ms().map(|_| ())
    }

    fn remaining_ms(&self) -> Result<u64> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("workflow cancelled".into());
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("workflow deadline exceeded".into());
        }
        Ok(remaining.as_millis().clamp(1, 120_000) as u64)
    }
}

fn program(runtime: &impl Runtime, args: Value) -> Result<Value> {
    runtime.call(RuntimeActionId::ToolProgram, args)
}

pub fn catalog(runtime: &impl Runtime, budget: &Budget<'_>) -> Result<HashSet<String>> {
    let mut offset = 0;
    let mut names = HashSet::new();
    loop {
        budget.check()?;
        let reply = program(
            runtime,
            json!({"op":"list","offset":offset,"limit":PAGE_SIZE}),
        )?;
        if reply["protocolVersion"] != 1
            || [
                "resultEnvelope",
                "hostAccounting",
                "parentProgress",
                "losslessValues",
            ]
            .iter()
            .any(|name| reply["capabilities"][*name] != 1)
        {
            return Err("workflow requires a host with ToolProgram v1 and resultEnvelope, hostAccounting, parentProgress, losslessValues capabilities".into());
        }
        let tools = reply["tools"]
            .as_array()
            .filter(|tools| tools.len() <= PAGE_SIZE)
            .ok_or("invalid host tool catalog page")?;
        let page_end = offset + tools.len();
        if page_end > MAX_CATALOG {
            return Err("host tool catalog exceeds 4096 tools".into());
        }
        for tool in tools {
            let name = nonempty(&tool["name"])
                .filter(|name| name.len() <= 200)
                .ok_or("invalid tool name in host catalog")?;
            if !tool["parameters"].is_object() || !names.insert(name.into()) {
                return Err("invalid or duplicate tool in host catalog".into());
            }
        }
        match reply.get("nextOffset") {
            Some(Value::Null) => return Ok(names),
            Some(next) if page_end > offset && next.as_u64() == Some(page_end as u64) => {
                offset = page_end
            }
            _ => return Err("invalid next offset in host tool catalog".into()),
        }
    }
}

pub struct Outcome {
    pub details: Value,
    pub is_error: bool,
    pub terminate: bool,
}

pub fn invoke(
    runtime: &impl Runtime,
    budget: &Budget<'_>,
    name: &str,
    arguments: Map<String, Value>,
) -> Result<Outcome> {
    let timeout = budget.remaining_ms()?;
    let started = program(
        runtime,
        json!({"op":"start","name":name,"arguments":arguments,"timeoutMs":timeout}),
    )?;
    let id = nonempty(&started["requestId"])
        .filter(|id| id.len() <= 256)
        .ok_or("host accepted no usable child request identity")?;
    let mut request = Child {
        runtime,
        id,
        settled: false,
    };
    if started["status"] != "running" {
        return Err("unexpected child start acknowledgment".into());
    }
    loop {
        budget.check()?;
        let mut reply = program(runtime, json!({"op":"poll","requestId":id}))?;
        if reply["requestId"] != id {
            return Err("host child response identity changed".into());
        }
        match reply["status"].as_str() {
            Some("running") => thread::sleep(Duration::from_millis(20)),
            Some("failed") => return Err("host could not confirm child completion".into()),
            Some("done") => {
                request.settled = true;
                let is_error = reply["isError"]
                    .as_bool()
                    .ok_or("child outcome has no error status")?;
                let object = reply["result"]
                    .as_object_mut()
                    .ok_or("host did not return a child result")?;
                let terminate = object
                    .get("terminate")
                    .and_then(Value::as_bool)
                    .ok_or("child outcome has no termination status")?;
                let details = object.remove("details").unwrap_or(Value::Null);
                return Ok(Outcome {
                    details,
                    is_error,
                    terminate,
                });
            }
            _ => return Err("invalid child outcome status".into()),
        }
    }
}

struct Child<'a, R: Runtime> {
    runtime: &'a R,
    id: &'a str,
    settled: bool,
}

impl<R: Runtime> Drop for Child<'_, R> {
    fn drop(&mut self) {
        if !self.settled {
            let _ = program(self.runtime, json!({"op":"cancel","requestId":self.id}));
        }
        let _ = program(self.runtime, json!({"op":"dispose","requestId":self.id}));
    }
}

pub struct Branch {
    pub leaf: Option<String>,
    pub entry: Option<(String, Value)>,
}

pub fn branch(runtime: &impl Runtime, session_id: &str, custom_type: &str) -> Result<Branch> {
    let reply = runtime.call(
        RuntimeActionId::GetSessionBranch,
        json!({
            "customTypes":[custom_type], "limit":1, "order":"newestFirst"
        }),
    )?;
    if reply["filtered"] != true || reply["scopedAppend"] != true {
        return Err(
            "workflow requires filtered branch reads and conditional entry writes from the host"
                .into(),
        );
    }
    if reply["sessionId"] != session_id {
        return Err("host session changed before workflow checkpoint access".into());
    }
    let leaf = match reply.get("leafId") {
        Some(Value::Null) => None,
        Some(value) => Some(nonempty(value).ok_or("invalid host branch leaf")?.into()),
        None => return Err("host branch reply omitted leaf identity".into()),
    };
    let entries = reply["entries"]
        .as_array()
        .ok_or("invalid host branch entries")?;
    let entry = match entries.as_slice() {
        [] => None,
        [entry] if entry["type"] == "custom" && entry["customType"] == custom_type => {
            let entry_id = nonempty(&entry["id"]).ok_or("invalid workflow checkpoint entry ID")?;
            let data = entry
                .get("data")
                .ok_or("workflow checkpoint entry omitted data")?;
            Some((entry_id.into(), data.clone()))
        }
        _ => return Err("host returned unexpected workflow checkpoint entries".into()),
    };
    Ok(Branch { leaf, entry })
}

pub fn checkpoint(
    runtime: &impl Runtime,
    session_id: &str,
    custom_type: &str,
    branch: &Branch,
    data: &impl serde::Serialize,
) -> Result<String> {
    bound(data, 16 * 1024, "workflow checkpoint")?;
    let response = runtime.call(
        RuntimeActionId::AppendEntry,
        json!({
            "customType": custom_type,
            "data": data,
            "expected": {
                "sessionId":session_id, "leafId":branch.leaf,
                "customType":custom_type, "entryId":branch.entry.as_ref().map(|(id, _)| id)
            }
        }),
    )?;
    if response["scoped"] != true {
        return Err("host did not confirm a conditional workflow checkpoint".into());
    }
    nonempty(&response["entryId"])
        .map(str::to_owned)
        .ok_or_else(|| "host did not acknowledge the workflow checkpoint".into())
}
