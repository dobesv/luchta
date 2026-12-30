# luchta-worker-watcher

`luchta-worker-watcher` is a binary middleware for the luchta JSONL-over-stdin/stdout worker protocol. It wraps a delegate worker command, watches file globs for changes, and gracefully hot-swaps the delegate when a change is detected.

## Usage

```bash
luchta-worker-watcher --watch <glob>... [--debounce-ms <n>] -- <delegate cmd> [args...]
```

## Flags

| Flag | Description |
|------|-------------|
| `--watch <glob>` | **(Required)** One or more file globs to watch. This flag may be repeated. |
| `--debounce-ms <n>` | Debounce window in milliseconds for coalescing rapid file events. Defaults to `300`. |
| `--` | Separator between watcher flags and the delegate command. Everything after this is executed as the delegate worker. |

## How it works

The watcher restarts its delegate when watched files change, running only one
delegate version at a time:

1. **Detection**: When a watched file changes (after the debounce period), the
   watcher restarts the delegate.
2. **Idle restart**: If the current delegate has no jobs in flight, it is shut
   down and a new generation starts at once.
3. **Draining**: Otherwise the current delegate drains: it finishes its
   in-flight jobs, and `runSubtask` grants and `resumeRun` for those jobs
   still go to it. New `run` and `resolve` requests are held in the watcher
   meanwhile. Further file changes during a drain are folded into the restart
   already under way.
4. **Replacement**: When the draining delegate has no jobs left (or exits),
   it is shut down, the new generation starts and the held requests are sent
   to it in order.
5. **Drain timeout**: A drain that hasn't finished after 10 minutes is cut
   short: the old delegate is terminated, every job still in flight on it is
   failed with `done(1)` (or a rejected `resolved`), and the replacement
   starts.
6. **Shutdown ladder**: A delegate is shut down by closing its `stdin`, aborting
   its stdin task, then sending `SIGTERM`. If it hasn't exited after 5 s, it gets
   `SIGKILL`.

On shutdown the watcher closes the current delegate's stdin and waits up to
3 s for it to exit. A delegate that is still running then with nothing in
flight is terminated at once. If jobs are still in flight, the watcher keeps
forwarding the delegate's output for 1 s more, so a `done` queued behind the
timeout still gets through; jobs that haven't finished by then (about 4 s
after shutdown began) get `done(1)` and the delegate is terminated.

## Limitations / Contracts

### 1. Resolve/Run Affinity is Unsupported
The watcher routes all new inbound work to the current generation and does **not** pin tasks to specific processes. If a delegate worker requires that a task's `resolve` and `run` phases happen on the same process, it is explicitly unsupported.

This watcher is intended to run behind `luchta-lazy-worker`, which handles resolution and passes `Run` messages to its delegate.

### 2. Globs do NOT respect `.gitignore`
Watched globs are matched directly against the filesystem. `.gitignore` files are intentionally ignored to support watching build outputs, caches, or other paths typically excluded from version control.

### 3. Output after a failed stdin write is kept for at most 500 ms
If writing a request to a delegate's stdin fails (the delegate closed its
stdin, say), the watcher fails that generation's in-flight jobs with
`done(1)` and terminates it. Before it does, it keeps reading what the
delegate already wrote, so a job that finished just before the failure keeps
its own `done`:

- After the failure the watcher keeps receiving the delegate's stdout for
  500 ms, counted from the failed write (not from when the stdout reader
  gets to it). The deadline is checked before each receive, so a delegate
  that keeps writing can't extend it.
- A line the watcher has already received, including a `done(0)`, is always
  delivered, even when the router is stalled for longer than 500 ms.
- When the 500 ms run out, the watcher stops reading, forwards the lines
  already buffered between the delegate's pipe and the router (at most 64),
  logs to stderr that later output is discarded, and only then fails the
  remaining jobs.
- Output still in the OS pipe, or written after that point, is lost.
- The failure is reported once the router takes events again; it can't
  overtake the delegate's earlier responses.
- A `runSubtask` grant or `resumeRun` that can't be written after such a
  failure doesn't fail its run on the spot: the run ends with the generation,
  so a `done` the delegate wrote first still wins. The same holds during
  shutdown, when the watcher has closed the delegate's stdin itself: the run
  ends with the delegate's own `done`, or with `done(1)` about 4 s after
  shutdown began (the 3 s grace plus the 1 s output drain). Any other error
  writing either frame (it can't be serialized, or the stdin channel's lock is
  poisoned) fails the run with `done(1)` right away, since nothing else would
  end it.

When a delegate is shut down while nobody reads its stdout, its stdout reader
gets 1 s to finish and is then aborted; that abort is logged to stderr too.

### 4. A reload can stall a subtask parent until the drain timeout

When a watched file changes, the old delegate drains: it finishes its
in-flight jobs while new `run` requests wait in the watcher until it exits.
`runSubtask` grants and `resumeRun` for a draining job still go to the old delegate. The
engine doesn't know the watcher is holding a `run`, so that task already holds
its weight.

A parent that announced subtasks has given its own weight back, and each of
its remaining units has to acquire weight again. If the held tasks leave too
little free, the parent waits for weight the held tasks won't release until
the drain ends, and the drain won't end until the parent finishes. After the
10-minute drain timeout the watcher terminates the old delegate and fails the
parent with `done(1)`, and the engine doesn't retry it. The held tasks then
start on the new delegate.

The drain timeout fails every job still in flight on the old delegate, not
only the parent. Spare `maxWeight` makes the stall less likely but doesn't
prevent it: nothing reserves it for the parent, so queued tasks can take it
first.

Possible fixes include keeping the parent's own weight until its last unit
is granted (the engine drops it at `spawnSubtasks` today), sending held runs
to the draining delegate instead of holding them, or a new frame that lets
the watcher tell the engine a `run` is held so its weight can be returned
until it is forwarded. Until one lands, avoid reloading a worker while a long
subtask job runs on it.

---
Part of the Luchta project (#170).
