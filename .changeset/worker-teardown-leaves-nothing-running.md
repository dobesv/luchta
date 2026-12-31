---
luchta: patch
---
Stop every process in a worker's process group when the worker stops. A process that ignored SIGTERM could keep running after luchta exited, and a job retried after a worker crash could run next to what the crashed worker left behind. When a worker exits or luchta stops it, luchta now sends SIGTERM to whatever is left in its group, sends SIGKILL two seconds later, and retries the job only once the group is empty. If a process can't be killed, luchta prints a warning that names the worker and continues instead of waiting forever. Several workers are now stopped at the same time, so Ctrl-C takes no longer than the slowest one.

This also stops servers that a task left running with `server &`. Start them with `setsid` to keep them; the README section "Stopping workers" has the details. Processes that start their own session or process group aren't covered. Behind a wrapper such as `luchta-command-filter`, neither is a background process that ignores SIGTERM if the wrapper stops because its stdin closed, nor anything at all if the wrapper crashes or is killed.
