#!/usr/bin/env bash
set -euo pipefail

umask 077
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing"
KEY_FILE="$CONFIG_DIR/api-key"

if [[ ! -f "$KEY_FILE" || -L "$KEY_FILE" ]]; then
  echo "Hopwing proxy key is missing or unsafe: $KEY_FILE" >&2
  exit 1
fi
IFS= read -r token <"$KEY_FILE"
if [[ ( "$token" != sk-hopwing-* && "$token" != sk-agentmux-* ) || "${#token}" -lt 32 ]]; then
  echo "Hopwing proxy key is invalid: $KEY_FILE" >&2
  exit 1
fi
printf '%s\n' "$token"
