use crate::{Control, CoreRequestContext, McpRuntime};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const PAGE_SIZE: usize = 8;
const RESPONSE_MARGIN: Duration = Duration::from_millis(125);

pub(crate) fn list(
    runtime: &McpRuntime,
    context: &CoreRequestContext,
    params: &Value,
    offset: usize,
    control: &Control,
) -> Result<Value, String> {
    let seconds = match params.get("timeoutSeconds") {
        None => 15,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=300).contains(n))
            .ok_or("timeoutSeconds must be an integer from 1 to 300")?,
    };
    // Leave time to join workers and serialize the page after network I/O ends.
    let deadline = Instant::now() + Duration::from_secs(seconds) - RESPONSE_MARGIN;
    let listed = runtime.list(context, params, control)?;
    let servers = listed["servers"]
        .as_array()
        .ok_or("MCP config returned no server list")?;
    let page: Vec<_> = servers
        .iter()
        .skip(offset)
        .take(PAGE_SIZE)
        .cloned()
        .collect();
    let results = std::thread::scope(|scope| {
        let jobs: Vec<_> = page
            .into_iter()
            .map(|mut server| {
                scope.spawn(move || {
                    if server["enabled"] != true {
                        server["status"] = json!("disabled");
                        return server;
                    }
                    let target =
                        json!({"configPath":params["configPath"],"server":server["server"]});
                    let result = runtime.probe(context, &target, control, deadline);
                    describe(server, result, deadline, seconds)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().expect("MCP probe worker panicked"))
            .collect::<Vec<_>>()
    });

    control.check()?;
    let mut result = json!({"servers":results});
    if offset + PAGE_SIZE < servers.len() {
        result["nextOffset"] = json!(offset + PAGE_SIZE);
    }
    Ok(result)
}

fn describe(
    mut server: Value,
    result: Result<Vec<crate::Tool>, String>,
    deadline: Instant,
    seconds: u64,
) -> Value {
    match result {
        Ok(tools) => {
            server["status"] = json!("ready");
            server["toolCount"] = json!(tools.len());
            let names: Vec<_> = tools
                .iter()
                .map(|tool| tool.name.as_str())
                .filter(|name| !name.trim().is_empty() && name.len() <= 200)
                .take(30)
                .collect();
            if names.len() < tools.len() {
                server["toolsTruncated"] = json!(true);
            }
            server["tools"] = json!(names);
        }
        Err(error) => {
            server["status"] = json!("failed");
            let (reason, stderr) = error
                .split_once("\nMCP server stderr:\n")
                .unwrap_or((&error, ""));
            server["error"] = if Instant::now() >= deadline {
                json!(format!("MCP probe timed out after {seconds} seconds"))
            } else {
                json!(first_line(reason))
            };
            if !stderr.is_empty() {
                server["stderr"] = json!(first_line(stderr));
            }
        }
    }
    server
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect()
}
