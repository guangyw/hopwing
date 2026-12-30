"""Wait for the configured local proxy, not just any listener on its port."""

import argparse
import hashlib
import hmac
import json
import os
import secrets
import shutil
import subprocess
import time
from pathlib import Path


def wait_for_proxy(
    port: int,
    key_file: Path,
    log: Path,
    *,
    once: bool = False,
    build_id: str | None = None,
    config_id: str | None = None,
) -> None:
    curl = shutil.which("curl")
    if curl is None:
        raise SystemExit("curl is required to verify the Hopwing proxy service")
    key = key_file.read_bytes().rstrip(b"\n")
    attempts = 1 if once else int(os.getenv("HOPWING_SERVICE_HEALTH_ATTEMPTS", "24"))
    if attempts < 1:
        raise SystemExit("HOPWING_SERVICE_HEALTH_ATTEMPTS must be positive")
    deadline = time.monotonic() + 12
    for attempt in range(min(attempts, 24)):
        start = time.monotonic()
        if start >= deadline:
            break
        challenge = secrets.token_hex(16)
        expected = hmac.new(key, f"{port}:{challenge}".encode(), hashlib.sha256).hexdigest()
        try:
            result = subprocess.run(  # noqa: S603 - fixed loopback URL and numeric port
                [
                    curl,
                    "--disable",
                    "--silent",
                    "--fail",
                    "--noproxy",
                    "127.0.0.1",
                    "--max-filesize",
                    "8192",
                    f"http://127.0.0.1:{port}/health?challenge={challenge}",
                ],
                capture_output=True,
                check=False,
                timeout=min(0.5, deadline - start),
            )
        except subprocess.TimeoutExpired:
            pass
        else:
            if result.returncode == 0:
                try:
                    data = json.loads(result.stdout)
                except (ValueError, UnicodeError):
                    data = None
                if not isinstance(data, dict) or data.get("proof") != expected:
                    if once:
                        raise SystemExit(1)
                    raise SystemExit(
                        f"Port {port} belongs to another listener. Stop it or set HOPWING_PORT."
                    )
                if (
                    data.get("status") == "ok"
                    and data.get("port") == port
                    and (build_id is None or data.get("build_id") == build_id)
                    and (config_id is None or data.get("config_id") == config_id)
                ):
                    return
        if attempt + 1 < attempts:
            time.sleep(max(0, min(deadline, start + 0.5) - time.monotonic()))
    if once:
        raise SystemExit(1)
    raise SystemExit(f"Hopwing proxy did not become healthy; see {log}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("port", type=int)
    parser.add_argument("key_file", type=Path)
    parser.add_argument("log", type=Path)
    parser.add_argument("--once", action="store_true")
    parser.add_argument("--build-id")
    parser.add_argument("--config-id")
    wait_for_proxy(**vars(parser.parse_args()))
