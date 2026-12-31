#!/usr/bin/env -S -u NODE_OPTIONS node
//
// Example luchta config for a Yarn Plug'n'Play TypeScript monorepo, with
// helpers to copy into your own.
//
// Luchta runs this file from the workspace root and reads the JSON it prints.
// Your copy must be executable (`chmod +x luchta-config.mts`), and needs a Node
// version that runs TypeScript directly: 22.18 or later, or 23.6 or later. The
// shebang clears NODE_OPTIONS because `yarn <script>` sets it to load Yarn's
// module hooks, which a config using only Node built-ins doesn't need and which
// can stop it from loading.
//
// To copy a section, take everything from its banner to the next one. Each has
// its own imports; anything it needs from another section is named under its
// banner. Only stdout is parsed, so debug with `console.error`.

// === Config types ===

/**
 * A dependency reference for a task. One of:
 * - `"^task"`    direct upstream packages' task
 * - `"^^task"`   transitive upstream packages' task
 * - `"task"`     same-package task
 * - `"pkg#task"` a specific package's task
 * - `"#task"`    a specific top-level task
 */
type DependsOn = string;

// --- Input / output pattern reference ---
//
// Prefixes (inputs only; outputs are always relative to the package):
//   path      relative to the package running the task; for a top-level
//             `#task`, relative to the workspace root
//   #path     relative to the workspace root
//   pkg#path  relative to a named package's directory
//   ^path     relative to each direct upstream package
//   ^^path    relative to each transitive upstream package
//   !path     exclusion; filters what every other pattern matched
//
// Glob syntax:
// - `*` matches zero or more characters within ONE directory level, `?` exactly
//   one character that is never `/`. Recursion is explicit: `src/*.ts` matches
//   `src/a.ts` but not `src/deep/a.ts`.
// - `**` matches zero or more directories, as a leading `**/`, a trailing
//   `/**`, a middle `/**/`, or the whole pattern. `**/*.ts` also matches `a.ts`
//   at the top level. `dist/**` matches everything under `dist/`. Anywhere else
//   (`src/**.ts`), `**` behaves like a plain `*`.
// - Patterns are anchored at their base directory, so `*.ts` is top-level only.
// - `{a,b}` alternatives are separated by commas. Don't nest braces.
// - An empty alternative is dropped: `foo{.ts,}` never matches plain `foo`. To
//   match both, list two patterns: `['foo', 'foo.ts']`.
// - `[abc]` and `[!abc]` are character classes. An unclosed `[` or `{` is an
//   error.
// - `\` escapes a special character: `src/\*.ts` matches a file literally named
//   `*.ts`, and `\!keep.txt` one named `!keep.txt`.
// - Matching is case-sensitive, and `*` matches dotfiles.
// - Don't start a pattern with `./` or end it with `/`: neither is stripped, so
//   such a glob matches nothing.
//
// Exclusions remove files instead of adding them:
//   inputs: ['src/**', '!src/**/*.test.ts']
// - They always win and their order doesn't matter, unlike in .gitignore.
// - One exclusion filters the files from every base directory (this package,
//   the `#` root and each `^`/`^^` upstream), matched relative to each.
// - They take no prefix: in `!pkg#src/**` the `pkg#` is just pattern text.
// - They also drop files listed by exact path.
// - An exclusion on its own selects nothing.
//
// Exact paths and globs differ: a pattern with none of `* ? [ {` is looked up
// directly (except after `^` or `^^`, where it is still a glob). If the file is
// missing, that is recorded, so creating it later reruns the task.
//
// Input globs only match files that git tracks, or that are untracked but not
// ignored, so `dist/**` as an input normally matches nothing. List an ignored
// file by its exact path to use it as an input. Output patterns are matched
// against the files on disk, which is how an ignored `dist/` gets cached.
//
// Changing a task's patterns invalidates its cached results, even when they
// match the same files.

/**
 * How a task gets one environment variable. Set at most one of `value` and
 * `default`; with neither, the variable is inherited from luchta's environment.
 *
 * Tasks only see variables declared here, plus a built-in list of basics such as
 * PATH, HOME and CI. Declare everything else a task reads.
 */
interface EnvSpec {
  /** Always use this value. */
  value?: string;
  /** Use this value when the variable is unset. An empty string counts as set. */
  default?: string;
  /** Whether a changed value invalidates cached results. Defaults to true. */
  input?: boolean;
}

interface CacheConfig {
  /** Change this to discard existing cached results. */
  nonce?: string;
}

interface TaskDefinition {
  /** Shown when listing tasks. */
  description?: string;

  /** Tasks that must finish before this one runs. */
  dependsOn?: DependsOn[];

  /**
   * Name of the worker (from `workers`) that runs this task. A task with
   * neither a worker nor a command runs nothing, and only groups others.
   */
  worker?: string;

  /**
   * What the worker should run; needs a `worker`. Its meaning depends on the
   * worker: a shell command for luchta-bash-worker, a package.json script and
   * its arguments for luchta-yarn-worker. Defaults to the task name.
   */
  command?: string;

  /** Files that affect the result; see the pattern reference above. */
  inputs?: string[];

  /** Files the task produces, relative to the package; see above. */
  outputs?: string[];

  /** Set to at least `{}` to skip the task when nothing it uses has changed. */
  cache?: CacheConfig;

  /**
   * Files such as a linter's own cache that make the task faster but never
   * affect its result. Same syntax as `outputs`; needs `cache`.
   */
  cacheFiles?: string[];

  /**
   * Dependencies whose resolved versions (for external packages) or built-in
   * `package.json` fields and external closures (for workspace packages) affect
   * the result, as globs on their names. A plain pattern selects from the
   * package's own direct dependencies (`dependencies`, `devDependencies`,
   * `optionalDependencies`, and workspace-bound `peerDependencies`); `pkg#`
   * selects what `pkg` declares, not `pkg` itself; `#` selects what the
   * project root declares. `^` and `^^` select what direct or transitive
   * upstream packages declare. Matched packages bring their full transitive
   * closures. The default selects all of this package's own dependencies;
   * setting this replaces that default. Use `[]` or an external-only filter to
   * opt out of workspace tracking.
   */
  dependencies?: string[];

  /** .tool-versions entries whose changes select this task under --since. */
  tools?: string[];

  /** Share of `concurrency.maxWeight` used while running. Defaults to 1. */
  weight?: number;

  /** Environment variables; these override the worker's and the global ones. */
  env?: Record<string, EnvSpec>;
}

interface WorkerDefinition {
  /** Shell command that starts the worker, from the workspace root. */
  command: string;
  /** Dependencies added to every task that uses this worker. */
  dependsOn?: DependsOn[];
  /** Cache settings for every task that uses this worker. */
  cache?: CacheConfig;
  /** Environment variables for every task that uses this worker. */
  env?: Record<string, EnvSpec>;
}

interface LuchtaConfig {
  /**
   * Tasks by name: `build` applies to every package, `pkg#build` to one package
   * (replacing `build` there), and `#build` runs once at the workspace root.
   */
  tasks?: Record<string, TaskDefinition>;
  /** Long-lived worker processes, by name. A string is just the command. */
  workers?: Record<string, string | WorkerDefinition>;
  concurrency?: {
    /** Total task weight that may run at once. Defaults to the CPU count. */
    maxWeight: number;
  };
  /** Environment variables for every task. */
  env?: Record<string, EnvSpec>;
  /** Cache settings for every task. */
  cache?: CacheConfig;
}

// === propagateEnv: pass environment variables and .env values to tasks ===
// Uses the `EnvSpec` type from "Config types".

import { existsSync } from 'node:fs';
import { loadEnvFile } from 'node:process';

// Variables that are already set keep their values.
if (existsSync('.env')) {
  loadEnvFile('.env');
}

/**
 * Declare environment variables for a task or worker, using the values loaded
 * from .env above as defaults. A variable set in the real environment still
 * wins, and one that is set in neither place stays unset.
 *
 * - inputs: a changed value invalidates cached results.
 * - configOnly: a changed value doesn't. Use this for settings that can't
 *   affect the result, such as cache locations.
 *
 * Use the result as a whole `env`, or spread it into one:
 * `env: { ...propagateEnv({ inputs: ['API_URL'] }), NODE_ENV: { value: 'test' } }`.
 */
const propagateEnv = ({
  inputs = [],
  configOnly = [],
}: {
  inputs?: string[];
  configOnly?: string[];
}): Record<string, EnvSpec> => {
  const declare = (names: string[], input: boolean): [string, EnvSpec][] =>
    names.map(name => [name, { default: process.env[name], input }]);

  return Object.fromEntries([
    ...declare(inputs, true),
    ...declare(configOnly, false),
  ]);
};

// === findFiles: look up files by name while building the config ===

import { execFileSync } from 'node:child_process';

/**
 * Paths, relative to the workspace root, of every file named `basename` that git
 * tracks or would offer to add. Ignored directories such as node_modules/ and
 * dist/ are left out, and new files are found before they are committed. A
 * tracked file you have deleted is still listed until the deletion is staged.
 */
const findFiles = (basename: string): string[] =>
  execFileSync(
    'git',
    ['ls-files', '-z', '--cached', '--others', '--exclude-standard'],
    { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 },
  )
    .split('\0')
    .filter(file => file === basename || file.endsWith(`/${basename}`))
    // Git lists untracked files first; sort so that adding one to the index
    // doesn't reorder the config.
    .sort();

// === workerCommand: start a worker written in TypeScript ===

import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

/**
 * Node options that let a script import dependencies installed by Yarn
 * Plug'n'Play. `yarn node` would add them too, but starting Yarn for each worker
 * slows down every build.
 *
 * Yarn only writes .pnp.loader.mjs for projects that use ES modules. If yours
 * doesn't have that file, remove the last two options.
 */
const pnpNodeOptions = (): string[] => [
  '--require',
  join(process.cwd(), '.pnp.cjs'),
  '--experimental-loader',
  pathToFileURL(join(process.cwd(), '.pnp.loader.mjs')).href,
];

/**
 * Build the command for a worker that runs on Node, such as one written with
 * `@dobesv/luchta-workers`. The worker starts when the first task needs it, and
 * can be limited to some packages and restarted when its source changes.
 *
 * If you use Yarn's node_modules linker, or another package manager, remove
 * `...pnpNodeOptions()` below.
 */
const workerCommand = ({
  script,
  dependency,
  hasScript,
  fileExistsFilter,
  resolveScript,
  watch = [],
  nodeOptions = [],
  exposeGc = true,
}: {
  /** The worker's entry file, relative to the workspace root. */
  script: string;
  /** Skip packages without this in `dependencies` or `devDependencies`. */
  dependency?: string;
  /**
   * Skip packages without this package.json script. `true` means the script
   * with the same name as the task, and has no effect along with `dependency`:
   * name the script instead.
   */
  hasScript?: string | true;
  /** Skip packages with no file matching this glob. */
  fileExistsFilter?: string;
  /**
   * A second worker, relative to the workspace root, that only answers luchta's
   * `resolveTask` messages, for example to compute a task's inputs from a config
   * file. Without it every task is accepted as configured, because
   * luchta-lazy-worker answers for the main worker, whose own `resolveTask` is
   * never called. It runs on plain Node before any task does, so it can't import
   * installed packages or build output.
   */
  resolveScript?: string;
  /**
   * Restart the worker when files matching these globs change, for use with
   * watch mode. Relative to the workspace root. Ignored in CI.
   */
  watch?: string[];
  /** Extra options for `node`. */
  nodeOptions?: string[];
  /**
   * Pass --expose-gc, which lets a worker built on `@dobesv/luchta-workers` free
   * memory when it is idle.
   */
  exposeGc?: boolean;
}): string => {
  // Luchta runs the command with `sh -c`, so quote anything that may hold
  // spaces or globs.
  const quote = (text: string): string => `'${text.replaceAll("'", `'\\''`)}'`;
  const fromRoot = (file: string): string => join(process.cwd(), file);

  // Each stage wraps the ones after it.
  const stages: string[][] = [];

  if (dependency || hasScript) {
    stages.push([
      'luchta-yarn-filter',
      ...(dependency ? ['--dependency', quote(dependency)] : []),
      ...(typeof hasScript === 'string' ? ['--script', quote(hasScript)] : []),
    ]);
  }

  if (fileExistsFilter) {
    stages.push(['luchta-file-exists-filter', quote(fileExistsFilter)]);
  }

  if (resolveScript) {
    stages.push([
      'luchta-extra-resolve-worker',
      // Workers inherit luchta's environment. Under `yarn <script>` that has a
      // NODE_OPTIONS that loads Yarn's module hooks, which can stop a plain
      // Node script from starting.
      'env -u NODE_OPTIONS node',
      quote(fromRoot(resolveScript)),
    ]);
  }

  stages.push(['luchta-lazy-worker']);

  if (watch.length > 0 && !process.env.CI) {
    stages.push([
      'luchta-worker-watcher',
      ...watch.flatMap(glob => ['--watch', quote(glob)]),
    ]);
  }

  stages.push([
    'node',
    ...(exposeGc ? ['--expose-gc'] : []),
    ...[...nodeOptions, ...pnpNodeOptions(), fromRoot(script)].map(quote),
  ]);

  return stages.map(stage => stage.join(' ')).join(' -- ');
};

// === Automatic #yarn-install dependency ===
// Uses the `TaskDefinition` type from "Config types", and expects your tasks to
// include `#yarn-install`.

/**
 * Make every task on the `yarn` worker wait for `#yarn-install`, so that no task
 * can be missed. Call it once all tasks are defined.
 *
 * The worker's own `dependsOn` would do the same, unless `#yarn-install` itself
 * runs on that worker: it would then depend on itself.
 */
const addYarnInstallDependency = (
  tasks: Record<string, TaskDefinition>,
): void => {
  for (const [name, task] of Object.entries(tasks)) {
    if (
      name !== '#yarn-install' &&
      task.worker === 'yarn' &&
      !task.dependsOn?.includes('#yarn-install')
    ) {
      // A new array, because tasks may share one.
      task.dependsOn = [...(task.dependsOn ?? []), '#yarn-install'];
    }
  }
};

// === #check-luchta-version: require the pinned luchta version ===
// Uses the `TaskDefinition` type from "Config types", and needs a `bash` worker
// that runs luchta-bash-worker.

/**
 * Fails unless .tool-versions has a line that is exactly `luchta <version>` for
 * the version that is running. Make it a dependency of tasks whose results depend
 * on tools built into luchta's own workers, such as its TypeScript compiler,
 * formatter and linter. Other tasks still run on a different version.
 *
 * Luchta sets LUCHTA_VERSION when it runs this config. There is no `cache`, so
 * that an earlier success can't hide a mismatch.
 */
const checkLuchtaVersion: TaskDefinition = {
  description: 'Require the luchta version pinned in .tool-versions.',
  worker: 'bash',
  command: 'grep -Fx -- "luchta $LUCHTA_VERSION" .tool-versions',
  env: { LUCHTA_VERSION: { value: process.env.LUCHTA_VERSION } },
};

// === The assembled config ===
// Uses everything above.

import { readFileSync } from 'node:fs';
import { dirname } from 'node:path';

// Where Corepack and Yarn keep their downloads can't affect a task's result.
const yarnEnv = propagateEnv({
  configOnly: ['COREPACK_HOME', 'YARN_GLOBAL_FOLDER'],
});

const workers: Record<string, WorkerDefinition> = {
  // Runs package.json scripts, and skips packages that don't have the script.
  yarn: { command: 'luchta-yarn-worker', env: yarnEnv },
  // Runs shell commands.
  bash: { command: 'luchta-bash-worker', env: yarnEnv },
  // Runs luchta's built-in TypeScript compiler in packages that have a script
  // named after the task. The script itself isn't used.
  tsc: { command: 'luchta-yarn-filter -- luchta-tsc-worker' },
  // A worker of your own, which stays running between tasks. It is named `.mts`
  // because Node warns about a `.ts` ES module without `"type": "module"`.
  'my-worker': {
    command: workerCommand({
      script: 'tools/my-worker/main.mts',
      hasScript: true,
      watch: ['.pnp.*', 'tools/my-worker/**/*.mts'],
    }),
    // The worker imports installed packages, so it can't start before this.
    dependsOn: ['#yarn-install'],
  },
  // Generates TypeScript from the GraphQL queries in packages that have any.
  'graphql-codegen': {
    command: workerCommand({
      script: 'tools/graphql-codegen/main.mts',
      dependency: 'graphql',
      fileExistsFilter: 'src/**/*.graphql',
      // Reads the package's codegen.json to find the schema it uses, and reports
      // the task's inputs, so that changing the schema reruns the task.
      resolveScript: 'tools/graphql-codegen/resolve.mts',
      // A large schema can need more memory than Node allows by default.
      nodeOptions: ['--max-old-space-size=4096'],
    }),
    dependsOn: ['#yarn-install'],
  },
  // Runs `node --test` scripts file by file, in packages that have a script
  // named after the task. Its entry file is test-runner.mjs, next to this
  // example.
  nodeTest: {
    command: workerCommand({
      script: 'tools/test-runner.mjs',
      hasScript: true,
      watch: ['.pnp.*', 'tools/test-runner.mjs'],
    }),
    dependsOn: ['#yarn-install'],
  },
};

const testTask: TaskDefinition = {
  description: "Run a package's tests.",
  worker: 'yarn',
  dependsOn: ['build', '^build'],
  // The yarn worker adds package.json to the inputs itself.
  inputs: ['src/**', '*.config.*', 'tsconfig.json'],
  cache: {},
  env: propagateEnv({
    inputs: ['TEST_DATABASE_URL'],
    configOnly: ['TEST_CONCURRENCY'],
  }),
};

const tasks: Record<string, TaskDefinition> = {
  '#yarn-install': {
    description: 'Install dependencies.',
    worker: 'bash',
    command: 'yarn install',
    // No `cache`: a cached success, perhaps from another machine, doesn't mean
    // that the packages are installed here.
  },

  '#check-luchta-version': checkLuchtaVersion,

  codegen: {
    description: "Generate types for a package's GraphQL queries.",
    worker: 'graphql-codegen',
    // The worker's resolveScript works out the inputs.
    outputs: ['src/generated/**'],
    cache: {},
  },

  'build:types': {
    description: 'Type-check a package and emit its declarations.',
    worker: 'tsc',
    dependsOn: [
      '#yarn-install',
      '#check-luchta-version',
      'codegen',
      '^build:types',
    ],
    tools: ['luchta'],
    // The worker works out the inputs and outputs from tsconfig.json.
    cache: {},
  },

  build: {
    description: 'Build a package.',
    worker: 'yarn',
    dependsOn: ['build:types', '^build'],
    inputs: ['src/**', '!src/**/*.test.ts', 'tsconfig.json'],
    // This example assumes that tsc emits declarations to dist/types.
    outputs: ['dist/**', '!dist/types/**'],
    cache: {},
  },

  test: testTask,

  'test:node': {
    description: "Run a package's node:test tests.",
    worker: 'nodeTest',
    dependsOn: ['build', '^build'],
    // `node --test` finds tests anywhere in the package. If yours are in other
    // directories than these, or import from them, add those.
    inputs: [
      'package.json',
      '*.{js,cjs,mjs,ts,cts,mts}',
      'src/**',
      'test/**',
      '*.config.*',
      'tsconfig.json',
      // The worker's entry file, since changing it can change the result.
      '#tools/test-runner.mjs',
    ],
    // The package's own dependencies, which are the default, and the runner that
    // the root package.json installs.
    dependencies: ['**/*', '#@dobesv/luchta-workers'],
    // Only written when COVERAGE is set, or when the script has
    // --experimental-test-coverage.
    outputs: ['coverage/node-test/**'],
    cache: {},
    env: propagateEnv({ inputs: ['COVERAGE'] }),
  },

  lint: {
    description: 'Lint a package.',
    worker: 'my-worker',
    // Includes the worker's source, since changing it can change the result.
    inputs: ['src/**', '#tools/my-worker/**'],
    cache: {},
  },
};

// Browser tests use more CPU and memory, so run fewer of them at once. A
// `pkg#test` task replaces `test` for that package and inherits nothing from it,
// hence the spread.
for (const file of findFiles('playwright.config.ts')) {
  const manifest = join(dirname(file), 'package.json');
  // Skip a config that isn't at the top of a package, or whose package has been
  // deleted but is still listed by git.
  if (!existsSync(manifest)) {
    continue;
  }
  const { name } = JSON.parse(readFileSync(manifest, 'utf8')) as {
    name: string;
  };
  tasks[`${name}#test`] = { ...testTask, weight: 4 };
}

addYarnInstallDependency(tasks);

const config: LuchtaConfig = { workers, tasks };

console.log(JSON.stringify(config, null, 2));
