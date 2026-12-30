export const ctrfTextLimit = 8 * 1024;

/**
 * `text` with a replacement character for each half of a surrogate pair, such
 * as a cut can leave. Luchta can't parse a report that has one.
 */
export const wellFormed = (text: string): string =>
  text.replace(/\p{Surrogate}/gu, '\ufffd');

export function truncateCtrfText(
  value: string | undefined,
): string | undefined {
  return value && wellFormed(value.slice(0, ctrfTextLimit));
}
