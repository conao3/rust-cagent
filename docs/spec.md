# cagent Specification

## Architecture Layers and Module Mapping

The project is organized into three architectural layers plus shared session and CLI adapters:

1. `server`
2. `communication`
3. `agent`

Layer dependencies remain one-way across runtime boundaries:

- `server` -> `communication` -> `session` <- `agent`
- `communication` must not own agent process lifecycle internals or depend directly on `agent/claude` or `agent/codex`.
- `agent` runtimes (`claude`, `codex`) depend on the shared `session` contract rather than on each other or Telegram.

### Source Directory Mapping

| Module path | Architectural role | Responsibility |
|---|---|---|
| `src/cli/` | CLI entrypoint and presentation | AWS CLI-style flag/paramfile grammar (`file://`, `file:///dev/stdin`), subcommand routing, exit codes (`0`, `252`, `254`, `255`), and `json` / `text` / `table` rendering with control-character sanitization |
| `src/server.rs` | `server` layer | Foreground supervisor (`server start-server`), `flock`-locked `server-pid` management, graceful `SIGINT`/`SIGTERM` shutdown, `GET /health`, and `POST /spawn` (restricted to `session run-session`, with child reaping) |
| `src/session/` | Shared session contract | Session ID validation, secure `0700` session root and FIFO lifecycle (`store.rs`), JSON-framed non-blocking FIFO transport (`fifo.rs`), shared `SessionMessage` types (`message.rs`), process group identity and termination (`process.rs`), and worker launch helpers (`mod.rs`) |
| `src/agent/claude/` | `agent` layer (Claude) | PTY launch and continuous master output draining (`pty.rs`), `CLAUDE_CONFIG_DIR` propagation and wrapper resolution, and `.jsonl` transcript watcher (`session.rs`, `run.rs`) |
| `src/agent/codex/` | `agent` layer (Codex) | JSON-RPC 2.0 `codex app-server` client with notification buffering and request timeouts (`client.rs`, `protocol.rs`) and turn execution loop (`run.rs`) |
| `src/telegram/` | `communication` layer | TOML configuration loader (`config.rs`), deterministic `<chat_id>:<topic_id>` mapping (`mapping.rs`), `/new` session reset, stale-session auto-respawn, output chunking and rate-limit retry (`format.rs`, `bot.rs`) |
| `src/cron/` | Configuration store | Atomic CRUD storage for cron job definitions in `cron.json` (`storage.rs`; definition storage only, no built-in scheduler) |
| `src/state_file.rs` | Durability helper | Atomic `0600` temporary-file write + `sync_all` + rename helper used by `meta.json`, `telegram-mapping.json`, and `cron.json` |

## 1. Server Layer

### Responsibility

The server layer is the process supervisor and daemon entrypoint.

- Runs `cagent server start-server` in the foreground until `SIGINT` or `SIGTERM`.
- Holds an exclusive `flock` on `${XDG_STATE_HOME:-~/.local/state}/cagent/server-pid` and removes the PID file on clean exit.
- Exposes local HTTP endpoints (`GET /health`, `POST /spawn`) on `127.0.0.1:45931`.
- Validates that `/spawn` requests execute only `session run-session` with valid parameters and reaps exited child processes asynchronously to prevent zombies.
- Runs the Telegram communication loop concurrently with the HTTP API loop without mutating process-wide working directories.

### Out of Scope

- Telegram message parsing and mapping logic.
- Claude PTY or Codex JSON-RPC protocol internals.

## 2. Communication Layer

### Responsibility

The communication layer adapts CLI and Telegram I/O to the shared session transport.

- Receives Telegram text updates via long polling after a read-only `getWebhookInfo` preflight check (omitting raw payloads from logs).
- Derives a deterministic session key:
  - `session_id = "{chat_id}:{message_thread_id_or_0}"`
- Handles `/new` by terminating any active session for that conversation key and spawning a fresh worker.
- Inspects existing session directories before writing; `Stale`, `MissingMetadata`, or `InvalidMetadata` sessions are cleaned up and respawned automatically.
- Writes user prompts to `message_send.fifo` using non-blocking JSON-line frames (`{"prompt":"..."}\n`) so multiline and >4 KiB prompts preserve exact message boundaries.
- Reads assistant events from `message_receive.fifo` in read-only mode so worker exit delivers `EOF`, releasing subscriber state and typing indicators cleanly.
- Persists conversation-to-session mappings atomically as sorted JSON entries under `${XDG_STATE_HOME:-~/.local/state}/cagent/telegram-mapping.json` without overwriting corrupt snapshots.

### Session Transport Contract

Each session owns a `0700` directory verified via `symlink_metadata` (non-symlink, owned by current effective UID) under:

- `/tmp/cagent/session/{session_id}/meta.json`
- `/tmp/cagent/session/{session_id}/message_send.fifo`
- `/tmp/cagent/session/{session_id}/message_receive.fifo`

An absolute `CAGENT_SESSION_DIR` overrides `/tmp/cagent/session` (relative paths are rejected). Both the server and CLI commands must use the same directory. `meta.json` records `pid`, `cwd`, and `start_ticks` (process start timestamp) atomically so `inspect-session`, `kill-session`, and `prune-sessions` do not misidentify recycled PIDs.

Direction:

- `message_send.fifo`: communication -> agent (JSON-framed user prompt lines)
- `message_receive.fifo`: agent -> communication (JSON-serialized `SessionMessage` lines)

## 3. Agent Layer

### Responsibility

The agent layer encapsulates Claude and Codex runtime behavior behind the shared `src/session/` contract.

- Creates and cleans up session directories, FIFOs, and `meta.json`.
- Runs each worker in its explicit `--cwd` directory without relying on global `set_current_dir`.
- Reads framed prompts from `message_send.fifo`:
  - Claude workers wrap prompts in bracketed paste sequences (`ESC [200~ ... ESC [201~`) followed by carriage return on the PTY master, while draining PTY master output until `EOF`.
  - Codex workers send each prompt as a single `turn/start` JSON-RPC 2.0 request and exit cleanly when the `codex app-server` stream closes.
- Streams normalized `SessionMessage` lines to `message_receive.fifo` using non-blocking writes so absent readers do not stall the runtime.

## Session Lifecycle

1. `cagent server start-server` acquires `server-pid` and starts the HTTP supervisor and Telegram responder.
2. CLI (`create-session`) or Telegram (`handle_message` / `/new`) selects or generates a validated `session_id` and target `cwd`.
3. `src/session/` creates the `0700` session directory and FIFOs and posts `session run-session` to `/spawn`.
4. The spawned worker records `pid`, `cwd`, and `start_ticks` in `meta.json` and launches `claude` or `codex`.
5. Clients write JSON-framed prompts to `message_send.fifo` using `O_NONBLOCK` (`ENXIO` maps to exit code `254` when no worker is listening).
6. The worker forwards assistant messages to `message_receive.fifo` and removes its session directory upon exit.
