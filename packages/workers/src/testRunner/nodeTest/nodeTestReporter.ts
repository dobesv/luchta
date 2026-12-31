/** What follows the token once Node has started a file or a test in it. */
export const ranMarker = '{"ran":true}';

// A node:test reporter that prints each result as one line, `token` and then
// JSON, for the worker to read. Node hands it the file's stderr, which it writes
// through at once. It also keeps the latest of it for failures that have no
// message of their own.
//
// It can't import from this package, so 8192 repeats `ctrfTextLimit`. The worker
// drops a line over 65536 bytes, and the result with it, so text that is still
// too long at that limit, being escaped or not ASCII, is cut further.
const reporterSource = (token: string): string => `
const token = ${JSON.stringify(token)};
const maxLineBytes = 60000;
const text = value => typeof value === 'string' ? value : undefined;
const resultLine = result => {
  for (let limit = 8192; ; limit /= 2) {
    // A cut can leave half a character, which Luchta can't parse.
    const cut = value => value?.slice(0, limit).toWellFormed();
    const line = token + JSON.stringify({
      ...result,
      name: cut(result.name),
      message: cut(result.message),
      trace: cut(result.trace),
    });
    if (Buffer.byteLength(line) <= maxLineBytes) return line;
  }
};
export default async function* report(source) {
  const stderr = new Map();
  // The tests being reported, outermost first. Node reports a test by its own
  // name alone, and two suites in one file can give their tests the same name.
  // It starts a test's report before those of its subtests.
  const names = [];
  // For each of those, whether the result of a test inside it was printed.
  const hasResults = [];
  // Output that doesn't end in a newline would otherwise run into the next
  // result line, and the result would be lost.
  let unterminated = false;
  let ran = false;
  for await (const { type, data } of source) {
    if (type === 'test:start') {
      if (!ran) {
        ran = true;
        yield (unterminated ? '\\n' : '') + token + ${JSON.stringify(ranMarker)} + '\\n';
        unterminated = false;
      }
      names.length = data.nesting;
      names.push(data.name);
      hasResults.length = data.nesting;
      hasResults.push(false);
      continue;
    }
    if (type === 'test:stdout') {
      unterminated = !data.message.endsWith('\\n');
      yield data.message;
      continue;
    }
    if (type === 'test:stderr') {
      process.stderr.write(data.message);
      const messages = stderr.get(data.file) ?? [];
      messages.push(data.message);
      stderr.set(data.file, messages.slice(-20));
      continue;
    }
    if (type !== 'test:pass' && type !== 'test:fail') continue;
    // Node counts these as neither passed nor failed, even a todo that fails.
    // Their value is the reason given, which can be an empty string.
    const skipped = data.skip !== undefined || data.todo !== undefined;
    // A suite's tests speak for it. A skipped one ran none, and without a result
    // of its own it would go unreported, or its file would count as passed.
    // Node 22.14 gives an ordinary test no type.
    if (data.details?.type === 'suite' &&
      (skipped ? hasResults[data.nesting] : type !== 'test:fail')) continue;
    hasResults.fill(true, 0, data.nesting);
    const error = data.details?.error;
    const cause = error?.cause;
    // A thrown string or number has no message, and Node's error describes it.
    // Node reports a file that exited as one too, with an \`exitCode\`, but there
    // only stderr says why.
    const primitive = type === 'test:fail' && error?.exitCode === undefined &&
      (cause === null || typeof cause !== 'object');
    const message = text(primitive ? error?.message : cause?.message);
    const trace = text(cause?.stack);
    const captured = type === 'test:fail' && (message ?? trace) === undefined
      ? (stderr.get(data.file) ?? []).join('')
      : '';
    // What comes next belongs to another test.
    stderr.delete(data.file);
    const separator = unterminated ? '\\n' : '';
    unterminated = false;
    yield separator + resultLine({
      name: [...names.slice(0, data.nesting), data.name].join(' > '),
      status: skipped ? 'skipped' : type === 'test:pass' ? 'passed' : 'failed',
      duration: data.details?.duration_ms,
      message: (message ?? captured) || text(error?.message),
      trace: (trace ?? captured) || text(error?.stack),
      quotesStderr: captured !== '',
    }) + '\\n';
  }
}
`;

/**
 * The reporter as a `--test-reporter` value. A data URL needs neither a temp
 * file nor a path that resolves from the package under test.
 */
export const nodeTestReporter = (token: string): string =>
  `data:text/javascript,${encodeURIComponent(reporterSource(token))}`;
