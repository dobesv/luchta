import type { CtrfTest } from '../types.ts';

/** A result as the reporter prints it. */
export interface NodeTestLine extends CtrfTest {
  /** The message and trace are stderr the child has already printed. */
  quotesStderr?: boolean;
}

/**
 * Reads one line of a child's stdout. Only a line that starts with the child's
 * own token is a result; a test may print anything else, JSON included.
 */
export const parseNodeTestLine = (
  line: string,
  token: string,
): NodeTestLine | undefined => {
  if (!line.startsWith(token)) {
    return undefined;
  }
  try {
    const value = JSON.parse(line.slice(token.length)) as Partial<NodeTestLine>;
    if (
      typeof value.name !== 'string' ||
      !['passed', 'failed', 'skipped'].includes(value.status ?? '')
    ) {
      return undefined;
    }
    return value as NodeTestLine;
  } catch {
    return undefined;
  }
};
