import { setTimeout as delay } from 'node:timers/promises';

/** How long a process has to act on SIGTERM. */
export const killGraceMs = 1000;

/** SIGKILL to whatever is left of the process group `pid` led. */
export const killProcessGroup = (pid: number): void => {
  try {
    process.kill(-pid, 'SIGKILL');
  } catch {
    // Nothing is left of it.
  }
};

/**
 * SIGTERM to the process group `pid` leads, then SIGKILL a second later unless
 * `ended` aborts first. Resolves once there is no more to send.
 */
export async function terminateProcessGroup(
  pid: number,
  ended: AbortSignal,
): Promise<void> {
  try {
    process.kill(-pid, 'SIGTERM');
  } catch {
    return;
  }
  try {
    await delay(killGraceMs, undefined, { signal: ended });
  } catch {
    return;
  }
  killProcessGroup(pid);
}
