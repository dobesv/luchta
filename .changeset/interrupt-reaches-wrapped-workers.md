---
luchta: patch
---
Fix tasks that kept running after Ctrl-C, or after another task failed, when their worker ran behind `luchta-lazy-worker`, `luchta-worker-watcher`, `luchta-extra-resolve-worker` or one of the filters. These wrappers now pass the stop signal on to the worker they wrap, also when wrappers are nested, and kill it if it doesn't stop in time. Behind more than about seven nested wrappers, a worker that ignores the signal can still be left running. To leave them time for that, luchta now waits 2 seconds instead of 1 between SIGTERM and SIGKILL.
