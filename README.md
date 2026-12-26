<p align="center"><img src="docs/assets/banner.png" alt="cagent: Run Claude, Codex and ACP sessions from the command line or Telegram" width="880"></p>

<p align="center"><strong>Run Claude, Codex and ACP sessions from the command line or Telegram</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cagent/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="https://crates.io/crates/cagent"><img src="https://img.shields.io/crates/v/cagent.svg" alt="Crates.io"></a> <a href="https://github.com/conao3/rust-cagent/releases"><img src="https://img.shields.io/github/v/tag/conao3/rust-cagent" alt="Latest tag"></a> <a href="https://github.com/conao3/rust-cagent/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cagent?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#installation">Installation</a> | <a href="#usage">Usage</a> | <a href="#telegram-integration">Telegram integration</a> | <a href="#cron-jobs">Cron jobs</a> | <a href="#development">Development</a></p>

<h1>cagent</h1>

`cagent` is a local session manager for Claude, Codex and ACP with CLI and Telegram interfaces. The name `cagent` is short for CLI agent.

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

- At least one of `claude`, `codex` or an ACP agent available in `PATH` (or configured via `--agent-command` / `config.toml`)
- `~/.config/cagent/config.toml` with a `[telegram]` table to use the Telegram responder (optional)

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

- Stops cleanly on `SIGINT` (`Ctrl-C`) or `SIGTERM` and removes its socket and its `flock`-locked PID file `${XDG_STATE_HOME:-~/.local/state}/cagent/server-pid`.
- Serves HTTP on the Unix domain socket `${XDG_STATE_HOME:-~/.local/state}/cagent/server.sock` (`GET /health`, and `POST /spawn` for `session run-session` workers, reaping child processes on exit). The socket has mode `0600`, and connections from other users are rejected.
- Runs the [cron jobs](#cron-jobs).
- Runs the Telegram bot responder when `config.toml` has a `[telegram]` table. Without the file or the table, the server runs without Telegram. A file with invalid syntax or an incomplete `[telegram]` table stops the startup with an error.
- Writes structured logs to standard error.

Check the server from a script:

```bash
curl --unix-socket "${XDG_STATE_HOME:-$HOME/.local/state}/cagent/server.sock" http://localhost/health
```

### 2. Create a session

In another terminal:

```bash
cagent session create-session --agent claude
# or
cagent session create-session --agent codex
# or
cagent session create-session --agent acp --agent-command /path/to/my-agent
```

The command prints `{"SessionId": "...", "Agent": "..."}`. Optional flags:

- `--session-id <id>`: use an explicit session ID instead of a random 8-digit hex ID
- `--agent-command <cmd>`: override the executable name or path (defaults to the agent name)
- `--claude-config-dir <dir>`: set `CLAUDE_CONFIG_DIR` for both the Claude child process and its `.jsonl` session watcher (`--agent claude` only)
- `--initial-prompt <text>`: send an initial prompt on startup (hyphen-leading values are accepted)
- `--cwd <dir>`: working directory for the session worker (defaults to the caller's current directory)

For Agent Client Protocol (ACP) v1, use an executable that speaks JSON-RPC over standard input and output. Use a wrapper script if the agent needs startup flags. Configure authentication before launch. The client sends text prompts, streams text deltas to attached sessions and sends the assembled reply to Telegram. It cancels interactive permission requests and advertises no filesystem or terminal capabilities.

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
cagent session attach-session --session-id <session_id> --from-end
cagent session send-prompt --session-id <session_id> --prompt "hello"
echo "hello" | cagent session send-prompt --session-id <session_id> --prompt file:///dev/stdin
cagent session kill-session --session-id <session_id>
cagent session prune-sessions --stale-only
cagent session prune-sessions
```

- `attach-session` prints the session output as JSON lines and forwards standard input lines to the session until interrupted or the worker exits. It starts with the recorded output unless `--from-end` is given. Any number of clients can attach to one session, and each receives every message.
- `inspect-session` reads local metadata without contacting the server or deleting directories. It reports `Running`, `Stale`, `MissingMetadata`, or `InvalidMetadata` (verifying PID liveness and process identity) and exits `254` when the session directory does not exist.
- `list-sessions` lists live sessions and changes nothing.
- `prune-sessions` kills every session and removes all session directories. With `--stale-only` it removes only the directories whose recorded processes are no longer running.
- `kill-session` and `prune-sessions` verify process group leadership and start-time identity before sending `SIGTERM` (followed by `SIGKILL` if needed) and cleaning up session directories.
- Session directories (`0700`) are created under the first of these roots that applies:
  1. `CAGENT_SESSION_DIR`, an absolute path
  2. `$XDG_RUNTIME_DIR/cagent/session`
  3. `${XDG_STATE_HOME:-~/.local/state}/cagent/session`
- The server and the CLI must use the same root. A service manager may start the server without `XDG_RUNTIME_DIR`; set `CAGENT_SESSION_DIR` for both in that case. `create-session` fails with a `session root mismatch` error when the roots differ.

## Telegram integration

Configuration file: `~/.config/cagent/config.toml` (or `$XDG_CONFIG_HOME/cagent/config.toml`)

```toml
agent = "claude" # or "codex" or "acp"
claude_command = "claude"
codex_command = "codex"
acp_command = "/path/to/my-agent"
# claude_config_dir = "/path/to/.claude"

[telegram]
token = "<BOT_TOKEN>"
allowed_user_ids = [123456789]
# allowed_chat_ids = [123456789, -1001234567890]
# working_dir = "/path/to/workdir"
```

- `allowed_user_ids` is required and must not be empty. Agents run without permission prompts, so list only users who may run commands on this machine. Messages from anyone else, and messages without a user such as anonymous group posts, are ignored.
- `allowed_chat_ids` optionally restricts the bot to the listed chats. Both conditions must hold. The private chat with a user has the same ID as the user.
- Unknown keys in `[telegram]` are errors. `cagent --debug server start-server` logs the user and chat IDs of ignored messages.
- Each chat or forum topic maps deterministically to `<chat_id>:<topic_id>` (`0` when outside a topic).
- Send `/new` in a chat or topic to terminate the current session for that conversation and start a fresh worker under the same conversation key.
- If a recorded session worker has exited (`Stale`, `MissingMetadata`, or `InvalidMetadata`), the next incoming message automatically cleans up the old directory and respawns the session.
- The bot uses long polling after a read-only `getWebhookInfo` preflight check (retrying transient failures up to twice without logging raw payloads or message text). If a webhook is active, delete it before starting `cagent`.
- Conversation mappings are persisted atomically to `${XDG_STATE_HOME:-~/.local/state}/cagent/telegram-mapping.json`. Corrupt files are preserved rather than overwritten.

## RelayKit command backend

Run the gateway under the same account and with the same config and session roots as the server. Start a dedicated session with `cagent session create-session --agent codex --session-id ops`. Add one route per conversation to cagent's `config.toml`.

```toml
[[relaykit]]
platform = "telegram"
chat_id = "-1001234567890"
thread_id = "20"
allowed_sender_ids = ["123456789"]
session_id = "ops"
```

IDs are strings. Omit `thread_id` to match only unthreaded messages. Each conversation and session must be unique. Allow only trusted senders who may run commands on this machine. All participants in the target chat can see replies. Keep the session exclusive to this route.

Set the following in [RelayKit](https://github.com/conao3/rust-relaykit)'s gateway configuration. Give the gateway sole ownership of polling for this bot token.

```toml
[backend]
command = ["cagent", "server", "relay-event"]
timeout_seconds = 70
```

The command reads one RelayKit v1 JSON line (up to 1 MiB) and writes one JSON reply. RelayKit provides the Telegram gateway. For Discord or Slack, use a gateway that supplies the same envelope with `platform` set to `discord` or `slack` and delivers the reply in the originating channel and thread. A minimal Slack input looks like this.

```json
{"version":1,"platform":"slack","update_type":"message","chat":{"id":"C123"},"sender":{"id":"U42","is_bot":false},"message":{"id":"123.4","text":"status"}}
```

Only matching text messages from human senders reach the session. Ignored events return `{"messages":[]}`. The command waits up to 60 seconds for the prompt in the session log and the first subsequent assistant text, then replies with `reply_to_message_id`. A busy or unavailable session or timeout fails the command. A timeout does not cancel a submitted prompt.

## Cron jobs

`cagent server start-server` sends the prompt of each job on its schedule. Jobs are stored in `~/.config/cagent/cron.json` (or `$XDG_CONFIG_HOME/cagent/cron.json`), and changes apply from the next minute without a restart:

```bash
cagent cron-job create-cron-job --cron-expression "*/5 * * * *" --prompt "status"
cagent cron-job list-cron-jobs
cagent cron-job delete-cron-job --job-id <job_id>
```

Optional flags of `create-cron-job`:

- `--session-id <id>`: session that receives the prompt (defaults to `cron-<job_id>`). A running session gets the prompt as its next input; otherwise the server starts the session with the prompt. The same session is used for every run.
- `--agent claude|codex|acp`: agent of a session that the job starts (defaults to `agent` in `config.toml`). The commands come from `claude_command`, `codex_command` and `acp_command` in `config.toml`.
- `--cwd <dir>`: working directory of a session that the job starts (defaults to the caller's current directory)

The expression has five numeric fields, `minute hour day-of-month month day-of-week`, evaluated in the server's local time zone:

- Each field is a comma-separated list of `*`, `a`, `a-b`, `*/step`, or `a-b/step`. Names such as `MON` and macros such as `@daily` are not supported.
- In the day-of-week field, both `0` and `7` mean Sunday.
- When neither day field starts with `*`, a day that matches either of them is selected.
- Minutes that pass while the server is stopped or the host is suspended are skipped.

An invalid expression exits with `252`. A corrupt `cron.json` returns an error (exit code `255`) instead of being silently overwritten.

### Quota-aware deferral

To gate selected low-priority jobs, add this table to cagent's `config.toml` and restart the server. Use IDs from `cagent cron-job list-cron-jobs` and the exact `Binary` from [llm-quota](https://github.com/conao3/rust-llm-quota).

```toml
[quota_gate]
low_priority_job_ids = ["8f3a19c4"]
binary = "codex.work"
threshold_percent = 95
snapshot = "/path/to/usage.json"
```

Refresh the snapshot with a single usage report or a batch report from `llm-quota --output json usage list-usages`. Omit `snapshot` for a live check via `llm-quota --format json`. On CLI syntax error (252), cagent uses the batch command. Unlisted jobs dispatch before the check. Unavailable data, a 30-second timeout or no usable window allows execution with a warning.

For each active window cagent projects usage at reset as `UsedPercent * (ResetsAt - PeriodStart) / (ObservedAt - PeriodStart)`. When the start is absent, cagent infers it from five-hour, weekly or minute-based period types such as `primary_300m`. At 50% usage halfway through a window, the projection is 100%. A projection strictly above the configured threshold (greater than zero and at most 100) in any matching window defers the listed jobs.

The server checks again each minute, keeping one pending run per job in memory. Deleted jobs and server restarts clear pending runs. Expired windows are ignored. The gate is disabled when the table is absent.

### Forecast contention

Run a read-only forecast before adding a job. Use the same local time zone as the server.

```bash
cagent cron forecast
cagent cron forecast --horizon 7d --cron-expression "0 9 * * 1-5" --output table
```

The default horizon is `24h`. Each window lists the job IDs due in one minute, starting with the next minute. An optional `--cron-expression` appears as `proposed` without changing the store. `Contention` marks minutes with two or more starts, `ContentionMinutes` counts them and `PeakConcurrency` gives the largest number due together. These counts measure scheduled starts. Job durations and dispatch delays are unknown.

## Development

```bash
make check   # cargo fmt --check + clippy (-D warnings) + cargo test --all-features
make test    # cargo test --all-features
make fmt     # nix fmt (nixfmt + rustfmt)
make build   # cargo build
make run     # cargo run -- server start-server
make proofs  # build the Lean proofs and compare their test vectors
nix build .#default
nix flake check  # package, formatting, and Lean proofs
```

`nix develop` provides the toolchain pinned in `rust-toolchain.toml` through `rustup`, together with `rust-analyzer` and Lean 4.

`proofs/` contains Lean 4 models of the Telegram message splitter, the session ID rules, and the cron expression parser, with proofs of their properties. The proofs cover the models. `cargo test` checks the Rust functions against test vectors that the models compute (`proofs/vectors.json`); run `make proof-vectors` after changing a model.

## Release

Dispatch the Release workflow from `master`. It bumps the version, verifies the crate, pushes the version commit and tag `v<version>`, publishes `cagent` to crates.io via trusted publishing, and creates the GitHub Release with prebuilt Linux and macOS archives:

```sh
gh workflow run release.yml --ref master -f version_bump=patch
```

Use `minor` or `major` for larger version bumps.
