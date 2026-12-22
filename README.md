<p align="center"><img src="docs/assets/banner.png" alt="cagent: Run Claude and Codex sessions from the command line or Telegram" width="880"></p>

<p align="center"><strong>Run Claude and Codex sessions from the command line or Telegram</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="https://crates.io/crates/cagent"><img src="https://img.shields.io/crates/v/cagent.svg" alt="Crates.io"></a> <a href="https://github.com/conao3/rust-cagent/releases"><img src="https://img.shields.io/github/v/tag/conao3/rust-cagent" alt="Latest tag"></a> <a href="https://github.com/conao3/rust-cagent/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cagent?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#installation">Installation</a> | <a href="#usage">Usage</a> | <a href="#telegram-integration">Telegram integration</a> | <a href="#cron-jobs">Cron jobs</a> | <a href="#development">Development</a></p>

<h1>cagent</h1>

`cagent` is a local session manager for Claude and Codex with CLI and Telegram interfaces. The name `cagent` is short for CLI agent.

### Why cagent?

Running `claude` or `codex` inside ad-hoc terminal tabs locks each conversation to one interactive TTY. Scripts cannot address a running session by ID, SSH pipes cannot feed prompts cleanly into an existing worker, and switching to Telegram means losing local working-directory state.

Spawn an addressable background session and inspect or prompt it with a single command:

```bash
cagent session create-session --agent claude --cwd /path/to/project
```

**Before** (manual terminal tabs):

```text
tty1: claude (interactive TUI only, no stable ID, cannot script over SSH pipes)
tty2: codex  (separate terminal, no shared status inspection or Telegram topic bridge)
```

**After** (`cagent` managed sessions):

```json
{
  "SessionId": "8f3a19c4",
  "Agent": "claude"
}
```

```bash
$ echo "Run the test suite and summarize failures" \
    | cagent session send-prompt --session-id 8f3a19c4 --prompt file:///dev/stdin
{
  "SessionId": "8f3a19c4"
}

$ cagent --output table session inspect-session --session-id 8f3a19c4
------------------------------------
|          InspectSession          |
+-----------+----------------------+
| Cwd       | /path/to/project     |
| Pid       | 48219                |
| SessionId | 8f3a19c4             |
| Status    | Running              |
+-----------+----------------------+
```

## Installation

### From crates.io

```bash
cargo install cagent
```

### With Nix

```bash
nix run github:conao3/rust-cagent -- --version
# Or install into your user profile:
nix profile install github:conao3/rust-cagent
```

### Runtime prerequisites

- `claude` and/or `codex` available in `PATH` (or configured via `--agent-command` / `config.toml`)
- `~/.config/cagent/config.toml` with a Telegram bot token when running `cagent server start-server`

## Usage

Commands follow the AWS CLI grammar: `cagent [global options] <command> <subcommand> [--parameter value ...]`.

- Every parameter is named (`--session-id`, `--prompt`, `--cwd`, ...).
- Any option value starting with `file://` loads its text from disk. `file:///dev/stdin` reads the inherited standard input stream once without reopening `/dev/stdin`, so it works across SSH pipes.
- Global options: `--output json|text|table` (default `json`), `--debug`, `--version`.
- `help` works at every level: `cagent help`, `cagent session help`, `cagent session send-prompt help`.
- Output keys use PascalCase, and `text` / `table` outputs sanitize terminal control sequences before rendering.
- Exit codes:
  - `0`: success
  - `252`: invalid command or parameter
  - `254`: target not found or not running (unknown session or cron job, closed session FIFO, or server not running)
  - `255`: internal or I/O failure

### 1. Start the server

Run the supervisor in the foreground:

```bash
cagent server start-server
```

- Stops cleanly on `SIGINT` (`Ctrl-C`) or `SIGTERM` and removes its `flock`-locked PID file `${XDG_STATE_HOME:-~/.local/state}/cagent/server-pid`.
- Exposes local HTTP endpoints on `http://127.0.0.1:45931` (`GET /health` and `POST /spawn` for `session run-session` workers, reaping child processes on exit).
- Runs the Telegram bot responder alongside the HTTP supervisor.
- Writes structured logs to standard error.

### 2. Create a session

In another terminal:

```bash
cagent session create-session --agent claude
# or
cagent session create-session --agent codex
```

The command prints `{"SessionId": "...", "Agent": "..."}`. Optional flags:

- `--session-id <id>`: use an explicit session ID instead of a random 8-digit hex ID
- `--agent-command <cmd>`: override the executable name or path (defaults to `claude` or `codex`)
- `--claude-config-dir <dir>`: set `CLAUDE_CONFIG_DIR` for both the Claude child process and its `.jsonl` session watcher (`--agent claude` only)
- `--initial-prompt <text>`: send an initial prompt on startup (hyphen-leading values are accepted)
- `--cwd <dir>`: working directory for the session worker (defaults to the caller's current directory)

To validate parameters without contacting the server or allocating state, pass `--dry-run`:

```bash
cagent session create-session --agent codex --session-id example --dry-run
```

The dry-run summary omits sensitive prompt text, executable paths, and config directory paths.

### 3. Session operations

```bash
cagent session list-sessions
cagent session inspect-session --session-id <session_id>
cagent session attach-session --session-id <session_id>
cagent session send-prompt --session-id <session_id> --prompt "hello"
echo "hello" | cagent session send-prompt --session-id <session_id> --prompt file:///dev/stdin
cagent session kill-session --session-id <session_id>
cagent session prune-sessions
```

- `attach-session` streams assistant output messages as JSON lines from the session FIFO and forwards standard input lines to the session until interrupted or the worker exits.
- `inspect-session` reads local metadata without contacting the server or deleting directories. It reports `Running`, `Stale`, `MissingMetadata`, or `InvalidMetadata` (verifying PID liveness and process identity) and exits `254` when the session directory does not exist.
- `list-sessions` lists live sessions and removes stale directories whose recorded processes are no longer running.
- `kill-session` and `prune-sessions` verify process group leadership and start-time identity before sending `SIGTERM` (followed by `SIGKILL` if needed) and cleaning up session directories.
- Set `CAGENT_SESSION_DIR` to an absolute directory path owned by the current user (`0700`) to override the default session root (`/tmp/cagent/session`). Use the same path for both the server and CLI commands.

## Telegram integration

Configuration file: `~/.config/cagent/config.toml` (or `$XDG_CONFIG_HOME/cagent/config.toml`)

```toml
agent = "claude" # or "codex"
claude_command = "claude"
codex_command = "codex"
# claude_config_dir = "/path/to/.claude"

[telegram]
token = "<BOT_TOKEN>"
# working_dir = "/path/to/workdir"
```

- Each chat or forum topic maps deterministically to `<chat_id>:<topic_id>` (`0` when outside a topic).
- Send `/new` in a chat or topic to terminate the current session for that conversation and start a fresh worker under the same conversation key.
- If a recorded session worker has exited (`Stale`, `MissingMetadata`, or `InvalidMetadata`), the next incoming message automatically cleans up the old directory and respawns the session.
- The bot uses long polling after a read-only `getWebhookInfo` preflight check (retrying transient failures up to twice without logging raw payloads or message text). If a webhook is active, delete it before starting `cagent`.
- Conversation mappings are persisted atomically to `${XDG_STATE_HOME:-~/.local/state}/cagent/telegram-mapping.json`. Corrupt files are preserved rather than overwritten.

## Cron jobs

Store, list, and delete cron job definitions in `~/.config/cagent/cron.json` (or `$XDG_CONFIG_HOME/cagent/cron.json`):

```bash
cagent cron-job create-cron-job --cron-expression "*/5 * * * *" --prompt "status"
cagent cron-job list-cron-jobs
cagent cron-job delete-cron-job --job-id <job_id>
```

Note: `cron-job` currently provides durable atomic CRUD storage for job definitions (`cron.json`); `cagent server start-server` does not execute scheduled jobs automatically yet. Corrupt `cron.json` files return an error (exit code `255`) instead of being silently overwritten.

## Development

```bash
make check   # cargo fmt --check + clippy (-D warnings) + cargo test --all-features
make test    # cargo test --all-features
make fmt     # nix fmt (nixfmt + rustfmt)
make build   # cargo build
make run     # cargo run -- server start-server
nix build .#default
```

## Release

Dispatch the Release workflow from `master`. It bumps the version, verifies the crate, pushes the version commit and tag `v<version>`, publishes `cagent` to crates.io via trusted publishing, and creates the GitHub Release with prebuilt Linux and macOS archives:

```sh
gh workflow run release.yml --ref master -f version_bump=patch
```

Use `minor` or `major` for larger version bumps.
