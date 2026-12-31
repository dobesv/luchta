---
luchta: patch
---
# Keep declared inputs in the oxlint and ast-grep workers

`luchta-oxlint-worker` replaced a task's `inputs` with its own list, and `luchta-ast-grep-worker` kept only the entries that started with `#`, so editing a file you had listed could still hit the cache. Both now add their own inputs to yours, and your `!` exclusions apply to theirs too.

A task whose `inputs` had entries the worker was dropping misses the cache once after upgrading. Other tasks keep their cache keys. Those entries are now checked as well, so one that names an unknown package or escapes its package with `../` fails the task instead of being ignored. One such stale entry can also abort `run --since` or `list --since`, even if you didn't ask for that task.
