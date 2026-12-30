import type { ScriptCommand } from '../types.ts';
import {
  expandShellToken,
  substituteReferences,
  unsupportedExpansion,
} from './expandShellToken.ts';

type Env = Readonly<Record<string, string>>;

// A stretch of a word, by what the shell may still do to it: `bare` is expanded
// and split, `double` is only expanded, `literal` is taken as it is.
interface Segment {
  text: string;
  quoting: 'bare' | 'double' | 'literal';
}

type Word = Segment[];

interface RawCommand {
  text: string;
  words: Word[];
  unsupportedSyntax: string | undefined;
}

// In order: line continuation, redirect or process substitution, separator,
// blank, single quotes, double quotes, escape, the start of a command
// substitution or a braced reference (which may hold blanks) or any other
// character.
const token =
  /(\\\n)|(&>>?|[<>]&|<<<|<<-?|<>|>>|>\||[<>]\(|[<>])|(&&|\|\||[;|&\n])|([^\S\n]+)|'([^']*)'?|"((?:\\[\s\S]|[^"\\])*)"?|\\([\s\S])|(\$\(|\$\{[^}]*\}|[\s\S])/g;

/** The command substitution in text the shell expands, if there is one. */
const substitutionIn = (text: string): string | undefined => {
  if (text.includes('$(')) {
    return '$(...)';
  }
  return text.includes('`') ? '`...`' : undefined;
};

const doubleQuoted = (content: string): Segment[] => {
  const parts = content.match(/\\[$"\\`\n]|[^\\]+|\\/g) ?? [''];
  return parts.map((part) =>
    part.length === 2 && part.startsWith('\\')
      ? { text: part.slice(1).replace('\n', ''), quoting: 'literal' }
      : { text: part, quoting: 'double' },
  );
};

const appendBare = (word: Word, text: string): void => {
  const last = word.at(-1);
  if (last?.quoting === 'bare') {
    last.text += text;
  } else {
    word.push({ text, quoting: 'bare' });
  }
};

interface ParsedScript {
  commands: RawCommand[];
  /**
   * The comment or separator the script ends in, if it does. Arguments appended
   * to the script wouldn't reach its last command.
   */
  ending: string | undefined;
}

// Splits a script into its simple commands, and each of those into words.
const parseScript = (script: string): ParsedScript => {
  const commands: RawCommand[] = [];
  let words: Word[] = [];
  let word: Word = [];
  let start = 0;
  let ending: string | undefined;
  // The first of the current command. What it would do isn't known, so the
  // words around it are kept as written.
  let unsupportedSyntax: string | undefined;
  const endWord = () => {
    if (word.length > 0) {
      for (const { text, quoting } of word) {
        unsupportedSyntax ??= quoting === 'literal' ? undefined : unsupportedExpansion(text);
      }
      words.push(word);
      word = [];
    }
  };
  const endCommand = (end: number) => {
    endWord();
    commands.push({ text: script.slice(start, end).trim(), words, unsupportedSyntax });
    words = [];
    unsupportedSyntax = undefined;
  };
  const tokens = new RegExp(token);
  for (let match = tokens.exec(script); match !== null; match = tokens.exec(script)) {
    const [whole, continuation, redirect, separator, blank, single, double, escaped, bare] =
      match;
    if (bare === '#' && word.length === 0) {
      const newline = script.indexOf('\n', match.index);
      endCommand(match.index);
      start = newline === -1 ? script.length : newline;
      tokens.lastIndex = start;
      if (newline === -1) {
        ending = '#';
        break;
      }
    } else if (redirect !== undefined) {
      unsupportedSyntax ??= redirect;
      appendBare(word, redirect);
    } else if (separator !== undefined) {
      endCommand(match.index);
      start = match.index + whole.length;
      ending = separator === '\n' ? 'newline' : separator;
    } else if (blank !== undefined) {
      endWord();
    } else if (single !== undefined) {
      if (whole.length < single.length + 2) {
        unsupportedSyntax ??= "unterminated '";
      }
      word.push({ text: single, quoting: 'literal' });
    } else if (double !== undefined) {
      if (whole.length < double.length + 2) {
        unsupportedSyntax ??= 'unterminated "';
      }
      const segments = doubleQuoted(double);
      for (const { text, quoting } of segments) {
        unsupportedSyntax ??= quoting === 'double' ? substitutionIn(text) : undefined;
      }
      word.push(...segments);
    } else if (escaped !== undefined) {
      word.push({ text: escaped, quoting: 'literal' });
    } else if (continuation === undefined && bare !== undefined) {
      unsupportedSyntax ??= substitutionIn(bare);
      appendBare(word, bare);
    }
  }
  endCommand(script.length);
  if (ending !== '#' && commands.at(-1)!.words.length > 0) {
    ending = undefined;
  }
  return { commands, ending };
};

const joinWord = (word: Word, env: Env): string =>
  word
    .map(({ text, quoting }) =>
      quoting === 'literal' ? text : substituteReferences(text, env),
    )
    .join('');

// A wholly unquoted word can become several words, or none.
const expandWord = (word: Word, env: Env): string[] => {
  const [first] = word;
  return word.length === 1 && first?.quoting === 'bare'
    ? expandShellToken(first.text, env)
    : [joinWord(word, env)];
};

// A reference whose value the shell would split, in a word that is only partly
// unquoted. `joinWord` doesn't split it.
const splitReference = (word: Word, env: Env): string | undefined =>
  word.length === 1
    ? undefined
    : word.find(
        ({ text, quoting }) =>
          quoting === 'bare' && text.includes('$') && /\s/.test(substituteReferences(text, env)),
      )?.text;

const assignmentName = ([first]: Word): string | undefined =>
  first?.quoting === 'bare' ? /^([A-Za-z_]\w*)=/.exec(first.text)?.[1] : undefined;

const toScriptCommand = (
  { text, words, unsupportedSyntax: syntax }: RawCommand,
  env: Env,
): ScriptCommand => {
  const assignments: Record<string, string> = {};
  let index = 0;
  for (; index < words.length; index += 1) {
    const [first, ...rest] = words[index]!;
    const name = assignmentName(words[index]!);
    if (name === undefined) {
      break;
    }
    const value = { ...first!, text: first!.text.slice(name.length + 1) };
    // The shell assigns from left to right, after it has expanded the words.
    assignments[name] = joinWord([value, ...rest], { ...env, ...assignments });
  }
  const rest = words.slice(index);
  const unsupportedSyntax =
    syntax ?? rest.map((word) => splitReference(word, env)).find((text) => text !== undefined);
  return {
    text,
    words: rest.flatMap((word) => expandWord(word, env)),
    assignments,
    ...(unsupportedSyntax !== undefined && { unsupportedSyntax }),
  };
};

const isRunAll = (word: string | undefined): boolean =>
  word === 'run-s' || word === 'run-p';

// The flags of npm and Yarn that only change what they print, or what happens
// when the script doesn't exist. Any other may run a script of another package.
const harmlessFlags = new Set([
  '-s',
  '--silent',
  '-q',
  '--quiet',
  '-d',
  '--verbose',
  '--if-present',
]);

const isFlag = (word: string): boolean => word.startsWith('-');

const skipHarmlessFlags = (words: readonly string[]): readonly string[] => {
  const index = words.findIndex((word) => !harmlessFlags.has(word));
  return index === -1 ? [] : words.slice(index);
};

// The long flags of `run-s` and `run-p` that don't change which scripts run to
// their end. Another may, or may take the next word as its value.
const harmlessRunAllFlags = new Set([
  '--continue-on-error',
  '--print-label',
  '--print-name',
  '--silent',
  '--aggregate-output',
  '--max-parallel',
]);

// As npm-run-all matches: `prefix:*` takes one more `:`-separated segment,
// `prefix:**` any number.
const matchingScripts = (pattern: string, scripts: Env): string[] => {
  const [, prefix, stars] = /^(.*:)(\*\*?)$/.exec(pattern) ?? [];
  if (prefix === undefined) {
    return Object.hasOwn(scripts, pattern) ? [pattern] : [];
  }
  return Object.keys(scripts).filter(
    (name) =>
      name.startsWith(prefix) && (stars === '**' || !name.slice(prefix.length).includes(':')),
  );
};

// The scripts `run-s` or `run-p` would run. Empty when any name matches
// nothing, as the command fails there. Another flag than the harmless ones,
// alone or combined as in `-cs`, is such a name.
const runAllScripts = (args: readonly string[], scripts: Env): string[] => {
  const end = args.indexOf('--');
  const names = args
    .slice(0, end === -1 ? args.length : end)
    .filter(
      (arg, i, all) =>
        !harmlessRunAllFlags.has(arg) &&
        !/^-[clns]+$/.test(arg) &&
        all[i - 1] !== '--max-parallel',
    );
  const matches = names.map((name) => matchingScripts(name, scripts));
  return matches.some((found) => found.length === 0) ? [] : matches.flat();
};

interface Reference {
  scripts: string[];
  /** Arguments the package manager appends to what the reference runs. */
  args: readonly string[];
}

const notAReference: Reference = { scripts: [], args: [] };

const yarnReference = (words: readonly string[], scripts: Env): Reference => {
  let args = skipHarmlessFlags(words);
  if (args[0] === 'run') {
    args = skipHarmlessFlags(args.slice(1));
  }
  // Another flag before the script's name ends up as `name`, and matches none.
  const [name, ...nameArgs] = args;
  if (isRunAll(name)) {
    return { scripts: runAllScripts(nameArgs, scripts), args: [] };
  }
  return name !== undefined && Object.hasOwn(scripts, name)
    ? { scripts: [name], args: nameArgs }
    : notAReference;
};

// npm reads its flags anywhere before `--`. It forwards the other words after
// the script's name, then what follows `--`.
const npmReference = (words: readonly string[], scripts: Env): Reference => {
  const dashes = words.indexOf('--');
  const own = dashes === -1 ? words : words.slice(0, dashes);
  if (own.some((word) => isFlag(word) && !harmlessFlags.has(word))) {
    return notAReference;
  }
  const [command, ...operands] = own.filter((word) => !isFlag(word));
  const isTest = command === 'test' || command === 't';
  const name = isTest ? 'test' : command === 'run' ? operands.shift() : undefined;
  const args = [...operands, ...(dashes === -1 ? [] : words.slice(dashes + 1))];
  return name !== undefined && Object.hasOwn(scripts, name)
    ? { scripts: [name], args }
    : notAReference;
};

// What a command runs through `yarn x`, `yarn run x`, `npm run x`, `npm test`,
// `run-s` or `run-p`. No scripts when it is not such a reference, or when it
// may be one to another package's script.
const referenceOf = ([program, ...args]: readonly string[], scripts: Env): Reference => {
  if (isRunAll(program)) {
    return { scripts: runAllScripts(args, scripts), args: [] };
  }
  if (program === 'yarn') {
    return yarnReference(args, scripts);
  }
  return program === 'npm' ? npmReference(args, scripts) : notAReference;
};

const quoted = (word: string): string => (/^$|\s/.test(word) ? `'${word}'` : word);

const withArgs = (command: ScriptCommand, args: readonly string[]): ScriptCommand => ({
  ...command,
  text: [command.text, ...args.map(quoted)].join(' '),
  words: [...command.words, ...args],
});

/** What a reference hands down to the commands it is replaced by. */
interface Inherited {
  assignments: Env;
  args: readonly string[];
  unsupportedSyntax?: string;
}

/**
 * The simple commands that `scriptName` runs. A command that refers to other
 * scripts is replaced by their commands, which inherit its assignments, its
 * unsupported syntax and, for the last of them, its arguments. A reference back
 * to a script that is being read is a cycle, and stays as it is.
 */
export const scriptCommands = (
  scripts: Record<string, string>,
  scriptName: string,
  env: Record<string, string>,
): ScriptCommand[] => {
  const read = (
    name: string,
    inherited: Inherited,
    reading: ReadonlySet<string>,
  ): ScriptCommand[] => {
    if (!Object.hasOwn(scripts, name)) {
      return [];
    }
    const stack = new Set(reading).add(name);
    const parsed = parseScript(scripts[name]!);
    // The first command that only assigns. The shell keeps the variables, which
    // can change how it expands every command after it.
    let assigned: string | undefined;
    let { ending } = parsed;
    const commands = parsed.commands.flatMap((raw, index) => {
      const command = toScriptCommand(raw, { ...env, ...inherited.assignments });
      const unsupportedSyntax = command.unsupportedSyntax ?? assigned;
      if (command.words.length === 0) {
        assigned ??= Object.keys(command.assignments).length > 0 ? command.text : undefined;
        if (index === parsed.commands.length - 1) {
          ending ??= command.text;
        }
        return command.unsupportedSyntax === undefined ? [] : [command];
      }
      return [{ ...command, ...(unsupportedSyntax !== undefined && { unsupportedSyntax }) }];
    });
    return commands.flatMap((own, index) => {
      const forwarded = index === commands.length - 1 ? inherited.args : [];
      // Before it is read as a reference, which may take them for its own flags.
      const command = withArgs(own, forwarded);
      const assignments = { ...inherited.assignments, ...command.assignments };
      const unsupportedSyntax =
        command.unsupportedSyntax ??
        (forwarded.length > 0 ? ending : undefined) ??
        inherited.unsupportedSyntax;
      const marked = {
        assignments,
        ...(unsupportedSyntax !== undefined && { unsupportedSyntax }),
      };
      const reference = referenceOf(command.words, scripts);
      const followed =
        reference.scripts.length > 0 &&
        !reference.scripts.some((script) => stack.has(script));
      if (followed) {
        const { args } = reference;
        const run = reference.scripts.flatMap((script) =>
          read(script, { ...marked, args }, stack),
        );
        // Without a command to carry the mark, it would be lost.
        if (run.length > 0 || unsupportedSyntax === undefined) {
          return run;
        }
      }
      return [{ ...command, ...marked }];
    });
  };
  return read(scriptName, { assignments: {}, args: [] }, new Set());
};
