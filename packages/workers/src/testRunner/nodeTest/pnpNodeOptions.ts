import { existsSync } from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// Node splits NODE_OPTIONS on spaces outside double quotes, and inside them
// reads backslash escapes, which is how JSON writes a string.
const optionValue = (value: string): string =>
  /[\s"]/.test(value) ? JSON.stringify(value) : value;

/** The words Node reads from `nodeOptions`; the reverse of `optionValue`. */
export const optionWords = (nodeOptions: string): string[] =>
  (nodeOptions.match(/(?:"(?:\\.|[^"\\])*"|[^ "])+/g) ?? []).map(word =>
    word.replace(/"((?:\\.|[^"\\])*)"/g, (_, quoted: string) =>
      quoted.replace(/\\(.)/g, '$1'),
    ),
  );

/** Whether `words` give one of the options `names` this `value`. */
const hasOption = (
  words: readonly string[],
  names: readonly string[],
  value: string,
): boolean =>
  words.some(
    (word, index) =>
      names.some(name => word === `${name}=${value}`) ||
      (names.includes(word) && words[index + 1] === value),
  );

/**
 * `nodeOptions` with the flags Yarn adds for Plug'n'Play, when the workspace at
 * `rootDir` uses it. Children don't start through Yarn, which would otherwise
 * add them. Flags that `nodeOptions` already has are not repeated.
 */
export const pnpNodeOptions = (
  nodeOptions: string | undefined,
  rootDir: string,
): string | undefined => {
  const hook = path.join(rootDir, '.pnp.cjs');
  if (!existsSync(hook)) {
    return nodeOptions;
  }
  const words = optionWords(nodeOptions ?? '');
  const flags: string[] = [];
  if (!hasOption(words, ['--require', '-r'], hook)) {
    flags.push(`--require ${optionValue(hook)}`);
  }
  // Yarn writes the loader only for projects that use ES modules.
  const loader = path.join(rootDir, '.pnp.loader.mjs');
  const loaderUrl = pathToFileURL(loader).href;
  if (
    existsSync(loader) &&
    !hasOption(words, ['--experimental-loader', '--loader'], loaderUrl)
  ) {
    flags.push(`--experimental-loader ${loaderUrl}`);
  }
  return [nodeOptions, ...flags].filter(Boolean).join(' ');
};
