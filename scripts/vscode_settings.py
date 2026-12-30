"""Small JSONC reader and atomic writer for VS Code settings."""

from __future__ import annotations

import json
import os
import tempfile
from pathlib import Path
from typing import Any


def load_settings(path: Path) -> dict[str, Any]:
    if path.is_symlink():
        path = path.resolve(strict=True)
    if not path.exists():
        return {}
    parsed = json.loads(_strip_jsonc(path.read_text()).strip() or "{}")
    if not isinstance(parsed, dict):
        raise ValueError("VS Code settings must contain a JSON object")
    return parsed


def write_settings(path: Path, value: dict[str, Any]) -> None:
    if path.is_symlink():
        path = path.resolve(strict=True)
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, name = tempfile.mkstemp(dir=path.parent)
    try:
        with os.fdopen(fd, "w") as stream:
            stream.write(json.dumps(value, indent=2, sort_keys=True) + "\n")
        os.replace(name, path)
    finally:
        Path(name).unlink(missing_ok=True)


def _strip_jsonc(source: str) -> str:
    without_comments: list[str] = []
    index = 0
    in_string = False
    escaped = False
    while index < len(source):
        char = source[index]
        following = source[index + 1] if index + 1 < len(source) else ""
        if in_string:
            without_comments.append(char)
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            without_comments.append(char)
            index += 1
            continue
        if char == "/" and following == "/":
            index += 2
            while index < len(source) and source[index] not in "\r\n":
                index += 1
            continue
        if char == "/" and following == "*":
            index += 2
            while index + 1 < len(source) and source[index : index + 2] != "*/":
                if source[index] in "\r\n":
                    without_comments.append(source[index])
                index += 1
            if index + 1 >= len(source):
                raise ValueError("unterminated block comment in VS Code settings")
            index += 2
            continue
        without_comments.append(char)
        index += 1

    result: list[str] = []
    in_string = False
    escaped = False
    index = 0
    while index < len(without_comments):
        char = without_comments[index]
        if in_string:
            result.append(char)
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            result.append(char)
            index += 1
            continue
        if char == ",":
            lookahead = index + 1
            while lookahead < len(without_comments) and without_comments[lookahead].isspace():
                lookahead += 1
            if lookahead < len(without_comments) and without_comments[lookahead] in "}]":
                index += 1
                continue
        result.append(char)
        index += 1
    return "".join(result)
