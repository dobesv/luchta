import type { ResolveTask, WorkerRequest } from './protocol.ts';

export interface Target {
  cwd: string;
  packageName?: string;
  task?: string;
  taskArgs: string[];
  /** Per-task environment from the run request (empty for resolve). */
  env: Record<string, string>;
}

// Split a "pkg#task" scoped id. A leading "#" means the root workspace, so the
// package part is empty.
const splitId = (id: string): { pkg?: string; task?: string } => {
  const hash = id.indexOf('#');
  if (hash === -1) {
    return { task: id || undefined };
  }
  const pkg = id.slice(0, hash);
  const task = id.slice(hash + 1);
  return { pkg: pkg || undefined, task: task || undefined };
};

// Minimal quote-aware argv splitter for the command string.
export const splitArgs = (command: string): string[] => {
  const args: string[] = [];
  const pattern = /"([^"]*)"|'([^']*)'|(\S+)/g;
  let match: RegExpExecArray | null = pattern.exec(command);
  while (match !== null) {
    args.push(match[1] ?? match[2] ?? match[3] ?? '');
    match = pattern.exec(command);
  }
  return args;
};

export const targetFromRequest = (req: WorkerRequest): Target => {
  const { pkg, task } = splitId(req.id);
  return {
    cwd: req.cwd ?? process.cwd(),
    packageName: req.workspace || pkg,
    task,
    taskArgs: splitArgs(req.command),
    env: req.env ?? {},
  };
};

export const targetFromResolve = (req: ResolveTask): Target => {
  const { task } = splitId(req.id);
  return {
    cwd: req.cwd ?? process.cwd(),
    packageName: req.package,
    task: task ?? req.name,
    // luchta sends `command: ""` for a task with no explicit command, and treats
    // a blank command the same as none: the task's name is what runs.
    taskArgs: splitArgs(req.command?.trim() || req.name),
    env: {},
  };
};
