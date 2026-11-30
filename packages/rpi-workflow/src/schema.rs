use rpi_plugin_sdk::{StableToolSchema, StbString};
use serde_json::{json, Value};

fn definition() -> Value {
    json!({
        "type":"object", "required":["steps"], "additionalProperties":false,
        "properties": {
            "description":{"type":"string","description":"Optional purpose. Up to 2048 UTF-8 bytes."},
            "steps":{"type":"array","minItems":1,"maxItems":32,"items":{
                "type":"object","required":["id","tool"],"additionalProperties":false,
                "properties":{
                    "id":{"type":"string","pattern":"^[a-z][a-z0-9-]{0,63}$","description":"Unique step ID."},
                    "tool":{"type":"string","description":"Name of an active rpi tool to call."},
                    "arguments":{"type":"object","description":"JSON object passed to the tool. Any value can use {\"$input\":\"/field\"} or {\"$step\":{\"id\":\"earlier-step\",\"pointer\":\"/field\"}} to read workflow input or earlier structured tool details. Empty JSON Pointer selects the whole value."}
                }
            }}
        }
    })
}

pub fn tool() -> StableToolSchema {
    let schema = json!({
        "type":"object", "required":["action"], "additionalProperties":true,
        "x-rpi-execution-mode":"sequential", "x-rpi-result-envelope":1,
        "properties": {
            "action":{"type":"string","enum":["create","update","list","get","check","run","status"]},
            "id":{"type":"string","pattern":"^[a-z][a-z0-9-]{0,63}$","description":"Project workflow ID. Required except for list."},
            "definition":definition(),
            "template":{
                "type":"object","required":["schemaVersion","id","version","definition"],"additionalProperties":false,
                "description":"Reusable template supplied by another extension or package. Create accepts exactly one of definition or template.",
                "properties":{
                    "schemaVersion":{"type":"integer","enum":[1]},
                    "id":{"type":"string","description":"Template identity in namespace/name form."},
                    "version":{"type":"integer","minimum":1},
                    "definition":definition()
                }
            },
            "expectedRevision":{"type":"integer","minimum":1,"description":"Required for update, along with the full definition. Use the latest revision from get."},
            "revision":{"type":"integer","minimum":1,"description":"Select an immutable revision for get, check or run. Defaults to latest."},
            "after":{"type":"string","description":"Pass the previous list page's nextAfter cursor."},
            "limit":{"type":"integer","minimum":1,"maximum":50,"default":25,"description":"Maximum number of workflows returned by list."},
            "input":{"description":"JSON input for run or optional input validation by check. Up to 64 KiB encoded."},
            "timeoutMs":{"type":"integer","minimum":1,"maximum":120000,"default":30000,"description":"Total run deadline in milliseconds. Child calls are cancellable and may have effects."},
            "acknowledgeRunId":{"type":"string","description":"Run only. Exact unconfirmed run ID from status. Use only after the user has reconciled the unresolved effects and explicitly authorized a fresh run from step one."}
        }
    });
    StableToolSchema {
        name: StbString::from_string(crate::TOOL.into()),
        description: StbString::from_string(
            "Manage reusable project workflows of sequential rpi tool calls. create requires id and exactly one of definition or a versioned template. update requires id, expectedRevision, and full definition, and creates a new immutable revision. list pages latest revisions. get reads one revision. check reads the definition and tests references and active tool availability without running steps. run pins the selected revision and invokes its tools under host permissions and cancellation. status reads the latest run checkpoint for the workflow in the active session branch. An outcome_unconfirmed step might already have had side effects. Reconcile it before authorizing a new run. Stored run checkpoints do not include input or tool outputs.".into(),
        ),
        parameters: StbString::from_string(schema.to_string()),
    }
}
