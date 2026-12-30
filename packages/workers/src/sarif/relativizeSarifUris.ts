import path from 'node:path';
import { fileURLToPath } from 'node:url';

// SARIF formatters (e.g. @microsoft/eslint-formatter-sarif) record each location
// as an absolute `file://` URI. Those are machine-specific — ugly in terminal
// output and non-portable across checkouts / CI uploads. Rewriting them to
// `baseDir`-relative paths keeps the report readable and reproducible.

interface UriHolder {
  uri?: string;
}

interface SarifResult {
  locations?: Array<{ physicalLocation?: { artifactLocation?: UriHolder } }>;
}

interface SarifRun {
  artifacts?: Array<{ location?: UriHolder }>;
  results?: SarifResult[];
}

interface SarifLog {
  runs?: SarifRun[];
}

const toForwardSlashes = (p: string): string => p.split(path.sep).join('/');

// Convert a `file://` URI to a baseDir-relative path; leave anything else
// (already-relative paths, http(s) help URIs) untouched.
const relativize = (uri: string, baseDir: string): string => {
  if (!uri.startsWith('file:')) {
    return uri;
  }
  try {
    return toForwardSlashes(path.relative(baseDir, fileURLToPath(uri)));
  } catch {
    return uri;
  }
};

const rewriteHolder = (
  holder: UriHolder | undefined,
  baseDir: string,
): void => {
  if (holder?.uri !== undefined) {
    holder.uri = relativize(holder.uri, baseDir);
  }
};

const rewriteResult = (result: SarifResult, baseDir: string): void => {
  for (const location of result.locations ?? []) {
    rewriteHolder(location.physicalLocation?.artifactLocation, baseDir);
  }
};

const rewriteRun = (run: SarifRun, baseDir: string): void => {
  for (const artifact of run.artifacts ?? []) {
    rewriteHolder(artifact.location, baseDir);
  }
  for (const result of run.results ?? []) {
    rewriteResult(result, baseDir);
  }
};

/**
 * Rewrite every `file://` location URI in a SARIF log to a path relative to
 * `baseDir`. Accepts and returns the SARIF as a JSON string.
 */
export const relativizeSarifUris = (sarif: string, baseDir: string): string => {
  const log = JSON.parse(sarif) as SarifLog;
  for (const run of log.runs ?? []) {
    rewriteRun(run, baseDir);
  }
  return JSON.stringify(log, null, 2);
};
