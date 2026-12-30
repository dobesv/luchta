// Worker for the end-to-end tests; the task's `command` picks its behaviour.
import {
  runWorkerMain,
  targetFromRequest,
  type JobContext,
  type Worker,
} from '../src/index.ts';

const runSubtasks = (ctx: JobContext): Promise<number> | number => {
  const { subtasks } = ctx;
  if (!subtasks) {
    ctx.stdout('no subtasks offered');
    return 0;
  }

  const pending = new Set(['one', 'two']);
  return new Promise(resolve => {
    subtasks.spawn([...pending].map(key => ({ key, weight: 1 })));
    subtasks.onGrant(grant => {
      ctx.stdout(`granted ${grant.key}`);
      subtasks.done(grant);
      pending.delete(grant.key);
      if (pending.size === 0) {
        resolve(0);
      }
    });
  });
};

const worker: Worker = {
  async run(req, ctx) {
    const [command] = targetFromRequest(req).taskArgs;
    switch (command) {
      case 'plain':
        ctx.stdout('fixture plain ok');
        return 0;
      case 'fail':
        ctx.stderr('fixture failure detail');
        return 3;
      case 'report':
        ctx.report('note.txt', 'text/plain', 'fixture report body');
        return 0;
      case 'subtasks':
        return runSubtasks(ctx);
      default:
        ctx.stderr(`fixture worker: unknown command ${command}`);
        return 2;
    }
  },
};

runWorkerMain(worker);
