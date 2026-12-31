import { randomUUID } from 'node:crypto';
import path from 'node:path';
import { createFailureTest } from '../ctrf/createFailureTest.ts';
import { createPassedFileTest } from '../ctrf/createPassedFileTest.ts';
import { hasNoFailedTests } from '../ctrf/hasNoFailedTests.ts';
import { logFileFailure } from '../ctrf/logFileFailure.ts';
import {
  errorDetail,
  shutDownError,
  TestTaskError,
  toError,
} from '../errors.ts';
import type {
  ChildResult,
  FileResult,
  RunnerContext,
} from '../types.ts';
import { handleNodeTestLine, type NodeTestResults } from './handleNodeTestLine.ts';
import { nodeTestReporter } from './nodeTestReporter.ts';
import { pnpNodeOptions } from './pnpNodeOptions.ts';

/** What one test file's child gets on top of its command's settings. */
export interface FileOptions {
  /** Node options, after the command's. */
  nodeArgs?: readonly string[];
  env?: Readonly<Record<string, string>>;
  /** Replaces the runner's `fileTimeoutMs`. `Infinity` means no deadline. */
  timeoutMs?: number;
}

export interface NodeTestFile {
  file: string;
  cwd: string;
  /** The workspace root, which reported paths are relative to. */
  rootDir: string;
  nodeArgs: readonly string[];
  env: Readonly<Record<string, string>>;
  timeoutMs: number;
  /** Arguments that add a second reporter, after the result reporter's. */
  coverageArgs?: readonly string[];
  /** Asked for just before the file runs. */
  fileOptions(): FileOptions | undefined | Promise<FileOptions | undefined>;
}

// Matches only `{`: a class of everything but the characters before and after it.
const braceClass = '[^\u0001-z|-\uffff]';

// Node matches the file it is given as a glob, so `[id].test.js` would run
// `i.test.js` instead. A brace expands even inside a class, so none may be left.
const literalGlob = (file: string): string =>
  file.replace(/[*?[(]/g, '[$&]').replaceAll('{', braceClass);

/** `promise`, or a rejection as soon as `signal` aborts. */
const unlessAborted = async <Value>(
  promise: Value | Promise<Value>,
  signal: AbortSignal,
): Promise<Value> => {
  let abort = (): void => {};
  const aborted = new Promise<never>((_, reject) => {
    abort = () => reject(shutDownError());
  });
  signal.addEventListener('abort', abort, { once: true });
  if (signal.aborted) {
    abort();
  }
  try {
    return await Promise.race([aborted, promise]);
  } finally {
    signal.removeEventListener('abort', abort);
  }
};

const runFile = async (
  testFile: NodeTestFile,
  results: NodeTestResults,
  ctx: RunnerContext,
): Promise<ChildResult> => {
  const { file, cwd, rootDir } = testFile;
  const own = await unlessAborted(testFile.fileOptions(), ctx.signal);
  const env: Record<string, string> = { ...testFile.env, ...own?.env };
  const nodeOptions = pnpNodeOptions(env.NODE_OPTIONS, rootDir);
  if (nodeOptions !== undefined) {
    env.NODE_OPTIONS = nodeOptions;
  }
  const token = `${randomUUID()} `;
  const args = [
    ...testFile.nodeArgs,
    ...(own?.nodeArgs ?? []),
    '--test',
    `--test-reporter=${nodeTestReporter(token)}`,
    '--test-reporter-destination=stdout',
    ...(testFile.coverageArgs ?? []),
    literalGlob(file),
  ];
  const result = await ctx.runChild(process.execPath, args, {
    cwd,
    env,
    timeoutMs: own?.timeoutMs ?? testFile.timeoutMs,
    onStdoutLine: line =>
      handleNodeTestLine(line, { token, file, rootDir }, results),
  });
  // `--version`, for one, makes Node print something and exit with 0.
  return result.code === 0 && !results.ran
    ? {
        ...result,
        error: new TestTaskError(
          'Node exited with code 0 but did not run the file. Check the options of the command',
        ),
      }
    : result;
};

/** Runs one test file in a child of its own. Never rejects. */
export const runNodeTestFile = async (
  testFile: NodeTestFile,
  ctx: RunnerContext,
): Promise<FileResult> => {
  const { file, rootDir } = testFile;
  const started = performance.now();
  const results: NodeTestResults = { ran: false, tests: [], quoting: new Set() };
  const { tests, quoting } = results;
  let passed = false;
  try {
    const result = await runFile(testFile, results, ctx);
    passed = result.code === 0 && !result.error && hasNoFailedTests(tests);
    // Before a failure is added for the file, which says nothing more, and
    // without those that only repeat stderr, which was printed as it came.
    const unprinted = tests.filter(test => !quoting.has(test));
    logFileFailure(file, result, unprinted, ctx, rootDir);
    // `error` says why the child was killed or never started. No test does.
    if (!passed && (result.error || hasNoFailedTests(tests))) {
      tests.push(createFailureTest(file, result));
    }
    if (passed && tests.length === 0) {
      tests.push(createPassedFileTest(file));
    }
  } catch (cause) {
    ctx.stderr(`${path.relative(rootDir, file)}: ${errorDetail(cause)}`);
    const error = toError(cause);
    tests.push(createFailureTest(file, { code: 1, error, stderr: [] }));
  }
  return { file, passed, tests, durationMs: performance.now() - started };
};
