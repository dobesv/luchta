import type { ScriptCommand } from '../types.ts';

export interface NodeTestCommand {
  /** The Node options to give every child. */
  nodeArgs: string[];
  /** The test files or globs, as written. */
  patterns: string[];
  coverage: {
    enabled: boolean;
    include: string[];
    exclude: string[];
    /** The threshold options, each as `--option=value`. */
    thresholds: string[];
  };
}

// Node's options that take a value, which may be the next word. Options whose
// value is optional, such as `--inspect`, only take it after `=`.
const valueOptions: ReadonlySet<string> = new Set([
  '-C',
  '-e',
  '-r',
  '--allow-fs-read',
  '--allow-fs-write',
  '--build-snapshot-config',
  '--conditions',
  '--cpu-prof-dir',
  '--cpu-prof-interval',
  '--cpu-prof-name',
  '--debug-port',
  '--diagnostic-dir',
  '--disable-proto',
  '--disable-warning',
  '--dns-result-order',
  '--env-file',
  '--env-file-if-exists',
  '--es-module-specifier-resolution',
  '--eval',
  '--experimental-config-file',
  '--experimental-default-type',
  '--experimental-loader',
  '--experimental-package-map',
  '--experimental-sea-config',
  '--experimental-specifier-resolution',
  '--experimental-test-isolation',
  '--experimental-test-tag-filter',
  '--heap-prof-dir',
  '--heap-prof-interval',
  '--heap-prof-name',
  '--heapsnapshot-near-heap-limit',
  '--heapsnapshot-signal',
  '--icu-data-dir',
  '--import',
  '--input-type',
  '--inspect-port',
  '--inspect-publish-uid',
  '--loader',
  '--localstorage-file',
  '--max-http-header-size',
  '--max-old-space-size-percentage',
  '--network-family-autoselection-attempt-timeout',
  '--openssl-config',
  '--redirect-warnings',
  '--report-dir',
  '--report-directory',
  '--report-filename',
  '--report-signal',
  '--require',
  '--run',
  '--secure-heap',
  '--secure-heap-min',
  '--security-revert',
  '--snapshot-blob',
  '--stack-trace-limit',
  '--test-concurrency',
  '--test-coverage-branches',
  '--test-coverage-exclude',
  '--test-coverage-functions',
  '--test-coverage-include',
  '--test-coverage-lines',
  '--test-global-setup',
  '--test-isolation',
  '--test-name-pattern',
  '--test-random-seed',
  '--test-reporter',
  '--test-reporter-destination',
  '--test-rerun-failures',
  '--test-shard',
  '--test-skip-pattern',
  '--test-timeout',
  '--title',
  '--tls-cipher-list',
  '--tls-keylog',
  '--trace-event-categories',
  '--trace-event-file-pattern',
  '--trace-require-module',
  '--unhandled-rejections',
  '--use-largepages',
  '--v8-pool-size',
  '--watch-kill-signal',
  '--watch-path',
]);

// The worker picks the files, schedules them and reads their results itself.
const ownedOption =
  /^--(test|test-reporter(-destination)?|test-concurrency|test-shard|watch(-.*)?)$/;

const thresholdOption = /^--test-coverage-(lines|branches|functions)$/;

type Argument =
  | { positional: string }
  | {
      name: string;
      value: string;
      /** The option as written, in one word or two. */
      words: string[];
    };

/** The command's words, from `node` on when Yarn is what starts it. */
const nodeWords = ({ words }: ScriptCommand): readonly string[] =>
  words[0] === 'yarn' && words[1] === 'node' ? words.slice(1) : words;

/** Splits a command's words after the program into options and the rest. */
const readArguments = (command: ScriptCommand): Argument[] => {
  const words = nodeWords(command).slice(1);
  const end = words.indexOf('--');
  const read: Argument[] = [];
  const options = end === -1 ? words : words.slice(0, end);
  for (let index = 0; index < options.length; index += 1) {
    const word = options[index]!;
    const equals = word.indexOf('=');
    if (!word.startsWith('-')) {
      read.push({ positional: word });
    } else if (equals !== -1) {
      const value = word.slice(equals + 1);
      read.push({ name: word.slice(0, equals), value, words: [word] });
    } else if (valueOptions.has(word) && index + 1 < options.length) {
      index += 1;
      const value = options[index]!;
      read.push({ name: word, value, words: [word, value] });
    } else {
      read.push({ name: word, value: '', words: [word] });
    }
  }
  const rest = end === -1 ? [] : words.slice(end + 1);
  return [...read, ...rest.map(positional => ({ positional }))];
};

// These run something else, or make Node refuse `--test`.
const otherProgram = /^(--run|-e|--eval|-p|--print|-pe)$/;

// After the first positional word `--test` would be an argument of the script
// that word names.
const startsNodeTest = (command: ScriptCommand): boolean => {
  if (
    command.unsupportedSyntax !== undefined ||
    nodeWords(command)[0] !== 'node'
  ) {
    return false;
  }
  let test = false;
  for (const argument of readArguments(command)) {
    if ('positional' in argument) {
      break;
    }
    if (otherProgram.test(argument.name)) {
      return false;
    }
    test ||= argument.name === '--test';
  }
  return test;
};

/**
 * The option, as written, that makes a `node --test` command depend on all its
 * files running together, if it has one. Each file has a run of its own here,
 * so it would mean something else.
 */
export const wholeRunOption = (command: ScriptCommand): string | undefined => {
  if (!startsNodeTest(command)) {
    return undefined;
  }
  for (const argument of readArguments(command)) {
    if (
      'name' in argument &&
      (/^--test-(rerun-failures|global-setup)$/.test(argument.name) ||
        (/^--(experimental-)?test-isolation$/.test(argument.name) &&
          argument.value === 'none'))
    ) {
      return argument.words.join(' ');
    }
  }
  return undefined;
};

/**
 * Whether a command runs Node's test runner, on files its words tell, and those
 * can run one by one.
 */
export const runsNodeTest = (command: ScriptCommand): boolean =>
  startsNodeTest(command) && wholeRunOption(command) === undefined;

/** Reads a `node --test` command: everything after `node` or `yarn node`. */
export const parseNodeTestCommand = (
  command: ScriptCommand,
): NodeTestCommand => {
  const parsed: NodeTestCommand = {
    nodeArgs: [],
    patterns: [],
    coverage: { enabled: false, include: [], exclude: [], thresholds: [] },
  };
  const { nodeArgs, patterns, coverage } = parsed;
  for (const argument of readArguments(command)) {
    if ('positional' in argument) {
      patterns.push(argument.positional);
      continue;
    }
    const { name, value } = argument;
    if (name === '--experimental-test-coverage') {
      coverage.enabled = true;
    } else if (name === '--test-coverage-include') {
      coverage.include.push(value);
    } else if (name === '--test-coverage-exclude') {
      coverage.exclude.push(value);
    } else if (thresholdOption.test(name)) {
      coverage.thresholds.push(`${name}=${value}`);
    } else if (!ownedOption.test(name)) {
      nodeArgs.push(...argument.words);
    }
  }
  return parsed;
};
