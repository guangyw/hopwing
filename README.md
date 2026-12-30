# Hopwing

**One Copilot login for Claude Code, Codex, and Copilot CLI.**

Hopwing connects your coding tools to GitHub Copilot through a local proxy at
`127.0.0.1:4141`. It supports streaming, tool calls, and images, and translates
between API protocols only when needed.

> Hopwing is an independent project, not an official GitHub product. The proxy
> runs locally, but model requests, including code and images, go to Copilot.
> Check your plan and organization policies before use.

## Quick start

Download Hopwing, run `./setup.sh`, then open a new terminal to launch your client.
**No Rust toolchain or Git checkout is required.**

You'll need GitHub Copilot access, Bash, `curl`, and Python 3.11+.
Prefer a single binary without shell or editor changes? See [Standalone](#standalone).

### 1. Download and extract

Choose your download below. If you're unsure which one to pick, run `uname -sm`.

| Computer | `uname -sm` | Download |
|---|---|---|
| Mac (Apple silicon) | `Darwin arm64` | [macOS ARM64](https://github.com/guangyw/hopwing/releases/latest/download/hopwing-macos-arm64.tar.gz) |
| Mac (Intel) | `Darwin x86_64` | [macOS x86-64](https://github.com/guangyw/hopwing/releases/latest/download/hopwing-macos-x86_64.tar.gz) |
| Linux (Intel or AMD) | `Linux x86_64` | [Linux x86-64](https://github.com/guangyw/hopwing/releases/latest/download/hopwing-linux-x86_64.tar.gz) |
| Linux (ARM64) | `Linux aarch64` | [Linux ARM64](https://github.com/guangyw/hopwing/releases/latest/download/hopwing-linux-arm64.tar.gz) |

Linux builds target glibc (Ubuntu 22.04 or newer). The macOS binaries are not notarized.

<details>
<summary>Verify the download with SHA-256</summary>

Download [SHA256SUMS](https://github.com/guangyw/hopwing/releases/latest/download/SHA256SUMS)
to the same folder as the archive. From that folder, run the command for your OS
and compare the result with the line for your filename in `SHA256SUMS`.

- macOS: `shasum -a 256 hopwing-macos-*.tar.gz`
- Linux: `sha256sum hopwing-linux-*.tar.gz`

If the checksums differ, don't run the installer.

</details>

Extract the archive and open a terminal **inside the extracted folder**.
For example, on an Apple silicon Mac:

```bash
cd ~/Downloads &&
  tar -xzf hopwing-macos-arm64.tar.gz &&
  cd hopwing-macos-arm64
```

### 2. Run setup

By default, setup configures your shell, VS Code, and Codex Desktop. It also
installs or updates Claude Code if needed. To skip any of these changes,
choose [setup options](#setup-options) before running the installer.

```bash
./setup.sh
```

Follow the GitHub sign-in prompt if it appears. Setup creates your local key
and starts Hopwing in the background where supported. You don't need to run
`hopwing serve` yourself.

### 3. Launch your client

**Open a new terminal** so your shell picks up the new commands.

| Client | How to start |
|---|---|
| Claude Code | `hopwing-claude` |
| Codex CLI | `hopwing-codex` |
| Copilot CLI | `hopwing-copilot` (install Copilot CLI separately) |
| Codex Desktop | Restart the app, then use it as usual. |

The Claude Code and Codex CLI launchers can install or update their clients on
first use. If your system has no user service manager, the launchers also start
the proxy on demand.

## Setup options

Run `./setup.sh --help` from the extracted folder for the full list. You can
combine flags. For example, to set up the proxy and shell commands without
installing clients or editing VS Code and Codex settings:

```bash
./setup.sh --no-clients --no-vscode --no-codex-app
```

| Goal | Command |
|---|---|
| Keep your existing Codex provider | `./setup.sh --no-codex-app` |
| Leave VS Code settings alone | `./setup.sh --no-vscode` |
| Skip client installation during setup | `./setup.sh --no-clients` |
| Use only an existing Copilot CLI | `./setup-copilot.sh` |
| Use a different port | `HOPWING_PORT=4242 ./setup.sh` |
| Remove Hopwing but keep your key and login | `./setup.sh --uninstall` |

<details>
<summary>What does setup change?</summary>

The [installer](setup.sh) copies Hopwing and its launchers to
`~/.local/share/hopwing/launcher`, stores settings in `~/.config/hopwing`, and
registers a user service with launchd or systemd when available. Use `--no-rc`
to skip shell changes or `--no-service` to skip service registration.

Setup selects the `hopwing` provider in `~/.codex/config.toml` and saves a
one-time backup as `config.toml.hopwing.bak` if the file exists. It leaves the
model picker, default model, and reasoning settings to Codex. If another provider
is selected, setup stops rather than overwriting it.

The [client installer](scripts/install-pinned-clients.sh) downloads Claude Code
or Codex CLI when missing or below the minimum supported version.

</details>

## Standalone

<details>
<summary>Run the binary without installing a service or changing client settings</summary>

This is an alternative to `./setup.sh`. Start in the extracted folder.

Sign in and follow the GitHub device login instructions if prompted.

```bash
./hopwing login
```

Create a local key once so the server and clients can read it from separate
terminals. This example uses OpenSSL and keeps an existing key intact.

```bash
(
  set -eC
  umask 077
  config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing"
  mkdir -p "$config_dir"
  if [ ! -e "$config_dir/api-key" ]; then
    key=$(openssl rand -hex 32)
    printf 'sk-hopwing-%s\n' "$key" > "$config_dir/api-key"
  fi
)
./hopwing serve
```

In a second terminal, from the same directory, check the server and start an
installed client:

```bash
curl --noproxy 127.0.0.1 -fsS http://127.0.0.1:4141/health
./hopwing run codex
```

Replace `codex` with `claude` or `copilot` to launch another client. `run`
checks the listener and sets the client's connection details for that process
only. Stop the foreground server with **Ctrl+C**. In the examples below, use
`./hopwing` wherever you see `hopwing` if it's not on your `PATH`.

</details>

## Using the API

Use the **local Hopwing key**, not a GitHub token. Send it as
`Authorization: Bearer <key>` or `x-api-key: <key>`. Gemini also accepts
`x-goog-api-key`. Only `/` and `/health` work without a key.

For example, send a Messages request using the key file from either setup:

```bash
key_file="${XDG_CONFIG_HOME:-$HOME/.config}/hopwing/api-key"
printf 'x-api-key: %s\n' "$(cat "$key_file")" | \
  curl --noproxy 127.0.0.1 -sS http://127.0.0.1:4141/v1/messages \
    -H @- -H 'Content-Type: application/json' \
    -d '{"model":"sonnet","max_tokens":64,"messages":[{"role":"user","content":"Hello"}]}'
```

| API | Endpoint |
|---|---|
| Anthropic Messages | `POST /v1/messages` |
| Local token estimate | `POST /v1/messages/count_tokens` |
| OpenAI Chat Completions | `POST /v1/chat/completions` |
| OpenAI Responses | `POST /v1/responses` |
| OpenAI and Anthropic model catalogs | `GET /v1/models` |
| Gemini model catalog | `GET /v1beta/models` |
| Gemini generation | `POST /v1beta/models/gemini-4-neon:generateContent` |
| Gemini streaming | `POST /v1beta/models/gemini-4-neon:streamGenerateContent` |

Gemini generation also accepts `/v1` in place of `/v1beta`. Only Neon is
supported on these routes. For Anthropic clients that require Chat translation,
send `X-Hopwing-Messages-Mode: chat`.

The local catalog lists models Hopwing can route, not necessarily models your
account can use. Run `hopwing models` to compare it with Copilot's catalog.
Copilot enforces context and output limits. Hopwing estimates tokens only on
the explicit count endpoint.

## Configuration

The standalone binary reads environment variables. Use the same settings in
both terminals so `hopwing run` can verify the server. For a managed service,
set options when running setup, for example `HOPWING_PORT=4242 ./setup.sh`.
Setup saves service settings in `~/.config/hopwing/service.env`. If you set
`XDG_CONFIG_HOME`, Hopwing uses `$XDG_CONFIG_HOME/hopwing` instead.

| Variable | Default | Purpose |
|---|---|---|
| `HOPWING_PORT` | `4141` | Loopback listener port |
| `HOPWING_API_KEY` | Private `api-key` file | Override the local key in standalone mode |
| `HOPWING_MAX_BODY_BYTES` | `33554432` (32 MiB) | Maximum request size; `0` disables the cap |
| `HOPWING_MAX_CONCURRENCY` | `0` (unlimited) | Maximum concurrent requests, including streams |
| `HOPWING_REQUEST_TIMEOUT` | `600` | Request and read timeout in seconds |
| `HOPWING_CONNECT_TIMEOUT` | `30` | Connection timeout in seconds |
| `HOPWING_PROCESS_IMAGES` | `true` | Resize inline images and strip metadata |
| `HOPWING_MAX_IMAGE_PIXELS` | `40000000` | Maximum decoded pixels per processed image |
| `GITHUB_COPILOT_TOKEN_DIR` | `~/.config/hopwing/github_copilot` | Private Copilot credential cache |
| `HOPWING_TOKEN_STATE_FILE` | `~/.claude/token_usage.json` | Latest context usage reported by Copilot |

<details>
<summary>Advanced settings</summary>

| Variable | Default | Purpose |
|---|---|---|
| `HOPWING_PORT_FALLBACK` | `false` | Try nearby ports in standalone mode; managed launchers use a fixed port |
| `HOPWING_DEVICE_FLOW` | `true` | Allow interactive device login |
| `HOPWING_SESSION_REFRESH_SKEW` | `300` | Seconds before session expiry to refresh credentials |
| `HOPWING_EDITOR_VERSION` | `vscode/1.103.1` | Copilot editor version header |
| `COPILOT_RESPONSES_INTEGRATION_ID` | Unset | Optional integration header for Responses requests |

</details>

## Troubleshooting

| Symptom | What to check |
|---|---|
| `./setup.sh: No such file or directory` | Open the extracted folder. `ls` should show both `setup.sh` and `hopwing`. |
| Setup asks for Cargo | Download a prebuilt archive from [Quick start](#quick-start), not GitHub's **Source code** archive. |
| `hopwing-codex: command not found` | Open a new terminal. If you used `--no-rc`, setup skipped the shell commands. |
| Connection refused | Check `/health` on the configured port. For managed installs, see `~/.local/state/hopwing/log/proxy.log`. |
| `401` from Hopwing | Make sure the client and proxy use the same local key. |
| Copilot authentication expired | Run `hopwing login`. Use `hopwing login --quick` for a noninteractive check. |
| `413` request body too large | Reduce the request size or raise `HOPWING_MAX_BODY_BYTES`. Image limits are separate. |

Hopwing buffers request bodies in memory. Disabling the size cap can exhaust
memory, especially with concurrent requests. Keep the listener on loopback and
do not share the key or credential cache. See the [security model](docs/security-review.md)
for the trust boundary and known limitations.

## Development

To build from source, install [stable Rust and Cargo](https://rustup.rs/).
Running `./setup.sh` from a source checkout builds the locked release locally
instead of using a bundled executable.

```bash
git clone https://github.com/guangyw/hopwing.git
cd hopwing
cargo build --release --locked
./target/release/hopwing --version
```

The [design notes](docs/design.md) cover routing, streaming, authentication,
and image handling. The Rust tests use local mock servers and do not require a
Copilot login.

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

To check the installer and client integrations, use [uv](https://docs.astral.sh/uv/)
with Python 3.12 after building the release binary:

```bash
uv sync --locked --dev
uv run --frozen ruff check .
uv run --frozen ruff format --check .
uv run --frozen pyright
uv run --frozen pytest -q
uv run --frozen pytest -q tests/managed_install.py
```

The model registry is embedded from [`rust/models.json`](rust/models.json).
`hopwing models --scaffold` prints candidate entries as JSON. Review their
protocol, limits, and tool support before adding them and rebuilding.

## License

Hopwing is licensed under the [MIT License](LICENSE).
