---
luchta: patch
---
Fix `luchta check` and other commands hanging forever when a filter, lazy, extra-resolve or watcher wrapper can't start the worker it wraps. The wrapper now exits and the startup error is shown.
