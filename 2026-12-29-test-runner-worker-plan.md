# Test runner worker, part 1 — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a test runner worker to `@dobesv/luchta-workers` with a runner registry and a node:test runner, proven against a real `luchta` binary and against an application's own runner plug-ins.

**Architecture:** `createTestRunnerWorker({runners})` returns a `Worker`. For each run it builds a `TestTask` from the package's script, asks each `TestRunner` for a `PackagePlan`, schedules the plans' units through luchta subtasks or its own weighted queue, then writes a CTRF report. `nodeTestRunner()` is the one runner shipped: a child process per file. All state lives in the worker instance.

**Tech Stack:** TypeScript run directly by Node 24 (`.tool-versions`), `node:test`, `tsc` for the tarball, `istanbul-lib-coverage`, the existing runtime in `packages/workers/src/runtime`.

**Spec:** the design document beside this file.

## Global Constraints

- **This is a port.** Source: the application's test runner worker, read through git at a fixed commit (private; below: `SRC/<path>`). Read through `git show` and `git ls-tree` at that commit only. Never check out, fetch, commit, write or run anything in that repository. Behaviour the spec does not mention comes over unchanged, with its tests.
- **Private names stay out.** Nothing from the source's repository may appear in this one: no organisation, repository, package scope, CI system, product or path names, in code, comments, tests, fixtures, docs or commit messages. Say "an application". Drop comments that only explain that application's history.
- **No module-level mutable state** in `packages/workers/src/testRunner`. Two workers created in one process share nothing. The one exception is the lock that serialises `process.env` mutation, if any code still needs it.
- Node `>=22` stays the declared floor. Tests run the `.ts` sources (`erasableSyntaxOnly`: no enums, no parameter properties, no namespaces). Relative imports end in `.ts`.
- `packages/workers/package.json` `version` stays `0.0.0`.
- Children are started only through the core's `runChild`, with exactly the environment passed in. Never merge `process.env` into a child's environment except where the spec's `childEnv: 'worker'` says so.
- Weights are positive integers everywhere (weight 0 only for the yield subtask).
- All work is on branch `dobesv/test-runner-worker`. Commit after each task with a plain message, no AI attribution lines. Stage files by name; never stage `.bashrc`, `.bash_profile`, `.mcp.json`, `.claude/`, `.idea`, `.vscode` or anything under `.agent/`. Never `git stash`.
- Per-task checks, from `packages/workers`: `npm run typecheck` and `npm test`. Use absolute paths or `cd <repository>/packages/workers &&` in every command; the shell's directory does not persist reliably.
- Temp files go under `$TMPDIR`, never `/tmp`.

## Review Focus

Each line names an input the spec implies and the task whose tests pin it.

1. A test that prints a JSON line shaped like a result (`{"name":"x","status":"passed"}`) must not add a test to the report. Task 6.
2. A unit with weight `0`, `1.5` or `-1` from a plug-in must fail the task with a message naming the unit, and nothing is announced to luchta. Task 5.
3. A `finish` that throws must still leave the CTRF report attached and the exit code decided by the units. Task 5.
4. Shutdown during a run: the running child's process group is killed, queued units settle as failed, every grant received gets its `subtaskDone`, and `run` resolves. Tasks 2, 3, 4.
5. `FOO=1 node --import ./setup.js --test-timeout 5000 --test 'src/**/*.test.ts' && tsc --noEmit`: the first command parses to env `FOO=1`, args `--import ./setup.js --test-timeout 5000`, glob `src/**/*.test.ts`; the second is uncovered, so the task fails before any file runs. Tasks 1, 5, 6.

---

### Task 1: Scaffold, types, CTRF and the script reader

**Files:**
- Create: `packages/workers/src/testRunner/types.ts`, `index.ts`
- Create: `packages/workers/src/testRunner/ctrf/{buildCtrf,truncateCtrfText,createFailureTest,createPassedFileTest,hasNoFailedTests,logFileFailure,relativizeTestText}.ts` and the tests that exist in the source
- Create: `packages/workers/src/testRunner/script/{scriptCommands,expandShellToken,buildTestTask}.ts` with tests
- Modify: `packages/workers/package.json` (add export `./test-runner` → `./dist/testRunner/index.{d.ts,js}`)
- Source: `SRC/FileResult.ts`, `ChildResult.ts`, `ctrf.ts`, `ctrf.test.ts`, `truncateCtrfText.ts`, `runners/ctrf/{createFailureTest,createPassedFileTest,hasNoFailedTests}.ts`, `runners/logFileFailure.ts`, `runners/relativizeTestText{,.test}.ts`, `detectRunner{,.test}.ts`, `expandShellToken{,.test}.ts`

**Interfaces — Produces** (all in `types.ts`, re-exported from `index.ts`):

```ts
export interface CtrfTest { name: string; status: 'passed' | 'failed' | 'skipped'; message?: string; trace?: string; duration?: number }
export interface FileResult { file: string; passed: boolean; tests: CtrfTest[]; durationMs: number }
export interface ScriptCommand {
  readonly text: string;                                   // the command as written
  readonly words: readonly string[];                       // after assignments, ${VAR} expanded
  readonly assignments: Readonly<Record<string, string>>;  // leading NAME=value
}
export interface TestTask {
  readonly target: Target;
  readonly scripts: Readonly<Record<string, string>>;
  readonly scriptName: string;
  readonly commands: readonly ScriptCommand[];
}
export interface ChildRunOptions { cwd: string; env: Record<string, string>; timeoutMs?: number; onStdoutLine?: ...; onStderrLine?: ... } // line callbacks as in SRC/ChildResult.ts
export interface ChildResult { code: number; signal?: string; error?: Error; pid?: number; stderr: string[] }
export interface RunnerContext {
  readonly signal: AbortSignal;
  stdout(line: string): void;
  stderr(line: string): void;
  runChild(cmd: string, args: string[], options: ChildRunOptions): Promise<ChildResult>;
  readonly scheduler: { readonly concurrency: number; heldSubtaskWeight(): number };
}
export interface TestUnit { file: string; kind: string; weight?: number; subtaskWeight?: number; run(ctx: RunnerContext): Promise<FileResult> }
export interface PackageSlots { run<Result>(fn: () => Promise<Result>): Promise<Result> }
export interface PackagePlan { commands: readonly ScriptCommand[]; units: TestUnit[]; finish?(results: readonly FileResult[]): void | Promise<void>; slot?: PackageSlots }
export interface TestRunner { name: string; plan(task: TestTask, ctx: RunnerContext): PackagePlan | undefined | Promise<PackagePlan | undefined>; purge?(): void | Promise<void>; shutdown?(): void | Promise<void> }
```

- `scriptCommands(scripts: Record<string,string>, scriptName: string, env: Record<string,string>): ScriptCommand[]`
- `buildTestTask(target: Target): Promise<TestTask>` — reads `<target.cwd>/package.json`; `scriptName` is `target.taskArgs.join(' ')`, which is the task's `command` when set and its name otherwise (the runtime applies luchta's blank-command rule in `targetFromRequest`). A name with no script gives no commands.
- `buildCtrf(results: readonly FileResult[]): CtrfReport` — tool name `luchta-test-runner`.

- [ ] **Step 1: Port the CTRF modules and their tests.** No behaviour change. Run `npm test`; the ported tests pass.
- [ ] **Step 2: Write failing tests for `scriptCommands`** in `script/scriptCommands.test.ts`:

```ts
const text = (cs: readonly ScriptCommand[]) => cs.map(c => c.text);
// splitting
assert.deepEqual(text(scriptCommands({ test: 'tsc --noEmit && node --test; echo done' }, 'test', {})),
  ['tsc --noEmit', 'node --test', 'echo done']);
// quotes keep separators and globs intact
const [c] = scriptCommands({ test: "FOO=1 BAR='a b' node --test 'src/**/*.test.ts' \"x;y\"" }, 'test', {});
assert.deepEqual(c.assignments, { FOO: '1', BAR: 'a b' });
assert.deepEqual(c.words, ['node', '--test', 'src/**/*.test.ts', 'x;y']);
// references are replaced by the referenced scripts' commands, once each
assert.deepEqual(text(scriptCommands({ test: 'yarn run unit && npm run lint', unit: 'node --test', lint: 'eslint .' }, 'test', {})),
  ['node --test', 'eslint .']);
assert.deepEqual(text(scriptCommands({ test: "run-s 'test:*'", 'test:a': 'node --test a', 'test:b': 'node --test b' }, 'test', {})),
  ['node --test a', 'node --test b']);
assert.deepEqual(text(scriptCommands({ test: 'run-p unit types', unit: 'node --test', types: 'tsc' }, 'test', {})),
  ['node --test', 'tsc']);
// a cycle ends
assert.deepEqual(text(scriptCommands({ test: 'yarn test' }, 'test', {})), []);
// expansion from the given env
assert.deepEqual(scriptCommands({ test: 'node --test ${OPTS:-src} $HOME_DIR' }, 'test', { HOME_DIR: '/h' })[0].words,
  ['node', '--test', 'src', '/h']);
// missing script
assert.deepEqual(scriptCommands({}, 'test', {}), []);
```

- [ ] **Step 3: Implement** `scriptCommands` and `expandShellToken` (port the latter with its tests; keep the source's reference-following rules from `detectRunner.ts`, including `yarn x`, `yarn run x`, `npm run x`, `run-s`, `run-p`, `'prefix:*'`). Split on `&&`, `||`, `;`, `|` and newlines outside quotes. A reference command is replaced, not kept. Port the cases from `detectRunner.test.ts` that test following (inline their `package.json` data; drop the ones that read real packages or test runner classification).
- [ ] **Step 4: `buildTestTask`** with a test over a temp directory: `command` set to a script name picks that script; no `package.json` rejects with a message naming the path.
- [ ] **Step 5: `index.ts`** exports the types only for now. Run `npm run typecheck` and `npm test`. Commit.

---

### Task 2: The child runner

**Files:**
- Create: `packages/workers/src/testRunner/child/{createChildRunner,BoundedLineWriter,boundedStderrWriter,startChildDeadline,terminateChild,terminateProcessGroup}.ts` with tests
- Source: `SRC/runners/{runChild,BoundedLineWriter,BoundedLineWriter.test,boundedStderrWriter,childProcesses,startChildDeadline,terminateChild,terminateChildren,terminateProcessGroup}.ts`; child cases in `SRC/runners/runners.test.ts`

**Interfaces — Produces:**

```ts
export interface ChildRunner {
  runChild(job: Pick<JobContext, 'signal' | 'stdout' | 'stderr'>, cmd: string, args: string[], options: ChildRunOptions): Promise<ChildResult>;
  terminateAll(): void;   // SIGTERM/SIGKILL every child still running
}
export const createChildRunner: () => ChildRunner;
```

- [ ] **Step 1: Port `BoundedLineWriter` and its tests,** then add a failing test: after a line longer than the limit spills to a temp file and the writer is flushed, the spill file no longer exists.
- [ ] **Step 2: Write failing tests for `runChild`** (children are `process.execPath -e '<script>'`):
  - env is exact: with `process.env.LEAK_CHECK = '1'` set in the test and `options.env = { ONLY: 'x', PATH: process.env.PATH }`, the child prints `LEAK_CHECK` as undefined and `ONLY` as `x`. `NODE_TEST_CONTEXT` is never passed even when given.
  - deadline: `timeoutMs: 200` on a child that sleeps 30 s resolves within 5 s with `code: 1` and `error.message` matching `/Timed out after 200ms/`.
  - abort kills the group: the child spawns a grandchild that sleeps and prints the grandchild's pid; aborting the signal resolves the call, and `process.kill(grandchildPid, 0)` throws `ESRCH` within 3 s.
  - two runners are separate: `terminateAll()` on one leaves the other's child running.
- [ ] **Step 3: Implement** by porting `runChild` with these changes: the child set belongs to the runner instance; `env` is `options.env` minus `NODE_TEST_CONTEXT`, with no `process.env` merge; the spill file is removed on flush.
- [ ] **Step 4:** `npm run typecheck`, `npm test`. Commit.

---

### Task 3: The queue, progress, ordering and trace

**Files:**
- Create: `packages/workers/src/testRunner/schedule/{createScheduler,defaultTestConcurrency,withTaskProgress,sortTestUnits,createTrace,readPositiveInteger,QueueTask}.ts` with tests
- Source: `SRC/scheduler{,.test}.ts`, `withTaskProgress{,.test}.ts`, `sortTestUnits{,.test}.ts`, `traceTestUnit{,.test}.ts`, `readPositiveInteger{,.test}.ts`

**Interfaces — Produces:**

```ts
export interface QueueTask<Result> { kind: string; weight: number; subtaskWeight: number; label?: string; run(): Promise<Result> }
export type Trace = (unit: object, event: TraceEvent) => void;          // TraceEvent as SRC, `runner` renamed `kind`
export const createTrace: (path: string | undefined) => Trace;          // no-op without a path
export interface Scheduler {
  readonly concurrency: number;
  enqueue<Result>(packageId: string, tasks: readonly QueueTask<Result>[], options: { signal: AbortSignal; failed(task: QueueTask<Result>, cause: unknown): Result }): Promise<Result>[];
}
export const createScheduler: (options: { concurrency: number; trace: Trace }) => Scheduler;
export const defaultTestConcurrency: (cpuCount: number, totalMemoryBytes: number) => number;
export const readPositiveInteger: (env: Record<string, string | undefined>, name: string, fallback: number) => number;
```

- [ ] **Step 1: Port** the scheduler, progress, sort, trace and integer reader with their tests, changing module state into the factories above. `readPositiveInteger` takes the env to read. Trace lines keep the source's JSONL format (`scripts/sched-trace-analyze.py --local-trace` reads it); the per-unit id counter belongs to the trace instance.
- [ ] **Step 2: Add failing tests:**
  - a task of weight 10 on a queue of capacity 4 runs, alone: while it runs no other task is running (today it rejects with `RangeError`);
  - aborting `signal` settles every task not yet started through `failed(task, cause)` with `cause.message` matching `/shut down before/`, and tasks already running are left to finish;
  - two schedulers do not share capacity: each runs `concurrency` tasks at once.
- [ ] **Step 3: Implement** the clamp (`Math.min(weight, concurrency)`) and the abort behaviour.
- [ ] **Step 4:** `npm run typecheck`, `npm test`. Commit.

---

### Task 4: Subtasks and package slots

**Files:**
- Create: `packages/workers/src/testRunner/subtasks/{planSubtasks,runGrantedSubtasks,runWithinWeight,yieldTaskWeight,PlannedSubtask,createHeldWeight,thrownUnitResult}.ts`, `packages/workers/src/testRunner/schedule/createPackageSlots.ts`, with tests
- Source: `SRC/subtasks/*`, `SRC/jestPool/subtaskLeaseAllowance{,.test}.ts` (only the held-weight counter), `SRC/withStorybookPackageSlot{,.test}.ts`

**Interfaces — Consumes:** `QueueTask`, `Trace` (Task 3); `createLimiter` from `../../runtime/runWorker.ts`; `JobSubtasks` from the runtime.

**Produces:**

```ts
export const planSubtasks: <Task extends QueueTask<unknown>>(tasks: readonly Task[], batchSize: number) => PlannedSubtask<Task>[]; // weight from task.subtaskWeight
export interface HeldWeight { hold(weight: number): () => void; held(): number }
export const createHeldWeight: () => HeldWeight;
export const runGrantedSubtasks: <Result>(subtasks: JobSubtasks, planned: readonly PlannedSubtask<QueueTask<Result>>[], options: { packageId: string; signal: AbortSignal; heldWeight: HeldWeight; trace: Trace; failed(task: QueueTask<Result>, cause: unknown): Result; warn(message: string): void }) => Promise<Result[]>;
export const yieldTaskWeight: (subtasks: JobSubtasks, signal: AbortSignal) => Promise<void>;
export const createPackageSlots: (limit: number) => PackageSlots;
export const withPackageSlot: <Result>(job: { signal: AbortSignal }, slots: PackageSlots, subtasks: JobSubtasks | undefined, run: () => Promise<Result>) => Promise<Result>; // yields the run's weight first when subtasks is set
```

- [ ] **Step 1: Port** every module with its tests, replacing the runner-type weight table with each task's own `subtaskWeight` and the module-level counter with `HeldWeight`. Use `driveSubtaskWorker` from `src/runtime/testing` where the source tests do. `fractionalFallbackWeights.test.ts`: port what still applies once weights are per task; say in the report what was dropped and why.
- [ ] **Step 2: Add failing tests:** `createPackageSlots(1)` runs two `withPackageSlot` calls one after the other; with `subtasks` set, a weight-0 subtask is spawned and its grant echoed before the slot is taken; an aborted signal rejects a waiter without running it; `heldWeight.held()` is the sum of granted weights of keys still running and returns to 0 after all settle.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** `npm run typecheck`, `npm test`. Commit.

---

### Task 5: The worker

**Files:**
- Create: `packages/workers/src/testRunner/worker/{createTestRunnerWorker,runPackageTests,runPackageUnits,workerSettings}.ts` with tests
- Modify: `packages/workers/src/testRunner/index.ts` (export `createTestRunnerWorker`, `createPackageSlots`, `TestRunnerWorkerOptions`, `StageEvent`)
- Source: `SRC/worker{,.test}.ts`, `runPackageTests.ts`, `runPackageUnits{,.test}.ts`, `subtasks/subtaskModeFor{,.test}.ts`, `purgeTestRunnerWorker.ts`, `shutdownTestRunnerWorker.ts`

**Interfaces — Consumes:** everything from Tasks 1–4.

**Produces:**

```ts
export interface StageEvent { stage: 'discovery' | 'execution'; task: TestTask; durationMs: number; ok: boolean }
export interface TestRunnerWorkerOptions {
  runners: readonly TestRunner[];
  concurrency?: number;
  subtasks?: boolean;
  subtaskBatch?: number;
  tracePath?: string;
  unrecognized?: 'fail' | 'pass';
  onStage?(event: StageEvent): void;
  env?: Record<string, string | undefined>;   // where the three variables are read; default process.env. For tests.
}
export const createTestRunnerWorker: (options: TestRunnerWorkerOptions) => Worker;
```

Defaults: `concurrency` from `LUCHTA_TEST_CONCURRENCY`, else `defaultTestConcurrency(os.cpus().length, os.totalmem())`; `subtasks` off when `LUCHTA_TEST_SUBTASKS` is `0`, `false`, `off` or `no` (any case); `tracePath` from `LUCHTA_TEST_TRACE`; `subtaskBatch` 1; `unrecognized` `'fail'`. The returned worker has `maxConcurrency: Number.MAX_SAFE_INTEGER`.

Run flow (spec, "Flow of one run"): build the task; ask each runner in order; a command is covered when it is `===` an element of some plan's `commands`; fail before running when there are uncovered commands or no plan at all (unless `'pass'`); validate weights; sort by file size; take each plan's slot in runner order; run through `runGrantedSubtasks` when `ctx.subtasks` exists and subtasks are on, else the queue; `finish` every plan in `finally`; attach `report.ctrf.json`; exit 1 if any unit failed. `onStage` fires after discovery and after execution, and a throw from it is written to stderr and ignored. The package id for the queue and traces is `target.packageName ?? target.cwd`. `purge` calls each runner's `purge`. `shutdown` calls `terminateAll()` on the child runner, then each runner's `shutdown` in order, continuing past one that throws.

- [ ] **Step 1: Write failing tests** with fake runners (plain objects) and a temp package directory, driving `worker.run` with a fake `JobContext` or `driveSubtaskWorker`:
  - no runner returns a plan → exit code 1, stderr names the script text and each runner's `name`, no unit ran;
  - `tsc --noEmit && node --test` with a runner covering only the second → exit 1, stderr names `tsc --noEmit`, no unit ran; with `unrecognized: 'pass'` the covered units run and the exit code follows them;
  - two runners each covering one command → both sets of units run, one report;
  - a plan that throws → exit 1 with the error on stderr;
  - weights `0`, `1.5`, `-1` (and the same for `subtaskWeight`) → exit 1, stderr names the unit's file, and in subtask mode no `spawnSubtasks` frame was sent;
  - `finish` throwing → report still attached, exit code 0 when the units passed, the error on stderr;
  - a unit whose `run` throws → a failed result for that file, other units still run;
  - a plan with no units → exit 0, stderr says no test files matched, a report with 0 tests;
  - `finish` receives that plan's results only;
  - subtasks on with an offer → units run under grants and every grant is echoed; `subtasks: false` or `LUCHTA_TEST_SUBTASKS=off` in `env` → the queue runs them;
  - a plan with `slot` → the slot is held until `finish` has run;
  - two workers in one process with `concurrency: 1` each run one unit at the same time;
  - `shutdown` calls every runner's `shutdown` even when the first throws;
  - `onStage` gets `discovery` then `execution`, with `ok: false` when a unit failed;
  - a unit's `run` sees `ctx.scheduler.concurrency` and, in subtask mode, a `heldSubtaskWeight()` of at least its own weight while it runs;
  - Review Focus 4, in both modes: with one unit running (it settles when `ctx.signal` aborts) and others waiting, aborting the job's signal makes `run` resolve with exit code 1, the waiting units reported as failed without having run, and in subtask mode a `subtaskDone` for every grant received.
- [ ] **Step 2: Implement.** Port the progress wiring and report attachment from `runPackageTests.ts` and `runPackageUnits.ts`.
- [ ] **Step 3:** `npm run typecheck`, `npm test`. Commit.

---

### Task 6: The node:test runner

**Files:**
- Create: `packages/workers/src/testRunner/nodeTest/{nodeTestRunner,nodeTestCommand,discoverFiles,runNodeTestFile,nodeTestReporter,handleNodeTestLine,parseNodeTestLine,pnpNodeOptions}.ts` with tests
- Modify: `packages/workers/src/testRunner/index.ts` (export `nodeTestRunner`, `NodeTestRunnerOptions`)
- Source: `SRC/runners/{runNodeTestFile,runIntTestFile,nodeTestFlags,nodeTestReporter,handleNodeTestLine}.ts`, `runners/ctrf/parseNodeTestLine.ts`, `discoverFiles{,.test}.ts`, `nonJestPackageTestUnits{,.test}.ts`, `pnpNodeOptions.ts`, `nativeNodeOptions.ts`, node:test cases in `runners/runners.test.ts`

**Interfaces — Produces:**

```ts
export interface NodeTestRunnerOptions {
  name?: string;                                                   // 'node-test'
  covers?(command: ScriptCommand, task: TestTask): boolean;        // words[0] is `node` and words include `--test`
  files?(command: ScriptCommand, task: TestTask): string[] | Promise<string[]>;
  exclude?: readonly string[];                                     // ['**/node_modules/**']
  nodeArgs?: readonly string[] | ((command: ScriptCommand, task: TestTask) => readonly string[]);
  classify?(file: string, task: TestTask): { kind?: string; weight?: number; subtaskWeight?: number } | undefined;
  fileOptions?(file: string, task: TestTask): FileOptions | undefined | Promise<FileOptions | undefined>; // { nodeArgs?, env?, timeoutMs? }
  weight?: number;                                                 // 1
  fileTimeoutMs?: number;                                          // 600_000
  childEnv?: 'task' | 'worker';                                    // 'task'
  coverage?: NodeTestCoverageOptions;                              // Task 7
}
export const nodeTestRunner: (options?: NodeTestRunnerOptions) => TestRunner;
export const parseNodeTestCommand: (command: ScriptCommand) => { nodeArgs: string[]; patterns: string[]; coverage: { enabled: boolean; include: string[]; exclude: string[]; thresholds: string[] } };
```

Rules:
- `parseNodeTestCommand`: words after `node`. Options (start with `-`) go to `nodeArgs`, keeping `--opt value` together for Node options that take a value (build the list from `node --help` and the Node CLI docs for 22 and 24: at least `-r/--require`, `--import`, `--loader/--experimental-loader`, `-C/--conditions`, `--env-file`, `--env-file-if-exists`, `--test-timeout`, `--test-name-pattern`, `--test-skip-pattern`, `--test-concurrency`, `--test-shard`, `--test-reporter`, `--test-reporter-destination`, `--test-coverage-*`). Dropped: `--test`, `--test-reporter*`, `--watch*`, `--test-concurrency`, `--test-shard`. Coverage flags are collected, not passed. The rest are `patterns`.
- Files: `patterns` as globs relative to `task.target.cwd` (a pattern that is an existing file or directory behaves as Node documents); with none, Node's documented default test-file patterns for the running version. Absolute paths, sorted, de-duplicated within a command. The plan's `commands` are the covered commands, and each covered command contributes its own units.
- Child: `process.execPath [...nodeArgs, ...fileOptions.nodeArgs, '--test', '--test-reporter=<data: URL>', '--test-reporter-destination=stdout', file]`, `cwd` the package, deadline `fileOptions.timeoutMs ?? fileTimeoutMs`. Env: the task's env (`childEnv: 'worker'`: `process.env` under it), then the command's assignments, then `fileOptions.env`, then `NODE_OPTIONS` extended with the PnP flags when `.pnp.cjs` and `.pnp.loader.mjs` exist at the workspace root.
- The reporter is generated per child with a random token; only stdout lines that start with the token are results. Everything else passes through as output.
- Results as the source: exit code and failed tests decide `passed`; a failed child with no failed test gets a synthetic failure; a passing file with no tests gets one passed entry; a thrown error becomes a failed result.
- No fixed `--experimental-transform-types`, `--test-timeout` or `--test-force-exit`: those come from the script or `nodeArgs`.
- A threshold flag in the command (`--test-coverage-lines`, `-branches`, `-functions`) makes `plan` throw, with a message naming the flag and saying thresholds are not supported.

- [ ] **Step 1: Write failing parser tests,** including Review Focus 5 exactly, `node --test` alone, `node --require=./a.js -C test --test a.test.js b.test.js`, `--watch` dropped, `--experimental-test-coverage --test-coverage-include=src/** --test-coverage-lines=80` collected into `coverage`.
- [ ] **Step 2: Write failing runner tests** over temp packages with real `.test.js` files, calling `nodeTestRunner().plan(task, ctx)` and running the units with a `RunnerContext` built on Task 2's child runner:
  - a passing and a failing test produce the right `CtrfTest` names and statuses; a skipped test is `skipped`;
  - Review Focus 1: a test that `console.log`s `{"name":"fake","status":"passed"}` adds no test, and the line appears in stdout;
  - a file that calls `process.exit(3)` at load fails with one synthetic failure;
  - a file that never finishes is killed at `fileTimeoutMs: 500` and fails with a timeout message;
  - env: a variable set only in `process.env` is not visible in the test; with `childEnv: 'worker'` it is; the command's `FOO=1` and `fileOptions.env` are visible, the latter winning;
  - `classify` sets `kind`, `weight`, `subtaskWeight` on units; `fileOptions.nodeArgs` reach the child (`--conditions=custom` resolving a package export);
  - two covered commands with different globs yield both sets of units; an uncovered command is absent from the plan's `commands`;
  - `covers` returning false for every command → `plan` returns `undefined`;
  - no pattern → Node's default patterns find `test/a.test.js`; `node_modules` is never searched;
  - a threshold flag → `plan` rejects naming the flag.
- [ ] **Step 3: Implement.** One file runner serves both of the source's near-duplicate `runNodeTestFile` and `runIntTestFile`.
- [ ] **Step 4:** `npm run typecheck`, `npm test`. Commit.

---

### Task 7: node:test coverage

**Files:**
- Create: `packages/workers/src/testRunner/nodeTest/coverage/{withNodeCoverage,nodeCoverageReporter,nodeCoverageToIstanbul,NodeCoverageFile,createCoverageMaps}.ts` with tests
- Modify: `nodeTestRunner.ts`, `packages/workers/package.json` and `package-lock.json` (`dependencies`: `istanbul-lib-coverage` `^3.2.2`; `devDependencies`: `@types/istanbul-lib-coverage`), `packages/workers/scripts/smoke-tarball.mjs` only if the install check needs it
- Source: `SRC/runners/{withNodeCoverage,withNodeCoverage.test,nodeCoverageReporter,nodeCoverageToIstanbul,nodeCoverageToIstanbul.test,NodeCoverageFile,packageCoverageMaps,packageCoverageMaps.test}.ts`, `writeTaskCoverage{,.test}.ts`

**Interfaces — Produces:**

```ts
export interface NodeTestCoverageOptions {
  enabled?(task: TestTask): boolean;   // default: a covered command has --experimental-test-coverage, or task env COVERAGE is set and not '', '0' or 'false'
  include?: readonly string[];         // default: the command's --test-coverage-include values, else none (Node's default)
  exclude?: readonly string[];         // default: the command's --test-coverage-exclude values, else none
  directory?: string;                  // default 'coverage/node-test', relative to the package
}
```

- [ ] **Step 1: Port** the conversion and the map store with their tests. The store is created per runner instance and keyed by output directory; an entry is removed before it is written so a failed write cannot leak into the next task.
- [ ] **Step 2: Write failing tests:** with `COVERAGE=1` in the task env, running a package's units then `finish` writes `<package>/coverage/node-test/coverage-final.json` containing the source file with non-zero statement hits, and replaces a stale file already in that directory; `COVERAGE=0` and unset write nothing; `directory: 'dist/cov'` is honoured; `include`/`exclude` reach the child as `--test-coverage-include/exclude`; two files covering one source merge into one entry; a second run of the same package without coverage writes nothing and does not see the first run's data; an unwritable directory is a stderr warning and the units' result stands.
- [ ] **Step 3: Implement** and wire `finish` in `nodeTestRunner`. The plan's `finish` writes coverage only for the package it planned.
- [ ] **Step 4:** `npm install` (updates the lockfile), `npm run typecheck`, `npm test`. Then, from the repository root, `cargo xtask pack-workers` and `npm run smoke -- <tarball>` from `packages/workers`: the smoke install must still pass with the new dependency. Commit.

---

### Task 8: End-to-end tests, example and smoke

**Files:**
- Create: `packages/workers/e2e/testRunner.e2e.test.ts`, `packages/workers/e2e/testRunnerEntry.ts` (fixture entry importing the sources)
- Create: `examples/test-runner.mjs`
- Modify: `examples/luchta-config.mts`, `packages/workers/e2e/exampleConfig.e2e.test.ts` if the example's shape is asserted there, `packages/workers/scripts/smoke-tarball.mjs`
- Read first: `packages/workers/e2e/{luchtaWorkspace,worker.e2e.test,fixtureWorker}.ts`, `crates/luchta-cli/tests/yarn_direct_e2e.rs` for reading a task's output back with `luchta logs`

**Interfaces — Consumes:** `createTestRunnerWorker`, `nodeTestRunner` (Tasks 5–7); `createWorkspaceFromFiles`, `luchtaBin` from `e2e/luchtaWorkspace.ts`.

- [ ] **Step 1: Write the e2e tests** (they need `cargo build --workspace` first; run with `npm run test:e2e`). A temp workspace with packages `pass` and `fail`, each with `"test": "node --test"` and a `test/*.test.js`, a `luchta-config` that defines the test worker as `node <abs path>/e2e/testRunnerEntry.ts` and a cached `test` task whose outputs include `coverage/node-test/**`:
  - `luchta run test`: exit non-zero; `luchta logs --file report.ctrf.json` for `fail#test` parses as CTRF with one failed test whose name contains the test's name; for `pass#test` all passed;
  - with `COVERAGE=1` declared on the task, `pass/coverage/node-test/coverage-final.json` exists after the run; delete it, run again, and it is restored from the cache;
  - the same first case with `LUCHTA_NO_WORKER_SUBTASKS=1` (the queue path);
  - a third package with `"test": "echo hi"` fails with a message naming `echo hi`.
- [ ] **Step 2: `examples/test-runner.mjs`:** the entry file from the spec, importing `@dobesv/luchta-workers` and `@dobesv/luchta-workers/test-runner`, with a commented example of one option.
- [ ] **Step 3: `examples/luchta-config.mts`:** add a `nodeTest` worker (`luchta-yarn-filter -- luchta-lazy-worker -- node <pnp flags> tools/test-runner.mjs`, depending on the install task, using the file's existing helpers for node options) and a task for packages that test with node:test, with `inputs` including the entry file and `outputs` for coverage. Leave the Playwright `test` tasks on the `yarn` worker. The example must still import only Node built-ins, and `npm run typecheck` covers it.
- [ ] **Step 4: Smoke:** `checkSubpathImports` also imports `@dobesv/luchta-workers/test-runner` and checks `createTestRunnerWorker` and `nodeTestRunner` are functions; the consumer type-check file defines a `TestRunner` of its own and passes it to `createTestRunnerWorker`.
- [ ] **Step 5:** `npm run typecheck`, `npm test`, `cargo build --workspace`, `npm run test:e2e`, `cargo xtask pack-workers`, `npm run smoke -- <tarball>`. Commit.

---

### Task 9: Documentation and changeset

**Files:**
- Modify: `README.md` (a "Test runner worker" section beside the workers package section), `AGENTS.md` ("TypeScript workers package")
- Create: `.changeset/test-runner-worker.md` (`luchta: minor`)

- [ ] **Step 1: README.** Cover: what it does and for whom; the entry file; the worker and task in the config, pointing at `examples/`; the worker's options table and the three environment variables; the node:test runner's options, how it reads the script, what it drops, and that a threshold flag fails; the strict child environment; that every command in the script must be covered and what to do about `tsc && node --test`; coverage output and declaring it as a task output; writing a `TestRunner` (the interface, `finish`, `slot`, the abort rule for `run`); limits (Unix only, one child per file, jest not yet included, Node versions the coverage flags need, taken from the Node docs).
- [ ] **Step 2: AGENTS.md.** Two bullets: the test runner keeps all state in the worker instance, and why (tests create several workers in a process; a resident worker must not carry one task's state into the next); children start only through the core's `runChild`, with an exact environment.
- [ ] **Step 3: Changeset,** written for users, single `#` header if any.
- [ ] **Step 4:** `npm run typecheck`. Commit.

---

### Task 10: Prove the application's switch locally (nothing is committed there)

The controller creates the throwaway worktree before dispatching and removes it afterwards; the implementer works only inside it.

- Controller, before: add a detached worktree of the application at the fixed commit. After: remove it, then confirm that the application's status and worktree list match the state recorded before.

**Files (in the throwaway worktree only):** the application's luchta workspace package and root config. **Report:** a gitignored file in this repository.

- [ ] **Step 1:** `cargo xtask pack-workers`; add the tarball to the application's luchta workspace as a `file:` dependency; `yarn install` once.
- [ ] **Step 2:** Rewrite the application's worker entry as `runWorkerMain(createTestRunnerWorker({runners: [...]}))` with three plug-ins written against the public API only: its node:test variant (custom `covers`/`files`, `classify` for integration files, `fileOptions` booting the shared datastores once, teardown in `shutdown`), its jest pool as a `TestRunner` (units call the pool; `finish` writes coverage and releases idle processes; `purge`/`shutdown` forward; the lease cap reads `ctx.scheduler.heldSubtaskWeight()`), and Storybook as a `TestRunner` (lazy runtime, closed in `finish`, `slot` from `createPackageSlots`). Options restore today's behaviour where the spec lists a change (`childEnv: 'worker'`, the fixed Node flags and suffix globs, coverage directory and exclusions, weights from the same environment variables, `onStage` for the timing records).
- [ ] **Step 3:** Delete the application files the package replaces. Keep copies of helpers the jest pool and Storybook still import. List both sets.
- [ ] **Step 4:** Run the workspace's type-check and its remaining tests, building only the workspace dependencies they need. Then run real test tasks through `luchta run test -p <package>` for: one package on plain node:test, one on jest, one mixing unit and integration jest files if the datastores can start in the sandbox, one Storybook package if a browser is available. Record commands, exit codes and counts. What cannot run in the sandbox is reported as not run, with the reason.
- [ ] **Step 5:** Write the report: outcome first; every place the public API was not enough and what was done about it (these are findings for this pull request, to be fixed in the package, not worked around in the application); every behaviour difference seen; file lists; notes for the real application pull request. Nothing is committed, pushed or left behind outside the worktree.

If the proof finds a seam that does not fit, fix the package (a new task with its own tests), repack, and re-run the affected steps.

## After the last task

1. Whole-branch review (most capable model), one fix wave.
2. Full pipeline from `AGENTS.md`: `cargo build --workspace`; `cargo fmt --all`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo nextest run --workspace` (the 28 `luchta-engine` `admitted::tests` need to run outside the sandbox); `cargo nextest run --workspace --stress-count=5`; `cargo xtask quality`; `CARGO_INSTALL_ROOT=$TMPDIR/install-root cargo xtask install`; `cargo xtask build-worker --target x86_64-unknown-linux-gnu`; then the package's `npm ci`, `typecheck`, `test`, `test:e2e`, `pack-workers`, `smoke`.
3. Independent review (`independent-review` skill), knowledge reconciliation, plan publication (needs the user's approval for this public repository; scrub private names first), squash onto the fetched `origin/main` hash, push, report the compare link. No pull request is created.

## Decisions and learnings

Written from the conversation, the branch's commits and work log, the review reports, and the proof against the application.

### Decisions

- **Split the worker into two pull requests.** This one has the core and the node:test runner; the jest pool follows with its own design. The developer chose this, so that the extension point is proven before the riskiest part moves.
- **A runner registry, not building blocks or a closed worker.** The agent's choice, approved with the design. Building blocks would leave every project to redo the orchestration, and a closed worker would leave the application maintaining a fork.
- **When the worker can't follow a script exactly, the task fails.** Command substitution, redirects, unusual `${...}` forms, unknown package-manager flags and commands after a bare assignment all leave the command uncovered. The agent decided this during review: a pass with no tests run is the design's first anti-goal. Some scripts that work in a shell need `covers`, `files` or a small rewrite.
- **References are followed every time they appear.** The plan said "once each", which would have skipped the second of `yarn unit a && yarn unit b`. The agent changed it.
- **`finish` is called exactly once for every plan, with no results when nothing ran.** A plan may already hold a resource when planning fails later. The agent's change to the design.
- **No spill file for long output lines.** They are cut, with a note of what was left out. The design kept a temporary file and deleted it, which left the message pointing at nothing.
- **Coverage data belongs to one plan.** The plan document kept it per output directory, which mixed the data of two tasks of one package.
- **The coverage directory must be inside the package.** It is deleted before each report. An earlier rule refused only directories that hold the package; outside reviewers pointed out that a sibling package could still be deleted.
- **A failing `todo` test is reported as skipped and doesn't fail the file,** because Node exits 0 for it.
- **What a test leaves running is killed when its process exits.** First done once the output had closed; reversed after both outside reviews, because a leftover process can hold the output open and make a passing file wait for its deadline.
- **A glob that matches nothing passes, as in Node.** The worker prints a line naming the command. The agent kept Node's behaviour.
- **npm `pre` and `post` scripts aren't run or checked.** This is documented. Both outside reviews objected.
- **Deferred:** jest, coverage thresholds, a fairness limit for heavy files waiting behind light ones, limiting log output a slow reader can't keep up with, coverage paths that survive a cache restore into another checkout, and a CI run on Node 22.14.

### Learnings

- Node 22.14 and Node 24 fill in the test reporter's events differently. Written against 24 only, the reporter dropped passing tests on 22.14 without an error. Array globs in `fs.globSync`'s `exclude` need 22.14, or 23.7 on the 23 line.
- Node's own answers to odd arguments are worth measuring. `node --test a.js missing.js` exits 0 and doesn't mention the missing file. A pattern with only braces, or with a one-character class such as `gone[x].js`, counts as a plain name, so it fails when nothing matches. Two suggested fixes from review would have made the worker differ from Node.
- Exit code 0 doesn't prove that a test file ran: `node --test --version a.test.js` prints a version. The worker needs a sign from the reporter.
- npm passes plain words on to a script without `--`. A nested `npm run` reads forwarded flags as its own.
- Node emits `close` for a child only when every process holding its pipes is gone, so cleanup that waits for it can wait forever.
- Cutting a string by length can split a surrogate pair. `JSON.stringify` writes the half as an escape, and `serde_json` then rejects the whole report.
- Yarn writes `.pnp.loader.mjs` only for projects with ES modules, so a PnP project may have `.pnp.cjs` alone.
- Two packages that take shared slots in different orders can deadlock. Slots are taken in one order for the whole worker.
