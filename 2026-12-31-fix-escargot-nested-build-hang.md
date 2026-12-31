# Stop luchta-cli tests hanging in nested cargo builds

## Goal
Fix https://github.com/dobesv/luchta/issues/1393: about 15 luchta-cli e2e tests stall at nextest's default thread count on a loaded machine.

## Cause
`escargot` 1.0.1 (`src/msg.rs`, `CommandMessages`) pipes stdout and stderr of its nested `cargo build` and reads stderr only after stdout EOF. Once cargo fills the stderr pipe both sides block forever. Process dumps of two stalled runs showed this: test in `anon_pipe_read`, cargo in `anon_pipe_write`, on different pipes. cargo writes ~10 KB of manifest warnings to stderr, under a normal 64 KB pipe. Inferred: under load the user's pipe quota (`pipe-user-pages-soft`) runs out and Linux hands out smaller pipes. The issue suspected the target-dir lock; that only serializes the builds. 1.0.1 is the newest escargot, so no upgrade helps.

## Design
One helper in `crates/luchta-test-support`, run through `std::process::Command::output()`, which drains both pipes together. It runs `$CARGO build --message-format=json-render-diagnostics --package <name> --bin <name>` and takes `executable` from the matching compiler-artifact message. Replace all five escargot call sites in `crates/luchta-cli/tests` (`common/mod.rs`, `worker_integration.rs`, `worker_subtasks_e2e.rs`, `worker_chain_integration.rs`, `since_integration.rs`) and drop the escargot dependency.

Rejected: cutting thread count (hides it, slows tests); only fixing manifest warnings (any later warning brings it back).

## Tasks
Single pull request.
1. Helper, regression test, call sites, dependency removal, AGENTS.md.
