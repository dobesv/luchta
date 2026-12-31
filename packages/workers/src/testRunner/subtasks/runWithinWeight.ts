/**
 * Runs every thunk with at most `limit` running at once, in order, and settles
 * like `Promise.allSettled`: one failure never stops the rest.
 */
export const runWithinWeight = async <Result>(
  thunks: readonly (() => Promise<Result>)[],
  limit: number,
): Promise<PromiseSettledResult<Result>[]> => {
  const results: PromiseSettledResult<Result>[] = new Array(thunks.length);
  let next = 0;
  const lane = async (): Promise<void> => {
    while (next < thunks.length) {
      const index = next;
      next += 1;
      try {
        results[index] = { status: 'fulfilled', value: await thunks[index]!() };
      } catch (reason) {
        results[index] = { status: 'rejected', reason };
      }
    }
  };
  const lanes = Math.max(1, Math.min(limit, thunks.length));
  await Promise.all(Array.from({ length: lanes }, lane));
  return results;
};
