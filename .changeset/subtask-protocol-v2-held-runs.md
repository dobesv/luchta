---
luchta: minor
---
# Workers can give back a waiting run's weight

Subtask protocol version 2 lets a worker or wrapper that has accepted a run, but can't start it yet, return the run's weight until it can. It sends `runHeld`, then `runReady` once it can start, and waits for `resumeRun`. Workers that speak version 1 keep working unchanged. `luchta-worker-watcher` uses it during a reload. The README section "Worker subtasks" describes the frames.
