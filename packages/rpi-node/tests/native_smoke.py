"""Exercise the built Node extension in an isolated native rpi process."""
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import sys
import tempfile
import threading


def read_frame(process):
    lines = queue.Queue()
    threading.Thread(target=lambda: lines.put(process.stdout.readline()), daemon=True).start()
    return json.loads(lines.get(timeout=20))


def check_node(command, cwd, env, *, interrupt=False):
    with subprocess.Popen(command, cwd=cwd, env=env, text=True, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
        try:
            ready = read_frame(process)
            assert process.poll() is None, "node exited while stdin was open"
            if interrupt:
                process.send_signal(signal.SIGINT)
                process.wait(timeout=10)
            process.stdin.close()
            process.stdin = None
            output, errors = process.communicate(timeout=10)
            assert process.returncode == 0, errors
            assert output == "", output
            assert ready["type"] == "node_ready", ready
            assert ready["protocol"] == "rpi-node", ready
            assert ready["extension"]["extensionId"] == "rpi-node", ready
            assert ready["capabilities"] == [], ready
            assert [binding["transport"]["kind"] for binding in ready["bindings"]] == ["stdio"], ready
            return ready
        except Exception:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
            print(process.stderr.read(), file=sys.stderr)
            raise


def check_service(command, root, env, ready):
    fixture = root / "local node service"
    fixture.write_text("""#!/usr/bin/env python3
import os
from pathlib import Path
import sys
import time

assert sys.argv[1:] == ["--rpi-node-service"]
assert "RPI_NODE_SERVICE_EXECUTABLE" not in os.environ
Path("service-spawned").touch()
assert sys.stdin.readline() == "a9" * 32 + "\\n"
mode = os.environ["NODE_FIXTURE_MODE"]
if mode == "crash":
    sys.exit(3)
if mode == "oversized":
    print("x" * (1024 * 1024), flush=True)
elif mode != "starting":
    print(Path("service-ready.json").read_text(), flush=True)
assert not sys.stdin.read()
if mode == "unresponsive":
    time.sleep(60)
Path("service-stopped").touch()
""")
    fixture.chmod(0o700)
    ready = {**ready, "nodeId": "service-owned-id", "ownerEpoch": "service-owned-epoch"}
    (root / "service-ready.json").write_text(json.dumps(ready))
    command = [*command, "--node=service"]
    env = {**env, "RPI_NODE_SERVICE_EXECUTABLE": str(fixture)}
    marker = {"type": "node_service", "protocol": "rpi-node", "version": 1}
    stopped = root / "service-stopped"
    spawned = root / "service-spawned"

    # Closing the launcher pipe during handoff must leave the executable idle.
    for token in ("", "a9" * 32):
        cancelled = subprocess.run(command, cwd=root, env=env, input=token,
                                   capture_output=True, text=True, timeout=15)
        assert not spawned.exists(), "service started after the launcher closed stdin during handoff"
        assert cancelled.returncode == 0 and not cancelled.stdout, cancelled

    for mode in ("ready", "interrupt", "starting", "crash", "oversized", "unresponsive"):
        stopped.unlink(missing_ok=True)
        with subprocess.Popen(command, cwd=root, env={**env, "NODE_FIXTURE_MODE": mode},
                              text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as process:
            try:
                process.stdin.write("a9" * 32 + "\n")
                process.stdin.flush()
                assert read_frame(process) == marker
                if mode in ("ready", "interrupt", "unresponsive"):
                    assert read_frame(process) == ready
                    assert process.poll() is None
                if mode == "interrupt":
                    process.send_signal(signal.SIGINT)
                    process.wait(timeout=15)
                if mode in ("ready", "interrupt", "starting", "unresponsive"):
                    process.stdin.close()
                    process.stdin = None
                process.wait(timeout=18)
                output, errors = process.communicate(timeout=5)
                assert output == "", output
                assert "a9" * 32 not in errors
                assert process.returncode == (0 if mode in ("ready", "interrupt", "starting") else 1), errors
                assert stopped.exists() == (mode not in ("crash", "unresponsive")), errors
                if mode == "unresponsive":
                    assert "shutdown timed out" in errors, errors
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
    for path in ("", fixture.name):
        invalid = subprocess.run(command, cwd=root, env={**env, "RPI_NODE_SERVICE_EXECUTABLE": path},
                                 stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        assert invalid.returncode == 1, invalid
        assert not invalid.stdout and "requires an absolute" in invalid.stderr, invalid
    print("PASS native service handoff, readiness relay, cancellation, and failure cleanup")


def main():
    rpi, extension = (str(Path(arg).resolve(strict=True)) for arg in sys.argv[1:])
    with tempfile.TemporaryDirectory(prefix="rpi-node-smoke-") as temporary:
        root = Path(temporary)
        agent = root / "agent"
        agent.mkdir()
        command = [rpi, "--local-only", "--extension", extension, "--offline", "--no-session",
                   "--no-skills", "--no-context-files", "--no-prompt-templates",
                   "--provider", "openai", "--model", "gpt-6-astra", "--base-url", "http://127.0.0.1:1/v1"]
        env = {**os.environ, "RPI_CODING_AGENT_DIR": str(agent), "OPENAI_API_KEY": "isolated-bootstrap-only"}
        usage = subprocess.run([*command, "--node=help"], cwd=root, env=env, capture_output=True,
                               text=True, timeout=20)
        assert usage.returncode == 0, usage.stderr
        assert usage.stdout.startswith("Usage: rpi --node"), usage.stdout
        assert not (agent / "node" / "identity.json").exists()
        first = check_node([*command, "--node"], root, env)
        second = check_node([*command, "--node=discovery"], root, env)
        assert first["nodeId"] == second["nodeId"]
        assert first["ownerEpoch"] != second["ownerEpoch"]
        if os.name == "posix":
            check_node([*command, "--node"], root, env, interrupt=True)
            bad_agent = root / "agent-with-fifo"
            (bad_agent / "node").mkdir(parents=True)
            os.mkfifo(bad_agent / "node" / "identity.json")
            invalid_identity = subprocess.run(
                [*command, "--node"], cwd=root,
                env={**env, "RPI_CODING_AGENT_DIR": str(bad_agent)}, input="",
                capture_output=True, text=True, timeout=5,
            )
            assert invalid_identity.returncode == 1 and not invalid_identity.stdout, invalid_identity
            assert "stored node identity must be a regular file" in invalid_identity.stderr, invalid_identity
        assert json.loads((agent / "node" / "identity.json").read_text())["node_id"] == first["nodeId"]
        redirected = subprocess.run([*command, "--node"], cwd=root, env=env, stdin=subprocess.DEVNULL,
                                    capture_output=True, text=True, timeout=20)
        assert redirected.returncode == 0, redirected.stderr
        assert json.loads(redirected.stdout)["type"] == "node_ready", redirected.stdout
        invalid = subprocess.run([*command, "--node=unknown"], cwd=root, env=env, capture_output=True,
                                 text=True, timeout=20)
        assert invalid.returncode == 2, invalid
        assert not invalid.stdout and "unknown node mode" in invalid.stderr, invalid
        print("PASS native Node extension help, readiness, stable identity, shutdown, and invalid mode")
        if os.name == "posix":
            check_service(command, root, env, first)


if __name__ == "__main__":
    main()
