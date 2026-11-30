#![forbid(unsafe_code)]

mod definition;
mod host;
mod project;
mod run;
mod schema;
#[cfg(test)]
mod tests;

use crate::definition::{Definition, Result, Template, SCHEMA_VERSION};
use crate::host::{Budget, Invocation, RuntimeFns};
use crate::project::Project;
use rpi_plugin_sdk::handles::ToolHandles;
use rpi_plugin_sdk::{StbString, StepHandle, StepResult, ToolPartialCb};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TOOL: &str = "workflow";
const MAX_REQUEST_BYTES: usize = 144 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

// The plugin stores callback functions only. All session authority comes from
// the current host invocation, and all run state comes from its active branch.
static HOST: Mutex<Option<RuntimeFns>> = Mutex::new(None);
static JOBS: ToolHandles<Job> = ToolHandles::new();

struct Job {
    receiver: Receiver<Result<Reply>>,
    worker: Option<JoinHandle<()>>,
    completed: bool,
}

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Request {
    Create {
        id: String,
        definition: Option<Definition>,
        template: Option<Template>,
    },
    Update {
        id: String,
        expected_revision: u32,
        definition: Definition,
    },
    List {
        after: Option<String>,
        limit: Option<usize>,
    },
    Get {
        id: String,
        revision: Option<u32>,
    },
    Check {
        id: String,
        revision: Option<u32>,
        #[serde(default, deserialize_with = "provided_input")]
        input: Option<Value>,
    },
    Run {
        id: String,
        revision: Option<u32>,
        input: Option<Value>,
        timeout_ms: Option<u64>,
        acknowledge_run_id: Option<String>,
    },
    Status {
        id: String,
    },
}

fn provided_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl Request {
    fn parse(mut params: Value) -> Result<Self> {
        params
            .as_object_mut()
            .ok_or("workflow arguments must be an object")?
            .remove("__rpi");
        serde_json::from_value(params).map_err(|error| format!("invalid workflow request: {error}"))
    }

    fn timeout(&self) -> Result<Duration> {
        let ms = match self {
            Self::Run {
                timeout_ms: Some(ms),
                ..
            } => *ms,
            _ => DEFAULT_TIMEOUT_MS,
        };
        if !(1..=120_000).contains(&ms) {
            return Err("timeoutMs must be 1–120000".into());
        }
        Ok(Duration::from_millis(ms))
    }
}

fn execute_request(request: Request, host: &Invocation, budget: &Budget<'_>) -> Result<Reply> {
    budget.check()?;
    if let Request::Status { id } = &request {
        return run::status(host, host.session_id()?, id);
    }
    let project = Project::new(Path::new(&host.cwd))?;
    match request {
        Request::Create {
            id,
            definition,
            template,
        } => {
            let (definition, origin) = match (definition, template) {
                (Some(definition), None) => (definition, None),
                (None, Some(template)) => {
                    if template.schema_version != SCHEMA_VERSION {
                        return Err("unsupported workflow template schemaVersion".into());
                    }
                    (
                        template.definition,
                        Some(definition::TemplateOrigin {
                            id: template.id,
                            version: template.version,
                        }),
                    )
                }
                _ => return Err("create requires exactly one of definition or template".into()),
            };
            Ok(Reply::ok(json!(
                project.write(id, None, definition, origin)?
            )))
        }
        Request::Update {
            id,
            expected_revision,
            definition,
        } => Ok(Reply::ok(json!(project.write(
            id,
            Some(expected_revision),
            definition,
            None
        )?))),
        Request::List { after, limit } => Ok(Reply::ok(json!(
            project.list(after.as_deref(), limit.unwrap_or(25))?
        ))),
        Request::Get { id, revision } => Ok(Reply::ok(json!(project.get(&id, revision)?))),
        Request::Check {
            id,
            revision,
            input,
        } => {
            if let Some(input) = &input {
                run::validate_input(input)?;
            }
            run::check(host, budget, &project.get(&id, revision)?, input.as_ref())
        }
        Request::Run {
            id,
            revision,
            input,
            acknowledge_run_id,
            ..
        } => {
            let input = input.unwrap_or(Value::Null);
            run::validate_input(&input)?;
            run::execute(
                host,
                budget,
                run::Launch {
                    project: &project,
                    session_id: host.session_id()?,
                    saved: &project.get(&id, revision)?,
                    input: &input,
                    acknowledge_run_id: acknowledge_run_id.as_deref(),
                },
            )
        }
        Request::Status { .. } => unreachable!("status reads only branch state"),
    }
}

struct Reply {
    details: Value,
    error: Option<String>,
    terminate: bool,
}

impl Reply {
    fn ok(details: Value) -> Self {
        Self {
            details,
            error: None,
            terminate: false,
        }
    }

    fn error(details: Value, error: &str) -> Self {
        Self {
            details,
            error: Some(host::bounded_text(error, 1024).into()),
            terminate: false,
        }
    }

    fn with_termination(mut self, terminate: bool) -> Self {
        self.terminate = terminate;
        self
    }

    fn encode(mut self) -> String {
        let is_error = self.error.is_some();
        if let Some(error) = self.error {
            self.details["error"] = json!(error);
        }
        let mut text = self.details.to_string();
        if text.len() > definition::MAX_DEFINITION_BYTES + 4096 {
            if let Some(output) = self
                .details
                .as_object_mut()
                .and_then(|details| details.remove("output"))
            {
                text = format!(
                    "{}\nThe full output is in structured details.",
                    self.details
                );
                self.details["output"] = output;
            }
        }
        json!({"$rpiToolResult":1,"isError":is_error,
            "result":{"content":[{"type":"text","text":text}],"details":self.details,"terminate":self.terminate}}).to_string()
    }
}

rpi_plugin_sdk::execute_handler!(fn execute(_tool_call_id, params) {
    rpi_plugin_sdk::guard(|| {
        let raw = params.to_string_lossy();
        drop(params);
        let functions = *HOST.lock().unwrap_or_else(|error| error.into_inner());
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new().name("rpi-workflow".into()).spawn(move || {
            let result = rpi_plugin_sdk::guard(|| {
                let functions = functions.ok_or("workflow host bridge is unavailable")?;
                if raw.len() > MAX_REQUEST_BYTES {
                    return Err("workflow request exceeds 144 KiB".into());
                }
                let params = serde_json::from_str::<Value>(&raw).map_err(|_| "invalid workflow JSON")?;
                let host = Invocation::bind(functions, &params)?;
                let request = Request::parse(params)?;
                let deadline = Instant::now() + request.timeout()?;
                execute_request(request, &host, &Budget { cancelled: &signal, deadline })
            }).unwrap_or_else(|_| Err("workflow worker panicked".into()));
            let _ = sender.send(result);
        });
        match worker {
            Ok(worker) => JOBS.insert_with_cancel(Job { receiver, worker: Some(worker), completed: false }, cancelled),
            Err(_) => std::ptr::null_mut(),
        }
    }).unwrap_or(std::ptr::null_mut())
});

extern "C" fn poll(
    handle: StepHandle,
    _: Option<ToolPartialCb>,
    _: *mut std::ffi::c_void,
) -> StepResult {
    rpi_plugin_sdk::guard(|| {
        let Some(entry) = JOBS.get(handle) else {
            return StepResult::err(StbString::from_string("invalid workflow handle".into()));
        };
        let mut job = entry.lock();
        if job.completed {
            return StepResult::err(StbString::from_string(
                "workflow polled after completion".into(),
            ));
        }
        match job.receiver.try_recv() {
            Ok(result) => {
                job.completed = true;
                let reply =
                    result.unwrap_or_else(|error| Reply::error(json!({"status":"error"}), &error));
                StepResult::done(StbString::from_string(reply.encode()))
            }
            Err(TryRecvError::Empty) => StepResult::pending(StbString::empty()),
            Err(TryRecvError::Disconnected) => {
                job.completed = true;
                StepResult::err(StbString::from_string(
                    "workflow worker disconnected".into(),
                ))
            }
        }
    })
    .unwrap_or_else(|_| StepResult::err(StbString::from_string("workflow poll panicked".into())))
}

extern "C" fn cancel(handle: StepHandle) {
    let _ = rpi_plugin_sdk::guard(|| JOBS.cancel(handle));
}

extern "C" fn destroy(handle: StepHandle) {
    let _ = rpi_plugin_sdk::guard(|| {
        JOBS.cancel(handle);
        if let Some(entry) = JOBS.remove(handle) {
            let worker = entry.lock().worker.take();
            if let Some(worker) = worker {
                let _ = worker.join();
            }
        }
    });
}

rpi_plugin_sdk::export_plugin!(|api| {
    let Some(register) = api.register_tool else {
        return 1;
    };
    *HOST.lock().unwrap_or_else(|error| error.into_inner()) = Some(RuntimeFns {
        action: api.runtime_action,
        free: api.free_string,
    });
    register(
        &schema::tool(),
        execute,
        poll,
        cancel,
        destroy,
        rpi_plugin_sdk::callbacks::free_string,
    )
});
