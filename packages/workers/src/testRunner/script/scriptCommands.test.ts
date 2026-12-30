import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { ScriptCommand } from '../types.ts';
import { scriptCommands } from './scriptCommands.ts';

const text = (commands: readonly ScriptCommand[]) => commands.map((c) => c.text);
const follow = (scripts: Record<string, string>, name = 'test') =>
  text(scriptCommands(scripts, name, {}));
const words = (script: string, env: Record<string, string> = {}) =>
  scriptCommands({ test: script }, 'test', env).map((c) => c.words);

test('splits a script into simple commands', () => {
  assert.deepEqual(follow({ test: 'tsc --noEmit && node --test; echo done' }), [
    'tsc --noEmit',
    'node --test',
    'echo done',
  ]);
  assert.deepEqual(follow({ test: 'a || b | c\nd;' }), ['a', 'b', 'c', 'd']);
});

test('quotes keep separators and globs intact', () => {
  const [command] = scriptCommands(
    { test: 'FOO=1 BAR=\'a b\' node --test \'src/**/*.test.ts\' "x;y"' },
    'test',
    {},
  );
  assert.deepEqual(command?.assignments, { FOO: '1', BAR: 'a b' });
  assert.deepEqual(command?.words, ['node', '--test', 'src/**/*.test.ts', 'x;y']);
});

test('backslashes escape, and join a continued line', () => {
  assert.deepEqual(words('echo a\\;b \\$X "say \\"hi\\"" c\\ d', { X: 'no' }), [
    ['echo', 'a;b', '$X', 'say "hi"', 'c d'],
  ]);
  assert.deepEqual(words('node \\\n--test'), [['node', '--test']]);
});

test('replaces references with the referenced commands', () => {
  assert.deepEqual(
    follow({ test: 'yarn run unit && npm run lint', unit: 'node --test', lint: 'eslint .' }),
    ['node --test', 'eslint .'],
  );
});

test('expands a script again each time it is referenced', () => {
  const unit = 'node --test';
  assert.deepEqual(follow({ test: 'yarn unit a.test.js && yarn unit b.test.js', unit }), [
    'node --test a.test.js',
    'node --test b.test.js',
  ]);
  assert.deepEqual(follow({ test: 'yarn unit && yarn -s unit', unit }), [unit, unit]);
  const zones = scriptCommands(
    { test: 'TZ=UTC yarn unit && TZ=Asia/Tokyo yarn unit', unit },
    'test',
    {},
  );
  assert.deepEqual(
    zones.map((command) => command.assignments.TZ),
    ['UTC', 'Asia/Tokyo'],
  );
});

test('follows npm test and npm t to the test script', () => {
  const scripts = { all: 'npm test -- a.test.js && npm t && npm --silent t x', test: 'node --test' };
  assert.deepEqual(follow(scripts, 'all'), ['node --test a.test.js', 'node --test', 'node --test x']);
});

test('follows run-s and run-p, by name and by prefix', () => {
  const scripts = { 'test:a': 'node --test a', 'test:b': 'node --test b' };
  const both = ['node --test a', 'node --test b'];
  assert.deepEqual(follow({ ...scripts, test: "run-s 'test:*'" }), both);
  assert.deepEqual(follow({ ...scripts, test: 'yarn run-p test:*' }), both);
  assert.deepEqual(follow({ test: 'run-p unit types', unit: 'node --test', types: 'tsc' }), [
    'node --test',
    'tsc',
  ]);
});

test('follows a test:* alias to a test bin', () => {
  assert.deepEqual(
    follow({ test: "run-s 'test:*'", 'test:node': "unit-runner 'src/**/*.test.ts'" }),
    ["unit-runner 'src/**/*.test.ts'"],
  );
});

test('matches one name segment with :* and any depth with :**', () => {
  const scripts = { 'test:a': 'run a', 'test:a:watch': 'run watch', 'test:b': 'run b' };
  assert.deepEqual(follow({ ...scripts, test: "run-s 'test:*'" }), ['run a', 'run b']);
  assert.deepEqual(follow({ ...scripts, test: "run-s 'test:**'" }), [
    'run a',
    'run watch',
    'run b',
  ]);
  assert.deepEqual(follow({ ...scripts, test: "run-s 'test:a:*'" }), ['run watch']);
});

test('keeps a whole run-s command when a name or pattern matches nothing', () => {
  const lint = 'eslint .';
  assert.deepEqual(follow({ test: 'run-s lint typo', lint }), ['run-s lint typo']);
  assert.deepEqual(follow({ test: "run-p lint 'x:*'", lint }), ["run-p lint 'x:*'"]);
});

test('reads run-s names up to -- and skips flag values', () => {
  const lint = 'eslint .';
  assert.deepEqual(follow({ test: 'run-p --max-parallel 2 -l lint -- typo', lint }), [lint]);
});

test('follows only the requested script', () => {
  const scripts = { test: 'jest', docs: 'check-docs' };
  assert.deepEqual(follow(scripts), ['jest']);
  assert.deepEqual(follow(scripts, 'docs'), ['check-docs']);
});

test('keeps a command that names no script', () => {
  assert.deepEqual(follow({ test: 'yarn jest && run-s missing && npm run constructor' }), [
    'yarn jest',
    'run-s missing',
    'npm run constructor',
  ]);
});

test('a cycle ends, leaving the reference that closes it', () => {
  assert.deepEqual(follow({ test: 'yarn test' }), ['yarn test']);
  assert.deepEqual(follow({ test: 'yarn a', a: 'node --test && yarn test' }), [
    'node --test',
    'yarn test',
  ]);
  const looped = { test: 'yarn a', a: 'run a && yarn b', b: 'run b && yarn a' };
  assert.deepEqual(follow(looped), ['run a', 'run b', 'yarn a']);
  assert.deepEqual(follow({ test: 'run-s lint test', lint: 'eslint .' }), ['run-s lint test']);
});

test('an unquoted & separates commands', () => {
  assert.deepEqual(follow({ test: 'node --test a & node --test b &' }), [
    'node --test a',
    'node --test b',
  ]);
  assert.deepEqual(follow({ test: "a 'x & y' \"&\" \\& |& b" }), ["a 'x & y' \"&\" \\&", 'b']);
});

/** The syntax each command of `script` is marked with. */
const marks = (script: string, scripts: Record<string, string> = {}) =>
  scriptCommands({ ...scripts, test: script }, 'test', {}).map((c) => c.unsupportedSyntax);

test('marks command substitution', () => {
  for (const script of [
    "node --test $(git ls-files '*.test.js')",
    'node --test "$(git ls-files)"',
    'node --test "a$(b)"',
    'node --test ${FILES:-$(git ls-files)}',
    'FILES=$(git ls-files) node --test',
    'FILES=$(git ls-files)',
  ]) {
    assert.deepEqual(marks(script), ['$(...)'], script);
  }
  for (const script of ["node --test `git ls-files '*.test.js'`", 'node --test "`ls`"']) {
    assert.deepEqual(marks(script), ['`...`'], script);
  }
});

test('marks redirects, which do not separate commands', () => {
  for (const [script, redirect] of [
    ['node --test > out.txt', '>'],
    ['node --test test/*.js >out.txt', '>'],
    ['node --test >> out.txt', '>>'],
    ['node --test >| out.txt', '>|'],
    ['node --test < in.txt', '<'],
    ['node --test <<< text', '<<<'],
    ['node --test 2>&1', '>&'],
    ['node --test >&2', '>&'],
    ['node --test &> out.txt', '&>'],
    ['node --test &>> out.txt', '&>>'],
    ['node --test <(ls)', '<('],
  ]) {
    assert.deepEqual(marks(script!), [redirect], script);
  }
});

test('marks only the command that holds the syntax', () => {
  assert.deepEqual(marks('a > b && c; d `e`'), ['>', undefined, '`...`']);
});

test('does not mark literal text or plain references', () => {
  for (const script of [
    "node --test '$(ls)' '`ls`' '> out'",
    'node --test \\$\\(ls\\) \\`ls\\` \\> out',
    'node --test "\\$(ls)" "\\`ls\\`" "a > b"',
    'node --test $FILES "${FILES}" ${FILES:-a>b}',
  ]) {
    assert.deepEqual(marks(script), [undefined], script);
  }
  const [command] = scriptCommands({ test: 'run $X' }, 'test', { X: '$(ls) > out' });
  assert.equal(command?.unsupportedSyntax, undefined);
});

test('a mark survives following a reference', () => {
  const unit = 'node --test';
  assert.deepEqual(marks('yarn unit', { unit: 'node --test > out' }), ['>']);
  assert.deepEqual(marks('yarn unit $(git ls-files)', { unit }), ['$(...)']);
  assert.deepEqual(marks('npm run unit -- $(git ls-files)', { unit }), ['$(...)']);
  assert.deepEqual(marks('npm run unit > out.txt', { unit }), ['>']);
  assert.deepEqual(marks('yarn a `ls`', { a: 'yarn unit', unit }), ['`...`']);
  assert.deepEqual(marks('run-s unit > out.txt', { unit }), ['>']);
});

test('keeps a reference whose flags may choose another script', () => {
  const unit = 'node --test';
  for (const command of [
    'npm run unit -w other',
    'npm run unit --workspace=other',
    'npm run unit --workspaces',
    'npm --prefix=../other run unit',
    'npm --prefix ../other run unit',
    'npm -C ../other run unit',
    'npm run --prefix=../other unit',
    'yarn --cwd=../other unit',
    'yarn --cwd ../other unit',
    'yarn run --top-level unit',
    'yarn --cwd=../other run-s unit',
  ]) {
    assert.deepEqual(follow({ test: command, unit }), [command]);
  }
  const all = 'npm test --workspaces && node --test b.test.js';
  assert.deepEqual(follow({ all, test: unit }, 'all'), all.split(' && '));
});

test('follows a reference past flags that do not change the script', () => {
  const unit = 'node --test';
  for (const command of [
    'npm -s run unit',
    'npm run --silent unit',
    'npm run unit --silent',
    'npm run --if-present unit',
    'yarn --silent unit',
    'yarn run -s unit',
  ]) {
    assert.deepEqual(follow({ test: command, unit }), [unit], command);
  }
  assert.deepEqual(follow({ test: 'npm run unit -- -w other', unit }), ['node --test -w other']);
  assert.deepEqual(follow({ test: 'yarn unit --cwd=x', unit }), ['node --test --cwd=x']);
});

test('assignments on a reference reach the referenced commands', () => {
  const [command] = scriptCommands(
    { test: 'MODE=ci LEVEL=1 yarn unit', unit: 'LEVEL=2 node --test $MODE' },
    'test',
    {},
  );
  assert.deepEqual(command?.assignments, { MODE: 'ci', LEVEL: '2' });
  assert.deepEqual(command?.words, ['node', '--test', 'ci']);
});

test('expands references from the given environment', () => {
  assert.deepEqual(words('node --test ${OPTS:-src} $HOME_DIR', { HOME_DIR: '/h' }), [
    ['node', '--test', 'src', '/h'],
  ]);
});

test('expands the way quoting asks', () => {
  const env = { OPTS: '--only x', SPACED: 'a b' };
  assert.deepEqual(words('run $OPTS "$SPACED" \'$SPACED\' "$UNSET" $UNSET', env), [
    ['run', '--only', 'x', 'a b', '$SPACED', ''],
  ]);
  assert.deepEqual(words('run ${UNSET:-c d; e}'), [['run', 'c', 'd;', 'e']]);
  const [command] = scriptCommands({ test: 'A=$SPACED run' }, 'test', env);
  assert.deepEqual(command?.assignments, { A: 'a b' });
});

test('drops commands that run nothing', () => {
  assert.deepEqual(follow({ test: 'X=1; ${UNSET:-} && ;' }), []);
});

test('a missing script has no commands', () => {
  assert.deepEqual(scriptCommands({}, 'test', {}), []);
});

test('appends the arguments of a reference to the last command it runs', () => {
  const commands = scriptCommands(
    { test: 'yarn unit --test-name-pattern=x', unit: 'tsc && node --test' },
    'test',
    {},
  );
  assert.deepEqual(text(commands), ['tsc', 'node --test --test-name-pattern=x']);
  assert.deepEqual(commands[1]?.words, ['node', '--test', '--test-name-pattern=x']);
  const unit = 'node --test';
  assert.deepEqual(follow({ test: 'yarn run unit a b', unit }), ['node --test a b']);
  assert.deepEqual(follow({ test: 'npm run unit -- a.test.js', unit }), [
    'node --test a.test.js',
  ]);
  assert.deepEqual(follow({ test: "yarn unit 'a b'", unit }), ["node --test 'a b'"]);
});

test('carries arguments through further references', () => {
  const b = 'node --test';
  assert.deepEqual(follow({ test: 'yarn a extra', a: 'yarn b', b }), ['node --test extra']);
  assert.deepEqual(follow({ test: 'yarn a extra', a: 'npm run b -- own', b }), [
    'node --test own extra',
  ]);
});

test('keeps a run-s or run-p that is given arguments', () => {
  const scripts = { all: 'run-s b c', b: 'tsc', c: 'node --test' };
  assert.deepEqual(follow({ ...scripts, test: 'yarn all extra' }), ['run-s b c extra']);
  assert.deepEqual(follow({ ...scripts, test: 'npm run all -- extra' }), ['run-s b c extra']);
  assert.deepEqual(follow({ test: 'run-s unit', unit: 'node --test' }), ['node --test']);
  assert.deepEqual(follow({ test: 'run-p unit -- x', unit: 'node --test' }), ['node --test']);
});

test('npm forwards the words after the script name, with or without --', () => {
  const unit = 'node --test a.test.js';
  for (const [command, extra] of [
    ['npm run unit b.test.js', 'b.test.js'],
    ['npm run unit b.test.js c.test.js', 'b.test.js c.test.js'],
    ['npm run unit b.test.js -- --test-only', 'b.test.js --test-only'],
    ['npm run -s unit --silent b.test.js', 'b.test.js'],
  ]) {
    assert.deepEqual(follow({ all: command!, unit }, 'all'), [`${unit} ${extra}`], command);
  }
  for (const command of ['npm test b.test.js', 'npm t b.test.js']) {
    assert.deepEqual(follow({ all: command, test: unit }, 'all'), [`${unit} b.test.js`], command);
  }
});

test('an unquoted # at the start of a word starts a comment', () => {
  assert.deepEqual(words('node --test a.test.js # b.test.js && c'), [
    ['node', '--test', 'a.test.js'],
  ]);
  assert.deepEqual(follow({ test: "a # don't\nb #c\n#d\n# e" }), ['a', 'b']);
  assert.deepEqual(words('a "#b" \'#c\' \\#d e#f ""#g'), [['a', '#b', '#c', '#d', 'e#f', '#g']]);
  assert.deepEqual(marks('a # $(b) > "c'), [undefined]);
});

test('arguments that a trailing comment swallows are not followed', () => {
  const unit = 'node --test # all of them';
  assert.deepEqual(marks('yarn unit', { unit }), [undefined]);
  assert.deepEqual(marks('yarn unit a.test.js', { unit }), ['#']);
  assert.deepEqual(marks('yarn unit a.test.js', { unit: '# x\nnode --test' }), [undefined]);
});

test('marks parameter expansions it does not know', () => {
  for (const expansion of [
    '${X-y}',
    '${X:+y}',
    '${X:=y}',
    '${X%y}',
    '${#X}',
    '${!X}',
    '${X:-$Y}',
    "${X:-'y'}",
  ]) {
    for (const script of [
      `node --test ${expansion}`,
      `node --test a${expansion}b`,
      `node --test "a ${expansion}"`,
      `A=${expansion} node --test`,
    ]) {
      assert.deepEqual(marks(script), [expansion], script);
    }
  }
  for (const script of ['node --test ${X:-${Y}}', 'node --test "${X:-${Y}}"']) {
    assert.deepEqual(marks(script), ['${X:-${Y}'], script);
  }
  for (const script of ['node --test ${X', 'node --test "${X"', 'node --test "${X:-\\"y\\"}"']) {
    assert.match(marks(script)[0] ?? '', /^\$\{X/, script);
  }
  assert.deepEqual(marks("node --test '${X-y}' \\${X-y} \"\\${X-y}\""), [undefined]);
});

test('marks what follows an assignment the shell would keep', () => {
  assert.deepEqual(marks('DIR=x; node --test "$DIR/*.test.js" && b'), ['DIR=x', 'DIR=x']);
  assert.deepEqual(marks('a; DIR=x; b', {}), [undefined, 'DIR=x']);
  assert.deepEqual(marks('DIR=x; yarn unit', { unit: 'node --test $DIR' }), ['DIR=x']);
  assert.deepEqual(marks('yarn set && node --test', { set: 'DIR=x' }), [undefined]);
  assert.deepEqual(marks('DIR=x node --test; b'), [undefined, undefined]);
});

test('marks quotes that do not end', () => {
  for (const [script, quote] of [
    ["node --test 'a b", "'"],
    ["node --test '", "'"],
    ['node --test "a b', '"'],
    ['node --test "a\\"', '"'],
    ['node --test "', '"'],
  ]) {
    assert.deepEqual(marks(script!), [`unterminated ${quote}`], script);
  }
});

test('a marked reference stays when its script runs nothing', () => {
  for (const nothing of ['', 'X=1', '# later']) {
    assert.deepEqual(marks('yarn unit > out', { unit: nothing }), ['>'], nothing);
    assert.deepEqual(marks('run-s unit > out', { unit: nothing }), ['>'], nothing);
    assert.deepEqual(marks('yarn unit', { unit: nothing }), [], nothing);
  }
});

test('marks a joined word that the shell would split', () => {
  const marksWith = (script: string, value: string) =>
    scriptCommands({ test: script }, 'test', { X: value }).map((c) => c.unsupportedSyntax);
  for (const script of ['run "tests/"$X', 'run $X"/a"', "run 'a'$X"]) {
    assert.deepEqual(marksWith(script, 'a b'), ['$X'], script);
    assert.deepEqual(marksWith(script, 'a'), [undefined], script);
  }
  assert.deepEqual(marksWith('run "a $X" $X', 'a b'), [undefined]);
  assert.deepEqual(marksWith('A="x"$X run', 'a b'), [undefined]);
  assert.deepEqual(words('run "tests/"$X', { X: 'a' }), [['run', 'tests/a']]);
});

test('follows run-s and run-p only past flags known to be harmless', () => {
  const unit = 'node --test';
  for (const command of [
    'run-s -s unit',
    'run-p --print-label unit',
    'run-s --continue-on-error unit',
    'run-p --max-parallel 2 unit',
    'run-p --aggregate-output unit',
  ]) {
    assert.deepEqual(follow({ test: command, unit }), [unit], command);
  }
  for (const command of ['run-p --race unit', 'run-p -r unit', 'run-s --npm-path x unit', 'run-s --what unit']) {
    assert.deepEqual(follow({ test: command, unit }), [command], command);
  }
});

test('arguments that would start a command of their own are not followed', () => {
  for (const [end, mark] of [
    [';', ';'],
    [' &', '&'],
    ['\n', 'newline'],
    [' # c\n', 'newline'],
    ['; X=1', 'X=1'],
  ]) {
    const unit = `node --test a.test.js${end}`;
    assert.deepEqual(marks('npm run unit b.test.js', { unit }), [mark], unit);
    assert.deepEqual(marks('npm run unit', { unit }), [undefined], unit);
    const all = `npm run unit${end}`;
    assert.deepEqual(marks('yarn all b', { all, unit: 'node --test' }), [mark], all);
  }
  assert.deepEqual(marks('yarn unit b', { unit: 'node --test ' }), [undefined]);
  assert.deepEqual(marks('yarn unit b', { unit: 'a; node --test' }), [undefined, undefined]);
});

test('forwarded arguments are read as part of the reference they reach', () => {
  const unit = 'node --test a.test.js';
  const all = 'npm run unit';
  for (const [command, expected] of [
    // npm has no such flag, but takes it for its own all the same.
    ['npm run all -- --test-only', 'npm run unit --test-only'],
    ['yarn all --workspaces', 'npm run unit --workspaces'],
    ['npm run all -- --silent', unit],
    ['npm run all -- b.test.js', `${unit} b.test.js`],
    ['npm run all -- -- --test-only', `${unit} --test-only`],
  ]) {
    assert.deepEqual(follow({ test: command!, all, unit }), [expected], command);
  }
  const own = 'npm run unit -- own';
  assert.deepEqual(follow({ test: 'npm run all -- --test-only', all: own, unit }), [
    `${unit} own --test-only`,
  ]);
});

test('arguments forwarded to run-s name more scripts', () => {
  const scripts = { all: 'run-s b', b: 'tsc', c: 'node --test' };
  assert.deepEqual(follow({ ...scripts, test: 'yarn all c' }), ['tsc', 'node --test']);
  assert.deepEqual(follow({ ...scripts, test: 'yarn all --race' }), ['run-s b --race']);
  assert.deepEqual(follow({ ...scripts, test: 'yarn all --silent' }), ['tsc']);
});

test('reads combined short flags of run-s and run-p', () => {
  const unit = 'node --test';
  for (const flags of ['-cs', '-clns']) {
    assert.deepEqual(follow({ test: `run-s ${flags} unit`, unit }), [unit], flags);
  }
  for (const flags of ['-cr', '-', '-cx']) {
    const command = `run-p ${flags} unit`;
    assert.deepEqual(follow({ test: command, unit }), [command], flags);
  }
});

test('an assignment sees those before it, but the words do not', () => {
  const [command] = scriptCommands(
    { test: 'A=1 B=$A C="$B$A" run $A' },
    'test',
    { A: 'old' },
  );
  assert.deepEqual(command?.assignments, { A: '1', B: '1', C: '11' });
  assert.deepEqual(command?.words, ['run', 'old']);
});
