import { inspect } from 'node:util';

/**
 * A failure of the task itself, whose message is all its author needs: a stack
 * through the worker would only hide it.
 */
export class TestTaskError extends Error {
  override stack: string | undefined = undefined;
}

/** `value` as text, whatever it is. */
export const describeValue = (value: unknown): string => {
  try {
    return typeof value === 'string' ? value : inspect(value);
  } catch {
    return `a value of type ${typeof value} that can't be printed`;
  }
};

/** What was thrown as an `Error` whose message and stack are safe to read. */
export const toError = (thrown: unknown): Error => {
  try {
    if (
      thrown instanceof Error &&
      typeof thrown.message === 'string' &&
      ['string', 'undefined'].includes(typeof thrown.stack)
    ) {
      return thrown;
    }
  } catch {
    // A proxy or a getter can throw even here.
  }
  return new TestTaskError(describeValue(thrown));
};

/** What to write to stderr about `thrown`: its stack, where that helps. */
export const errorDetail = (thrown: unknown): string => {
  const { stack, message } = toError(thrown);
  return stack ?? message;
};

/** Why a file has no results: the job was aborted before its turn. */
export const shutDownError = (): Error =>
  new TestTaskError('The worker shut down before the file ran');
