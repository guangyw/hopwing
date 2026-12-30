"""Publish one complete private key even when several launchers start at once."""

import os
import secrets
import sys
import tempfile
from pathlib import Path


def ensure_key(path: Path) -> None:
    if not path.exists() and not path.is_symlink():
        fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=".api-key.")
        try:
            with os.fdopen(fd, "w") as stream:
                stream.write("sk-hopwing-" + secrets.token_hex(32) + "\n")
            try:
                os.link(temporary, path)
            except FileExistsError:
                pass  # Another launcher won the race. Validate its key below.
        finally:
            os.unlink(temporary)
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise SystemExit(f"Refusing empty or unsafe Hopwing key file: {path}")
    path.chmod(0o600)


if __name__ == "__main__":
    ensure_key(Path(sys.argv[1]))
