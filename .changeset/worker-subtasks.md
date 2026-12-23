---
luchta: minor
---
# Let resident workers share the scheduling budget

Workers can now announce subtasks (`spawnSubtasks`) for a running task. Luchta
releases the parent's weight and queues each subtask for its own weight on the
shared concurrency budget, sends `runSubtask` when it's granted and releases the
weight on `subtaskDone`. Other tasks start as soon as capacity frees up instead
of waiting behind the whole parent task.

The frames are subtask protocol v1, and their shape is frozen from this
release on. A `run` request offers subtasks with `"subtasks": 1` (the highest
version the engine supports); `spawnSubtasks` must carry `"version": 1`; every
`runSubtask` carries a `grant` token that the worker echoes in `subtaskDone`.
A `subtaskDone` releases weight only for a live grant of the current run, so a
late report from an earlier run of the same task can't release a later run's
weight. A missing or `null` `version`, or one from 0 to 4294967295 outside the
offer, is a protocol error; any other value makes the frame undecodable, which
crashes the worker's jobs and retries them once. Older workers and middleware that
don't pass the offer through keep the existing behavior. The bundled wrappers
lower the offer to the version they understand before forwarding it.

`luchta run --no-worker-subtasks` and `luchta watch --no-worker-subtasks`, or
`LUCHTA_NO_WORKER_SUBTASKS=1`, stop offering subtasks, so workers fall back to
running each task under its own weight.

The README lists the known gaps: resources a worker uses outside its grants
(per-package Jest workers, shared Mongo or Redis) aren't counted, and on
failure paths weight can be released while the worker's own processes are
still running.

`LUCHTA_SCHED_TRACE=<path>` writes a JSON-lines scheduling trace (format still
experimental), and `scripts/sched-trace-analyze.py` summarises it.
