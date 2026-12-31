interface NodeCoverageCount {
  line: number;
  count: number;
}

/** One entry of node:test's `test:coverage` `summary.files`. */
export interface NodeCoverageFile {
  path: string;
  lines: NodeCoverageCount[];
  functions: (NodeCoverageCount & { name: string })[];
  branches: NodeCoverageCount[];
}
