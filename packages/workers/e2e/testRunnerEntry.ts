// The test runner worker, as a project's entry file would start it.
import { runWorkerMain } from '../src/index.ts';
import { createTestRunnerWorker, nodeTestRunner } from '../src/testRunner/index.ts';

runWorkerMain(createTestRunnerWorker({ runners: [nodeTestRunner()] }));
