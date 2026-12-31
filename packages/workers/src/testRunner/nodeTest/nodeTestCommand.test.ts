import assert from 'node:assert/strict';
import test from 'node:test';
import { scriptCommands } from '../script/scriptCommands.ts';
import { parseNodeTestCommand, runsNodeTest } from './nodeTestCommand.ts';

const noCoverage = { enabled: false, include: [], exclude: [], thresholds: [] };

const commandsOf = (script: string) =>
  scriptCommands({ test: script }, 'test', {});

const parse = (script: string) => parseNodeTestCommand(commandsOf(script)[0]!);

void test('keeps an option and its value together and finds the glob', () => {
  const commands = commandsOf(
    "FOO=1 node --import ./setup.js --test-timeout 5000 --test 'src/**/*.test.ts' && tsc --noEmit",
  );
  assert.equal(commands.length, 2);
  assert.deepEqual(commands[0]!.assignments, { FOO: '1' });
  assert.deepEqual(parseNodeTestCommand(commands[0]!), {
    nodeArgs: ['--import', './setup.js', '--test-timeout', '5000'],
    patterns: ['src/**/*.test.ts'],
    coverage: noCoverage,
  });
});

void test('a bare `node --test` has no options and no patterns', () => {
  assert.deepEqual(parse('node --test'), {
    nodeArgs: [],
    patterns: [],
    coverage: noCoverage,
  });
});

void test('reads `--opt=value`, short options and several patterns', () => {
  assert.deepEqual(
    parse('node --require=./a.js -C test --test a.test.js b.test.js'),
    {
      nodeArgs: ['--require=./a.js', '-C', 'test'],
      patterns: ['a.test.js', 'b.test.js'],
      coverage: noCoverage,
    },
  );
});

void test('an option without a value does not take the next word', () => {
  const { nodeArgs, patterns } = parse(
    'node --test --test-only a.test.js --enable-source-maps',
  );
  assert.deepEqual(nodeArgs, ['--test-only', '--enable-source-maps']);
  assert.deepEqual(patterns, ['a.test.js']);
});

void test('drops the options the worker owns, with their values', () => {
  const owned = [
    '--watch',
    '--watch-preserve-output',
    '--watch-path=src',
    '--watch-path src',
    '--test-reporter spec',
    '--test-reporter=tap',
    '--test-reporter-destination stdout',
    '--test-concurrency 4',
    '--test-concurrency=4',
    '--test-shard 1/2',
    '--test-shard=1/2',
  ];
  for (const option of owned) {
    assert.deepEqual(
      parse(`node ${option} --test a.test.js`),
      { nodeArgs: [], patterns: ['a.test.js'], coverage: noCoverage },
      option,
    );
  }
});

void test('collects the coverage options instead of passing them', () => {
  assert.deepEqual(
    parse(
      'node --experimental-test-coverage --test-coverage-include=src/** --test-coverage-lines=80 --test-coverage-exclude gen/** --test-coverage-branches 70 --test',
    ),
    {
      nodeArgs: [],
      patterns: [],
      coverage: {
        enabled: true,
        include: ['src/**'],
        exclude: ['gen/**'],
        thresholds: ['--test-coverage-lines=80', '--test-coverage-branches=70'],
      },
    },
  );
});

void test('everything after `--` is a pattern', () => {
  const { nodeArgs, patterns } = parse('node --test -- --odd.js a.test.js');
  assert.deepEqual(nodeArgs, []);
  assert.deepEqual(patterns, ['--odd.js', 'a.test.js']);
});

void test('`yarn node` reads as `node` does', () => {
  for (const args of [
    '--test',
    '--import ./x.js --test test/a.test.js',
    '--experimental-test-coverage --test -- --odd.js',
  ]) {
    assert.equal(runsNodeTest(commandsOf(`yarn node ${args}`)[0]!), true, args);
    assert.deepEqual(parse(`yarn node ${args}`), parse(`node ${args}`), args);
  }
  assert.deepEqual(parse('yarn node --import ./x.js --test test/a.test.js'), {
    nodeArgs: ['--import', './x.js'],
    patterns: ['test/a.test.js'],
    coverage: noCoverage,
  });
});

void test('claims no other command that has `--test`', () => {
  for (const script of [
    'yarn node build.js --test',
    'yarn nodemon --test',
    'yarn --test',
    'yarn exec node --test',
    'yarn workspace x node --test',
    'npx node --test',
    'node yarn --test',
    'node --run build --test',
    'node --run=build --test',
    'node -e code --test',
    'node --eval code --test',
    'node --eval=code --test',
    'node -p code --test',
    'node -p --test',
    'node --print --test',
    'node --print=code --test',
    'node -pe code --test',
    'node --test -e code',
    'node --test --run build',
  ]) {
    assert.equal(runsNodeTest(commandsOf(script)[0]!), false, script);
  }
});
