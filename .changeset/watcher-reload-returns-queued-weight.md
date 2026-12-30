---
luchta: patch
---
# Reloading a worker no longer stalls a job that uses subtasks

When a watched file changed, `luchta-worker-watcher` kept new runs waiting for the old worker to finish, but those runs still counted against `maxWeight`. A job on the old worker that needed weight for its remaining subtasks could then wait until the 10-minute drain timeout and fail. Waiting runs now give their weight back and get it again once the new worker has started. This needs a `luchta` and wrappers that support subtask protocol version 2; with older ones in front of the watcher the stall is still possible.
