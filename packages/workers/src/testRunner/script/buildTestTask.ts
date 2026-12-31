import { readFile } from 'node:fs/promises';
import path from 'node:path';
import type { Target } from '../../runtime/target.ts';
import type { TestTask } from '../types.ts';
import { scriptCommands } from './scriptCommands.ts';

interface Manifest {
  name?: string;
  scripts: Record<string, string>;
}

export const readManifest = async (cwd: string): Promise<Manifest> => {
  const file = path.join(cwd, 'package.json');
  try {
    const { name, scripts } = JSON.parse(
      await readFile(file, 'utf8'),
    ) as Partial<Manifest>;
    return { name, scripts: scripts ?? {} };
  } catch (cause) {
    throw new Error(`Cannot read ${file}: ${(cause as Error).message}`, { cause });
  }
};

/** Reads the package script that a task's request names. */
export const buildTestTask = async (target: Target): Promise<TestTask> => {
  const { scripts } = await readManifest(target.cwd);
  const scriptName = target.taskArgs.join(' ');
  const commands = scriptCommands(scripts, scriptName, target.env);
  return { target, scripts, scriptName, commands };
};
