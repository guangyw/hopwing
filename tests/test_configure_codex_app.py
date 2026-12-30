from __future__ import annotations

import os
import stat
import subprocess
import tomllib
from pathlib import Path

import pytest

PACKAGE = Path(__file__).parents[1]
CONFIGURE = PACKAGE / "scripts" / "configure_codex_app.py"
TOKEN_COMMAND = PACKAGE / "scripts" / "codex-app-token.sh"


def test_configure_codex_app_is_secret_free_and_idempotent(tmp_path: Path) -> None:
    config = tmp_path / ".codex" / "config.toml"
    config.parent.mkdir()
    original = (
        'model = "gpt-5.6-sol"\n'
        'model_reasoning_effort = "high"\n\n'
        'model_catalog_json = "user.json"\n'
        '[projects."/workspace"]\n'
        'trust_level = "trusted"\n'
    )
    config.write_text(original)
    token_command = tmp_path / "hopwing-token"
    token_command.write_text("#!/bin/sh\nprintf 'test-token\\n'\n")
    token_command.chmod(0o700)
    args = [
        "python3",
        str(CONFIGURE),
        "--config",
        str(config),
        "--token-command",
        str(token_command),
    ]

    subprocess.run(args, check=True)
    first = config.read_text()
    parsed = tomllib.loads(first)
    assert parsed["model"] == "gpt-5.6-sol"
    assert parsed["model_reasoning_effort"] == "high"
    assert parsed["model_provider"] == "hopwing"
    assert parsed["model_catalog_json"] == "user.json"
    assert parsed["projects"]["/workspace"]["trust_level"] == "trusted"
    provider = parsed["model_providers"]["hopwing"]
    assert provider["base_url"] == "http://127.0.0.1:4141/v1"
    assert provider["wire_api"] == "responses"
    assert provider["requires_openai_auth"] is False
    assert provider["auth"]["command"] == str(token_command)
    assert "test-token" not in first
    backup = config.with_name("config.toml.hopwing.bak")
    assert backup.read_text() == original
    assert stat.S_IMODE(backup.stat().st_mode) == 0o600

    subprocess.run(args, check=True)
    assert config.read_text() == first

    subprocess.run(
        ["python3", str(CONFIGURE), "--config", str(config), "--remove"],
        check=True,
    )
    removed = tomllib.loads(config.read_text())
    assert removed["model"] == "gpt-5.6-sol"
    assert removed["model_reasoning_effort"] == "high"
    assert "model_provider" not in removed
    assert removed["model_catalog_json"] == "user.json"
    assert "model_providers" not in removed


def test_remove_leaves_unmanaged_config_byte_identical(tmp_path: Path) -> None:
    config = tmp_path / "config.toml"
    original = b'\xef\xbb\xbf\r\nmodel = "my-model"\r\n\r\n'
    config.write_bytes(original)
    subprocess.run(["python3", str(CONFIGURE), "--config", str(config), "--remove"], check=True)
    assert config.read_bytes() == original


def test_remove_preserves_new_user_choices_in_managed_selection(tmp_path: Path) -> None:
    config = tmp_path / "config.toml"
    config.write_text(
        '# >>> hopwing codex app selection >>>\nmodel = "different-model"\n'
        'model_provider = "custom"\nmodel_catalog_json = "hopwing.json"\n'
        "# <<< hopwing codex app selection <<<\n"
    )
    subprocess.run(["python3", str(CONFIGURE), "--config", str(config), "--remove"], check=True)
    assert tomllib.loads(config.read_text()) == {
        "model": "different-model",
        "model_provider": "custom",
    }


def test_configure_codex_app_refuses_to_replace_another_provider(tmp_path: Path) -> None:
    config = tmp_path / "config.toml"
    original = 'model_provider = "other"\n'
    config.write_text(original)
    token_command = tmp_path / "hopwing-token"
    token_command.write_text("#!/bin/sh\nexit 0\n")
    token_command.chmod(0o700)

    result = subprocess.run(
        [
            "python3",
            str(CONFIGURE),
            "--config",
            str(config),
            "--token-command",
            str(token_command),
        ],
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    assert "already uses model_provider" in result.stderr
    assert config.read_text() == original


@pytest.mark.parametrize("prefix", ["sk-hopwing-", "sk-agentmux-"])
def test_codex_app_token_accepts_new_and_existing_local_keys(tmp_path: Path, prefix: str) -> None:
    config = tmp_path / ".config" / "hopwing"
    config.mkdir(parents=True)
    key = prefix + "0123456789abcdef" * 4
    (config / "api-key").write_text(key + "\n")
    env = os.environ.copy()
    env["HOME"] = str(tmp_path)
    env.pop("XDG_CONFIG_HOME", None)

    result = subprocess.run(
        [str(TOKEN_COMMAND)],
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    assert result.stdout == key + "\n"
