from __future__ import annotations

import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import time
import tomllib
from pathlib import Path

PACKAGE = Path(__file__).parents[1]


def test_service_uses_fixed_loopback_port_and_canonical_key_file() -> None:
    source = (PACKAGE / "scripts" / "hopwing-proxy.sh").read_text()
    assert ': "${HOPWING_PORT:=4141}"' in source
    assert "HOPWING_PORT_FALLBACK=false" in source
    assert 'KEY_FILE="$CONFIG_DIR/api-key"' in source
    assert "exec hopwing serve --host 127.0.0.1" in source


def test_launcher_restarts_stale_systemd_service_and_checks_full_config() -> None:
    source = (PACKAGE / "scripts" / "run-agent.sh").read_text()
    assert "systemctl --user restart hopwing-proxy.service" in source
    assert 'EXPECTED_CONFIG_ID="$("$HOPWING_BIN" config-id)"' in source
    assert '--config-id "$EXPECTED_CONFIG_ID"' in source


def test_launcher_owns_and_cleans_up_only_recorded_fallback_processes() -> None:
    source = (PACKAGE / "scripts" / "run-agent.sh").read_text()
    assert 'FALLBACK_PID_FILE="$STATE_DIR/proxy.pid"' in source
    assert "fallback_process_owned" in source
    assert 'write_fallback_record "$fallback_pid"' in source
    assert 'kill -KILL "$FALLBACK_PID"' in source
    assert "HOPWING_PORT_FALLBACK=false" in source
    assert "managed hopwing proxy did not become healthy" in source
    assert 'FALLBACK_LOCK_DIR="$STATE_DIR/proxy-start.lock"' in source
    assert 'mkdir "$FALLBACK_LOCK_DIR"' in source
    assert "start_service_locked" in source
    assert "if ! health_owned; then" in source.split("start_service() {", maxsplit=1)[1]


def test_copilot_launcher_has_a_copilot_backed_default() -> None:
    source = (PACKAGE / "scripts" / "run-agent.sh").read_text()
    assert ': "${COPILOT_MODEL:=gpt-5.6-sol}"' in source
    assert "PROVIDER_ENABLED" not in source


def test_concurrent_launchers_share_one_owned_fallback(tmp_path: Path) -> None:
    bin_dir = tmp_path / "bin"
    config_dir = tmp_path / "config" / "hopwing"
    state_dir = tmp_path / "state" / "hopwing"
    bin_dir.mkdir()
    config_dir.mkdir(parents=True)
    state_dir.mkdir(parents=True)

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    (config_dir / "service.env").write_text(f"HOPWING_PORT={port}\n")

    hopwing = bin_dir / "hopwing"
    hopwing.write_text(
        """#!/usr/bin/env python3
import hashlib
import hmac
import json
import os
import sys
from http.server import BaseHTTPRequestHandler
from socketserver import TCPServer
from urllib.parse import parse_qs, urlparse

command = sys.argv[1]
if command == "login":
    print("login diagnostic")
    raise SystemExit(0)
if command == "build-id":
    print("test-build")
    raise SystemExit(0)
if command == "config-id":
    print("test-config")
    raise SystemExit(0)
if command != "serve":
    raise SystemExit(2)
port = int(sys.argv[sys.argv.index("--port") + 1])
with open(os.environ["STARTED_PIDS"], "a") as starts:
    print(os.getpid(), file=starts)

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        parsed = urlparse(self.path)
        if parsed.path != "/health":
            self.send_response(404)
            self.end_headers()
            return
        challenge = parse_qs(parsed.query).get("challenge", [""])[0]
        key = os.environ["HOPWING_API_KEY"].encode()
        proof = hmac.new(key, f"{port}:{challenge}".encode(), hashlib.sha256).hexdigest()
        body = json.dumps({
            "status": "ok",
            "port": port,
            "proof": proof,
            "build_id": "test-build",
            "config_id": "test-config",
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        pass

# HTTPServer performs a reverse DNS lookup on bind, even for loopback.
with TCPServer(("127.0.0.1", port), Handler) as server:
    print("listener ready", flush=True)
    server.serve_forever()
"""
    )
    hopwing.chmod(0o700)
    copilot = bin_dir / "copilot"
    copilot.write_text("#!/bin/sh\necho agent-output\n")
    copilot.chmod(0o700)
    codex = bin_dir / "codex"
    codex.write_text("""#!/usr/bin/env python3
import json, sys
print("codex-cli 99.0.0" if "--version" in sys.argv else json.dumps(sys.argv[1:]))
""")
    codex.chmod(0o700)

    started = tmp_path / "started-pids"
    env = os.environ.copy()
    env.pop("HOPWING_CLI", None)
    env.pop("XDG_BIN_HOME", None)
    env.update(
        {
            "HOME": str(tmp_path),
            "STARTED_PIDS": str(started),
            "XDG_CONFIG_HOME": str(tmp_path / "config"),
            "XDG_STATE_HOME": str(tmp_path / "state"),
            "PATH": f"{bin_dir}:{env['PATH']}",
        }
    )
    launcher = PACKAGE / "scripts" / "run-agent.sh"
    log = state_dir / "log/proxy.log"

    processes = [
        subprocess.Popen(
            [str(launcher), "copilot"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for _ in range(2)
    ]
    try:
        for process in processes:
            stdout, stderr = process.communicate(timeout=20)
            assert process.returncode == 0, (stderr, log.read_text() if log.exists() else None)
            assert stdout == "agent-output\n"
            assert "login diagnostic" in stderr

        pid_file = state_dir / "proxy.pid"
        recorded_pid = int(pid_file.read_text().split()[0])
        os.kill(recorded_pid, 0)
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        connection.request("GET", "/health?challenge=test")
        response = connection.getresponse()
        assert json.loads(response.read())["status"] == "ok"
        connection.close()

        assert started.read_text().splitlines() == [str(recorded_pid)]
        key_file = config_dir / "api-key"
        check = [
            sys.executable,
            str(PACKAGE / "scripts/wait_for_proxy.py"),
            str(port),
            str(key_file),
            str(tmp_path / "log"),
            "--once",
        ]
        for option in ("--config-id", "--build-id"):
            assert subprocess.run([*check, option, "stale"], env=env, check=False).returncode == 1
        result = subprocess.run(
            [str(launcher), "codex", "exec", "hello"],
            env=env,
            capture_output=True,
            text=True,
            check=True,
            timeout=20,
        )
        args = json.loads(result.stdout)
        assert args[-2:] == ["exec", "hello"]
        assert key_file.read_text().strip() not in result.stdout
        overrides = tomllib.loads("\n".join(args[1:-2:2]))
        provider = overrides["model_provider"]
        assert provider != "hopwing"  # Desktop's auth command conflicts with CLI env_key.
        assert overrides["model_providers"][provider]["env_key"] == "OPENAI_API_KEY"
        assert overrides["model_providers"][provider]["base_url"] == f"http://127.0.0.1:{port}/v1"
    finally:
        for process in processes:
            if process.poll() is None:
                process.terminate()
        server_pids = (
            [int(pid) for pid in started.read_text().splitlines()] if started.exists() else []
        )
        for pid in server_pids:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        deadline = time.monotonic() + 5
        for pid in server_pids:
            while time.monotonic() < deadline:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
