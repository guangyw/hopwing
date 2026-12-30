#!/usr/bin/env bash
set -euo pipefail

CLAUDE_FLOOR="${CLAUDE_FLOOR_VERSION:-2.1.281}"
CODEX_FLOOR="${CODEX_FLOOR_VERSION:-0.172.0}"
export PATH="${XDG_BIN_HOME:-$HOME/.local/bin}:$HOME/.local/bin:$PATH"
UPGRADE_ONLY=0
CLIENT="all"

usage() {
  echo "usage: install-pinned-clients.sh [--upgrade-only] [claude|codex|all]" >&2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --upgrade-only)
      UPGRADE_ONLY=1
      ;;
    claude | codex | all)
      CLIENT="$1"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage
      exit 2
      ;;
  esac
  shift
done

version_of() {
  local command_name="$1"
  if ! command -v "$command_name" >/dev/null 2>&1; then
    return 1
  fi
  "$command_name" --version 2>/dev/null | head -1 | \
    sed -E 's/[^0-9]*([0-9]+\.[0-9]+\.[0-9]+).*/\1/'
}

version_at_least() {
  python3 - "$1" "$2" <<'PY'
import re
import sys
def parts(value):
    match = re.search(r"\d+(?:\.\d+){1,3}", value)
    if not match:
        return ()
    return tuple(int(part) for part in match.group(0).split("."))
current, floor = map(parts, sys.argv[1:3])
raise SystemExit(0 if current and current >= floor else 1)
PY
}

install_claude() {
  local current=""
  current="$(version_of claude || true)"
  if [[ -n "$current" ]] && version_at_least "$current" "$CLAUDE_FLOOR"; then
    return
  fi
  if [[ "$UPGRADE_ONLY" -eq 1 ]] && ! command -v claude >/dev/null 2>&1; then
    return
  fi
  if command -v curl >/dev/null 2>&1; then
    local installer
    installer="$(mktemp)"
    if curl -fsSL https://claude.ai/install.sh -o "$installer"; then
      chmod 700 "$installer"
      if bash "$installer" "$CLAUDE_FLOOR"; then
        rm -f "$installer"
        return
      fi
    fi
    rm -f "$installer"
  fi
  if command -v npm >/dev/null 2>&1; then
    npm install --global "@anthropic-ai/claude-code@$CLAUDE_FLOOR"
    return
  fi
  echo "could not install Claude Code; install version $CLAUDE_FLOOR or newer" >&2
  return 1
}

install_codex() (
  local current=""
  current="$(version_of codex || true)"
  if [[ -n "$current" ]] && version_at_least "$current" "$CODEX_FLOOR"; then
    return
  fi
  if [[ "$UPGRADE_ONLY" -eq 1 ]] && ! command -v codex >/dev/null 2>&1; then
    return
  fi
  local temp install_dir
  install_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
  temp="$(mktemp -d)"
  trap 'rm -f "$temp/install.sh"; rmdir "$temp/home" "$temp" 2>/dev/null || true' EXIT
  mkdir -p "$temp/home" "$install_dir"
  curl -fsSL https://chatgpt.com/codex/install.sh -o "$temp/install.sh"
  CODEX_HOME="${CODEX_HOME:-$HOME/.codex}" HOME="$temp/home" \
    CODEX_NON_INTERACTIVE=1 CODEX_INSTALL_DIR="$install_dir" \
    sh "$temp/install.sh" --release "$CODEX_FLOOR"
)

verify_floor() {
  local version
  version="$(version_of "$1" || true)"
  if [[ "$UPGRADE_ONLY" -eq 1 ]] && ! command -v "$1" >/dev/null 2>&1; then
    return
  fi
  if ! version_at_least "$version" "$2"; then
    echo "Expected $1 $2 or newer on PATH after installation." >&2
    return 1
  fi
}

case "$CLIENT" in
  claude)
    install_claude
    verify_floor claude "$CLAUDE_FLOOR"
    ;;
  codex)
    install_codex
    verify_floor codex "$CODEX_FLOOR"
    ;;
  all)
    install_claude
    verify_floor claude "$CLAUDE_FLOOR"
    install_codex
    verify_floor codex "$CODEX_FLOOR"
    ;;
esac

