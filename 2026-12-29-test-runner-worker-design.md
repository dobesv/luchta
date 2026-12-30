# Test runner worker, part 1: the core and node:test

Date: 2026-12-29. Status: approved and implemented.

## Intent

`@dobesv/luchta-workers` holds the generic worker runtime. The next reusable
piece is the test runner worker a private application ("the app") built on that
runtime: a resident worker that runs a package's tests file by file, through
luchta's subtask budget or its own queue, and reports CTRF and coverage.

The work is split in two pull requests, one at a time:

1. **This design:** the worker's core (planning, scheduling, subtasks, reports)
   with an extension point for runner kinds, and the node:test runner.
2. The jest pool, as a second runner kind. Its own design, after this merges.

After part 1 the app replaces its core and node:test runner with the package
and keeps its jest pool, Storybook runner and integration-test glue as plug-ins
of its own. That proves the extension point against real runners before the
jest pool, the riskiest part, is moved.

## Goals

- A luchta project whose packages test with `node --test` gets a resident test
  worker by installing the package and writing a short entry file.
- A project can add its own runner kinds, and adapt the node:test runner,
  without forking the worker.
- The app can delete its copies of everything this moves, with no change in
  what its tests do apart from the differences listed under "Behaviour
  changes".
- The worker is tested here against a real `luchta` binary, in subtask mode and
  with its own queue.

## Non-goals

- Jest in any form. Part 2.
- Storybook, databases or other services. Those stay application code.
- Runners for vitest, mocha or others. The extension point allows them; none
  ships.
- Windows. Luchta workers are Unix-only.
- A way to start a worker that lives in an installed package without a file in
  the project (see "Starting the worker").

## Anti-goals

- A test task that passes without running tests because the worker did not
  understand the package. The app's worker does this today for a script it does
  not recognise.
- Module-level state. Two workers made in one process (as tests do) must not
  share a queue, weights or coverage.
- Public API that exists only until part 2. Helpers the app's jest pool needs
  in the meantime stay copied in the app.

## Constraints

- Node 22 or later, as the package declares. Tests run the `.ts` sources; the
  tarball ships compiled JavaScript.
- Subtask protocol v1 rules hold: one `subtaskDone` per grant, weights are
  non-negative integers, a run that spawned subtasks holds no weight itself.
- A resident process: nothing a task does may leak into the next task (env,
  coverage, child processes, temp files).
- `packages/workers` stays at version `0.0.0`; `cargo xtask pack-workers` stamps
  it.
- Private names stay out of this repository: the app is "an application".

## Approaches

1. **A worker with a runner registry (chosen).** The package owns the whole
   run: read the package, ask each runner for a plan, schedule the units, write
   reports. A runner kind is an object with one required method. Costs a public
   interface that has to be right for runners that don't exist here yet, which
   is why the app's three plug-ins are the acceptance test.
2. **Building blocks only.** Export the queue, the subtask runner, CTRF and the
   node:test file runner, and let each project write its own `run`. Smallest
   API commitment, but every project re-implements the orchestration, which is
   where the subtle rules live (yielding weight, always closing resources,
   never losing the report).
3. **A closed worker configured by options.** No plug-ins; the app keeps a fork
   for Storybook and integration tests. Simplest to publish, and it defeats the
   purpose: the app would still maintain a copy.

The developer chose the two-pull-request split. The registry is the agent's pick within
it.

## Design

### Entry point and use

A new export, `@dobesv/luchta-workers/test-runner`:

```ts
// tools/test-runner.mjs, in the project
import { runWorkerMain } from '@dobesv/luchta-workers';
import {
  createTestRunnerWorker,
  nodeTestRunner,
} from '@dobesv/luchta-workers/test-runner';

runWorkerMain(createTestRunnerWorker({ runners: [nodeTestRunner()] }));
```

### Starting the worker

The config names the entry file by its path in the workspace, so the path is
known before `yarn install`. `luchta-lazy-worker` delays the start until the
first `run`, by which time the worker's `dependsOn` (the install task) has run
and the import resolves:

```
luchta-yarn-filter -- luchta-lazy-worker -- node <pnp flags> tools/test-runner.mjs
```

This is the answer to the problem part 1 of the package work left open. The
entry file is also where a project's hooks go, since hooks are functions.
`examples/` gets the entry file, and `examples/luchta-config.mts` gets a worker
and a task for packages that test with node:test. Its existing `test` task for
Playwright packages stays on the `yarn` worker.

### Flow of one run

1. Build a `TestTask` from the request: the target, the package's scripts, the
   script luchta resolves for the task (the task's `command` when set, else the
   task name, as `luchta_types::resolve_script_name` does), and that script's
   `commands`: the simple commands it runs, split on `&&`, `||`, `;` and
   newlines, with references to other scripts (`yarn x`, `yarn run x`,
   `npm run x`, `run-s`, `run-p`, `run-s 'x:*'`) replaced by those scripts'
   commands. Each command has its text, its words and its leading `NAME=value`
   assignments.
2. Ask every runner, in the order given, for a plan. A runner returns
   `undefined` when the task has nothing of its kind. A plan lists the commands
   it covers. Every runner that returns a plan contributes, so a task that
   mixes two kinds runs both.
3. Any command that no plan covers fails the task before anything runs, with a
   message naming the command and the runners asked. So `tsc --noEmit && node
   --test` fails until the project moves the type-check to its own task, adds a
   runner for it, or sets `unrecognized: 'pass'`, which runs what was covered
   and skips the rest. A plan that throws also fails the task.
4. Sort units by file size, largest first, keeping order for ties.
5. Acquire each plan's package slot, if it has one (below).
6. Run the units: as subtasks when luchta offered them and they are not turned
   off, else through the worker's queue. Report progress as units start and
   finish.
7. In a `finally`, call each plan's `finish`. A failure there is written to the
   task's stderr and does not lose the report or change the exit code.
8. Attach `report.ctrf.json` (`application/vnd.ctrf+json`) and return exit code
   1 if any unit failed.

A plan with no units is a pass, with a line on stderr saying no test files
matched.

### Runner interface

```ts
interface TestRunner {
  name: string;
  plan(task: TestTask, ctx: RunnerContext):
    PackagePlan | undefined | Promise<PackagePlan | undefined>;
  purge?(): void | Promise<void>;     // no job in flight: give memory back
  shutdown?(): void | Promise<void>;  // worker is exiting
}

interface PackagePlan {
  commands: readonly ScriptCommand[];  // the task's commands this plan covers
  units: TestUnit[];
  finish?(results: readonly FileResult[]): void | Promise<void>;
  slot?: PackageSlots;
}

interface TestUnit {
  file: string;            // absolute path
  kind: string;            // for traces and batching, e.g. 'node-test'
  weight?: number;         // in the worker's queue; default 1
  subtaskWeight?: number;  // as a luchta subtask; default `weight`
  run(ctx: RunnerContext): Promise<FileResult>;
}

interface FileResult {
  file: string;
  passed: boolean;
  tests: CtrfTest[];
  durationMs: number;
}
```

- A unit carries its own `run`, so a runner keeps per-unit data in a closure
  and the core needs no opaque payload.
- `finish` covers what the app does after a package today: close a Storybook
  runtime, write coverage, release a pool's idle processes.
- `RunnerContext` is the job's `signal`, `stdout` and `stderr`, a `runChild`,
  and `scheduler.concurrency` and `scheduler.heldSubtaskWeight()`. The last is
  the weight held, across the whole worker, by granted subtasks that are still
  running; a process pool uses it to size itself. It replaces a module-level
  counter in the app.
- `runChild(cmd, args, {cwd, env, timeoutMs, onStdoutLine, onStderrLine})` is
  the one way the core starts a process, and plug-ins get the same one: its own
  process group, a deadline, SIGTERM then SIGKILL of the group when the job's
  signal aborts, output bounded per line, and exactly the environment it is
  given. The runtime's `spawn`, which merges the worker's own environment and
  has none of the rest, is not passed on.
- A unit's `run` must settle soon after the job's signal aborts. The runtime
  aborts the signal, waits for running jobs, and only then calls `shutdown`, so
  a unit that ignores the signal holds up the worker's exit.
- Weights must be positive integers. A unit that breaks this fails the task
  with a message naming the unit, before anything is announced to luchta. A
  fractional weight today makes luchta reject the frame and the package hang.
- `PackageSlots` comes from an exported `createPackageSlots(limit)`. The core
  holds a slot for the length of the run. In subtask mode it first gives the
  run's own weight back (a weight-0 subtask), because enough waiting packages
  would otherwise fill luchta's budget and no slot would ever free.
- `purge` and `shutdown` on the worker call each runner's, after ending the
  core's own children.

### Worker options

| Option | Default | Notes |
|---|---|---|
| `runners` | required | Asked in order. |
| `concurrency` | `LUCHTA_TEST_CONCURRENCY`, else `max(4, floor(min(cpus - 1, RAM / 2 GiB)))` | Capacity of the worker's own queue. |
| `subtasks` | on, unless `LUCHTA_TEST_SUBTASKS` is `0`, `false`, `off` or `no` | Off means the worker's queue. |
| `subtaskBatch` | 1 | Up to this many consecutive weight-1 units of one kind share a subtask whose weight is the number of units. They run in parallel, at most as many at once as the granted weight. |
| `tracePath` | `LUCHTA_TEST_TRACE` | JSONL in the format `scripts/sched-trace-analyze.py --local-trace` reads. |
| `unrecognized` | `'fail'` | See step 3. |
| `onStage` | none | Called after discovery and after execution with the task, the stage, its duration and whether it succeeded. For timing records. |

The three environment variables are read once, from the worker process's own
environment, when the worker is created. Everything else is an option, and the
entry file is free to read whatever variables the project likes. The worker's
`maxConcurrency` is unlimited: its queue, or luchta's budget, is the only limit.

A unit heavier than `concurrency` is clamped to it in the worker's queue, so it
runs alone. Today it fails. Luchta already does the same for a subtask heavier
than its budget: the grant carries the clamped weight (`admission.rs`, `clamp`).

On shutdown, running units are stopped through the job's signal, and units
still queued settle as failed ("worker shut down before the file ran") in both
modes. Today only subtask mode fails the queued ones.

### The node:test runner

`nodeTestRunner(options?)`. One child process per file:
`node <args> --test --test-reporter=<inline reporter> <file>`, in its own
process group, with a deadline. The inline reporter prints one JSON line per
test; other output passes through to the task's log, bounded per line.

| Option | Default |
|---|---|
| `name` | `'node-test'` |
| `covers(command, task)` | the command runs `node` with `--test` |
| `files(command, task)` | the command's positional arguments as globs relative to the package; if it has none, Node's documented default test-file patterns |
| `exclude` | `['**/node_modules/**']` |
| `nodeArgs` | the Node options in the script (see below); an array or a function of the task replaces them |
| `classify(file, task)` | none. Returns `{kind?, weight?, subtaskWeight?}` at plan time. |
| `fileOptions(file, task)` | none. Returns `{nodeArgs?, env?, timeoutMs?}`, possibly async, just before the file runs. |
| `weight` | 1 |
| `fileTimeoutMs` | 600,000 |
| `coverage` | `{enabled, include, exclude, directory}`; see below |

Reading the script: every command the runner covers gets its own units, with
that command's globs, options and assignments, so `run-s 'test:*'` over three
`node --test` scripts runs all three. Leading `NAME=value` assignments go into
the child's environment. Options pass through to every child, with
`--opt value` pairs kept together for the Node options that take a value.
Options the worker owns are dropped: reporters and their destinations,
`--watch`, `--test-concurrency` and `--test-shard`. `${VAR}` and
`${VAR:-default}` are expanded from the task's environment. A project whose
script this does not fit sets `files` and `nodeArgs` itself.

Under Yarn PnP (a `.pnp.cjs` and `.pnp.loader.mjs` at the workspace root) the
child's `NODE_OPTIONS` gains the `--require` and `--experimental-loader` flags
Yarn would add.

Coverage is on when `coverage.enabled(task)` says so; by default when the
command has `--experimental-test-coverage`, or the task's `COVERAGE` is set to
something other than an empty string, `0` or `false`. The command's
`--test-coverage-include` and `--test-coverage-exclude` are used when the
options give none. A command with a coverage threshold
(`--test-coverage-lines`, `-branches`, `-functions`) fails at plan time as
unsupported: a child per file cannot enforce a threshold for the package, and
dropping it would let a package pass below its own bar. Each child writes Node's coverage through a second inline reporter;
the runner converts it to istanbul format, merges the package's files and
writes `<directory>/coverage-final.json` in `finish`, replacing the directory.
`directory` defaults to `coverage/node-test` under the package; `include` and
`exclude` otherwise default to Node's own. `istanbul-lib-coverage` becomes the package's
first runtime dependency.

### What the app's plug-ins need from this

These are the acceptance cases for the interface. None is built here.

- **Its node:test variant with integration tests:** `nodeTestRunner` with its
  own `covers` and `files`, `classify` to weigh integration files, and
  `fileOptions` to boot shared datastores once and return their URLs as `env`
  plus `--conditions=test`. Teardown goes in `shutdown`, by spreading the
  runner object and adding the method.
- **Its jest pool:** a `TestRunner` whose units call the pool, with `finish`
  writing coverage and releasing idle processes, `purge` and `shutdown`
  forwarding to the pool, and `scheduler.heldSubtaskWeight()` for its cap.
- **Storybook:** a `TestRunner` whose plan opens nothing until the first unit
  runs, closes the runtime in `finish`, and sets `slot` to limit open packages.

### Behaviour changes from the app's worker

Each is deliberate, and each has an option or a hook that restores the old
behaviour in the app:

1. A script with a command no runner covers fails instead of passing.
2. Children get the task's environment only, plus what the runner adds. That
   is luchta's strict environment: the declared variables and the passthrough
   whitelist (`PATH`, `HOME`, `CI` and so on), which `build_execution_env` puts
   in every request's `env`. Today they also inherit the worker
   process's ambient environment. `childEnv: 'worker'` on the node:test runner
   restores that.
3. A task that mixes two kinds of test runs both, not the first one matched.
4. The script's own globs and Node options are honoured. Today they are ignored
   in favour of fixed suffixes and flags, which the app supplies as options.
5. Coverage defaults (directory, include, exclude) are Node's, not the app's.
6. `COVERAGE=0` no longer turns coverage on.

Small fixes made on the way: a very long output line is cut, with a note of how
much was left out, instead of spilling into a temp file that was never deleted; each child's reporter lines carry a random token, so a test that
prints JSON cannot be counted as a result.

### Tests

- Unit tests come over with the code they cover: queue, subtask planning and
  running, yielding, tracing, CTRF, output bounding, script following, coverage
  conversion. New ones cover the registry (no runner, two runners, a `finish`
  that throws, a bad weight), per-instance state, the script reader and
  shutdown of queued units.
- End-to-end, against `target/debug/luchta` in a temporary Yarn workspace: a
  passing and a failing package with `node --test`; the CTRF report read back
  with `luchta logs --file`; coverage written and cached as an output; the same
  with subtasks off; a script no runner recognises.
- The tarball smoke test imports the new entry point and type-checks a consumer
  that defines its own `TestRunner`.

### Proof against the app

As with the runtime package: in a throwaway worktree of the app, install the
packed tarball, write the entry file with the three plug-ins above, delete the
files the package replaces, and run its type-check, the remaining test-runner
tests, and real packages' test tasks of each kind the sandbox can run. The
worktree is removed afterwards and nothing is committed or pushed there. The
report, including anything that could not be run, stays in a gitignored file
here. A seam that turns out wrong is fixed in this pull request.

### Documentation

README: a "Test runner worker" section (entry file, config wiring, options,
writing a runner, what the environment variables do). `AGENTS.md`: the
per-instance-state rule and how to run the new tests. A `minor` changeset.

## Source

This is a port, not a rewrite. The code comes from the app's test runner
worker, which the builder may read through git at a fixed commit and must not
modify, check out or run in place (its location is private). Behaviour this document does not mention
(the queue's admission order, output line limits, the coverage conversion, the
CTRF fields) comes over as it is, with its tests. The plan names the files for
each task.

## Left to the builder

- File layout under `packages/workers/src/testRunner/`, and which internals get
  split or merged on the way over.
- The exact shape of `onStage`'s event and of `RunnerContext`.
- The list of Node options that take a value, and Node's default test-file
  patterns, both taken from the Node documentation for the supported versions.
- Which helpers are exported beyond the names in this document. The rule: only
  what a runner outside the package cannot reasonably do without.

## Not addressed

- Children run in their own process groups, so a SIGKILL of the worker's group
  leaves them running. Unchanged from the app.
- A jest runner for public users until part 2.
- Coverage thresholds. Checking them against the merged coverage needs a way
  for `finish` to fail the task; an optional return value can add that later
  without breaking runners.
