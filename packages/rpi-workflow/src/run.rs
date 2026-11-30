use crate::definition::{
    bound, valid_id, validate_id, Definition, Outputs, Result, Revision, MAX_STEPS, SCHEMA_VERSION,
};
use crate::host::{self, Branch, Budget, Runtime};
use crate::project::Project;
use crate::Reply;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

const MAX_OUTPUT_BYTES: usize = 256 * 1024;

pub fn check(
    runtime: &impl Runtime,
    budget: &Budget<'_>,
    saved: &Revision,
    input: Option<&Value>,
) -> Result<Reply> {
    let tools = host::catalog(runtime, budget)?;
    let checks = diagnostics(&saved.definition, input, &tools);
    let healthy = checks.iter().all(|step| step.errors.is_empty());
    Ok(Reply::ok(
        json!({"id":saved.id,"revision":saved.revision,"healthy":healthy,"steps":checks}),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Diagnostic<'a> {
    step_id: &'a str,
    tool: &'a str,
    errors: Vec<String>,
}

fn diagnostics<'a>(
    definition: &'a Definition,
    input: Option<&Value>,
    tools: &HashSet<String>,
) -> Vec<Diagnostic<'a>> {
    definition
        .steps
        .iter()
        .map(|step| {
            let mut errors = Vec::new();
            if !tools.contains(&step.tool) {
                errors.push("tool is unavailable in the current invocation".into());
            }
            if let Err(error) = step.check_input(input) {
                errors.push(host::bounded_text(&error, 512).into());
            }
            Diagnostic {
                step_id: &step.id,
                tool: &step.tool,
                errors,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Ready,
    InProgress,
    Completed,
    Failed,
    Stopped,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Checkpoint {
    schema_version: u32,
    workflow_id: String,
    revision: u32,
    run_id: String,
    steps: Vec<String>,
    completed_steps: usize,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl Checkpoint {
    fn new(saved: &Revision) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            workflow_id: saved.id.clone(),
            revision: saved.revision,
            run_id: Uuid::new_v4().to_string(),
            steps: saved
                .definition
                .steps
                .iter()
                .map(|step| step.id.clone())
                .collect(),
            completed_steps: 0,
            phase: Phase::Ready,
            reason: None,
        }
    }

    fn parse(data: Value, id: &str) -> Result<Self> {
        let checkpoint: Self =
            serde_json::from_value(data).map_err(|_| "invalid workflow checkpoint")?;
        let total = checkpoint.steps.len();
        let valid_count = match checkpoint.phase {
            Phase::Ready | Phase::InProgress => checkpoint.completed_steps < total,
            Phase::Completed => checkpoint.completed_steps == total,
            Phase::Failed | Phase::Stopped => checkpoint.completed_steps <= total,
        };
        let mut ids = HashSet::new();
        if checkpoint.schema_version != SCHEMA_VERSION
            || checkpoint.workflow_id != id
            || checkpoint.revision == 0
            || Uuid::parse_str(&checkpoint.run_id).is_err()
            || !(1..=MAX_STEPS).contains(&total)
            || !valid_count
            || !checkpoint
                .steps
                .iter()
                .all(|step| valid_id(step) && ids.insert(step))
            || checkpoint
                .reason
                .as_ref()
                .is_some_and(|reason| reason.len() > 512)
        {
            return Err("stored workflow checkpoint has invalid identity or progress".into());
        }
        Ok(checkpoint)
    }

    fn report(&self) -> Value {
        let next = self.steps.get(self.completed_steps);
        let (status, unconfirmed) = match self.phase {
            Phase::Ready => ("between_steps", None),
            Phase::InProgress => ("outcome_unconfirmed", next),
            Phase::Completed => ("completed", None),
            Phase::Failed => ("failed", None),
            Phase::Stopped => ("stopped", None),
        };
        json!({"id":self.workflow_id,"revision":self.revision,"runId":self.run_id,
            "status":status,"completedSteps":self.steps[..self.completed_steps],
            "unconfirmedStep":unconfirmed,"reason":self.reason})
    }
}

struct Journal<'a, R> {
    runtime: &'a R,
    session_id: &'a str,
    custom_type: String,
    head: Option<String>,
}

impl<'a, R: Runtime> Journal<'a, R> {
    fn open(runtime: &'a R, session_id: &'a str, id: &str) -> Result<(Self, Option<Checkpoint>)> {
        validate_id(id)?;
        let custom_type = format!("rpi-workflow-v1.{id}");
        let Branch { entry, .. } = host::branch(runtime, session_id, &custom_type)?;
        let (head, state) = match entry {
            Some((entry, data)) => (Some(entry), Some(Checkpoint::parse(data, id)?)),
            None => (None, None),
        };
        Ok((
            Self {
                runtime,
                session_id,
                custom_type,
                head,
            },
            state,
        ))
    }

    fn append(&mut self, state: &Checkpoint) -> Result<()> {
        let branch = host::branch(self.runtime, self.session_id, &self.custom_type)?;
        if branch.entry.as_ref().map(|(id, _)| id) != self.head.as_ref() {
            return Err("workflow checkpoint changed on the active branch".into());
        }
        self.head = Some(host::checkpoint(
            self.runtime,
            self.session_id,
            &self.custom_type,
            &branch,
            state,
        )?);
        Ok(())
    }
}

pub fn status(runtime: &impl Runtime, session_id: &str, id: &str) -> Result<Reply> {
    let (_, state) = Journal::open(runtime, session_id, id)?;
    Ok(Reply::ok(state.map_or_else(
        || json!({"id":id,"status":"no_run"}),
        |state| state.report(),
    )))
}

pub struct Launch<'a> {
    pub project: &'a Project,
    pub session_id: &'a str,
    pub saved: &'a Revision,
    pub input: &'a Value,
    pub acknowledge_run_id: Option<&'a str>,
}

pub fn execute(runtime: &impl Runtime, budget: &Budget<'_>, launch: Launch<'_>) -> Result<Reply> {
    let tools = host::catalog(runtime, budget)?;
    let checks = diagnostics(&launch.saved.definition, Some(launch.input), &tools);
    if checks.iter().any(|step| !step.errors.is_empty()) {
        return Ok(Reply::error(
            json!({"id":launch.saved.id,"revision":launch.saved.revision,
            "status":"preflight_failed","steps":checks}),
            "workflow preflight failed",
        ));
    }
    budget.check()?;
    let _lock = launch
        .project
        .lock_run(&launch.saved.id, launch.session_id)?;
    let (mut journal, previous) = Journal::open(runtime, launch.session_id, &launch.saved.id)?;
    let needs_ack = previous
        .as_ref()
        .filter(|last| last.phase == Phase::InProgress);
    match (needs_ack, launch.acknowledge_run_id) {
        (Some(last), Some(id)) if last.run_id == id => {}
        (Some(last), _) => {
            return Ok(Reply::error(
                last.report(),
                "The previous step outcome is unconfirmed. Reconcile it before acknowledging its runId for a new run.",
            ));
        }
        (None, Some(_)) => {
            return Err("acknowledgeRunId does not match an unconfirmed run on this branch".into())
        }
        (None, None) => {}
    }
    let mut state = Checkpoint::new(launch.saved);
    journal.append(&state)?;
    let mut outputs = Outputs::new();
    let mut output_bytes = 0;
    for step in &launch.saved.definition.steps {
        let arguments = match budget
            .check()
            .and_then(|()| step.arguments(launch.input, &outputs))
        {
            Ok(arguments) => arguments,
            Err(error) => return Ok(finish_failure(&mut journal, state, &error)),
        };
        let mut candidate = state.clone();
        candidate.phase = Phase::InProgress;
        if let Err(error) = journal.append(&candidate) {
            return Ok(write_error(&state, &error, false));
        }
        state = candidate;
        let outcome = match host::invoke(runtime, budget, &step.tool, arguments) {
            Ok(outcome) => outcome,
            Err(error) => return Ok(Reply::error(state.report(), &error)),
        };
        let mut candidate = state.clone();
        if outcome.is_error {
            candidate.phase = Phase::Failed;
            candidate.reason = Some(format!(
                "tool {} reported an error at step {}",
                step.tool, step.id
            ));
        } else {
            candidate.completed_steps += 1;
            candidate.phase = if candidate.completed_steps == candidate.steps.len() {
                Phase::Completed
            } else if outcome.terminate {
                candidate.reason = Some(format!(
                    "tool {} requested termination at step {}",
                    step.tool, step.id
                ));
                Phase::Stopped
            } else {
                Phase::Ready
            };
            // Keep the step confirmed even if its details exceed the output budget.
            output_bytes += serde_json::to_vec(&outcome.details)
                .map_err(|error| error.to_string())?
                .len();
            if output_bytes > MAX_OUTPUT_BYTES {
                candidate.phase = Phase::Failed;
                candidate.reason =
                    Some("workflow step output exceeds the 256 KiB total limit".into());
            }
        }
        if let Err(error) = journal.append(&candidate) {
            return Ok(write_error(&state, &error, outcome.terminate));
        }
        state = candidate;
        if state.phase == Phase::Failed {
            let error = state.reason.as_deref().unwrap_or("workflow failed");
            return Ok(Reply::error(state.report(), error).with_termination(outcome.terminate));
        }
        if state.phase != Phase::Ready {
            let mut details = state.report();
            details["output"] = outcome.details;
            return Ok(Reply::ok(details).with_termination(outcome.terminate));
        }
        outputs.insert(step.id.clone(), outcome.details);
    }
    Err("workflow has no steps".into())
}

fn finish_failure<R: Runtime>(
    journal: &mut Journal<'_, R>,
    state: Checkpoint,
    error: &str,
) -> Reply {
    let mut failed = state.clone();
    failed.phase = Phase::Failed;
    failed.reason = Some(host::bounded_text(error, 512).into());
    match journal.append(&failed) {
        Ok(()) => Reply::error(failed.report(), error),
        Err(error) => write_error(&state, &error, false),
    }
}

fn write_error(previous: &Checkpoint, error: &str, terminate: bool) -> Reply {
    Reply::error(
        previous.report(),
        &format!("Inspect workflow status before another run. Could not confirm the checkpoint write ({error})."),
    )
    .with_termination(terminate)
}

pub fn validate_input(input: &Value) -> Result<()> {
    bound(
        input,
        crate::definition::MAX_ARGUMENT_BYTES,
        "workflow input",
    )
}
