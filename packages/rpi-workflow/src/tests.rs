use crate::definition::{Definition, Outputs, Revision, SCHEMA_VERSION};
use crate::host::{Budget, Runtime};
use crate::project::Project;
use crate::run::{self, Launch};
use crate::Request;
use rpi_plugin_sdk::RuntimeActionId;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn definition() -> Definition {
    serde_json::from_value(json!({"steps":[
        {"id":"fetch","tool":"record","arguments":{"field":{"$input":"/key~1with-slash"}}},
        {"id":"store","tool":"record","arguments":{"nested":[{"$step":{"id":"fetch","pointer":"/key"}}]}}
    ]})).unwrap()
}

#[test]
fn references_are_typed_backward_and_bounded() {
    let mut definition = definition();
    definition.validate().unwrap();
    let mut outputs = Outputs::new();
    outputs.insert("fetch".into(), json!({"key":{"runtimeKey":15}}));
    let input = json!({"key/with-slash":42});
    assert_eq!(
        definition.steps[0].arguments(&input, &outputs).unwrap()["field"],
        42
    );
    assert_eq!(
        definition.steps[1].arguments(&input, &outputs).unwrap()["nested"],
        json!([{"runtimeKey":15}])
    );
    assert!(definition.steps[0].check_input(Some(&json!({}))).is_err());
    definition.steps[0]
        .arguments
        .insert("field".into(), json!({"$step":{"id":"store","pointer":""}}));
    assert!(definition.validate().unwrap_err().contains("earlier step"));
    definition.steps[0]
        .arguments
        .insert("field".into(), json!({"$input":"/invalid~2"}));
    assert!(definition.validate().unwrap_err().contains("escapes"));
    definition.steps[0]
        .arguments
        .insert("field".into(), json!({"$input":""}));
    definition.steps[0]
        .arguments
        .insert("again".into(), json!({"$input":""}));
    assert!(definition.steps[0]
        .arguments(&json!("a".repeat(35_000)), &outputs)
        .is_err());
}

#[test]
fn update_publishes_one_version_across_competing_writers() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new(dir.path()).unwrap();
    project.list(None, 1).unwrap();
    assert!(!dir.path().join(".rpi").exists());
    project
        .write("pipeline".into(), None, definition(), None)
        .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let results = std::thread::scope(|scope| {
        let launch = |description: &'static str| {
            let barrier = barrier.clone();
            let project = &project;
            scope.spawn(move || {
                let mut changed = definition();
                changed.description = description.into();
                barrier.wait();
                project.write("pipeline".into(), Some(1), changed, None)
            })
        };
        let one = launch("first writer");
        let two = launch("second writer");
        [one.join().unwrap(), two.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|error| error.contains("conflict")));
    assert_eq!(
        project.get("pipeline", Some(1)).unwrap().definition,
        definition()
    );
    assert_eq!(project.get("pipeline", None).unwrap().revision, 2);
    assert!(project.get("pipeline", Some(3)).is_err());
}

#[test]
fn list_paginates_workspaces_with_more_than_1024_workflows() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new(dir.path()).unwrap();
    let root = dir.path().join(".rpi/workflows");
    std::fs::create_dir_all(&root).unwrap();
    for index in (0..1025).rev() {
        let path = root.join(format!("workflow-job-{index:04}"));
        std::fs::create_dir(&path).unwrap();
        let revision = Revision {
            schema_version: SCHEMA_VERSION,
            id: format!("job-{index:04}"),
            revision: 1,
            template: None,
            definition: definition(),
        };
        std::fs::write(path.join("v1.json"), serde_json::to_vec(&revision).unwrap()).unwrap();
    }
    // An unfinished creation has a directory but no published revision.
    std::fs::create_dir(root.join("workflow-incomplete")).unwrap();
    let first = serde_json::to_value(project.list(None, 1).unwrap()).unwrap();
    assert_eq!(
        first,
        json!({"workflows":[{"id":"job-0000","revision":1}],"nextAfter":"job-0000"})
    );
    let next = serde_json::to_value(project.list(first["nextAfter"].as_str(), 1).unwrap()).unwrap();
    assert_eq!(next["workflows"][0]["id"], "job-0001");
    let last = serde_json::to_value(project.list(Some("job-1023"), 1).unwrap()).unwrap();
    assert_eq!(
        last,
        json!({"workflows":[{"id":"job-1024","revision":1}],"nextAfter":null})
    );
}

#[test]
fn project_and_step_ids_cannot_reference_internal_paths_or_recursive_tools() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new(dir.path()).unwrap();
    assert!(project
        .write("../escape".into(), None, definition(), None)
        .is_err());
    let mut definition = definition();
    definition.steps[0].tool = "workflow".into();
    assert!(definition.validate().unwrap_err().contains("recursive"));
    assert!(!dir.path().join(".rpi").exists());
}

#[test]
fn host_metadata_is_read_separately_from_request_fields() {
    let request = Request::parse(
        json!({"action":"update","id":"pipeline","expectedRevision":1,
        "definition":definition(),"__rpi":{"cwd":"/workspace"}}),
    )
    .unwrap();
    assert!(matches!(
        request,
        Request::Update {
            expected_revision: 1,
            ..
        }
    ));
    assert!(Request::parse(json!({"action":"list","cwd":"/other"})).is_err());
}

#[test]
fn replies_keep_definitions_visible_and_large_outputs_structured() {
    let definition = json!({"definition":{"steps":[{"arguments":{"text":"x".repeat(3000)}}]}});
    let saved = crate::Reply::ok(definition.clone()).encode();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        saved["result"]["content"][0]["text"],
        definition.to_string()
    );

    let details = json!({"status":"completed","output":"x".repeat(80_000)});
    let report = crate::Reply::ok(details.clone()).encode();
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["result"]["details"], details);
    assert!(report["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("{\"status\":\"completed\"}"));
}

#[derive(Default)]
struct State {
    entries: Vec<Value>,
    starts: Vec<Value>,
    operations: Vec<String>,
    reject_completion: bool,
    lose_child: bool,
    child_error: bool,
    terminal: bool,
    tools_unavailable: bool,
}

#[derive(Default)]
struct Host {
    state: RefCell<State>,
    cancelled: AtomicBool,
}

impl Runtime for Host {
    fn call(&self, action: RuntimeActionId, args: Value) -> crate::definition::Result<Value> {
        let mut state = self.state.borrow_mut();
        match action {
            RuntimeActionId::GetSessionBranch => {
                let entries: Vec<_> = state.entries.iter().rev().take(1).collect();
                Ok(
                    json!({"filtered":true,"scopedAppend":true,"sessionId":"session","leafId":entries.first().map(|entry| &entry["id"]),"entries":entries}),
                )
            }
            RuntimeActionId::AppendEntry => {
                let last = state
                    .entries
                    .last()
                    .map_or(Value::Null, |entry| entry["id"].clone());
                assert_eq!(args["expected"]["entryId"], last);
                assert_eq!(args["expected"]["leafId"], last);
                assert_eq!(args["expected"]["sessionId"], "session");
                assert_eq!(args["expected"]["customType"], args["customType"]);
                if state.reject_completion && args["data"]["completedSteps"] == 1 {
                    return Err("fixture lost checkpoint write".into());
                }
                let id = format!("checkpoint-{}", state.entries.len());
                state.entries.push(json!({"type":"custom","customType":args["customType"],"id":id,"data":args["data"]}));
                Ok(json!({"scoped":true,"entryId":id}))
            }
            RuntimeActionId::ToolProgram => {
                let op = args["op"].as_str().unwrap();
                state.operations.push(op.to_owned());
                match op {
                    "list" => {
                        let tools = if state.tools_unavailable {
                            json!([])
                        } else {
                            json!([{"name":"record","parameters":{"type":"object"}}])
                        };
                        Ok(
                            json!({"protocolVersion":1,"capabilities":{"resultEnvelope":1,"hostAccounting":1,"parentProgress":1,"losslessValues":1},"tools":tools,"nextOffset":null}),
                        )
                    }
                    "start" => {
                        assert_eq!(
                            state.entries.last().unwrap()["data"]["phase"],
                            "in_progress"
                        );
                        state.starts.push(args["arguments"].clone());
                        Ok(json!({"requestId":"child","status":"running"}))
                    }
                    "poll" if state.lose_child => {
                        self.cancelled.store(true, Ordering::Release);
                        Ok(json!({"requestId":"child","status":"running"}))
                    }
                    "poll" => Ok(
                        json!({"requestId":"child","status":"done","isError":state.child_error,
                        "result":{"details":{"key":123},"terminate":state.terminal}}),
                    ),
                    "cancel" | "dispose" => Ok(json!({"requestId":"child"})),
                    _ => panic!("unexpected tool operation {op}"),
                }
            }
            _ => panic!("unexpected action {action:?}"),
        }
    }
}

fn saved() -> Revision {
    Revision {
        schema_version: SCHEMA_VERSION,
        id: "pipeline".into(),
        revision: 2,
        template: None,
        definition: definition(),
    }
}

fn budget(host: &Host) -> Budget<'_> {
    Budget {
        cancelled: &host.cancelled,
        deadline: Instant::now() + Duration::from_secs(5),
    }
}

fn execute(host: &Host, project: &Project, acknowledgment: Option<&str>) -> crate::Reply {
    run::execute(
        host,
        &budget(host),
        Launch {
            project,
            session_id: "session",
            saved: &saved(),
            input: &json!({"key/with-slash":42}),
            acknowledge_run_id: acknowledgment,
        },
    )
    .unwrap()
}

#[test]
fn missing_tool_preflight_has_no_effect_and_reports_the_steps() {
    let host = Host::default();
    host.state.borrow_mut().tools_unavailable = true;
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new(dir.path()).unwrap();
    let check = run::check(&host, &budget(&host), &saved(), None).unwrap();
    assert_eq!(check.details["healthy"], false);
    assert!(check.details["steps"][0]["errors"][0]
        .as_str()
        .unwrap()
        .contains("unavailable"));
    assert_eq!(
        execute(&host, &project, None).details["status"],
        "preflight_failed"
    );
    assert!(!dir.path().join(".rpi").exists());
    assert!(host.state.borrow().entries.is_empty());
    assert!(host.state.borrow().starts.is_empty());
}

#[test]
fn lost_completion_write_never_relaunches_a_step() {
    let host = Host::default();
    host.state.borrow_mut().reject_completion = true;
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new(dir.path()).unwrap();
    let result = execute(&host, &project, None);
    assert!(result
        .error
        .as_deref()
        .unwrap()
        .contains("checkpoint write"));
    assert_eq!(host.state.borrow().starts.len(), 1);
    assert_eq!(
        host.state.borrow().operations,
        ["list", "start", "poll", "dispose"]
    );

    let status = run::status(&host, "session", "pipeline").unwrap().details;
    assert_eq!(status["status"], "outcome_unconfirmed");
    assert_eq!(status["unconfirmedStep"], "fetch");
    assert_eq!(status["completedSteps"], json!([]));
    assert_eq!(status["revision"], 2);
    let refused = execute(&host, &project, Some("wrong-id"));
    assert_eq!(refused.details["runId"], status["runId"]);
    assert_eq!(host.state.borrow().starts.len(), 1);

    host.state.borrow_mut().reject_completion = false;
    let rerun = execute(&host, &project, status["runId"].as_str());
    assert_eq!(rerun.details["status"], "completed");
    assert_ne!(rerun.details["runId"], status["runId"]);
    assert_eq!(
        host.state.borrow().starts.as_slice(),
        [
            json!({"field":42}),
            json!({"field":42}),
            json!({"nested":[123]})
        ]
    );
}

#[test]
fn cancel_disposes_in_flight_child_and_leaves_uncertain_step() {
    let host = Host::default();
    host.state.borrow_mut().lose_child = true;
    let dir = tempfile::tempdir().unwrap();
    let result = execute(&host, &Project::new(dir.path()).unwrap(), None);
    assert_eq!(result.details["status"], "outcome_unconfirmed");
    assert_eq!(
        host.state.borrow().operations,
        ["list", "start", "poll", "cancel", "dispose"]
    );
    assert_eq!(host.state.borrow().starts.len(), 1);
}

#[test]
fn confirmed_child_error_and_termination_stop_the_sequence() {
    for child_error in [true, false] {
        let host = Host::default();
        host.state.borrow_mut().child_error = child_error;
        host.state.borrow_mut().terminal = true;
        let dir = tempfile::tempdir().unwrap();
        let result = execute(&host, &Project::new(dir.path()).unwrap(), None);
        assert!(result.terminate);
        let status = run::status(&host, "session", "pipeline").unwrap().details;
        assert_eq!(
            status["status"],
            if child_error { "failed" } else { "stopped" }
        );
        assert_eq!(
            status["completedSteps"],
            if child_error {
                json!([])
            } else {
                json!(["fetch"])
            }
        );
        assert_eq!(host.state.borrow().starts.len(), 1);
    }
}
