import path from 'node:path';
import { pathToFileURL } from 'node:url';

const escaped = (text: string): string =>
  text.replace(/[\\^$.*+?()[\]{}|]/g, '\\$&');

/**
 * Removes the checkout-specific prefix, as a path or as a file URL, while
 * preserving stack frame text. The same names further on in a longer path or
 * URL are part of it, and stay.
 */
export const relativizeTestText = (
  text: string | undefined,
  repoRoot: string,
): string | undefined => {
  const url = escaped(`${pathToFileURL(repoRoot).href}/`);
  const root = escaped(`${repoRoot}${path.sep}`);
  return text?.replace(
    new RegExp(`${url}|(?<![\\p{L}\\p{N}_.~%@+/\\\\-])${root}`, 'gu'),
    '',
  );
};
