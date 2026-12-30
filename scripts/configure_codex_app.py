"""Configure the shared Codex CLI/desktop settings for the Hopwing proxy."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import tempfile
import tomllib
from pathlib import Path
from urllib.parse import urlparse

SELECTION_START = "# >>> hopwing codex app selection >>>"
SELECTION_END = "# <<< hopwing codex app selection <<<"
PROVIDER_START = "# >>> hopwing codex app provider >>>"
PROVIDER_END = "# <<< hopwing codex app provider <<<"
ROOT_PROVIDER = re.compile(r"^\s*model_provider\s*=")
TABLE_HEADER = re.compile(r"^\s*\[\[?")


def _remove_block(source: str, start: str, end: str) -> tuple[str, bool]:
    output: list[str] = []
    inside = False
    found = False
    for line in source.splitlines(keepends=True):
        marker = line.strip()
        if marker == start:
            if inside:
                raise ValueError(f"nested managed block: {start}")
            inside = True
            found = True
            continue
        if marker == end:
            if not inside:
                raise ValueError(f"unmatched managed block end: {end}")
            inside = False
            continue
        if not inside:
            output.append(line)
    if inside:
        raise ValueError(f"unmatched managed block start: {start}")
    return "".join(output), found


def _remove_root_provider(source: str) -> str:
    output: list[str] = []
    in_root = True
    removed = False
    for line in source.splitlines(keepends=True):
        if in_root and TABLE_HEADER.match(line):
            in_root = False
        if in_root and ROOT_PROVIDER.match(line):
            if removed:
                raise ValueError("config.toml contains duplicate root model_provider settings")
            removed = True
            continue
        output.append(line)
    return "".join(output)


def _parse(source: str) -> dict[str, object]:
    try:
        return tomllib.loads(source)
    except tomllib.TOMLDecodeError as exc:
        raise ValueError(f"invalid Codex config.toml: {exc}") from exc


def _toml_string(value: str | Path) -> str:
    return json.dumps(str(value))


def _validate_base_url(base_url: str) -> str:
    parsed = urlparse(base_url)
    if (
        parsed.scheme != "http"
        or parsed.hostname not in {"127.0.0.1", "localhost", "::1"}
        or parsed.username is not None
        or parsed.password is not None
    ):
        raise ValueError("Codex app proxy URL must be a loopback HTTP endpoint")
    return base_url.rstrip("/")


def _strip_selection(source: str) -> str:
    stripped, found = _remove_block(source, SELECTION_START, SELECTION_END)
    if not found:
        return source
    # Codex may edit the selected model or provider in place inside our managed block.
    current = _parse(source)
    remaining = _parse(stripped)
    retained = []
    for key in ("model", "model_reasoning_effort", "model_provider"):
        value = current.get(key)
        if key == "model_provider" and value == "hopwing":
            continue
        if isinstance(value, str) and key not in remaining:
            retained.append(f"{key} = {_toml_string(value)}\n")
    return "".join(retained) + stripped


def render_config(
    source: str,
    token_command: Path,
    base_url: str,
) -> str:
    _parse(source)
    without_selection = _strip_selection(source)
    stripped, _ = _remove_block(without_selection, PROVIDER_START, PROVIDER_END)
    parsed = _parse(stripped)

    current_provider = parsed.get("model_provider")
    if current_provider not in {None, "hopwing"}:
        raise ValueError(
            f"Codex already uses model_provider={current_provider!r}; "
            "remove it before enabling Hopwing"
        )
    providers = parsed.get("model_providers")
    if isinstance(providers, dict) and "hopwing" in providers:
        raise ValueError("config.toml contains an unmanaged model_providers.hopwing table")

    stripped = _remove_root_provider(stripped)
    lines = stripped.splitlines(keepends=True)
    table_index = next(
        (index for index, line in enumerate(lines) if TABLE_HEADER.match(line)),
        len(lines),
    )
    selection = f'{SELECTION_START}\nmodel_provider = "hopwing"\n{SELECTION_END}\n\n'
    root = "".join(lines[:table_index]).rstrip()
    tables = "".join(lines[table_index:]).lstrip("\n")
    updated = (root + "\n\n" if root else "") + selection + tables
    updated = updated.rstrip() + "\n\n"
    updated += (
        f"{PROVIDER_START}\n"
        "[model_providers.hopwing]\n"
        'name = "Hopwing"\n'
        f"base_url = {_toml_string(_validate_base_url(base_url))}\n"
        'wire_api = "responses"\n'
        "supports_websockets = false\n"
        "requires_openai_auth = false\n\n"
        "[model_providers.hopwing.auth]\n"
        f"command = {_toml_string(token_command)}\n"
        "timeout_ms = 5000\n"
        "refresh_interval_ms = 0\n"
        f"{PROVIDER_END}\n"
    )
    parsed_updated = _parse(updated)
    if parsed_updated.get("model_provider") != "hopwing":
        raise ValueError("failed to select the Hopwing Codex provider")
    return updated


def remove_config(source: str) -> str:
    _parse(source)
    without_selection = _strip_selection(source)
    updated, _ = _remove_block(without_selection, PROVIDER_START, PROVIDER_END)
    if updated == source:
        return source
    updated = updated.strip() + ("\n" if updated.strip() else "")
    _parse(updated)
    return updated


def write_config(path: Path, updated: str, *, backup: bool, original: str) -> None:
    if path.is_symlink():
        raise ValueError(f"refusing to replace symlinked Codex config: {path}")
    if updated == original:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    if backup and path.exists():
        backup_path = path.with_name(path.name + ".hopwing.bak")
        if backup_path.is_symlink():
            raise ValueError(f"refusing to use symlinked Codex config backup: {backup_path}")
        if not backup_path.exists():
            shutil.copyfile(path, backup_path)
            os.chmod(backup_path, 0o600)
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{path.name}.",
        dir=path.parent,
        text=True,
    )
    temporary = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "w") as stream:
            stream.write(updated)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temporary, 0o600)
        if path.is_symlink() or (path.read_bytes().decode() if path.exists() else "") != original:
            raise ValueError(f"Codex config changed during setup; refusing to overwrite {path}")
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--token-command", type=Path)
    parser.add_argument("--base-url", default="http://127.0.0.1:4141/v1")
    parser.add_argument("--remove", action="store_true")
    parser.add_argument("--check", action="store_true", help="Validate without updating Codex")
    args = parser.parse_args()

    path = args.config.expanduser()
    if path.is_symlink() or (path.exists() and not path.is_file()):
        raise ValueError(f"refusing non-regular Codex config: {path}")
    original = path.read_bytes().decode() if path.exists() else ""
    source = original.removeprefix("\ufeff")
    prefix = "\ufeff" if original.startswith("\ufeff") else ""
    if args.remove:
        write_config(path, prefix + remove_config(source), backup=False, original=original)
        return
    if args.token_command is None:
        parser.error("--token-command is required unless --remove is used")
    token_command = args.token_command.expanduser().resolve()
    if not token_command.is_file() or not os.access(token_command, os.X_OK):
        raise ValueError(f"token command is not executable: {token_command}")
    updated = prefix + render_config(source, token_command, args.base_url)
    if args.check:
        return
    write_config(path, updated, backup=True, original=original)
    print(f"Configured Codex desktop app to use Hopwing via {path}.")


if __name__ == "__main__":
    main()
