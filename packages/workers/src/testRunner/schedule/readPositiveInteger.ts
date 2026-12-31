export const isPositiveInteger = (value: number): boolean =>
  Number.isSafeInteger(value) && value > 0;

/** `value`, or a `RangeError` that names it when it isn't a positive integer. */
export const checkPositiveInteger = (name: string, value: number): number => {
  if (!isPositiveInteger(value)) {
    throw new RangeError(`${name} must be a positive integer, got ${value}`);
  }
  return value;
};

/**
 * A positive integer environment variable, or `fallback` when unset or invalid.
 * The fallback is floored and kept at least 1 too, since callers pass these on as
 * Luchta weights, which must be positive integers.
 */
export const readPositiveInteger = (
  env: Record<string, string | undefined>,
  name: string,
  fallback: number,
): number => {
  const value = Number(env[name]);
  return isPositiveInteger(value)
    ? value
    : Math.max(1, Math.floor(fallback));
};
