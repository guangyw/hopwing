"""Install a secret-free VS Code terminal profile for the Codex wrapper."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from vscode_settings import load_settings, write_settings


def update_settings(path: Path, launcher: Path, platform: str, *, remove: bool = False) -> None:
    value = load_settings(path)
    profile_key = f"terminal.integrated.profiles.{platform}"
    profiles = value.setdefault(profile_key, {})
    if not isinstance(profiles, dict):
        raise ValueError(f"{profile_key} must be an object")
    profile = {"path": str(launcher)}
    if remove:
        if profiles.get("Hopwing Codex") != profile:
            return
        del profiles["Hopwing Codex"]
    else:
        profiles["Hopwing Codex"] = profile
    write_settings(path, value)


def default_platform() -> str:
    if sys.platform == "darwin":
        return "osx"
    if sys.platform == "win32":
        return "windows"
    return "linux"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--settings", type=Path, required=True)
    parser.add_argument("--launcher", type=Path, required=True)
    parser.add_argument(
        "--platform",
        choices=("osx", "linux", "windows"),
        default=default_platform(),
    )
    parser.add_argument("--remove", action="store_true")
    args = parser.parse_args()
    update_settings(
        args.settings.expanduser(),
        args.launcher.expanduser(),
        args.platform,
        remove=args.remove,
    )


if __name__ == "__main__":
    main()
