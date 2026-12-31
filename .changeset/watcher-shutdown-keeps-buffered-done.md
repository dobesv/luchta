---
luchta: patch
---
Fix `luchta-worker-watcher` reporting a finished job as failed at shutdown. When its output was held up for more than a second after the shutdown grace period, the watcher could terminate the worker and send `done` with exit code 1 before forwarding the worker's own `done`. It now forwards all output it has already received first.
