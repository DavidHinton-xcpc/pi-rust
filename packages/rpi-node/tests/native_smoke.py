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


if __name__ == "__main__":
    main()
