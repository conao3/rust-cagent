# Independent disproof of Stage 1

Audited `d1c829dbc009e7b0bbb93a920fc62c3f95787324` against base `43fbdba400eba377462c9bf22575530dcb3adea9`.

**6 survived, 0 disproved, 0 vetoed.** No actions.lock update needed.

The six audit.json IDs determine the totals. CI and 10wh are separate measurements. The pinned tree differs from the audit base only in Stage 1 records. Cargo.toml and src/main.rs confirm a binary-only package. Preserve all symbols and the full api-surface.before.txt contract including flags, exit codes, JSON, socket, FIFO, logs, config and relay interfaces. No victim sleep, cancellation window or bounded readiness poll qualifies for shortening.

Source and caller review, a Linux child-state probe, predicate comparison and arithmetic checks. The ten baseline runs report 113 passes each and a recomputed median of 2.119832 s. Cargo, rustc and Nix were unavailable here. Native tests, CI builds and the Rust benchmark were not rerun.

## Audit findings

### F01 - Concurrent cron writes lose acknowledged changes (survived)

`src/cron/storage.rs:76-88`, `src/cron/storage.rs:103-111`, `src/state_file.rs:9-17`

Two creates can both load an empty store, generate distinct IDs and persist [A] then [B]. Both return success but the scheduler and list see only B. Starting from [X], an add that saves [X,Y] after a delete saves [] also restores X. NamedTempFile.persist replaces a snapshot. Neither CLI entry nor storage serializes writers. The server PID lock cannot order separate CLI processes. The roundtrip and corruption tests use sequential calls.

Serialize all writers on a stable lock separate from the replaced inode, from before load through persist. Retain atomic writes, first-use directory creation, legacy JSON and IDs. Test simultaneous creates and mixed add/delete against one isolated config root.

### F02 - Relative session cwd changes meaning across spawn (survived)

`src/cli/mod.rs:203-215`, `src/cli/mod.rs:506-514`, `src/session/mod.rs:56-57`, `src/cli/mod.rs:426-434`, `src/server.rs:365-366`, `src/cli/mod.rs:532`

An explicit sub passes is_dir in /client when /client/sub exists. resolve_cwd returns sub unchanged. launch_at forwards build_run_session_argv to the server, where validate_spawn_argv checks /server/sub. Even if the server starts in /client, current_dir enters /client/sub and run-session checks /client/sub/sub. Omitted cwd uses current_dir and escapes this problem. The distinct-directory server test passes full paths to a shell script, bypassing worker parsing.

Resolve explicit relative paths at the create-session client before dispatch, as cron does at src/cli/mod.rs:666. Compare dry-run, relative and absolute launches with different parent directories and a fake agent recording pwd. Preserve direct run-session, the spawn payload and agent options.

### F03 - Linux reaping assertion accepts an unreaped zombie (survived)

`src/server.rs:535-568`, `src/session/process.rs:43-53`

The production task calls child.wait().await at src/server.rs:383. The test can pass without observing that wait. On Linux I held /bin/true after exit with waitid(WEXITED | WNOWAIT). Its stat state was Z and the entry disappeared after wait. The actual is_pid_alive branch returns false for Z, so both the loop and assertion accept this unreaped state. This proves a test gap, not a production leak.

Keep the spawn response checks and deadline. Observe successful wait completion or disappearance of the original process identity on Linux. Retain portable coverage and leave the liveness semantics used by session cleanup and server PID checks unchanged.

### F04 - Late attachment relies on a fixed 500 ms delay (survived)

`tests/server.rs:96-112`, `tests/server.rs:193-204`, `src/session/output.rs:116-123`

Attached::new starts a stdout reader but gets no acknowledgement from the child. If the child starts after again and reply-4 are appended, seek(End(0)) skips both. The existing multi-subscriber output unit test opens its tail synchronously and cannot establish ordering in the CLI test. The 500 ms delay belongs to the parent driver, not a timeout victim.

Pipe stdin for the late subscriber and write again followed by a newline through it. src/session/fifo.rs:189-210 opens the tail before starting stdin forwarding, so the prompt cannot precede the seek. Keep both replay readers, all three next-message assertions and shutdown checks. tests/server.rs:294 also exercises send-prompt. Remove only the fixed driver delay. No suite timing guarantee.

### F05 - Cron deletion reads and decodes the store twice (survived)

`src/cli/mod.rs:691-699`, `src/cron/storage.rs:103-115`

On a hit, list -> list_at -> load_at and remove -> remove_at -> load_at both read and deserialize cron.json. More importantly, two deleters can pass list, then one removes the job before the other reloads. The loser goes through failed -> Other (255) instead of Target (254) in src/cli/error.rs. Locking remove_at alone leaves this race. The missing-job unit test checks error text only.

Handle absence inside the serialized mutation from F01 and classify it distinctly at the CLI. Preserve the existing removal signatures and diagnostic, success JobId, 254 for absence and 255 for corrupt data or I/O. Test competing deletes. No speed claim.

### F06 - Separator check is subsumed by the hyphen check (survived)

`src/cli/grammar.rs:69-78`

The first predicate implies the second with exactly the same return value and no intervening side effect. I compared both guard sequences for --, --debug, -, an ordinary token and empty input with both hyphen settings and both possible continuation results. All 20 cases matched. With hyphens allowed, both guards fall through to the same ValueRange logic.

Only the exact -- guard inside the private helper is redundant. Keep both outer separator checks at lines 97 and 156, option matching, file expansion and debug/help tests. This is a provably redundant branch, with no performance claim or wider parser cleanup.

## Supplemental measurements

### CI - Standalone check before test (survived)

Both ci.yml:85-86 and ci-macos.yml:55-56 run adjacent all-feature commands. Cargo.toml defines a binary package and both integration suites use CARGO_BIN_EXE_cagent, so test builds the normal binary too. Stage 1 cold Linux compilation saved 21.18 + 28.68 - 34.79 = 15.07 s. This is duplicate CI work, not a 1.5x runtime win. Warm checks cost about 0.12 s. No hosted macOS or nightly timing was established.

Omit only the two matrix check steps. Compile failures may surface later. Keep tests, toolchains, Clippy, coverage and release checks. No uses reference changes.

### 10WH - Large ASCII Telegram splitting (survived)

Recalculation from all 12 raw pairs gives median 20.291x, minimum 19.090x and third smallest 19.485x. Even the weakest pair clears 1.5x. For ASCII each byte costs one UTF-16 unit. The same last newline in the first 4096 bytes is included on overflow, exactly 4096 bytes remain whole, empty input emits nothing and mixed text falls back. The fixed order and repeated log pattern limit generalization.

Only large ASCII splitting in src/telegram/format.rs qualifies. Preserve non_blank_chunks filtering in the bot, Unicode behavior, property tests, split_with_limit proof vectors and proofs/Cagent/Split.lean. No delivery or typical-message speedup inferred.
