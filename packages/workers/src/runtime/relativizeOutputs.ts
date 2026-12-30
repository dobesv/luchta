import path from 'node:path';

// Normalize a set of output file paths to cwd-relative, forward-slash form for
// the luchta protocol. Absolute paths are made relative to `cwd`; already-
// relative paths are passed through. Results are deduped and sorted so a task's
// reported outputs are deterministic across runs.
export const relativizeOutputs = (
  cwd: string,
  files: Iterable<string>,
): string[] => {
  const out = new Set<string>();
  for (const file of files) {
    const rel = path.isAbsolute(file) ? path.relative(cwd, file) : file;
    out.add(rel.split(path.sep).join('/'));
  }
  return [...out].sort();
};
