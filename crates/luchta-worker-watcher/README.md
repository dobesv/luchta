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
   still go to it. New `run` and `resolveTask` requests wait in the watcher
   meanwhile, and a waiting `run` gives its weight back to the engine if it
   can (see [section 4](#4-runs-give-their-weight-back-while-they-wait-for-a-reload)).
   Further file changes during a drain are folded into the restart already
   under way.
4. **Replacement**: When the draining delegate has no jobs left (or exits),
   it is shut down and the new generation starts. Waiting requests that gave
   no weight back are sent to it first, in the order they arrived. Each
   run that gave its weight back follows once the engine has weight for it
   again, even if it arrived before them.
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
receiving the delegate's output for 1 s more, then stops reading and forwards
the lines it has already received (at most 64 are buffered). Only after those
do the jobs that haven't finished get `done(1)` and the delegate is
terminated. That's normally about 4 s after shutdown began. A delegate that
keeps writing can't extend the 1 s, and a replacement started during shutdown
for held requests gets no extra time: the same deadline applies to it.
Runs that gave their weight back get `done(1)` as soon as shutdown begins,
since the engine can't tell the watcher to start them any more.

Forwarding the received lines has no time limit of its own. If whatever reads
the watcher's output is slow, it can run past those 4 s, and the watcher still
won't replace a `done` among them with a `done(1)`. The engine does have a
limit: it gives a worker 5 s to exit, then sends the watcher `SIGTERM`.
Lines not forwarded by then are lost. The watcher passes the signal on to its
delegate's process group, kills whatever is left of it after at most 0.8 s, and
exits.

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
  ends with the delegate's own `done`, or with `done(1)` once the 3 s grace
  and the 1 s output drain are over and the output already received has been
  forwarded. That's about 4 s after shutdown began, or later if forwarding is
  slow, up to the engine's 5 s limit (see [How it works](#how-it-works)). Any
  other error writing either frame (it can't be serialized, or the stdin channel's lock is
  poisoned) fails the run with `done(1)` right away, since nothing else would
  end it.

When a delegate is shut down while nobody reads its stdout, its stdout reader
gets 1 s to finish and is then aborted; that abort is logged to stderr too.

### 4. Runs give their weight back while they wait for a reload

The engine gives a task its weight before it sends the `run`. If the watcher
kept a waiting run's weight during a drain, a draining job that uses subtasks
could be stuck: it gave its own weight back when it announced them, and each
remaining unit has to get weight again. With the rest taken by waiting runs,
the job couldn't finish, and the waiting runs couldn't start until it did.

So when a `run` that offers subtask protocol version 2 or later arrives during
a drain:

1. The watcher answers `runHeld` and the engine takes the run's weight back.
2. Once the replacement has started and has been sent the requests that gave
   nothing back (listed below), the watcher sends `runReady` for each held run,
   in the order the held runs arrived. The engine queues for their weight along
   with everything else.
3. On `resumeRun` the watcher sends the stored `run` to the current delegate.
   If another drain has begun in the meantime, it answers `runHeld` again and
   repeats from step 2 after that drain.

A held run fails with `done(1)` if the watcher shuts down before the run
starts. If the replacement can't be started (the delegate's binary is missing
during a rebuild, for example), the watcher exits with an error and leaves its
waiting runs unanswered. The engine treats that as a worker crash and retries
them once with a new watcher.

These still wait without giving anything back:

- A `run` that offers version 1. That happens with a luchta release from
  before version 2, or with a wrapper from before then between luchta and the
  watcher, since wrappers lower the offer to what they understand. The stall
  is still possible there: after the 10-minute drain timeout the watcher
  terminates the old delegate, every job still in flight on it fails with
  `done(1)` (or a rejected `resolved`) without a retry, and the waiting runs start on the new delegate.
  Update luchta and its wrappers together, or avoid reloading a worker while a
  long subtask job runs on it.
- A `run` without an offer. Behind an old wrapper that drops the field this
  is harmless, since no job on this worker can use subtasks then. The same
  goes for `--no-worker-subtasks`.
- `resolveTask`, which has no weight.

---
Part of the Luchta project (#170).
