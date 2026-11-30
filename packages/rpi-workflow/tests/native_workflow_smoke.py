"""Run the workflow and Todo extensions on a real rpi with a local model fixture."""

import argparse
from copy import deepcopy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import tempfile
import threading
import uuid

PACKAGE = Path(__file__).resolve().parents[1]
Rpc = runpy.run_path(str(PACKAGE.parent / "rpi-todo/tests/native_todo_smoke.py"))["Rpc"]


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        message = request["messages"][-1]
        if message["role"] == "user":
            content = message["content"]
            if isinstance(content, list):
                content = "".join(part.get("text", "") for part in content)
            arguments = json.loads(content)
            delta = {"tool_calls": [{
                "index": 0, "id": f"fixture-{uuid.uuid4().hex}", "type": "function",
                "function": {"name": "workflow", "arguments": json.dumps(arguments)},
            }]}
            finish = "tool_calls"
        else:
            assert message["role"] == "tool", message
            delta = {"content": "Fixture completed."}
            finish = "stop"
        events = [{"choices": [{"index": 0, "delta": part, "finish_reason": reason}]}
                  for part, reason in [({"role": "assistant"}, None), (delta, None), ({}, finish)]]
        data = ("".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def workflow(rpc, error=False, **arguments):
    accepted = rpc.call("prompt", message=json.dumps(arguments))
    assert accepted["accepted"], accepted
    results = []
    while True:
        event = rpc.output.get(timeout=15)
        if event["type"] == "tool_execution_end" and event["toolName"] == "workflow":
            assert event["isError"] == error, event
            results.append(event["result"]["details"])
        if event["type"] == "agent_settled":
            assert event["outcome"] == "completed", (event, rpc.errors)
            assert len(results) == 1, results
            return results[0]


def branch(rpc, kind, limit=1):
    result = rpc.call("get_session_branch", customTypes=[kind], limit=limit, order="newestFirst")
    assert result["filtered"] is True, result
    return result["entries"]


def smoke(rpi, workflow_plugin, todo_plugin):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="rpi-workflow-native-") as work:
            root = Path(work)
            agent = root / "agent"
            agent.mkdir()
            (agent / "models.json").write_text(json.dumps({"providers": {"fixture": {
                "api": "openai-completions", "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
                "apiKey": "fixture-only", "models": [{"id": "fixture", "name": "fixture",
                    "reasoning": False, "input": ["text"], "contextWindow": 32768, "maxTokens": 1024}]
            }}}), encoding="utf-8")
            (agent / "settings.json").write_text(json.dumps({"defaultProvider": "fixture",
                "defaultModel": "fixture", "defaultThinkingLevel": "off"}), encoding="utf-8")
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(("RPI_", "PI_")) and not key.endswith(("_API_KEY", "_AUTH_TOKEN"))}
            env.update(RPI_CODING_AGENT_DIR=str(agent), RPI_OFFLINE="1")
            command = [str(rpi), "--mode", "rpc", "--offline", "--local-only",
                       "--extension", str(workflow_plugin), "--extension", str(todo_plugin),
                       "--session-dir", str(root / "sessions"), "--no-builtin-tools", "--no-skills",
                       "--no-context-files", "--no-prompt-templates", "--approve"]
            template = json.loads((PACKAGE / "examples/todo-follow-up.json").read_text(encoding="utf-8"))
            workflow_id = "follow-up"
            journal = f"rpi-workflow-v1.{workflow_id}"
            rpc = Rpc(command, env, root)
            try:
                assert workflow(rpc, action="list")["workflows"] == []
                assert not (root / ".rpi" / "workflows").exists()
                created = workflow(rpc, action="create", id=workflow_id, template=template)
                assert created["revision"] == 1 and created["template"] == {"id": "todo/follow-up", "version": 1}
                assert workflow(rpc, action="check", id=workflow_id)["healthy"] is True
                for missing in ({}, None):
                    bad = workflow(rpc, action="check", id=workflow_id, input=missing)
                    assert bad["healthy"] is False and bad["steps"][1]["errors"], bad
                good = workflow(rpc, action="check", id=workflow_id, input={"text": "Follow up"})
                assert good["healthy"] is True and len(good["steps"]) == 3, good
                assert branch(rpc, journal) == [] and branch(rpc, "todo-state") == []

                first = workflow(rpc, action="run", id=workflow_id, input={"text": "Follow up"})
                assert first["status"] == "completed" and first["completedSteps"] == ["list", "add", "mark"], first
                assert first["output"]["todos"] == [{
                    "id": 0, "text": "Follow up", "done": False, "status": "in_progress"
                }], first
                checkpoints = branch(rpc, journal, limit=7)
                boundary = checkpoints[0]["id"]
                dispatch = next(entry["id"] for entry in checkpoints
                                if entry["data"]["phase"] == "in_progress"
                                and entry["data"]["completedSteps"] == 2)

                changed = deepcopy(template["definition"])
                changed["steps"][-1]["arguments"]["status"] = "completed"
                updated = workflow(rpc, action="update", id=workflow_id, expectedRevision=1, definition=changed)
                assert updated["revision"] == 2 and updated["template"] == created["template"]
                stale = workflow(rpc, error=True, action="update", id=workflow_id, expectedRevision=1, definition=changed)
                assert "revision conflict" in stale["error"], stale
                assert workflow(rpc, action="get", id=workflow_id, revision=1) == created
                assert workflow(rpc, action="get", id=workflow_id) == updated
                assert workflow(rpc, action="status", id=workflow_id)["revision"] == 1
                second = workflow(rpc, action="run", id=workflow_id, revision=2, input={"text": "Second"})
                assert second["status"] == "completed" and second["revision"] == 2, second
                assert second["output"]["todos"][1]["status"] == "completed", second

                assert rpc.call("navigate", targetId=boundary)["outcome"] == "completed"
                status = workflow(rpc, action="status", id=workflow_id)
                assert status["runId"] == first["runId"] and status["revision"] == 1, status
                assert workflow(rpc, action="get", id=workflow_id)["revision"] == 2
                # Branch at the persisted dispatch boundary, before the completion checkpoint.
                assert rpc.call("navigate", targetId=dispatch)["outcome"] == "completed"
                uncertain = workflow(rpc, action="status", id=workflow_id)
                assert uncertain["runId"] == first["runId"] and uncertain["revision"] == 1, uncertain
                assert uncertain["status"] == "outcome_unconfirmed", uncertain
                assert uncertain["unconfirmedStep"] == "mark" and uncertain["completedSteps"] == ["list", "add"], uncertain
                todo_state = branch(rpc, "todo-state")
                assert todo_state, "the Todo addition should already exist at dispatch"
            finally:
                rpc.close()

            transcripts = [file for file in (root / "sessions").rglob("*.jsonl")
                           if not file.name.endswith(".progress.jsonl")]
            assert len(transcripts) == 1, transcripts
            reopened = Rpc(command + ["--session", str(transcripts[0])], env, root)
            try:
                assert workflow(reopened, action="status", id=workflow_id) == uncertain
                refused = workflow(reopened, error=True, action="run", id=workflow_id, input={"text": "Retry"})
                assert refused["runId"] == first["runId"] and "unconfirmed" in refused["error"], refused
                assert branch(reopened, "todo-state") == todo_state
                assert branch(reopened, journal)[0]["id"] == dispatch
                assert workflow(reopened, action="get", id=workflow_id, revision=1) == created
                assert workflow(reopened, action="get", id=workflow_id)["revision"] == 2
                retry = workflow(reopened, action="run", id=workflow_id, revision=1,
                                 input={"text": "Restarted"}, acknowledgeRunId=first["runId"])
                assert retry["status"] == "completed" and retry["revision"] == 1, retry
                assert retry["runId"] != first["runId"], retry
                added = retry["output"]["todos"][1]
                assert added["text"] == "Restarted" and added["status"] == "in_progress", retry
            finally:
                reopened.close()
            print("PASS: template import, read-only preflight, cross-extension calls, immutable revisions, branch recovery, and acknowledged restart")
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpi", type=Path, required=True)
    parser.add_argument("--workflow", type=Path, required=True)
    parser.add_argument("--todo", type=Path, required=True)
    args = parser.parse_args()
    smoke(args.rpi.resolve(), args.workflow.resolve(), args.todo.resolve())
