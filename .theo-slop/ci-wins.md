# Workflow execution audit

## One measured win across both test matrices

In ci.yml lines 85-86 and ci-macos.yml lines 55-56, omit the standalone
`cargo check --all-features` immediately before `cargo test --all-features`.
Tests compile the binary and exercise its integration interface. Keep the
pinned and nightly test legs and the dedicated Linux Clippy job. The tradeoff
is later feedback on compile errors.

On this Linux x86_64 VM with Rust 1.100.1 and identical local crate sources,
Cargo reported these execution times for separate empty target directories.
Both paths used --all-features. --no-run isolates compilation and leaves
the common test execution out of the comparison.

| Build sequence | Seconds |
| --- | ---: |
| cargo test --locked --no-run | 34.79 |
| cargo check then cargo test --no-run | 21.18 + 28.68 = 49.86 |
| Observed difference per cold build | 15.07 |

One cold comparison, with test-only measured first. Shared compilation
makes the full check duration an overestimate of the saving. With check
artifacts already warm, five additional check invocations took 0.123129,
0.129676, 0.118054, 0.122405 and 0.122311 seconds wall time (median 0.122405).
These are VM estimates. No runner queue time, hosted macOS or nightly
measurements, or assumption that parallel job durations add to elapsed time.

## Other observations excluded from the count

- All jobs have timeouts. No workflow forces --max-jobs 1. The macOS
  workflow cancels superseded runs. Linux CI lacks a concurrency group.
  PR-scoped cancellation only saves work when runs overlap.
- Linux and macOS test jobs cache Cargo data and target files. Linux
  Clippy and coverage also cache them. Coverage installs cargo-llvm-cov
  on each run and its binary is outside those paths. The Nix job has
  no explicit persistent store cache. No savings claimed without timings.
- release.yml serializes releases, has no explicit Cargo cache and installs
  cross on two targets. Target builds differ. Keep release verification,
  dispatch, publishing and tagging unchanged.

No uses references change for the measured win. No actions.lock update.
