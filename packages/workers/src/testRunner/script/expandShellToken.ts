const reference =
  /\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}|\$([A-Za-z_][A-Za-z0-9_]*)/g;

const supported = /^\$\{[A-Za-z_][A-Za-z0-9_]*(:-[^$`'"\\]*)?\}$/;

/**
 * The first `${...}` in `token` that is more than a name with, at most, plain
 * text for a default.
 */
export const unsupportedExpansion = (token: string): string | undefined =>
  token.match(/\$\{[^}]*\}?/g)?.find((expansion) => !supported.test(expansion));

/** Replaces `${NAME}`, `${NAME:-default}` and `$NAME` with their values in `env`. */
export const substituteReferences = (
  token: string,
  env: Readonly<Record<string, string | undefined>>,
): string =>
  token.replace(reference, (_match, braced?: string, fallback?: string, bare?: string) => {
    const name = braced ?? bare ?? '';
    const value = Object.hasOwn(env, name) ? env[name] : undefined;
    return value && value !== '' ? value : (fallback ?? '');
  });

/**
 * Expands the references in an unquoted package-script token, then splits on
 * whitespace the way a shell would.
 *
 * Package test scripts pass selection options this way
 * (`node --test ${TEST_OPTS:-}`), and no shell runs between the script and the
 * worker.
 */
export const expandShellToken = (
  token: string,
  env: Readonly<Record<string, string | undefined>>,
): string[] => {
  if (!token.includes('$')) {
    return [token];
  }
  return substituteReferences(token, env)
    .split(/\s+/)
    .filter((part) => part !== '');
};
