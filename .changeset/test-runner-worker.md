---
luchta: minor
---
# Test runner worker for node:test

`@dobesv/luchta-workers/test-runner` is a resident worker that runs your packages' `node --test` scripts. It runs each test file in its own process, schedules the files within Luchta's concurrency budget, attaches a CTRF report to each task, and can collect coverage. You can add runners for other test tools. The README section "Test runner worker" shows the setup, and `examples/luchta-config.mts` has a worker and task to copy.
