#!/usr/bin/env bash
set -euo pipefail

umask 077

usage() {
  echo "usage: run-agent.sh {claude|codex|copilot} [agent arguments...]" >&2
}

if [[ $# -lt 1 ]]; then
  usage
  exit 2
fi

CLIENT="$1"
CLIENT_BIN="$CLIENT"
shift
case "$CLIENT" in
  claude | codex | copilot | hopwing) ;;
  /*/claude) CLIENT=claude ;;
  *)
    usage
    exit 2
    ;;
esac

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/hopwing"
KEY_FILE="$CONFIG_DIR/api-key"
SERVICE_ENV="$CONFIG_DIR/service.env"
FALLBACK_PID_FILE="$STATE_DIR/proxy.pid"
FALLBACK_LOCK_DIR="$STATE_DIR/proxy-start.lock"
mkdir -p "$CONFIG_DIR" "$STATE_DIR/log"
chmod 700 "$CONFIG_DIR" "$STATE_DIR" "$STATE_DIR/log"

python3 "$SCRIPT_DIR/ensure_key.py" "$KEY_FILE"
NO_PROXY="${NO_PROXY:+$NO_PROXY,}127.0.0.1,localhost,::1"
no_proxy="${no_proxy:+$no_proxy,}127.0.0.1,localhost,::1"
export NO_PROXY no_proxy

if [[ -f "$SERVICE_ENV" ]]; then
  set -a
  # shellcheck disable=SC1090
  source "$SERVICE_ENV"
  set +a
fi
: "${HOPWING_PORT:=4141}"
HOPWING_PORT_FALLBACK=false
export HOPWING_PORT HOPWING_PORT_FALLBACK
BASE_URL="http://127.0.0.1:$HOPWING_PORT"

export PATH="${XDG_BIN_HOME:-$HOME/.local/bin}:$HOME/.local/bin:$PATH"
if [[ "$CLIENT" == hopwing ]]; then
  export HOPWING_API_KEY="$(<"$KEY_FILE")"
  exec "$SCRIPT_DIR/hopwing" "$@"
fi
if [[ "$CLIENT_BIN" == "$CLIENT" && -x "$SCRIPT_DIR/install-pinned-clients.sh" && "$CLIENT" != "copilot" ]]; then
  if command -v "$CLIENT" >/dev/null 2>&1; then
    if ! "$SCRIPT_DIR/install-pinned-clients.sh" --upgrade-only "$CLIENT" >&2; then
      echo "Could not upgrade $CLIENT; using the installed version." >&2
    fi
    hash -r
  else
    "$SCRIPT_DIR/install-pinned-clients.sh" "$CLIENT" >&2
  fi
fi

HOPWING_API_KEY="$(<"$KEY_FILE")"
export HOPWING_API_KEY
if [[ -x "$SCRIPT_DIR/hopwing" ]]; then
  HOPWING_BIN="$SCRIPT_DIR/hopwing"
elif [[ -n "${HOPWING_CLI:-}" && -x "$HOPWING_CLI" ]]; then
  HOPWING_BIN="$HOPWING_CLI"
elif command -v hopwing >/dev/null 2>&1; then
  HOPWING_BIN="$(command -v hopwing)"
elif [[ -n "${HOPWING_DEV_CHECKOUT:-}" && -x "$HOPWING_DEV_CHECKOUT/target/release/hopwing" ]]; then
  HOPWING_BIN="$HOPWING_DEV_CHECKOUT/target/release/hopwing"
else
  echo "hopwing is not installed; run ./setup.sh from the repository root" >&2
  exit 1
fi

"$HOPWING_BIN" login --quick >&2 || {
  status=$?
  if [[ "$status" != 2 ]]; then exit "$status"; fi
  "$HOPWING_BIN" login >&2
}

EXPECTED_BUILD_ID="$("$HOPWING_BIN" build-id)"
EXPECTED_CONFIG_ID="$("$HOPWING_BIN" config-id)"

health_owned() {
  python3 "$SCRIPT_DIR/wait_for_proxy.py" "$HOPWING_PORT" "$KEY_FILE" \
    "$STATE_DIR/log/proxy.log" --once --build-id "$EXPECTED_BUILD_ID" \
    --config-id "$EXPECTED_CONFIG_ID"
}

acquire_service_lock() {
  local attempt owner missing_owner_attempts=0 owner_temp
  for attempt in {1..300}; do
    if mkdir "$FALLBACK_LOCK_DIR" 2>/dev/null; then
      chmod 700 "$FALLBACK_LOCK_DIR"
      owner_temp="$FALLBACK_LOCK_DIR/.owner.$$"
      printf '%s\n' "$$" >"$owner_temp"
      mv -f "$owner_temp" "$FALLBACK_LOCK_DIR/owner"
      trap release_service_lock EXIT
      return 0
    fi
    if [[ -f "$FALLBACK_LOCK_DIR/owner" ]]; then
      missing_owner_attempts=0
      owner="$(<"$FALLBACK_LOCK_DIR/owner")"
      if [[ ! "$owner" =~ ^[1-9][0-9]*$ ]] || ! kill -0 "$owner" 2>/dev/null; then
        rm -f "$FALLBACK_LOCK_DIR/owner"
        rmdir "$FALLBACK_LOCK_DIR" 2>/dev/null || true
        continue
      fi
    else
      ((missing_owner_attempts += 1))
      if ((missing_owner_attempts >= 10)); then
        rmdir "$FALLBACK_LOCK_DIR" 2>/dev/null || true
        missing_owner_attempts=0
        continue
      fi
    fi
    sleep 0.1
  done
  echo "timed out waiting for the hopwing service startup lock" >&2
  return 1
}

release_service_lock() {
  local owner=""
  if [[ -f "$FALLBACK_LOCK_DIR/owner" ]]; then
    owner="$(<"$FALLBACK_LOCK_DIR/owner")"
  fi
  if [[ "$owner" == "$$" ]]; then
    rm -f "$FALLBACK_LOCK_DIR/owner"
    rmdir "$FALLBACK_LOCK_DIR" 2>/dev/null || true
  fi
}

read_fallback_record() {
  FALLBACK_PID=""
  FALLBACK_PORT=""
  local trailing=""
  [[ -f "$FALLBACK_PID_FILE" ]] || return 1
  IFS=' ' read -r FALLBACK_PID FALLBACK_PORT trailing <"$FALLBACK_PID_FILE" || return 1
  [[ -z "$trailing" ]] || return 1
  [[ "$FALLBACK_PID" =~ ^[1-9][0-9]*$ ]] || return 1
  [[ "$FALLBACK_PORT" =~ ^[1-9][0-9]*$ ]] || return 1
  ((FALLBACK_PORT <= 65535))
}

fallback_process_owned() {
  local process_uid command_line
  kill -0 "$FALLBACK_PID" 2>/dev/null || return 1
  process_uid="$(ps -p "$FALLBACK_PID" -o uid= 2>/dev/null | tr -d '[:space:]')" || return 1
  [[ "$process_uid" == "$(id -u)" ]] || return 1
  command_line="$(ps -ww -p "$FALLBACK_PID" -o command= 2>/dev/null)" || return 1
  [[ "$command_line" == *hopwing* && "$command_line" == *" serve "* ]] || return 1
  [[ "$command_line" == *"--host 127.0.0.1"* ]] || return 1
  [[ "$command_line" =~ (^|[[:space:]])--port[[:space:]]+$FALLBACK_PORT($|[[:space:]]) ]]
}

stop_fallback_service() {
  if ! read_fallback_record; then
    rm -f "$FALLBACK_PID_FILE"
    return 0
  fi
  if fallback_process_owned; then
    kill "$FALLBACK_PID" 2>/dev/null || true
    local attempt
    for attempt in {1..20}; do
      if ! fallback_process_owned; then
        break
      fi
      sleep 0.1
    done
    if fallback_process_owned; then
      kill -KILL "$FALLBACK_PID" 2>/dev/null || true
    fi
  elif kill -0 "$FALLBACK_PID" 2>/dev/null; then
    echo "Ignoring unowned process referenced by $FALLBACK_PID_FILE." >&2
  fi
  rm -f "$FALLBACK_PID_FILE"
}

write_fallback_record() {
  local pid="$1" temporary
  temporary="$(mktemp "$STATE_DIR/.proxy.pid.XXXXXX")"
  chmod 600 "$temporary"
  printf '%s %s\n' "$pid" "$HOPWING_PORT" >"$temporary"
  mv -f "$temporary" "$FALLBACK_PID_FILE"
}

start_service_locked() {
  local managed_service=0
  stop_fallback_service
  if [[ "$(uname -s)" == "Darwin" ]] && command -v launchctl >/dev/null 2>&1 && \
    [[ -f "$HOME/Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist" ]]; then
    local target="gui/$UID/io.github.guangyw.hopwing.proxy"
    if ! launchctl print "$target" >/dev/null 2>&1; then
      launchctl bootstrap "gui/$UID" \
        "$HOME/Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist" || return 1
    elif ! launchctl kickstart -k "$target"; then
      echo "failed to start the hopwing launchd service" >&2
      return 1
    fi
    managed_service=1
  elif command -v systemctl >/dev/null 2>&1 && [[ -d /run/systemd/system ]] && \
    [[ -f "$HOME/.config/systemd/user/hopwing-proxy.service" ]] && \
    systemctl --user show-environment >/dev/null 2>&1; then
    if ! systemctl --user restart hopwing-proxy.service; then
      echo "failed to start the hopwing systemd service" >&2
      return 1
    fi
    managed_service=1
  fi
  local attempt
  if [[ "$managed_service" -eq 1 ]]; then
    for attempt in {1..48}; do
      if health_owned; then
        return 0
      fi
      sleep 0.25
    done
    echo "managed hopwing proxy did not become healthy; see $STATE_DIR/log/proxy.log" >&2
    return 1
  fi

  local fallback_pid
  nohup "$HOPWING_BIN" serve --host 127.0.0.1 --port "$HOPWING_PORT" \
    >>"$STATE_DIR/log/proxy.log" 2>&1 </dev/null &
  fallback_pid="$!"
  FALLBACK_PID="$fallback_pid"
  FALLBACK_PORT="$HOPWING_PORT"
  local process_attempt
  for process_attempt in {1..20}; do
    if fallback_process_owned; then
      break
    fi
    sleep 0.05
  done
  if ! fallback_process_owned; then
    kill "$fallback_pid" 2>/dev/null || true
    echo "hopwing fallback process exited during startup" >&2
    return 1
  fi
  write_fallback_record "$fallback_pid"
  for attempt in {1..20}; do
    if health_owned; then
      return 0
    fi
    sleep 0.25
  done
  stop_fallback_service
  echo "hopwing proxy did not become healthy; see $STATE_DIR/log/proxy.log" >&2
  return 1
}

start_service() {
  acquire_service_lock || return 1
  local result=0
  if ! health_owned; then
    start_service_locked || result=$?
  fi
  release_service_lock
  trap - EXIT
  return "$result"
}

if ! health_owned; then
  start_service
fi

case "$CLIENT" in
  claude)
    unset ANTHROPIC_CUSTOM_MODEL_OPTION ANTHROPIC_CUSTOM_MODEL_OPTION_NAME \
      ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION
    export ANTHROPIC_BASE_URL="$BASE_URL"
    export ANTHROPIC_AUTH_TOKEN="$HOPWING_API_KEY"
    export ANTHROPIC_API_KEY="$HOPWING_API_KEY"
    export ANTHROPIC_DEFAULT_OPUS_MODEL="opus"
    export ANTHROPIC_DEFAULT_SONNET_MODEL="sonnet"
    export ANTHROPIC_DEFAULT_HAIKU_MODEL="haiku"
    exec "$CLIENT_BIN" "$@"
    ;;
  codex)
    export OPENAI_BASE_URL="$BASE_URL/v1"
    export OPENAI_API_KEY="$HOPWING_API_KEY"
    exec codex \
      -c 'model_provider="hopwing-cli"' \
      -c 'model_providers.hopwing-cli.name="Hopwing"' \
      -c "model_providers.hopwing-cli.base_url=\"$BASE_URL/v1\"" \
      -c 'model_providers.hopwing-cli.wire_api="responses"' \
      -c 'model_providers.hopwing-cli.supports_websockets=false' \
      -c 'model_providers.hopwing-cli.env_key="OPENAI_API_KEY"' \
      -c 'model_providers.hopwing-cli.requires_openai_auth=false' \
      "$@"
    ;;
  copilot)
    export COPILOT_PROVIDER_BASE_URL="$BASE_URL/v1"
    export COPILOT_PROVIDER_API_KEY="$HOPWING_API_KEY"
    : "${COPILOT_MODEL:=gpt-5.6-sol}"
    export COPILOT_MODEL
    exec copilot "$@"
    ;;
esac
