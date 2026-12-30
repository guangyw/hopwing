from __future__ import annotations

import json
import os
import plistlib
import stat
import subprocess
import sys
import tomllib
from pathlib import Path

import pytest

PACKAGE = Path(__file__).parents[1]
SETUP = PACKAGE / "setup.sh"


def setup_env(home: Path) -> dict[str, str]:
    env = os.environ.copy()
    for name in list(env):
        if name.startswith(("HOPWING_", "GITHUB_COPILOT_", "COPILOT_RESPONSES_")):
            env.pop(name)
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "XDG_STATE_HOME": str(home / ".local" / "state"),
            "CODEX_HOME": str(home / ".codex"),
            "XDG_BIN_HOME": str(home / ".local" / "bin"),
            "SHELL": "/bin/zsh",
        }
    )
    return env


def install_fake_health_curl(bin_dir: Path) -> None:
    curl = bin_dir / "curl"
    curl.write_text("""#!/usr/bin/env python3
import hashlib, hmac, json, os, sys
from pathlib import Path
from urllib.parse import urlparse, parse_qs
url = urlparse(sys.argv[-1])
challenge = parse_qs(url.query)["challenge"][0]
key = (Path(os.environ["XDG_CONFIG_HOME"]) / "hopwing/api-key").read_bytes().strip()
proof = hmac.new(key, f"{url.port}:{challenge}".encode(), hashlib.sha256).hexdigest()
Path.home().joinpath("health-checked").write_text(str(url.port))
print(json.dumps({"status":"ok", "port":url.port, "proof":proof}))
""")
    curl.chmod(0o700)


def vscode_settings(home: Path) -> tuple[Path, str]:
    if sys.platform == "darwin":
        return (
            home / "Library" / "Application Support" / "Code" / "User" / "settings.json",
            "osx",
        )
    return home / ".config" / "Code" / "User" / "settings.json", "linux"


def test_setup_refuses_to_be_sourced() -> None:
    result = subprocess.run(
        ["bash", "-c", f"source {SETUP!s}"],
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    assert result.returncode != 0
    assert "must be executed" in result.stderr


def test_vscode_only_setup_is_private_and_idempotent(tmp_path: Path) -> None:
    args = [
        str(SETUP),
        "--vscode-only",
        "--no-rc",
        "--no-service",
        "--no-clients",
        "--no-login",
        "--no-plugins",
    ]
    env = setup_env(tmp_path)
    env["HOPWING_PORT_FALLBACK"] = "true"
    for _ in range(2):
        subprocess.run(
            args,
            env=env,
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )

    config = tmp_path / ".config" / "hopwing"
    launcher = tmp_path / ".local" / "share" / "hopwing" / "launcher"
    key = config / "api-key"
    assert key.read_text().startswith("sk-hopwing-")
    assert len(key.read_text().strip()) == len("sk-hopwing-") + 64
    assert stat.S_IMODE(key.stat().st_mode) == 0o600
    assert stat.S_IMODE(config.stat().st_mode) == 0o700
    assert os.access(launcher / "run-agent.sh", os.X_OK)
    assert (config / "service.env").read_text() == "HOPWING_PORT=4141\n"
    settings, profile = vscode_settings(tmp_path)
    configured = json.loads(settings.read_text())
    assert configured["claudeCode.claudeProcessWrapper"].endswith("run-agent.sh")
    assert "Hopwing Codex" in configured[f"terminal.integrated.profiles.{profile}"]


def test_setup_no_rc_leaves_shell_files_untouched(tmp_path: Path) -> None:
    rc = tmp_path / ".zshrc"
    original = "# >>> other-tool >>>\nother_tool\n# <<< other-tool <<<\n"
    rc.write_text(original)
    subprocess.run(
        [
            str(SETUP),
            "--no-rc",
            "--no-tool-install",
            "--no-login",
            "--no-service",
            "--no-clients",
            "--no-vscode",
            "--no-codex-app",
        ],
        env=setup_env(tmp_path),
        check=True,
        timeout=15,
    )
    assert rc.read_text() == original


def test_setup_parses_jsonc_and_removes_retired_provider_key(tmp_path: Path) -> None:
    settings, _ = vscode_settings(tmp_path)
    settings.parent.mkdir(parents=True)
    settings.write_text('{\n  // Keep this existing setting.\n  "editor.fontSize": 14,\n}\n')
    env = setup_env(tmp_path)
    env["HOPWING_PROVIDER_API_KEY"] = "provider-secret"
    service_env = tmp_path / ".config" / "hopwing" / "service.env"
    service_env.parent.mkdir(parents=True)
    service_env.write_text("HOPWING_PORT=4141\nHOPWING_PROVIDER_API_KEY=old-secret\n")
    subprocess.run(
        [
            str(SETUP),
            "--vscode-only",
            "--no-rc",
            "--no-service",
            "--no-clients",
            "--no-login",
            "--no-plugins",
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert json.loads(settings.read_text())["editor.fontSize"] == 14
    assert service_env.read_text() == "HOPWING_PORT=4141\n"


def test_setup_retries_transient_launchd_bootstrap_failure(tmp_path: Path) -> None:
    launcher = tmp_path / ".local/share/hopwing/launcher"
    launcher.mkdir(parents=True)
    previous = launcher / "serve-service.sh"
    previous.touch()
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "uname").write_text("#!/bin/sh\nprintf 'Darwin\\n'\n")
    (bin_dir / "launchctl").write_text(
        """#!/bin/sh
state="$HOME/launchctl-state"
case "$1" in
  bootout|enable|kickstart) exit 0 ;;
  print) exit 1 ;;
  bootstrap)
    attempts=0
    if [ -f "$state" ]; then attempts="$(cat "$state")"; fi
    attempts=$((attempts + 1))
    printf '%s\\n' "$attempts" >"$state"
    if [ "$attempts" -eq 1 ]; then
      echo "Bootstrap failed: 5: Input/output error" >&2
      exit 5
    fi
    exit 0
    ;;
esac
exit 2
"""
    )
    (bin_dir / "uname").chmod(0o700)
    (bin_dir / "launchctl").chmod(0o700)
    install_fake_health_curl(bin_dir)
    env = setup_env(tmp_path)
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    subprocess.run(
        [
            str(SETUP),
            "--no-tool-install",
            "--no-login",
            "--no-clients",
            "--no-vscode",
            "--no-plugins",
            "--no-rc",
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert (tmp_path / "launchctl-state").read_text() == "2\n"
    assert (tmp_path / "health-checked").exists()
    plist = tmp_path / "Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist"
    (program,) = plistlib.loads(plist.read_bytes())["ProgramArguments"]
    assert Path(program) == launcher / "hopwing-proxy.sh"
    assert os.access(program, os.X_OK)
    assert not previous.exists()


def test_setup_does_not_accept_stopping_launchd_job_as_bootstrap_success(
    tmp_path: Path,
) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "uname").write_text("#!/bin/sh\nprintf 'Darwin\\n'\n")
    (bin_dir / "launchctl").write_text(
        """#!/bin/sh
state="$HOME/bootstrap-attempts"
case "$1" in
  bootout|enable|kickstart) exit 0 ;;
  print) exit 0 ;;
  bootstrap)
    attempts=0
    if [ -f "$state" ]; then attempts="$(cat "$state")"; fi
    attempts=$((attempts + 1))
    printf '%s\\n' "$attempts" >"$state"
    if [ "$attempts" -eq 1 ]; then
      echo "Bootstrap failed: 5: Input/output error" >&2
      exit 5
    fi
    touch "$HOME/service-registered"
    exit 0
    ;;
esac
exit 2
"""
    )
    (bin_dir / "uname").chmod(0o700)
    (bin_dir / "launchctl").chmod(0o700)
    install_fake_health_curl(bin_dir)
    env = setup_env(tmp_path)
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    subprocess.run(
        [
            str(SETUP),
            "--no-tool-install",
            "--no-login",
            "--no-clients",
            "--no-vscode",
            "--no-plugins",
            "--no-rc",
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert (tmp_path / "bootstrap-attempts").read_text() == "2\n"
    assert (tmp_path / "service-registered").exists()


def test_setup_configures_codex_app_without_copying_proxy_key(tmp_path: Path) -> None:
    env = setup_env(tmp_path)
    env["CODEX_HOME"] = str(tmp_path / "codex-home")
    env["HOPWING_PORT"] = "4242"
    subprocess.run(
        [
            str(SETUP),
            "--no-tool-install",
            "--no-login",
            "--no-clients",
            "--no-vscode",
            "--no-plugins",
            "--no-rc",
            "--no-service",
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    config_path = tmp_path / "codex-home" / "config.toml"
    source = config_path.read_text()
    parsed = tomllib.loads(source)
    assert "model" not in parsed
    assert "model_reasoning_effort" not in parsed
    assert parsed["model_providers"]["hopwing"]["base_url"] == "http://127.0.0.1:4242/v1"
    assert parsed["model_provider"] == "hopwing"
    assert "model_catalog_json" not in parsed
    assert not (tmp_path / ".config/hopwing/codex-models.json").exists()
    auth = parsed["model_providers"]["hopwing"]["auth"]
    token_command = Path(auth["command"])
    assert token_command == (
        tmp_path / ".local" / "share" / "hopwing" / "launcher" / "codex-app-token.sh"
    )
    proxy_key = (tmp_path / ".config" / "hopwing" / "api-key").read_text().strip()
    assert proxy_key not in source
    result = subprocess.run(
        [str(token_command)],
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    assert result.stdout.strip() == proxy_key


def test_setup_refuses_unmatched_shell_marker_without_truncating(tmp_path: Path) -> None:
    zshrc = tmp_path / ".zshrc"
    original = "# before\n# >>> hopwing >>>\n# must remain\n"
    zshrc.write_text(original)
    result = subprocess.run(
        [
            str(SETUP),
            "--vscode-only",
            "--no-service",
            "--no-clients",
            "--no-login",
            "--no-plugins",
        ],
        env=setup_env(tmp_path),
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode != 0
    assert "unmatched hopwing start marker" in result.stderr
    assert zshrc.read_text() == original


def test_uninstall_stops_a_validated_fallback_process(tmp_path: Path) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "uname").write_text("#!/bin/sh\nprintf 'Darwin\\n'\n")
    (bin_dir / "launchctl").write_text("#!/bin/sh\nexit 0\n")
    (bin_dir / "uname").chmod(0o700)
    (bin_dir / "launchctl").chmod(0o700)
    executable = tmp_path / "hopwing"
    executable.write_text("#!/bin/sh\nwhile :; do sleep 1; done\n")
    executable.chmod(0o700)
    process = subprocess.Popen(
        [
            str(executable),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "4141",
        ]
    )
    state = tmp_path / ".local" / "state" / "hopwing"
    state.mkdir(parents=True)
    pid_file = state / "proxy.pid"
    pid_file.write_text(f"{process.pid} 4141\n")
    env = setup_env(tmp_path)
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    try:
        subprocess.run(
            [str(SETUP), "--uninstall"],
            env=env,
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )
        process.wait(timeout=5)
        assert not pid_file.exists()
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)


def test_failed_build_leaves_running_service_untouched(tmp_path: Path) -> None:
    env = setup_env(tmp_path)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    plist = tmp_path / "Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist"
    plist.parent.mkdir(parents=True)
    plist.touch()
    (bin_dir / "uname").write_text("#!/bin/sh\necho Darwin\n")
    (bin_dir / "cargo").write_text("#!/bin/sh\nexit 42\n")
    (bin_dir / "launchctl").write_text('#!/bin/sh\ntouch "$HOME/service-touched"\n')
    for command in bin_dir.iterdir():
        command.chmod(0o700)
    result = subprocess.run(
        [
            str(SETUP),
            "--no-login",
            "--no-clients",
            "--no-vscode",
            "--no-codex-app",
            "--no-rc",
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert result.returncode == 42, result.stderr
    assert not (tmp_path / "service-touched").exists()
    assert "setup complete" not in result.stdout


def test_incompatible_release_keeps_installed_proxy(tmp_path: Path) -> None:
    bundle = tmp_path / "release"
    bundle.mkdir()
    (bundle / "setup.sh").write_bytes(SETUP.read_bytes())
    (bundle / "hopwing").write_text("#!/bin/sh\nexit 1\n")
    (bundle / "hopwing").chmod(0o755)
    binary = tmp_path / ".local/share/hopwing/launcher/hopwing"
    binary.parent.mkdir(parents=True)
    binary.write_text("working binary")
    result = subprocess.run(
        ["bash", str(bundle / "setup.sh"), "--no-codex-app", "--no-service", "--no-login"],
        env=setup_env(tmp_path),
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode != 0
    assert "incompatible Hopwing binary" in result.stderr
    assert binary.read_text() == "working binary"


def test_setup_rejects_foreign_listener(tmp_path: Path) -> None:
    env = setup_env(tmp_path)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    (bin_dir / "uname").write_text("#!/bin/sh\necho Darwin\n")
    (bin_dir / "launchctl").write_text("#!/bin/sh\nexit 0\n")
    (bin_dir / "curl").write_text("""#!/bin/sh
echo '{"status":"ok","port":4141,"proof":"foreign"}'
""")
    for command in bin_dir.iterdir():
        command.chmod(0o700)
    result = subprocess.run(
        [str(SETUP), "--no-tool-install", "--no-login", "--no-clients", "--no-rc"],
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert result.returncode != 0
    assert "another listener" in result.stderr
    assert "setup complete" not in result.stdout


def test_codex_provider_conflict_stops_before_install(tmp_path: Path) -> None:
    config = tmp_path / ".codex/config.toml"
    config.parent.mkdir()
    original = 'model_provider = "other"\nmodel = "my-model"\n'
    config.write_text(original)
    result = subprocess.run(
        [str(SETUP), "--no-login", "--no-clients", "--no-service", "--no-rc", "--no-vscode"],
        env=setup_env(tmp_path),
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode != 0
    assert "Codex already uses" in result.stderr
    assert config.read_text() == original
    assert not (tmp_path / ".config/hopwing").exists()


@pytest.mark.parametrize("previous_native", [True, False])
def test_default_upgrade_rolls_back_if_signed_listener_is_stale(
    tmp_path: Path, previous_native: bool
) -> None:
    env = setup_env(tmp_path)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    env["PATH"] = f"{bin_dir}:{env['PATH']}"
    env["HOPWING_SERVICE_HEALTH_ATTEMPTS"] = "1"
    env["HOPWING_PORT"] = "4242"
    # A private checkout keeps the fake build away from Cargo's real target directory.
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    (checkout / "scripts").symlink_to(PACKAGE / "scripts")
    (checkout / "Cargo.toml").touch()
    (checkout / "setup.sh").write_bytes(SETUP.read_bytes())
    release = checkout / "target/release"
    release.mkdir(parents=True)
    (release / "hopwing").write_text('#!/bin/sh\necho "new-$1"\n')
    (release / "hopwing").chmod(0o755)
    (bin_dir / "cargo").write_text('#!/bin/sh\necho build >>"$HOME/events"\n')
    (bin_dir / "uname").write_text("#!/bin/sh\necho Darwin\n")
    (bin_dir / "launchctl").write_text("""#!/bin/sh
echo "$1" >>"$HOME/events"
case "$1" in
  print) test -f "$HOME/loaded" ;;
  bootout) rm "$HOME/loaded" ;;
  bootstrap) touch "$HOME/loaded" ;;
  enable|kickstart) exit 0 ;;
  *) exit 2 ;;
esac
""")
    for command in bin_dir.iterdir():
        command.chmod(0o700)
    install_fake_health_curl(bin_dir)
    plist = tmp_path / "Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist"
    plist.parent.mkdir(parents=True)
    plist.write_text("old job")
    (tmp_path / "loaded").touch()
    config = tmp_path / ".config/hopwing/service.env"
    config.parent.mkdir(parents=True)
    config.write_text("HOPWING_PORT=4241\n")
    launcher = tmp_path / ".local/share/hopwing/launcher"
    launcher.mkdir(parents=True)
    binary = launcher / "hopwing"
    if previous_native:
        binary.write_text("previous binary")
        binary.chmod(0o700)
    result = subprocess.run(
        [
            "bash",
            str(checkout / "setup.sh"),
            "--no-login",
            "--no-clients",
            "--no-vscode",
            "--no-rc",
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode != 0
    assert "did not become healthy" in result.stderr
    events = (tmp_path / "events").read_text().splitlines()
    assert events.index("build") < events.index("bootout")
    assert events[-2:] == ["bootout", "bootstrap"]
    assert (tmp_path / "loaded").exists()
    assert plist.read_text() == "old job"
    assert config.read_text() == "HOPWING_PORT=4241\n"
    assert not list(launcher.glob(".previous.*"))
    if previous_native:
        assert binary.read_text() == "previous binary"
    else:
        assert not binary.exists()
