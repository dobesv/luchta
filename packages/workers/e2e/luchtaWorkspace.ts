import { execFile } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';

const repoRoot = resolve(import.meta.dirname, '../../..');

// Far above what a run needs, so only a hang reaches it.
const commandTimeoutMs = 60_000;

export const luchtaBin = (): string => {
  const path =
    process.env.LUCHTA_BIN || join(repoRoot, 'target/debug/luchta');
  if (!existsSync(path)) {
    throw new Error(
      `luchta binary not found at ${path}; run cargo build --workspace or set LUCHTA_BIN`,
    );
  }
  return path;
};

interface CommandResult {
  code: number;
  stdout: string;
  stderr: string;
}

// Rejects when the command can't start or is killed; a non-zero exit resolves.
const exec = (
  file: string,
  args: string[],
  cwd: string,
  env: Record<string, string>,
): Promise<CommandResult> =>
  new Promise((done, fail) => {
    execFile(
      file,
      args,
      { cwd, env, timeout: commandTimeoutMs, killSignal: 'SIGKILL' },
      (error, stdout, stderr) => {
        if (!error) {
          done({ code: 0, stdout, stderr });
        } else if (typeof error.code === 'number') {
          done({ code: error.code, stdout, stderr });
        } else {
          fail(
            new Error(`${error.message}\n${stdout}${stderr}`, { cause: error }),
          );
        }
      },
    );
  });

const git = async (
  dir: string,
  env: Record<string, string>,
  ...args: string[]
): Promise<void> => {
  const result = await exec('git', args, dir, env);
  if (result.code !== 0) {
    throw new Error(`git ${args.join(' ')} failed: ${result.stderr}`);
  }
};

/** File contents by workspace-relative path; `#!` files become executable. */
export type WorkspaceFiles = Record<string, string>;

const writeFiles = async (
  dir: string,
  files: WorkspaceFiles,
): Promise<void> => {
  for (const [name, content] of Object.entries(files)) {
    const path = join(dir, name);
    await mkdir(dirname(path), { recursive: true });
    await writeFile(path, content, {
      mode: content.startsWith('#!') ? 0o755 : 0o644,
    });
  }
};

export interface Workspace {
  dir: string;
  /** Run any command from the workspace root, in the workspace's environment. */
  exec(file: string, args: string[]): Promise<CommandResult>;
  /** `env` is added to the workspace's environment for this run. */
  luchta(args: string[], env?: Record<string, string>): Promise<CommandResult>;
  cleanup(): Promise<void>;
}

/** A temporary git repository holding `files`, all committed. */
export const createWorkspaceFromFiles = async (options: {
  files: WorkspaceFiles;
  /** Put ahead of the inherited PATH; relative ones are workspace-relative. */
  pathDirs?: string[];
}): Promise<Workspace> => {
  const root = await mkdtemp(join(tmpdir(), 'luchta-workers-e2e-'));
  const cleanup = (): Promise<void> =>
    rm(root, { recursive: true, force: true });
  const dir = join(root, 'workspace');
  const home = join(root, 'home');
  const temp = join(root, 'tmp');
  // Built from scratch so that no LUCHTA_* setting (shared cache, subtask
  // switch) of the developer's can change the result.
  const env = {
    PATH: [
      ...(options.pathDirs ?? []).map(path => resolve(dir, path)),
      process.env.PATH ?? '',
    ].join(delimiter),
    HOME: home,
    // Without it, tasks would use /tmp, which may not be writable.
    TMPDIR: temp,
  };

  try {
    await mkdir(home);
    await mkdir(temp);
    await writeFiles(dir, options.files);
    await git(dir, env, 'init', '--quiet');
    await git(dir, env, 'config', 'user.email', 'test@example.com');
    await git(dir, env, 'config', 'user.name', 'Test User');
    await git(dir, env, 'add', '.');
    await git(dir, env, 'commit', '--quiet', '-m', 'fixture');
  } catch (error) {
    await cleanup();
    throw error;
  }

  return {
    dir,
    exec: (file, args) => exec(file, args, dir, env),
    luchta: async (args, extraEnv) =>
      exec(luchtaBin(), args, dir, { ...env, ...extraEnv }),
    cleanup,
  };
};

/** A temporary git repository with one package, `a`, wired to worker `fx`. */
export const createWorkspace = async (options: {
  tasks: Record<string, object>;
  workerCommand: string;
}): Promise<Workspace> => {
  luchtaBin(); // Fail before creating anything when the binary is missing.
  const { tasks, workerCommand } = options;
  const config = JSON.stringify({
    // Fixed so that subtasks have room whatever the host's CPU count.
    concurrency: { maxWeight: 4 },
    workers: { fx: { command: workerCommand } },
    tasks,
  });
  const scripts = Object.fromEntries(
    Object.keys(tasks).map(name => [name, `echo ${name}`]),
  );

  return createWorkspaceFromFiles({
    files: {
      'package.json': JSON.stringify({
        name: 'root',
        private: true,
        workspaces: ['packages/*'],
      }),
      'packages/a/package.json': JSON.stringify({
        name: 'a',
        version: '1.0.0',
        scripts,
      }),
      'packages/a/src.txt': 'a\n',
      'luchta-config.sh': `#!/bin/sh\ncat <<'EOF'\n${config}\nEOF\n`,
    },
  });
};
