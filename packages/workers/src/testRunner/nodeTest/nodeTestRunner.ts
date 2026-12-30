import path from 'node:path';
import { findRepoRoot } from '../../sarif/findRepoRoot.ts';
import { TestTaskError } from '../errors.ts';
import type {
  FileResult,
  PackagePlan,
  RunnerContext,
  ScriptCommand,
  TestRunner,
  TestTask,
  TestUnit,
} from '../types.ts';
import {
  createCoverageReport,
  type CoverageReport,
} from './coverage/createCoverageReport.ts';
import { withNodeCoverage } from './coverage/withNodeCoverage.ts';
import { absoluteFiles, discoverFiles } from './discoverFiles.ts';
import {
  parseNodeTestCommand,
  runsNodeTest,
  wholeRunOption,
  type NodeTestCommand,
} from './nodeTestCommand.ts';
import { optionWords } from './pnpNodeOptions.ts';
import { requireGlobExclude } from './requireGlobExclude.ts';
import {
  runNodeTestFile,
  type FileOptions,
  type NodeTestFile,
} from './runNodeTestFile.ts';

/** The coverage report of a package, `coverage-final.json` in istanbul's form. */
export interface NodeTestCoverageOptions {
  /**
   * Whether to collect it. Defaults to when a covered command has
   * `--experimental-test-coverage`, or a covered command's `COVERAGE` is set
   * and not `0` or `false`. A command's `COVERAGE` is its own assignment, else
   * the task's.
   */
  enabled?(task: TestTask): boolean;
  /** Globs of the files to report. Defaults to the command's. */
  include?: readonly string[];
  /** Globs of the files to leave out. Defaults to the command's. */
  exclude?: readonly string[];
  /**
   * Where to write the report, relative to the package and inside it. It is
   * cleared first. Defaults to `coverage/node-test`.
   */
  directory?: string;
}

export interface NodeTestRunnerOptions {
  /** Defaults to `node-test`. Also the kind of a unit `classify` gives none. */
  name?: string;
  /**
   * Which commands to run. Defaults to `node` or `yarn node` with `--test`, no
   * `unsupportedSyntax` and no option that needs all files in one run;
   * `isNodeTest` is that check's answer. A command with unsupported syntax needs
   * `files` and `nodeArgs` too.
   */
  covers?(command: ScriptCommand, task: TestTask, isNodeTest: boolean): boolean;
  /**
   * The test files, absolute or relative to the package. Defaults to what the
   * command's arguments match or, when it has none, to what `node --test` finds.
   */
  files?(command: ScriptCommand, task: TestTask): string[] | Promise<string[]>;
  /** Globs the default `files` leaves out, besides every `node_modules`. */
  exclude?: readonly string[];
  /** Node options for every child, in place of the command's own. */
  nodeArgs?:
    | readonly string[]
    | ((command: ScriptCommand, task: TestTask) => readonly string[]);
  /**
   * How to schedule a file, asked when its package is planned. `command` is the
   * one of `task.commands` that the file came from.
   */
  classify?(
    file: string,
    task: TestTask,
    command: ScriptCommand,
  ): { kind?: string; weight?: number; subtaskWeight?: number } | undefined;
  /**
   * What to add for a file, asked just before it runs. `unit` has the kind the
   * file was scheduled as, and the one of `task.commands` that it came from.
   */
  fileOptions?(
    file: string,
    task: TestTask,
    unit: { kind: string; command: ScriptCommand },
  ): FileOptions | undefined | Promise<FileOptions | undefined>;
  /** The weight of a unit `classify` gives none. Defaults to 1. */
  weight?: number;
  /**
   * How long a file may run before it is killed. Defaults to 10 minutes;
   * `Infinity` means no deadline.
   */
  fileTimeoutMs?: number;
  /**
   * What a child inherits: the task's environment alone (the default), or that
   * on top of the worker's own.
   */
  childEnv?: 'task' | 'worker';
  coverage?: NodeTestCoverageOptions;
}

// Turning on transforming turns on stripping, but turning it off changes nothing.
const typesOption =
  /^--((no-)?(experimental-)?strip|(experimental-)?transform)-types$/;

/** Whether Node started with `nodeArgs`, the last one winning, runs TypeScript files. */
const runsTypeScript = (nodeArgs: readonly string[]): boolean => {
  const option = nodeArgs.filter(arg => typesOption.test(arg)).at(-1);
  return option === undefined
    ? Boolean(process.features.typescript)
    : !option.startsWith('--no-');
};

const coverageRequested = (
  task: TestTask,
  commands: readonly ScriptCommand[],
  parsed: readonly NodeTestCommand[],
): boolean =>
  parsed.some(({ coverage }) => coverage.enabled) ||
  commands.some(({ assignments }) => {
    const value = assignments.COVERAGE ?? task.target.env.COVERAGE ?? '';
    return !['', '0', 'false'].includes(value);
  });

const workerEnv = (): Record<string, string> =>
  Object.fromEntries(
    Object.entries(process.env).flatMap(([name, value]) =>
      value === undefined ? [] : [[name, value]],
    ),
  );

/**
 * Runs the files of `node --test` commands, each in a child of its own. Throws
 * on a Node release older than 22.14.0, or 23.7.0 for Node 23.
 */
export const nodeTestRunner = (
  options: NodeTestRunnerOptions = {},
): TestRunner => {
  requireGlobExclude(process.versions.node);
  const {
    name = 'node-test',
    exclude = [],
    weight = 1,
    // Well clear of a slow file. It is the backstop for a hang that
    // `--test-timeout` can't see, such as a module-level await that never
    // settles, before any test is registered.
    fileTimeoutMs = 600_000,
    coverage = {},
  } = options;

  const nodeTestFiles = async (
    command: ScriptCommand,
    task: TestTask,
    patterns: readonly string[],
    nodeArgs: readonly string[],
    env: Readonly<Record<string, string>>,
  ): Promise<string[]> => {
    const { cwd } = task.target;
    if (options.files) {
      return absoluteFiles(await options.files(command, task), cwd);
    }
    return discoverFiles(patterns, {
      cwd,
      exclude: ['**/node_modules/**', ...exclude],
      typescript: runsTypeScript([
        ...optionWords(env.NODE_OPTIONS ?? ''),
        ...nodeArgs,
      ]),
    });
  };

  /** Runs a file, adding its coverage to `report` when there is one. */
  const runUnit = (
    testFile: NodeTestFile,
    parsed: NodeTestCommand,
    report: CoverageReport | undefined,
    ctx: RunnerContext,
  ): Promise<FileResult> =>
    report === undefined
      ? runNodeTestFile(testFile, ctx)
      : withNodeCoverage(
          {
            cwd: testFile.cwd,
            include: coverage.include ?? parsed.coverage.include,
            exclude: coverage.exclude ?? parsed.coverage.exclude,
          },
          ctx,
          coverageArgs =>
            runNodeTestFile({ ...testFile, coverageArgs }, ctx),
          data => report.record(data),
        );

  const commandUnits = async (
    command: ScriptCommand,
    parsed: NodeTestCommand,
    task: TestTask,
    rootDir: string,
    report: CoverageReport | undefined,
  ): Promise<TestUnit[]> => {
    const { thresholds } = parsed.coverage;
    if (thresholds.length > 0) {
      throw new Error(
        `Coverage thresholds are not supported: ${thresholds.join(' ')} in "${command.text}"`,
      );
    }
    const { text, unsupportedSyntax } = command;
    if (unsupportedSyntax !== undefined && !(options.files && options.nodeArgs)) {
      throw new TestTaskError(
        `Can't tell the files and the Node options of "${text}", because of its "${unsupportedSyntax}". Set the runner's \`files\` and \`nodeArgs\``,
      );
    }
    const nodeArgs =
      typeof options.nodeArgs === 'function'
        ? options.nodeArgs(command, task)
        : (options.nodeArgs ?? parsed.nodeArgs);
    const { cwd } = task.target;
    const env = {
      ...(options.childEnv === 'worker' ? workerEnv() : {}),
      ...task.target.env,
      ...command.assignments,
    };
    const files = await nodeTestFiles(
      command,
      task,
      parsed.patterns,
      nodeArgs,
      env,
    );
    return files.map(file => {
      const own = options.classify?.(file, task, command);
      const kind = own?.kind ?? name;
      return {
        file,
        kind,
        weight: own?.weight ?? weight,
        subtaskWeight: own?.subtaskWeight,
        run: ctx =>
          runUnit(
            {
              file,
              cwd,
              rootDir,
              nodeArgs,
              env,
              timeoutMs: fileTimeoutMs,
              fileOptions: () =>
                options.fileOptions?.(file, task, { kind, command }),
            },
            parsed,
            report,
            ctx,
          ),
      };
    });
  };

  return {
    name,
    async plan(task, ctx): Promise<PackagePlan | undefined> {
      const commands = task.commands.filter(command => {
        const isNodeTest = runsNodeTest(command);
        return options.covers
          ? options.covers(command, task, isNodeTest)
          : isNodeTest;
      });
      for (const command of task.commands) {
        const option = wholeRunOption(command);
        if (option !== undefined && !commands.includes(command)) {
          ctx.stderr(
            `${name}: can't run the files of "${command.text}" one by one, because of its "${option}"`,
          );
        }
      }
      if (commands.length === 0) {
        return undefined;
      }
      const { cwd } = task.target;
      const rootDir = findRepoRoot(cwd);
      const parsed = commands.map(parseNodeTestCommand);
      const collect = coverage.enabled
        ? coverage.enabled(task)
        : coverageRequested(task, commands, parsed);
      // The plan's own, so another run of this package never adds to it.
      const report = collect
        ? createCoverageReport(
            path.resolve(cwd, coverage.directory ?? 'coverage/node-test'),
            cwd,
          )
        : undefined;
      const units: TestUnit[] = [];
      const unmatched: ScriptCommand[] = [];
      for (const [index, command] of commands.entries()) {
        const own = await commandUnits(
          command,
          parsed[index]!,
          task,
          rootDir,
          report,
        );
        units.push(...own);
        if (own.length === 0) {
          unmatched.push(command);
        }
      }
      // The worker says it for a plan without any.
      if (units.length > 0) {
        for (const { text } of unmatched) {
          ctx.stderr(`${name}: no test files matched "${text}"`);
        }
      }
      if (report === undefined) {
        return { commands, units };
      }
      const warn = (message: string): void => ctx.stderr(message);
      return {
        commands,
        units,
        finish: () => report.write(warn),
      };
    },
  };
};
