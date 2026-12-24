# AGENTS.md

Development guide for contributors and coding agents working on `cagent`.

## Architecture Overview

`cagent` manages local `claude` and `codex` worker sessions behind a CLI and a Telegram bot supervisor. Keep runtime dependencies one-way (`server -> telegram -> session <- agent`, `server -> cron -> session`):

- `src/cli/`: AWS CLI-style command grammar (`grammar.rs`), clap definitions (`mod.rs`), exit-code mapping (`error.rs`), and `json` / `text` / `table` output rendering with ANSI/control sanitization (`output.rs`).
- `src/server.rs`: Foreground supervisor (`cagent server start-server`), `flock`-backed `server-pid` lifecycle, graceful `SIGINT` / `SIGTERM` shutdown, and the owner-only Unix socket `server.sock` with `GET /health` and `POST /spawn` (restricted to `session run-session`, with async child reaping).
- `src/session/`: Shared session layer used by both agents and all transports:
  - `store.rs`: Session ID validation, `0700` symlink-checked session directories, `meta.json` (`pid`, `cwd`, `start_ticks`), `list`, `inspect`, `kill`, and `prune`.
  - `fifo.rs`: Non-blocking JSON-line prompt framing (`{"prompt":"..."}\n`), bracketed paste encoding, worker readiness, and `attach-session`.
  - `output.rs`: Append-only `output.jsonl` writer and independent subscribers with an explicit end of stream.
  - `process.rs`: Single source of truth for PID liveness, `/proc/<pid>/stat` start-time identity, process-group leadership verification, and `SIGTERM` -> `SIGKILL` termination.
  - `message.rs`: Shared `SessionMessage` schema.
- `src/agent/claude/`: PTY execution (`pty.rs`, continuously draining master output until `EOF`), `CLAUDE_CONFIG_DIR` propagation and `PATH` wrapper inspection, and `--session-id` transcript tailing (`transcript.rs`, `run.rs`).
- `src/agent/codex/`: JSON-RPC 2.0 `codex app-server` client with request timeouts and notification buffering (`client.rs`, `protocol.rs`) and turn loop (`run.rs`).
- `src/telegram/`: Sender and chat allowlist (`access.rs`), deterministic `<chat_id>:<topic_id>` mapping (`mapping.rs`), `/new` reset, stale-session auto-respawn, and chunked message delivery with bounded `RetryAfter` retries (`format.rs`, `bot.rs`).
- `src/cron/`: Atomic CRUD storage for jobs in `cron.json` (`storage.rs`), expression parser (`expression.rs`), and per-minute scheduler (`scheduler.rs`).
- `src/config.rs`: `config.toml` parsing without secret leakage; `[telegram]` is optional.
- `src/state_dir.rs`: State directory lookup for the server lock, the server socket, and state files.
- `src/config_dir.rs`: Config directory lookup that honors `XDG_CONFIG_HOME` on every platform.
- `src/state_file.rs`: Atomic `0600` temp-file write + `sync_all` + rename helper for JSON state files.
- `proofs/`: Lean 4 models and proofs of the message splitter, session IDs, and cron expressions. `src/proof_vectors.rs` compares the Rust code with `proofs/vectors.json`.

See `docs/spec.md` for the full layer contract.

## CLI Conventions

- Commands follow `cagent [global options] <command> <subcommand> [--parameter value ...]`. All parameters are named flags rather than positional arguments.
- `file://<path>` expands option values before clap parsing (only in option-value positions prior to `--`).
- `file:///dev/stdin` must read from inherited `std::io::stdin()` at most once per invocation; never reopen `/dev/stdin` via `std::fs`, because SSH pipes owned by `sshd` fail with `Permission denied`.
- Output keys are `PascalCase`. Support `--output json`, `--output text`, and `--output table` consistently.
- Preserve standard exit codes: `0` (success), `252` (invalid command or parameter), `254` (target missing or not running), `255` (internal or I/O error).
- Never log raw user prompts, Telegram bot tokens, or full external API payloads.

## Build, Format, and Verification

Run all checks before committing:

```bash
make check
nix fmt -- --ci
nix build --no-link .#default
nix flake check
```

`make check` runs:

1. `cargo fmt --check` (Rust 2024 edition / `rustfmt.toml`)
2. `cargo clippy --all-targets --all-features -- -D warnings`
3. `cargo test --all-features`

Inside a Nix environment without global Rust tools, run `nix develop --command make check`. The development shell uses `rustup`, so `rust-toolchain.toml` is the only place that pins the Rust version.

After changing a modeled function, update its model in `proofs/`, then run `make proofs` and, for changed vectors, `make proof-vectors`.

## Test Isolation Rules

- Never read or write the host's live `$XDG_RUNTIME_DIR/cagent`, `~/.config/cagent`, or `~/.local/state/cagent` during tests.
- Do not use `unsafe { std::env::set_var(...) }` in unit tests. Pass explicit `tempfile::TempDir` paths to `*_at(root: &Path, ...)` helpers instead so tests remain thread-safe and zero-`unsafe`.
- In subprocess integration tests (`tests/`), always override `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, and `CAGENT_SESSION_DIR` to subdirectories of a per-test `TempDir` (or remove `CAGENT_SESSION_DIR` to test the default root), and avoid mutating process-wide working directories (`std::env::set_current_dir`).

## Release and CI Notes

- Default branch is `master`.
- `.github/workflows/actions.lock` pins GitHub Action commit SHAs. Whenever you add or update a `uses:` reference in `.github/workflows/*.yml`, regenerate the lockfile with `gh actions-lock`.
- Releases are dispatched from `master` via `.github/workflows/release.yml`:
  ```bash
  gh workflow run release.yml --ref master -f version_bump=patch
  ```
