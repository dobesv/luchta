---
luchta: patch
---
Fix `luchta check` and other commands waiting forever when a worker never answers a request to resolve a task. They now fail after the worker has been silent for 120 seconds, or for the number of seconds in `LUCHTA_RESOLVE_TIMEOUT_SECS`, with an error that names the worker and the task.
