// Example entry file for the test runner worker from `@dobesv/luchta-workers`,
// which runs each test file of a package's `node --test` script in a process of
// its own.
//
// Copy it to `tools/test-runner.mjs`, where the `nodeTest` worker in
// luchta-config.mts expects it, and add `@dobesv/luchta-workers` to the
// dependencies of your root package.json.

import { runWorkerMain } from '@dobesv/luchta-workers';
import {
  createTestRunnerWorker,
  nodeTestRunner,
} from '@dobesv/luchta-workers/test-runner';

runWorkerMain(
  createTestRunnerWorker({
    runners: [
      nodeTestRunner({
        // Kill a test file that runs for longer than this. The default is 10
        // minutes.
        // fileTimeoutMs: 2 * 60_000,
      }),
    ],
  }),
);
