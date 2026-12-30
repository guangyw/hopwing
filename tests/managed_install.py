"""Run explicitly after the locked release build; never use a host service manager."""

import http.client
import json
import os
import socket
import subprocess
import tomllib
from pathlib import Path

from tests.test_setup_script import PACKAGE, setup_env


def test_managed_install_and_upgrade(tmp_path: Path) -> None:
    home = tmp_path / "managed home"
    home.mkdir()
    env = setup_env(home)
    for name, default in (("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")):
        env.setdefault(name, str(Path.home() / default))
    env["SHELL"] = "/bin/bash"
    env["CARGO_NET_OFFLINE"] = "true"
    (home / ".local/bin").mkdir(parents=True)
    package = Path(os.environ.get("HOPWING_TEST_BUNDLE", PACKAGE))
    if package != PACKAGE:
        # Hosted runners include Rust. Catch even an accidental toolchain probe.
        for tool in ["cargo", "rustc", "rustup"]:
            stub = home / ".local/bin" / tool
            stub.write_text('#!/bin/sh\ntouch "$HOME/toolchain-used"\nexit 1\n')
            stub.chmod(0o700)
        env["PATH"] = f"{home}/.local/bin:{env['PATH']}"
        assert not (package / "Cargo.toml").exists()
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    env["HOPWING_PORT"] = str(port)
    env["HOPWING_MAX_BODY_BYTES"] = "0"
    launcher = home / ".local/share/hopwing/launcher"
    config = home / ".config/hopwing"
    codex = home / ".codex/config.toml"
    codex.parent.mkdir()
    preferences = 'model = "chosen-model"\nmodel_reasoning_effort = "high"\n'
    codex.write_text(preferences)

    def run(*args: str | Path) -> str:
        return subprocess.check_output(args, env=env, text=True, timeout=180).strip()

    def setup(*args: str) -> None:
        run(
            package / "setup.sh", "--no-clients", "--no-login", "--no-service", "--no-vscode", *args
        )

    setup()
    key = (config / "api-key").read_text().strip()
    session = config / "github_copilot/api-key.json"
    session.parent.mkdir(mode=0o700, exist_ok=True)
    session.write_text('{"token":"test-only","expires_at":9999999999}')
    session.chmod(0o600)
    saved = codex.read_bytes()
    del env["HOPWING_PORT"], env["HOPWING_MAX_BODY_BYTES"]
    native_bin = launcher / "hopwing"
    cli = launcher / "run-agent.sh"
    for args in [("--no-tool-install",), ("--rust",)]:
        setup(*args)
        assert native_bin.exists()
        assert codex.read_bytes() == saved
        assert (config / "api-key").read_text().strip() == key
        assert (config / "api-key").stat().st_mode & 0o777 == 0o600
        assert session.exists()
        build = run(native_bin, "build-id")
        assert build == run(PACKAGE / "target/release/hopwing", "build-id")
        assert build == run("bash", "-c", 'source "$HOME/.bashrc" && hopwing build-id')
        assert "succeeded" in run(cli, "hopwing", "login", "--quick")
        proc = subprocess.Popen([launcher / "hopwing-proxy.sh"], env=env)
        try:
            run(
                "python3",
                launcher / "wait_for_proxy.py",
                str(port),
                config / "api-key",
                home / "proxy.log",
                "--build-id",
                build,
            )
            assert proc.poll() is None
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
            try:
                # Omit the model so this stops at local validation, never at Copilot.
                body = b'{"input":"' + b"a" * (33 * 1024 * 1024) + b'"}'
                conn.request("POST", "/v1/responses", body, {"Authorization": f"Bearer {key}"})
                response = conn.getresponse()
                assert (
                    response.status == 400
                    and "model" in json.loads(response.read())["error"]["message"]
                )
            finally:
                conn.close()
            for tool, var in [
                ("copilot", "COPILOT_PROVIDER_BASE_URL"),
                ("codex", "OPENAI_BASE_URL"),
                ("claude", "ANTHROPIC_BASE_URL"),
            ]:
                fake = home / ".local/bin" / tool
                fake.write_text(
                    '#!/bin/sh\nif [ "$1" = "--version" ]; then echo 999.0.0; exit; fi\n'
                    f'printf "%s\\n" "${var}"\n'
                )
                fake.chmod(0o700)
                suffix = "" if tool == "claude" else "/v1"
                assert run(cli, tool, "test") == f"http://127.0.0.1:{port}{suffix}"
        finally:
            proc.terminate()
            proc.wait(timeout=10)
    setup("--uninstall")
    assert not (home / "toolchain-used").exists()
    assert not launcher.exists()
    assert session.exists() and (config / "api-key").exists()
    assert tomllib.loads(codex.read_text()) == tomllib.loads(preferences)
