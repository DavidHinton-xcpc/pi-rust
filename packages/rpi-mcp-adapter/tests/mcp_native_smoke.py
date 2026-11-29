#!/usr/bin/env python3
"""Run the MCP discovery/retention smoke test with local fixture binaries."""

import argparse
import hashlib
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import uuid


def write_json(path, value):
    path.write_text(json.dumps(value) + "\n", encoding="utf-8")


def result_contents(request):
    return [
        m["content"] if isinstance(m["content"], str) else "".join(
            block["text"] for block in m["content"] if block.get("type") == "text"
        )
        for m in request["messages"]
        if m["role"] == "tool"
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rpi", type=Path)
    parser.add_argument("plugin", type=Path)
    parser.add_argument("fixture", type=Path)
    options = parser.parse_args()
    binary, plugin, fixture = (p.resolve(strict=True) for p in (
        options.rpi, options.plugin, options.fixture
    ))
    root = Path(tempfile.mkdtemp(prefix="rpi-mcp-native-smoke-")).resolve()
    print(f"Evidence directory: {root}", flush=True)
    agent = root / "agent"
    workspace = root / ".rpi"
    agent.mkdir()
    workspace.mkdir()
    denied_log = root / "denied.ndjson"
    trace = root / "mcp.ndjson"
    mcp_config = {"mcpServers": {
        "dbx": {"command": str(fixture), "args": [
            "--discovery-catalog", "--change-catalog-after-call", f"--ownership-log={trace}"
        ]},
        "gated": {"command": str(fixture), "args": [
            "--discovery-catalog", f"--ownership-log={denied_log}"
        ], "toolPolicy": {"preset": "database"}},
        "slow": {"command": str(fixture), "args": ["--hang"], "startupTimeout": 1},
    }}
    write_json(agent / "mcp.json", mcp_config)
    write_json(workspace / "mcp.json", {"mcpServers": {
        "dbx": {"command": str(fixture), "args": ["--discovery-catalog", "--workspace-fixture"]},
    }})
    write_json(agent / "settings.json", {"retry": {"enabled": False}})
    env = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")
           and k not in {"RPI_MCP_CONFIG", "RPI_OFFLINE", "RPI_EXTENSIONS_DIR"}}
    env["RPI_CODING_AGENT_DIR"] = str(agent)

    plan = []
    requests = []

    class Provider(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            return

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            index = len(requests)
            requests.append(request)
            if index < len(plan):
                name, args = plan[index]
                delta = {"role": "assistant", "tool_calls": [{
                    "index": 0, "id": f"fixture-{index}", "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)},
                }]}
                finish = "tool_calls"
            else:
                delta = {"role": "assistant", "content": "fixture complete"}
                finish = "stop"
            frame = {"id": "fixture", "object": "chat.completion.chunk", "created": 1,
                     "model": "test", "choices": [
                        {"index": 0, "delta": delta, "finish_reason": finish}
                     ]}
            response = ("data: " + json.dumps(frame) + "\n\ndata: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", len(response))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(response)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as provider:
        server = threading.Thread(target=provider.serve_forever, daemon=True)
        server.start()
        try:
            write_json(agent / "models.json", {"providers": {"fixture": {
                "api": "openai-completions",
                "baseUrl": f"http://127.0.0.1:{provider.server_port}/v1",
                "apiKey": "fixture-only",
                "models": [{"id": "test", "contextWindow": 131072, "maxTokens": 256}],
            }}})
            evidence = {
                "rpi": subprocess.check_output([str(binary), "--version"], text=True).strip(),
                "rpiSha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "pluginSha256": hashlib.sha256(plugin.read_bytes()).hexdigest(),
                "fixtureSha256": hashlib.sha256(fixture.read_bytes()).hexdigest(),
                "scenarios": {},
            }

            def run(label, steps, trust="--no-approve", session=None):
                plan[:] = steps
                requests.clear()
                if trace.exists():
                    trace.unlink()
                session_args = (["--session-dir", str(root / "sessions"), "--session-id", session]
                                if session else ["--no-session"])
                started = time.monotonic()
                process = subprocess.run([
                    str(binary), "--local-only", "--extension", str(plugin), trust,
                    *session_args, "--no-context-files", "--tools", "mcp_list,mcp_call,mcp_forget",
                    "--provider", "fixture", "--model", "test", "--thinking", "off",
                    "--mode", "json", "-p", "Run the fixture MCP tools.",
                ], cwd=root, env=env, capture_output=True, text=True, timeout=30)
                elapsed = time.monotonic() - started
                (root / f"{label}.jsonl").write_text(process.stdout, encoding="utf-8")
                (root / f"{label}.stderr").write_text(process.stderr, encoding="utf-8")
                write_json(root / f"{label}-requests.json", requests)
                if trace.exists():
                    (root / f"{label}-mcp.ndjson").write_bytes(trace.read_bytes())
                assert process.returncode == 0, (label, process.stderr)
                assert len(requests) == len(steps) + 1, (label, len(requests), process.stdout)
                results = [result_contents(req) for req in requests]
                evidence["scenarios"][label] = {
                    "providerRequests": len(requests),
                    "resultBytes": len(results[-1][-1].encode()),
                    "elapsedSeconds": round(elapsed, 3),
                }
                return results

            direct = ("mcp_call", {"server": "dbx", "tool": "dbx_list_connections"})
            assert run("agent-default", [direct])[-1] == ["[fixture-db]"]
            assert run("project-approved", [direct], "--approve")[-1] == ["[workspace-db]"]

            probed = run("probe", [("mcp_list", {})])
            servers = {s["server"]: s for s in json.loads(probed[-1][-1])["servers"]}
            assert servers["dbx"]["toolCount"] == len(servers["dbx"]["tools"]) == 23
            assert servers["slow"]["status"] == "failed", servers
            assert "timed out after 1 seconds" in servers["slow"]["error"], servers
            assert "deliberately blocked" in servers["slow"]["stderr"], servers
            assert evidence["scenarios"]["probe"]["elapsedSeconds"] < 15

            mcp_config["mcpServers"]["slow"]["startupTimeout"] = 60
            write_json(agent / "mcp.json", mcp_config)
            timed_probe = run("probe-page-deadline", [
                ("mcp_list", {"probe": True, "timeoutSeconds": 1}),
            ])
            slow = next(s for s in json.loads(timed_probe[-1][-1])["servers"]
                        if s["server"] == "slow")
            assert slow["status"] == "failed", slow
            assert "probe timed out after 1 seconds" in slow["error"], slow
            assert evidence["scenarios"]["probe-page-deadline"]["elapsedSeconds"] < 3
            mcp_config["mcpServers"]["slow"]["startupTimeout"] = 1
            write_json(agent / "mcp.json", mcp_config)

            assert not denied_log.exists() or denied_log.read_text().count("tools/call") == 0
            if denied_log.exists():
                denied_log.unlink()
            denied = run("deny-before-start", [
                ("mcp_call", {"server": "gated", "tool": "dbx_execute_query"}),
            ])
            assert "denied by toolPolicy" in denied[-1][-1]
            assert not denied_log.exists()

            selection = {"server": "dbx", "tools": ["dbx_describe_table"]}
            schema = ("mcp_list", selection)
            invalid = ("mcp_call", {"server": "dbx", "tool": "dbx_describe_table"})
            cached = run("local-validation", [schema, invalid])
            selected = cached[1][0]
            assert "inputSchema" in selected and len(selected.encode()) <= 360
            assert "invalid_tool_arguments" in cached[-1][-1]
            methods = [json.loads(line)["details"]["method"]
                       for line in trace.read_text(encoding="utf-8").splitlines()
                       if json.loads(line)["event"] == "request"]
            assert methods == ["initialize", "tools/list"], methods

            stale = ("mcp_call", {"server": "dbx", "tool": "dbx_describe_table",
                                  "arguments": {"table": "inventory"}})
            changed = run("cache-invalidation", [schema, direct, stale])
            assert '"field":"relation"' in changed[-1][-1], changed
            methods = [json.loads(line)["details"]["method"]
                       for line in trace.read_text(encoding="utf-8").splitlines()
                       if json.loads(line)["event"] == "request"]
            assert methods == ["initialize", "tools/list", "tools/call", "tools/list"], methods

            expired = run("schema-expiry", [schema, direct])
            assert "inputSchema" in expired[1][0]
            assert expired[2] == ["[Tool result content expired.]", "[fixture-db]"], expired
            assert "inputSchema" in (root / "schema-expiry.jsonl").read_text(encoding="utf-8")

            retained = ("mcp_list", {**selection, "retainSchemaTurns": 20})
            forget = ("mcp_forget", {"server": "dbx", "tool": "dbx_describe_table"})
            forgotten = run("schema-forget", [retained, direct, forget])
            assert "inputSchema" in forgotten[2][0]
            assert forgotten[3][0] == "[Tool result content expired.]", forgotten

            session = str(uuid.uuid4())
            assert "inputSchema" in run("persist-schema", [schema], session=session)[1][0]
            resumed = run("resume-expired-schema", [], session=session)
            assert resumed[0] == ["[Tool result content expired.]"], resumed
            write_json(root / "results.json", evidence)
            print(json.dumps(evidence, indent=2))
        finally:
            provider.shutdown()
            server.join()


if __name__ == "__main__":
    main()
