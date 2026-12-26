# Stage 1 audit of cagent

Base `43fbdba400eba377462c9bf22575530dcb3adea9`. Evidence only, pending independent verification.
The highest priorities are lost cron updates and incorrect session directories.

Ten warm native runs, median 2.119832 s. See baseline.json for
suite counts, timing and failures. The toolchain used the pinned version
and a temporary Cargo directory source verified against Cargo.lock.
No duplicate test justified removal. The reaping test needs a stronger
assertion. Keep bounded readiness polls, the typing cancellation observation
window and victim child waits. No test or production file was changed.

## F01 Concurrent cron writes lose acknowledged changes (high)

src/cron/storage.rs:76-88, src/cron/storage.rs:103-111, src/state_file.rs:9-17

In a fresh XDG config directory, 32 concurrent create-cron-job processes with schedule "* * * * *" and prompt test returned 32 unique IDs and exit 0. list-cron-jobs then contained only 12 jobs. Each writer loads an independent snapshot. Atomic rename commits a complete file but does not serialize the read, modification and save.

**Independent check**

Start two writers against the same snapshot. After both succeed, check that both IDs remain. Repeat with add and remove. A shared writer lock must cover the load through persist.

## F02 Relative session cwd changes meaning across spawn (high)

src/cli/mod.rs:203-215, src/cli/mod.rs:506-514, src/session/mod.rs:56-57, src/cli/mod.rs:426-434, src/server.rs:365-366, src/cli/mod.rs:532

Start the server in a temporary root. From root/client with client/sub present and root/sub absent, session create-session --agent codex --agent-command /bin/true --cwd sub --dry-run succeeds. The real request exits 255 and fails at server directory validation. The client forwards the relative string. Even with matching initial directories, the worker receives sub again after the server changes its cwd.

**Independent check**

Use a fake agent and different client and server directories. Verify that relative and absolute forms both launch in client/sub. Compare the absolute conversion for cron at src/cli/mod.rs:666.

## F03 Linux reaping assertion accepts an unreaped zombie (medium)

src/server.rs:535-568, src/session/process.rs:43-53

A native harness using the original process module and a child running /bin/true observed state Z and is_pid_alive=false before wait, then no proc entry after wait. The test waits for !is_pid_alive(pid) to prove reaping. The Linux implementation returns false for state Z while the process still has a proc entry. A live child is detected, but the zombie regression named in the assertion is invisible.

**Independent check**

In an isolated harness, hold an exited child before wait and confirm the liveness predicate already returns false. Check proc entry disappearance for that identity or observe wait completion. Retain the spawn checks.

## F04 Late attachment relies on a fixed 500 ms delay (medium)

tests/server.rs:96-112, tests/server.rs:193-204, src/session/output.rs:116-123

Attached::new returns after spawn without observing the seek to EOF. The parent sleeps 500 ms on every run. A delayed child can still seek after the new prompt and skip it. This is a test driver wait outside any victim process.

**Independent check**

Delay child startup beyond the sleep. Synchronize on completion of the seek via a test hook or test the positioned tail directly. Preserve the assertion that history is skipped. Simply deleting the wait introduces a race.

## F05 Cron deletion reads and decodes the store twice (low)

src/cli/mod.rs:691-699, src/cron/storage.rs:103-115

The CLI calls list to check existence before remove loads the same file again. If another deleter wins between reads, the second lookup maps absence to internal failure. Keep the intended missing-target exit code.

**Independent check**

Trace reads of cron.json on successful deletion. Have the mutation return a typed missing outcome and check that deletion of an absent ID exits 254 while I/O errors still exit 255.

## F06 Separator check is subsumed by the hyphen check (low)

src/cli/grammar.rs:69-78

In can_consume_next_value, next == "--" with !allow_hyphen returns false. The next guard returns the same value for every string starting with a hyphen under the identical condition.

**Independent check**

Compare both forms on --, --debug, -, and ordinary values with both allow_hyphen settings. Keep the outer command scanners and their own separator checks intact.
