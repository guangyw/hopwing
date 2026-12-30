"""Install a secret-free VS Code command wrapper for Claude Code."""

from __future__ import annotations

import argparse
from pathlib import Path

from vscode_settings import load_settings, write_settings


def update_settings(path: Path, launcher: Path, *, remove: bool = False) -> None:
    value = load_settings(path)
    key = "claudeCode.claudeProcessWrapper"
    if remove:
        if value.get(key) != str(launcher):
            return
        del value[key]
    else:
        value[key] = str(launcher)
    write_settings(path, value)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--settings", type=Path, required=True)
    parser.add_argument("--launcher", type=Path, required=True)
    parser.add_argument("--remove", action="store_true")
    args = parser.parse_args()
    update_settings(args.settings.expanduser(), args.launcher.expanduser(), remove=args.remove)


if __name__ == "__main__":
    main()
