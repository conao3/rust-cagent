<p align="center"><img src="docs/assets/banner.png" alt="cagent: Run Claude and Codex sessions from the command line or Telegram" width="880"></p>

<p align="center"><strong>Run Claude and Codex sessions from the command line or Telegram</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="https://github.com/conao3/rust-cagent/releases"><img src="https://img.shields.io/github/v/tag/conao3/rust-cagent" alt="Latest tag"></a> <a href="https://github.com/conao3/rust-cagent/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cagent?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#requirements">Requirements</a> | <a href="#build">Build</a> | <a href="#usage">Usage</a> | <a href="#telegram-integration">Telegram integration</a> | <a href="#cron-jobs">Cron jobs</a></p>

<h1>cagent</h1>

`cagent` is a local session manager for Claude/Codex with CLI and Telegram interfaces.

The name `cagent` contracts `CLI` and `agent`.

## Requirements

- Rust (Cargo)
- `claude` and/or `codex` command available in `PATH`
- Telegram bot token (if you use Telegram integration)

## Build

```bash
cargo build
```

## Usage

Commands follow the AWS CLI grammar: `cagent [global options] <command> <subcommand> [--parameter value ...]`.

- Every parameter is named (`--session-id`, `--prompt`, ...). A value starting with `file://` is read from that file, and `file:///dev/stdin` reads standard input.
- Global options: `--output json|text|table` (default `json`), `--debug`, `--version`.
- `help` works at every level: `cagent help`, `cagent session help`, `cagent session send-prompt help`.
- Output keys are PascalCase.
- Exit codes: 0 success, 252 invalid command or parameter, 254 the target is missing (unknown session or cron job, server not running), 255 other failures.

### 1. Start the server

Run the server in the foreground:

```bash
cagent server start-server
```

- Stop with `Ctrl-C` (default process behavior; no custom signal handling)
- PID file: `${XDG_STATE_HOME:-~/.local/state}/cagent/server-pid`
- REST endpoint: `http://127.0.0.1:45931`
- Telegram bot responder is also started by this command.
- Logs go to standard error.

### 2. Create a session

In another terminal:

```bash
cagent session create-session --agent claude
# or
cagent session create-session --agent codex
```

The command prints `{"SessionId": "...", "Agent": "..."}`. `--session-id`, `--agent-command`, `--claude-config-dir` (claude only), and `--initial-prompt` are optional.

The server runs each session as `cagent session run-session --agent <agent> --session-id <id> ...` in the foreground.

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

`attach-session` streams the session's messages as JSON lines (one per message, as the agent emits them) and forwards standard input to the session until interrupted.

`inspect-session` reads local metadata without contacting the server or cleaning up state. It reports
`Running`, `Stale`, `MissingMetadata`, or `InvalidMetadata`, and exits 254 for an unknown session.
`Running` means the recorded PID exists; it is not an agent health check. Set
`CAGENT_SESSION_DIR` to use a different session directory (default `/tmp/cagent/session`).
Use the same absolute directory for the server and CLI commands.

To validate a create request without starting a worker, add `--dry-run`:

```bash
cagent session create-session --agent codex --session-id example --dry-run
```

The summary does not print the prompt, agent executable, or configuration path.
If you omit `--session-id`, the summary reports `null` and no ID is allocated.

## Telegram integration

Configuration file: `~/.config/cagent/config.toml`

```toml
agent = "claude" # or "codex"
claude_command = "claude"
codex_command = "codex"
# claude_config_dir = "/path/to/.claude"

[telegram]
token = "<BOT_TOKEN>"
# working_dir = "/path/to/workdir"
```

Telegram responses are served by `cagent server start-server`. The bot uses long polling;
if a webhook is configured, remove it before starting cagent. cagent does not change your
webhook configuration. It retries transient webhook-check failures up to twice and does not log
raw Telegram responses or received text. Polling retries follow Telegram's retry delays.

Local chat and topic mappings are saved to
`${XDG_STATE_HOME:-~/.local/state}/cagent/telegram-mapping.json`. The file holds chat,
topic, and session IDs, not messages or the bot token. A damaged file is not overwritten;
move it aside before restarting if you no longer need the contents.

## Cron jobs

Store, list, and remove cron job definitions:

```bash
cagent cron-job create-cron-job --cron-expression "*/5 * * * *" --prompt "status"
cagent cron-job list-cron-jobs
cagent cron-job delete-cron-job --job-id <job_id>
```

Storage file: `~/.config/cagent/cron.json`

## Development commands

```bash
make build
make run
make test
make check
make fmt
```

## Release

Dispatch the Release workflow from `master`. It bumps the version, verifies the crate, pushes the version commit and the tag `v<version>`, publishes `cagent` to crates.io through trusted publishing, and creates the GitHub Release with the binaries for Linux and macOS.

```sh
gh workflow run release.yml --ref master -f version_bump=patch
```

Use `minor` or `major` for the other bumps.
