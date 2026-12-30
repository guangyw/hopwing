#!/usr/bin/env bash
set -euo pipefail

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
  echo "setup.sh must be executed, not sourced" >&2
  return 1
fi

umask 077

PACKAGE_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/hopwing"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/hopwing"
LAUNCHER_DIR="$DATA_DIR/launcher"
LAUNCHER_FILES=(
  run-agent.sh hopwing-proxy.sh install-pinned-clients.sh codex-vscode
  configure_claude_code_vscode.py configure_codex_vscode.py configure_codex_app.py
  codex-app-token.sh vscode_settings.py ensure_key.py wait_for_proxy.py
)
KEY_FILE="$CONFIG_DIR/api-key"
CODEX_CONFIG="${CODEX_HOME:-$HOME/.codex}/config.toml"
SERVICE_ENV="$CONFIG_DIR/service.env"
FALLBACK_PID_FILE="$STATE_DIR/proxy.pid"
START_MARKER="# >>> hopwing >>>"
END_MARKER="# <<< hopwing <<<"

DO_LOGIN=1
DO_CLIENTS=1
DO_VSCODE=1
DO_CODEX_APP=1
DO_TOOL_INSTALL=1
DO_SERVICE=1
DO_RC=1
COPILOT_ONLY=0
VSCODE_ONLY=0
UNINSTALL=0

usage() {
  cat <<'EOF'
usage: setup.sh [options]

  --no-login                  Skip GitHub Copilot login
  --no-clients                Do not install agent clients
  --no-vscode                 Do not configure VS Code wrappers
  --no-codex-app              Do not configure the Codex desktop app
  --vscode-only               Only install/configure VS Code wrappers
  --rust                      Install the Rust proxy (default)
  --no-tool-install           Reuse the currently installed runtime
  --no-service                Do not install a launchd/systemd user service
  --no-rc                     Do not change shell startup files
  --copilot-only              Install only the Copilot CLI wrapper path
  --uninstall                 Remove the installed tool, service, and shell wiring
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-login) DO_LOGIN=0 ;;
    --no-clients) DO_CLIENTS=0 ;;
    --no-vscode) DO_VSCODE=0 ;;
    --no-codex-app) DO_CODEX_APP=0 ;;
    --vscode-only) VSCODE_ONLY=1 ;;
    --no-plugins) : ;; # Accepted by older setup callers.
    --no-tool-install) DO_TOOL_INSTALL=0 ;;
    --rust) : ;;
    --no-service) DO_SERVICE=0 ;;
    --no-rc) DO_RC=0 ;;
    --copilot-only) COPILOT_ONLY=1 ;;
    --uninstall) UNINSTALL=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if [[ "$COPILOT_ONLY" -eq 1 ]]; then
  DO_CLIENTS=0
  DO_LOGIN=0
  DO_VSCODE=0
  DO_CODEX_APP=0
fi

if [[ "$DO_CODEX_APP" -eq 1 && "$VSCODE_ONLY" -eq 0 ]] && \
   [[ "$UNINSTALL" -eq 0 || -f "$CODEX_CONFIG" ]] && \
   ! python3 -c 'import tomllib' 2>/dev/null; then
  echo "Codex configuration requires Python 3.11+ on PATH; use --no-codex-app to skip it." >&2
  exit 1
fi

replace_marked_block() {
  local path="$1"
  local replacement="$2"
  RC_PATH="$path" RC_REPLACEMENT="$replacement" python3 - <<'PY'
import os
from pathlib import Path

path = Path(os.environ["RC_PATH"]).expanduser()
start = "# >>> hopwing >>>"
end = "# <<< hopwing <<<"
replacement = os.environ["RC_REPLACEMENT"]
original = path.read_text() if path.exists() else ""
lines = original.splitlines(keepends=True)
output = []
skipping = False
for line in lines:
    if line.strip() == start:
        if skipping:
            raise ValueError(f"nested hopwing start marker in {path}")
        skipping = True
        continue
    if line.strip() == end:
        if not skipping:
            raise ValueError(f"unmatched hopwing end marker in {path}")
        skipping = False
        continue
    if not skipping:
        output.append(line)
if skipping:
    raise ValueError(f"unmatched hopwing start marker in {path}")
updated = "".join(output).rstrip()
if replacement:
    updated = (updated + "\n\n" if updated else "") + replacement.rstrip() + "\n"
elif updated:
    updated += "\n"
path.parent.mkdir(parents=True, exist_ok=True)
path.write_text(updated)
PY
}

remove_native_fish() {
  local file="$HOME/.config/fish/functions/hopwing.fish"
  if [[ -f "$file" && ! -L "$file" ]] && grep -Fq "\"$LAUNCHER_DIR/run-agent.sh\" hopwing " "$file"; then
    rm -f "$file"
  fi
}

remove_shell_wiring() {
  local rc
  for rc in "$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.bash_profile" "$HOME/.profile"; do
    if [[ -f "$rc" ]]; then
      replace_marked_block "$rc" ""
    fi
  done
  rm -f \
    "$HOME/.config/fish/functions/hopwing-claude.fish" \
    "$HOME/.config/fish/functions/hopwing-codex.fish" \
    "$HOME/.config/fish/functions/hopwing-copilot.fish"
  remove_native_fish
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

configure_vscode() {
  local root edition settings
  if [[ "$(uname -s)" == Darwin ]]; then
    root="$HOME/Library/Application Support"
  else
    root="${XDG_CONFIG_HOME:-$HOME/.config}"
  fi
  for edition in Code "Code - Insiders"; do
    settings="$root/$edition/User/settings.json"
    if [[ "$edition" != Code && ! -d "$(dirname "$settings")" ]]; then continue; fi
    if [[ "$UNINSTALL" -eq 1 && ! -f "$settings" ]]; then continue; fi
    python3 "$PACKAGE_DIR/scripts/configure_claude_code_vscode.py" \
      --settings "$settings" --launcher "$LAUNCHER_DIR/run-agent.sh" "$@"
    python3 "$PACKAGE_DIR/scripts/configure_codex_vscode.py" \
      --settings "$settings" --launcher "$LAUNCHER_DIR/codex-vscode" "$@"
  done
}

remove_service() {
  stop_fallback_service
  if [[ "$(uname -s)" == "Darwin" ]]; then
    launchctl bootout "gui/$UID/io.github.guangyw.hopwing.proxy" >/dev/null 2>&1 || true
    rm -f "$HOME/Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist"
  elif command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now hopwing-proxy.service >/dev/null 2>&1 || true
    rm -f "$HOME/.config/systemd/user/hopwing-proxy.service"
    systemctl --user daemon-reload >/dev/null 2>&1 || true
  fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
  if [[ "$DO_VSCODE" -eq 1 ]]; then configure_vscode --remove; fi
  if [[ "$DO_SERVICE" -eq 1 ]]; then remove_service; fi
  if [[ "$DO_RC" -eq 1 ]]; then remove_shell_wiring; fi
  if [[ "$DO_CODEX_APP" -eq 1 && -f "$CODEX_CONFIG" ]]; then
    python3 "$PACKAGE_DIR/scripts/configure_codex_app.py" \
      --config "$CODEX_CONFIG" --remove
  fi
  if [[ -d "$LAUNCHER_DIR" && ! -L "$LAUNCHER_DIR" ]]; then
    rm -f "$LAUNCHER_DIR/hopwing" "$LAUNCHER_DIR/serve-service.sh"
    for script in "${LAUNCHER_FILES[@]}"; do
      if [[ ! -d "$LAUNCHER_DIR/$script" ]]; then rm -f "$LAUNCHER_DIR/$script"; fi
    done
    rmdir "$LAUNCHER_DIR" "$DATA_DIR" 2>/dev/null || true
  fi
  echo "Removed hopwing tool and wiring. Credentials remain in $CONFIG_DIR."
  exit 0
fi

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_CODEX_APP" -eq 1 ]]; then
  python3 "$PACKAGE_DIR/scripts/configure_codex_app.py" --check \
    --config "$CODEX_CONFIG" --token-command "$PACKAGE_DIR/scripts/codex-app-token.sh"
fi

for path in "$CONFIG_DIR" "$DATA_DIR" "$STATE_DIR" "$STATE_DIR/log" "$LAUNCHER_DIR" \
            "$LAUNCHER_DIR/hopwing" "$SERVICE_ENV"; do
  if [[ -L "$path" ]]; then
    echo "Refusing to install through a symlink: $path" >&2
    exit 1
  fi
done
if [[ -d "$LAUNCHER_DIR/hopwing" ]]; then
  echo "Refusing to replace directory: $LAUNCHER_DIR/hopwing" >&2
  exit 1
fi
mkdir -p "$CONFIG_DIR" "$DATA_DIR" "$STATE_DIR/log" "$LAUNCHER_DIR"
chmod 700 "$CONFIG_DIR" "$DATA_DIR" "$STATE_DIR" "$STATE_DIR/log" "$LAUNCHER_DIR"

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_TOOL_INSTALL" -eq 1 ]]; then
  if [[ -f "$PACKAGE_DIR/Cargo.toml" ]]; then
    if ! command -v cargo >/dev/null 2>&1; then
      echo "This is a source checkout. Install Rust or download a prebuilt archive from:" >&2
      echo "https://github.com/guangyw/hopwing/releases/latest" >&2
      exit 1
    fi
    cargo build --manifest-path "$PACKAGE_DIR/Cargo.toml" --target-dir "$PACKAGE_DIR/target" \
      --release --locked --bin hopwing
    binary="$PACKAGE_DIR/target/release/hopwing"
  else
    binary="$PACKAGE_DIR/hopwing"
  fi
  if [[ ! -f "$binary" || -L "$binary" || ! -x "$binary" ]] || ! "$binary" build-id >/dev/null; then
    echo "Missing or incompatible Hopwing binary for $(uname -sm): $binary" >&2
    exit 1
  fi
fi

for script in "${LAUNCHER_FILES[@]}"; do
  if [[ -d "$LAUNCHER_DIR/$script" ]]; then
    echo "Refusing to replace directory: $LAUNCHER_DIR/$script" >&2
    exit 1
  fi
  temporary="$(mktemp "$LAUNCHER_DIR/.install.XXXXXX")"
  cp "$PACKAGE_DIR/scripts/$script" "$temporary"
  chmod 700 "$temporary"
  mv -f "$temporary" "$LAUNCHER_DIR/$script"
done

python3 "$LAUNCHER_DIR/ensure_key.py" "$KEY_FILE"

configure_service_env() {
  HOPWING_SERVICE_ENV="$SERVICE_ENV" python3 - <<'PY'
import os
import re
import shlex
from pathlib import Path

path = Path(os.environ["HOPWING_SERVICE_ENV"])
managed = (
    "HOPWING_PORT",
    "GITHUB_COPILOT_API_BASE",
    "GITHUB_COPILOT_TOKEN_DIR",
    "HOPWING_EDITOR_VERSION",
    "HOPWING_DEVICE_FLOW",
    "HOPWING_PROCESS_IMAGES",
    "HOPWING_MAX_CONCURRENCY",
    "HOPWING_TOKEN_STATE_FILE",
    "HOPWING_MAX_IMAGE_PIXELS",
    "HOPWING_MAX_BODY_BYTES",
    "HOPWING_SESSION_REFRESH_SKEW",
    "HOPWING_REQUEST_TIMEOUT",
    "HOPWING_CONNECT_TIMEOUT",
    "COPILOT_RESPONSES_INTEGRATION_ID",
)
retired = (
    "HOPWING_ENFORCE_CONTEXT",
    "HOPWING_PROVIDER_API_KEY",
    "HOPWING_PROVIDER_BASE_URL",
    "HOPWING_PROVIDER_ALIAS",
    "HOPWING_PROVIDER_MODEL",
    "HOPWING_PROVIDER_CONTEXT_WINDOW",
    "HOPWING_PROVIDER_MAX_OUTPUT_TOKENS",
)
updates = {name: os.environ[name] for name in managed if name in os.environ}
if not path.exists() and "HOPWING_PORT" not in updates:
    updates["HOPWING_PORT"] = "4141"
lines = path.read_text().splitlines() if path.exists() else []
assignment_names = (*updates, *retired, "HOPWING_PORT_FALLBACK")
if assignment_names:
    assignment = re.compile(
        r"^\s*(?:export\s+)?(" + "|".join(map(re.escape, assignment_names)) + r")="
    )
    lines = [line for line in lines if assignment.match(line) is None]
if updates:
    lines.extend(f"{name}={shlex.quote(value)}" for name, value in updates.items())
service_port = "4141"
for line in lines:
    if not re.match(r"^\s*(?:export\s+)?HOPWING_PORT=", line):
        continue
    fields = shlex.split(line, comments=True)
    if fields[:1] == ["export"]:
        fields = fields[1:]
    if len(fields) != 1:
        raise SystemExit("Expected one HOPWING_PORT assignment per line")
    service_port = fields[0].partition("=")[2] or "4141"
try:
    parsed_port = int(service_port)
except ValueError as exc:
    raise SystemExit("HOPWING_PORT must be an integer") from exc
if not 1 <= parsed_port <= 65535:
    raise SystemExit("HOPWING_PORT must be between 1 and 65535")
path.write_text("\n".join(lines).rstrip() + "\n")
print(parsed_port)
PY
}

configure_shell() {
  local cli=""
  if [[ -x "$LAUNCHER_DIR/hopwing" ]]; then
    cli="hopwing() { \"$LAUNCHER_DIR/run-agent.sh\" hopwing \"\$@\"; }
"
  fi
  if [[ "$COPILOT_ONLY" -eq 1 ]]; then
    shell_block="$START_MARKER
${cli}hopwing-copilot() { \"$LAUNCHER_DIR/run-agent.sh\" copilot \"\$@\"; }
$END_MARKER"
  else
    shell_block="$START_MARKER
${cli}hopwing-claude() { \"$LAUNCHER_DIR/run-agent.sh\" claude \"\$@\"; }
hopwing-codex() { \"$LAUNCHER_DIR/run-agent.sh\" codex \"\$@\"; }
hopwing-copilot() { \"$LAUNCHER_DIR/run-agent.sh\" copilot \"\$@\"; }
$END_MARKER"
  fi
  rc_targets=()
  for candidate in "$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.bash_profile" "$HOME/.profile"; do
    if [[ -f "$candidate" ]]; then
      rc_targets+=("$candidate")
    fi
  done
  if [[ ${#rc_targets[@]} -eq 0 ]]; then
    case "${SHELL:-}" in
      */bash) rc_targets+=("$HOME/.bashrc") ;;
      *) rc_targets+=("$HOME/.zshrc") ;;
    esac
  fi
  for rc in "${rc_targets[@]}"; do
    replace_marked_block "$rc" "$shell_block"
  done

  fish_dir="$HOME/.config/fish/functions"
  mkdir -p "$fish_dir"
  chmod 700 "$HOME/.config/fish" "$fish_dir"
  if [[ -n "$cli" ]]; then
    cat >"$fish_dir/hopwing.fish" <<EOF
function hopwing
    "$LAUNCHER_DIR/run-agent.sh" hopwing \$argv
end
EOF
  else
    remove_native_fish
  fi
  fish_clients=(claude codex copilot)
  if [[ "$COPILOT_ONLY" -eq 1 ]]; then
    fish_clients=(copilot)
  fi
  for client in "${fish_clients[@]}"; do
    cat >"$fish_dir/hopwing-$client.fish" <<EOF
function hopwing-$client
    "$LAUNCHER_DIR/run-agent.sh" $client \$argv
end
EOF
  done
}

wait_for_proxy() {
  if [[ -x "$LAUNCHER_DIR/hopwing" ]]; then
    local build config
    build="$("$LAUNCHER_DIR/hopwing" build-id)"
    config="$("$LAUNCHER_DIR/run-agent.sh" hopwing config-id)"
    set -- --build-id "$build" --config-id "$config"
  fi
  python3 "$PACKAGE_DIR/scripts/wait_for_proxy.py" "$SERVICE_PORT" "$KEY_FILE" \
    "$STATE_DIR/log/proxy.log" "$@"
}

bootstrap_launchd() {
  local error attempt
  error="$(mktemp "$STATE_DIR/.launchctl-bootstrap.XXXXXX")" || return 1
  for attempt in {1..30}; do
    if launchctl bootstrap "gui/$UID" "$plist" 2>"$error"; then
      rm -f "$error"
      return 0
    fi
    sleep 0.2
  done
  cat "$error" >&2
  rm -f "$error"
  echo "Unable to register the Hopwing user LaunchAgent after multiple attempts." >&2
  return 1
}

install_service() {
  if [[ "$(uname -s)" == "Darwin" ]]; then
    stop_fallback_service
    mkdir -p "$(dirname "$plist")"
    registration=launchd
    python3 - "$plist" "$LAUNCHER_DIR/hopwing-proxy.sh" "$STATE_DIR/log/proxy.log" <<'PY'
import os
import plistlib
import sys
from pathlib import Path

plist, launcher, log = sys.argv[1:]
with Path(plist).open("wb") as stream:
    plistlib.dump({
        "Label": "io.github.guangyw.hopwing.proxy",
        "ProgramArguments": [launcher],
        "RunAtLoad": True,
        "KeepAlive": True,
        "ThrottleInterval": 10,
        "ProcessType": "Interactive",
        "WorkingDirectory": os.environ["HOME"],
        "EnvironmentVariables": {
            key: os.environ[key] for key in ("XDG_CONFIG_HOME", "UV_TOOL_BIN_DIR")
            if os.environ.get(key)
        },
        "StandardOutPath": log,
        "StandardErrorPath": log,
    }, stream)
PY
    chmod 600 "$plist"
    if [[ "$restore" != launchd ]]; then
      launchctl bootout "$target" >/dev/null 2>&1 || true
    fi
    launchctl enable "$target"
    bootstrap_launchd
    started=launchd
    launchctl kickstart "$target"
    wait_for_proxy
  elif [[ -d /run/systemd/system ]] && command -v systemctl >/dev/null 2>&1 && \
    systemctl --user show-environment >/dev/null 2>&1; then
    stop_fallback_service
    mkdir -p "$(dirname "$unit")"
    registration=systemd
    cat >"$unit" <<EOF
[Unit]
Description=Hopwing localhost proxy

[Service]
Type=simple
Environment="XDG_CONFIG_HOME=${XDG_CONFIG_HOME:-$HOME/.config}" "UV_TOOL_BIN_DIR=${UV_TOOL_BIN_DIR:-$HOME/.local/bin}"
ExecStart="$LAUNCHER_DIR/hopwing-proxy.sh"
Restart=on-failure
RestartSec=10
StandardOutput=append:$STATE_DIR/log/proxy.log
StandardError=append:$STATE_DIR/log/proxy.log

[Install]
WantedBy=default.target
EOF
    chmod 600 "$unit"
    systemctl --user daemon-reload
    systemctl --user enable hopwing-proxy.service
    started=systemd
    systemctl --user restart hopwing-proxy.service
    wait_for_proxy
  else
    echo "No usable user service manager; run-agent.sh will use a private nohup fallback."
    if [[ "$restore" == fallback ]]; then
      restart_fallback
    fi
  fi
}

restart_fallback() {
  started=fallback
  nohup "$LAUNCHER_DIR/hopwing-proxy.sh" >>"$STATE_DIR/log/proxy.log" 2>&1 </dev/null &
  local pid=$!
  printf '%s %s\n' "$pid" "$SERVICE_PORT" >"$FALLBACK_PID_FILE"
  wait_for_proxy
}

restore=""
started=""
registration=""
native=""
backup=""
switched=0
plist="$HOME/Library/LaunchAgents/io.github.guangyw.hopwing.proxy.plist"
target="gui/$UID/io.github.guangyw.hopwing.proxy"
unit="$HOME/.config/systemd/user/hopwing-proxy.service"

cleanup_install() {
  if [[ -n "$native" ]]; then rm -f "$native"; fi
  if [[ -n "$backup" ]]; then
    rm -f "$backup/hopwing" "$backup/service.env" "$backup/plist" "$backup/unit"
    rmdir "$backup"
  fi
}

restore_on_exit() {
  local status=$?
  trap - EXIT
  set +e
  case "$started" in
    launchd) launchctl bootout "$target" ;;
    systemd) systemctl --user stop hopwing-proxy.service ;;
    fallback) stop_fallback_service ;;
  esac
  if [[ "$switched" -eq 1 ]]; then
    if [[ -f "$backup/hopwing" ]]; then
      mv -f "$backup/hopwing" "$LAUNCHER_DIR/hopwing"
    else
      rm -f "$LAUNCHER_DIR/hopwing"
    fi
  fi
  if [[ -f "$backup/service.env" ]]; then
    cp -p "$backup/service.env" "$SERVICE_ENV"
  else
    rm -f "$SERVICE_ENV"
  fi
  if [[ "$registration" == launchd ]]; then
    if [[ -f "$backup/plist" ]]; then
      cp -p "$backup/plist" "$plist"
    else
      rm -f "$plist"
    fi
  elif [[ "$registration" == systemd ]]; then
    if [[ -f "$backup/unit" ]]; then
      cp -p "$backup/unit" "$unit"
    else
      systemctl --user disable hopwing-proxy.service
      rm -f "$unit"
    fi
    systemctl --user daemon-reload
  fi
  cleanup_install
  if [[ -n "$restore" ]]; then
    echo "Setup interrupted; attempting to restore the proxy." >&2
    case "$restore" in
      launchd) bootstrap_launchd ;;
      systemd) systemctl --user start hopwing-proxy.service ;;
      fallback) SERVICE_PORT="$previous_port"; restart_fallback ;;
    esac || echo "Could not restore the proxy automatically; re-run setup." >&2
  fi
  exit "$status"
}

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_TOOL_INSTALL" -eq 1 ]]; then
  backup="$(mktemp -d "$LAUNCHER_DIR/.previous.XXXXXX")"
  if [[ -f "$SERVICE_ENV" ]]; then cp -p "$SERVICE_ENV" "$backup/service.env"; fi
  if [[ -f "$plist" ]]; then cp -p "$plist" "$backup/plist"; fi
  if [[ -f "$unit" ]]; then cp -p "$unit" "$backup/unit"; fi
  if [[ -f "$LAUNCHER_DIR/hopwing" ]]; then ln "$LAUNCHER_DIR/hopwing" "$backup/hopwing"; fi
  trap restore_on_exit EXIT
fi
SERVICE_PORT="$(configure_service_env)"
chmod 600 "$SERVICE_ENV"
if [[ -n "$backup" ]]; then
  native="$(mktemp "$LAUNCHER_DIR/.hopwing.XXXXXX")"
  install -m 700 "$binary" "$native"
  (
    set -a
    source "$SERVICE_ENV"
    HOPWING_PORT_FALLBACK=false HOPWING_API_KEY="" "$native" config-id >/dev/null
  )
  if [[ "$(uname -s)" == Darwin && -f "$plist" ]] && launchctl print "$target" >/dev/null 2>&1; then
    restore=launchd
    launchctl bootout "$target"
    for attempt in {1..60}; do
      if ! launchctl print "$target" >/dev/null 2>&1; then break; fi
      sleep 0.1
    done
    if launchctl print "$target" >/dev/null 2>&1; then
      echo "Timed out stopping the Hopwing LaunchAgent." >&2
      exit 1
    fi
  elif [[ -f "$unit" ]] && \
       systemctl --user is-active --quiet hopwing-proxy.service; then
    restore=systemd
    systemctl --user stop hopwing-proxy.service
  elif read_fallback_record && fallback_process_owned; then
    restore=fallback
    previous_port="$FALLBACK_PORT"
    stop_fallback_service
  fi
  mv -f "$native" "$LAUNCHER_DIR/hopwing"
  native=""
  switched=1
fi
if [[ -x "$LAUNCHER_DIR/hopwing" ]]; then
  export PATH="$LAUNCHER_DIR:$PATH"
fi

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_SERVICE" -eq 1 ]]; then
  install_service
elif [[ -n "$restore" ]]; then
  case "$restore" in
    launchd) bootstrap_launchd; started=launchd; wait_for_proxy ;;
    systemd) started=systemd; systemctl --user start hopwing-proxy.service; wait_for_proxy ;;
    fallback) restart_fallback ;;
  esac
fi
restore=""
trap - EXIT
cleanup_install
# A skipped service update or a restored registration may still use the old launcher.
if [[ -n "$registration" ]]; then rm -f "$LAUNCHER_DIR/serve-service.sh"; fi

if [[ "$DO_RC" -eq 1 ]]; then configure_shell; fi
if [[ "$DO_VSCODE" -eq 1 ]]; then configure_vscode; fi

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_CLIENTS" -eq 1 ]]; then
  "$LAUNCHER_DIR/install-pinned-clients.sh" claude
fi

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_LOGIN" -eq 1 ]]; then
  if [[ -x "$LAUNCHER_DIR/hopwing" ]]; then
    "$LAUNCHER_DIR/run-agent.sh" hopwing login
  elif command -v hopwing >/dev/null 2>&1; then
    hopwing login
  else
    echo "Skipping login because hopwing is not installed." >&2
  fi
fi

if [[ "$VSCODE_ONLY" -eq 0 && "$DO_CODEX_APP" -eq 1 ]]; then
  python3 "$LAUNCHER_DIR/configure_codex_app.py" \
    --config "$CODEX_CONFIG" \
    --token-command "$LAUNCHER_DIR/codex-app-token.sh" \
    --base-url "http://127.0.0.1:$SERVICE_PORT/v1"
fi

echo "Hopwing setup complete. Restart your shell or source its startup file."
