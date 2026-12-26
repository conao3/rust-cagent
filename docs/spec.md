# cagent Specification

## Architecture Layers and Module Mapping

The project is organized into three architectural layers plus shared session and CLI adapters:

1. `server`
2. `communication`
3. `agent`

Layer dependencies remain one-way across runtime boundaries:

- `server` -> `communication` -> `session` <- `agent`
- `server` -> `cron` -> `session`
- `communication` must not own agent process lifecycle internals or depend directly on `agent/claude`, `agent/codex` or `agent/acp`.
- `agent` runtimes (`claude`, `codex`, `acp`) depend on the shared `session` contract rather than on each other or Telegram.

### Source Directory Mapping

| Module path | Architectural role | Responsibility |
|---|---|---|
| `src/cli/` | CLI entrypoint and presentation | AWS CLI-style flag/paramfile grammar (`file://`, `file:///dev/stdin`), subcommand routing, exit codes (`0`, `252`, `254`, `255`), and `json` / `text` / `table` rendering with control-character sanitization |
| `src/server.rs` | `server` layer | Foreground supervisor (`server start-server`), `flock`-locked `server-pid` management, graceful `SIGINT`/`SIGTERM` shutdown, and the owner-only Unix socket `server.sock` with `GET /health` and `POST /spawn` (restricted to `session run-session`, with child reaping) |
| `src/session/` | Shared session contract | Session ID validation, secure `0700` session directory lifecycle (`store.rs`), JSON-framed non-blocking prompt FIFO (`fifo.rs`), append-only output log and its subscribers (`output.rs`), shared `SessionMessage` types (`message.rs`), process group identity and termination (`process.rs`), and worker launch and dispatch-plan helpers (`mod.rs`) |
| `src/agent/claude/` | `agent` layer (Claude) | PTY launch and continuous master output draining (`pty.rs`), `CLAUDE_CONFIG_DIR` propagation and wrapper resolution, and `.jsonl` transcript tail (`transcript.rs`, `run.rs`) |
| `src/agent/acp.rs` | `agent` layer (ACP) | ACP v1 stdio session, text streaming and cancellation |
| `src/agent/codex/` | `agent` layer (Codex) | JSON-RPC 2.0 `codex app-server` client with notification buffering and request timeouts (`client.rs`, `protocol.rs`) and turn execution loop (`run.rs`) |
| `src/telegram/` | `communication` layer | Sender and chat allowlist (`access.rs`), deterministic `<chat_id>:<topic_id>` mapping (`mapping.rs`), `/new` session reset, stale-session auto-respawn, output chunking and rate-limit retry (`format.rs`, `bot.rs`) |
| `src/relaykit.rs` | Communication | RelayKit v1 command backend for Telegram, Discord and Slack envelopes |
| `src/cron/` | Scheduler | Atomic CRUD storage for cron jobs in `cron.json` (`storage.rs`), five-field expression parser and matcher (`expression.rs`), and per-minute dispatch to sessions (`scheduler.rs`) |
| `src/config.rs` | Configuration | `config.toml` loader without secret leakage, shared by the Telegram responder and the scheduler |
| `src/state_dir.rs` | Path lookup | State directory resolution from `XDG_STATE_HOME` and `HOME` |
| `src/state_file.rs` | Durability helper | Atomic `0600` temporary-file write + `sync_all` + rename helper used by `meta.json`, `telegram-mapping.json`, and `cron.json` |

## 1. Server Layer

### Responsibility

The server layer is the process supervisor and daemon entrypoint.

- Runs `cagent server start-server` in the foreground until `SIGINT` or `SIGTERM`.
- Holds an exclusive `flock` on `${XDG_STATE_HOME:-~/.local/state}/cagent/server-pid` and removes the PID file on clean exit.
- Loads `config.toml` before accepting requests. A missing file or a missing `[telegram]` table disables Telegram. Invalid syntax, an empty token, or a missing or empty `allowed_user_ids` stops the startup.
- Serves HTTP (`GET /health`, `POST /spawn`) on the Unix domain socket `${XDG_STATE_HOME:-~/.local/state}/cagent/server.sock`. The socket has mode `0600`, the server rejects peers whose effective UID differs from its own, and the `server-pid` lock guards the replacement of a stale socket.
- Validates that `/spawn` requests execute only `session run-session` with valid parameters and reaps exited child processes asynchronously to prevent zombies.
- Rejects `/spawn` requests whose `session_root` differs from its own session root (`409`).
- Runs the cron scheduler and, when configured, the Telegram communication loop concurrently with the HTTP API loop without mutating process-wide working directories.

### Out of Scope

- Telegram message parsing and mapping logic.
- Claude PTY, ACP or Codex JSON-RPC protocol internals.

## 2. Communication Layer

### Responsibility

The communication layer adapts CLI, RelayKit and Telegram I/O to the shared session transport.

- Receives Telegram text updates via long polling after a read-only `getWebhookInfo` preflight check (omitting raw payloads from logs).
- Ignores every message whose sender is not in `allowed_user_ids`, whose sender is unknown, or whose chat is not in `allowed_chat_ids` when that list is set. The check precedes every other action, including `/new`.
- Derives a deterministic session key:
  - `session_id = "{chat_id}:{message_thread_id_or_0}"`
- Handles `/new` by terminating any active session for that conversation key and spawning a fresh worker.
- Inspects existing session directories before writing; `Stale`, `MissingMetadata`, or `InvalidMetadata` sessions are cleaned up and respawned automatically.
- Writes user prompts to `message_send.fifo` using non-blocking JSON-line frames (`{"prompt":"..."}\n`) so multiline and >4 KiB prompts preserve exact message boundaries.
- Tails assistant events from `output.jsonl`: from the beginning for a session it starts, and from the end for a session that is already running. The end of the stream releases subscriber state and typing indicators.
- Persists conversation-to-session mappings atomically as sorted JSON entries under `${XDG_STATE_HOME:-~/.local/state}/cagent/telegram-mapping.json` without overwriting corrupt snapshots.

### RelayKit command backend

- `server relay-event` accepts one JSONL event and selects an existing session by platform, chat, optional thread and allowed human sender. Unmatched messages produce an empty reply list.
- The backend locks the session directory, opens its output at the end and sends the prompt through the FIFO. It waits for the matching user turn and returns the first assistant text to the source message. The gateway owns authentication and delivery.

### Session Transport Contract

Each session owns a `0700` directory verified via `symlink_metadata` (non-symlink, owned by current effective UID) with these files:

- `{session_root}/{session_id}/meta.json`
- `{session_root}/{session_id}/message_send.fifo`
- `{session_root}/{session_id}/output.jsonl`

`session_root` is the first of these that applies:

1. `CAGENT_SESSION_DIR` (relative paths are rejected)
2. `$XDG_RUNTIME_DIR/cagent/session` (relative `XDG_RUNTIME_DIR` values are ignored)
3. `${XDG_STATE_HOME:-~/.local/state}/cagent/session`

Both the server and CLI commands must use the same directory. `meta.json` records `pid`, `cwd`, and `start_ticks` (process start timestamp) atomically so `inspect-session`, `kill-session`, and `prune-sessions` do not misidentify recycled PIDs.

Direction:

- `message_send.fifo`: communication -> agent (JSON-framed user prompt lines)
- `output.jsonl`: agent -> communication (JSON-serialized `SessionMessage` lines)

Output log contract:

- The worker is the only writer and appends whole lines. Absent or slow readers never block it.
- Any number of subscribers read the log independently, each from the beginning or from the end.
- When the log would exceed 64 MiB, the worker replaces it with an empty file. Subscribers finish reading the old file and continue with the new one.
- The stream ends when the session directory is removed or replaced, or when the recorded process is no longer running. Subscribers consume the remaining lines first.

`list-sessions` and `inspect-session` are read-only. Only `prune-sessions`, `kill-session`, a worker's own exit, and a respawn remove session directories. `prune-sessions --stale-only` leaves live sessions running.

## 3. Agent Layer

### Responsibility

The agent layer encapsulates Claude, Codex and ACP runtime behavior behind the shared `src/session/` contract.

- Writes `meta.json` and removes the session directory on exit.
- Runs each worker in its explicit `--cwd` directory without relying on global `set_current_dir`.
- Reads framed prompts from `message_send.fifo`:
  - Claude workers wrap prompts in bracketed paste sequences (`ESC [200~ ... ESC [201~`) followed by carriage return on the PTY master, while draining PTY master output until `EOF`.
  - Codex workers send each prompt as a single `turn/start` JSON-RPC 2.0 request and exit cleanly when the `codex app-server` stream closes.
  - ACP workers negotiate protocol version 1 with `initialize`, call `session/new` with an absolute working directory and send one `session/prompt` at a time. Text chunks from matching `session/update` notifications produce `progress` deltas and one assembled `assistant` message on completion. On interrupt or termination the worker attempts `session/cancel` for an active turn and closes stdin.
- Claude workers start `claude` with `--session-id <uuid>`, using a new UUID for every worker, and follow only the transcript `projects/*/<uuid>.jsonl` in the Claude config directory.
- Appends `SessionMessage` lines to `output.jsonl` and writes the remaining lines before the session directory is removed.

## 4. Cron Layer

- `cron forecast` reads one snapshot of `cron.json` and matches each upcoming minute over 24 hours or seven days. It reports simultaneous starts with local timestamps and UTC offsets. Invalid stored schedules fail the forecast.
- Reloads `cron.json` every minute and evaluates each expression in the server's local time zone. An invalid stored expression is skipped with a warning.
- A minute is evaluated at most once, even when the clock is set back. Minutes that pass while the host is suspended are skipped.
- Optional `[quota_gate]` checks the selected llm-quota binary once per minute with due or pending low-priority jobs. A projection above the threshold defers one run per listed job until a subsequent check permits dispatch. Missing or unusable data allows dispatch. Pending IDs are in memory and removed on job deletion.
- Each job targets one session: its `session_id`, or `cron-{job_id}` when it has none. The job sends its prompt to a running session, and otherwise starts the session with the prompt as the initial prompt.
- `agent` falls back to `agent` in `config.toml`, and `cwd` to the working directory of the server.
- Due jobs run one at a time, and each waits until a started worker accepts prompts, so jobs that share a session do not replace each other's worker.
- Logs contain job IDs but no prompts.

## Formal Models

`proofs/` is a Lean 4 project without external dependencies. Its theorems are about models of the Rust functions:

| Model | Rust function | Proven properties |
|---|---|---|
| `Cagent/Split.lean` | `split_for_telegram` | Chunks are non-empty, fit into the limit, and concatenate to the input |
| `Cagent/SessionId.lean` | `validate_session_id`, `ConversationKey::session_id` | A valid ID is a single path component; conversation IDs are valid and injective |
| `Cagent/Cron.lean` | `CronExpression` | Accepted fields select only values in range, `*` selects all of them, and restricted day fields are alternatives |

`Vectors.lean` prints inputs and results computed by the models. `src/proof_vectors.rs` compares the Rust functions with the committed output `proofs/vectors.json`, and `nix flake check` verifies that the file is up to date.

## Session Lifecycle

1. `cagent server start-server` loads `config.toml`, acquires `server-pid`, and starts the HTTP supervisor, the cron scheduler, and the Telegram responder if configured.
2. CLI (`create-session`), Telegram (`handle_message` / `/new`), or the cron scheduler selects or generates a validated `session_id` and target `cwd`.
3. `src/session/` creates the `0700` session directory, the prompt FIFO, and the output log, and posts `session run-session` to `/spawn`.
4. The spawned worker records `pid`, `cwd`, and `start_ticks` in `meta.json` and launches the selected agent.
5. Clients write JSON-framed prompts to `message_send.fifo` using `O_NONBLOCK` (`ENXIO` maps to exit code `254` when no worker is listening).
6. The worker appends session messages to `output.jsonl` and removes its session directory upon exit.
