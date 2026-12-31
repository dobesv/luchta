import { statSync } from 'node:fs';

/** Start likely long files early so they overlap the rest of the package. */
export const sortTestUnits = <Unit extends { file: string }>(
  units: readonly Unit[],
): Unit[] => {
  const sizes = new Map<string, number>();
  for (const { file } of units) {
    if (!sizes.has(file)) {
      try {
        sizes.set(file, statSync(file).size);
      } catch {
        // Let the runner report an unreadable/missing file as a test failure.
        sizes.set(file, 0);
      }
    }
  }
  // Jest's default sequencer also uses descending file size on a cold cache.
  // Preserve discovery order for ties and for units that share a file.
  return [...units].sort(
    (left, right) => (sizes.get(right.file) ?? 0) - (sizes.get(left.file) ?? 0),
  );
};
