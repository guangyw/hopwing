#!/usr/bin/env bash
set -euo pipefail

umask 077

CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing"
SERVICE_ENV="$CONFIG_DIR/service.env"
KEY_FILE="$CONFIG_DIR/api-key"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
export PATH="${UV_TOOL_BIN_DIR:-$HOME/.local/bin}:$HOME/.local/bin:$HOME/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"

if [[ -f "$SERVICE_ENV" ]]; then
  set -a
  # service.env is a private, same-user configuration file installed by setup.sh.
  # shellcheck disable=SC1090
  source "$SERVICE_ENV"
  set +a
fi

: "${HOPWING_PORT:=4141}"
HOPWING_PORT_FALLBACK=false
export HOPWING_PORT HOPWING_PORT_FALLBACK

if [[ ! -s "$KEY_FILE" || ! -f "$KEY_FILE" || -L "$KEY_FILE" ]]; then
  echo "hopwing proxy key is missing: $KEY_FILE" >&2
  exit 1
fi
HOPWING_API_KEY="$(<"$KEY_FILE")"
export HOPWING_API_KEY

if [[ -x "$SCRIPT_DIR/hopwing" ]]; then
  exec "$SCRIPT_DIR/hopwing" serve --host 127.0.0.1 --port "$HOPWING_PORT"
fi

if ! command -v hopwing >/dev/null 2>&1; then
  echo "installed hopwing command was not found in PATH" >&2
  exit 1
fi

exec hopwing serve --host 127.0.0.1 --port "$HOPWING_PORT"
