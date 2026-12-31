import type { ChildProcess } from 'node:child_process';
import { killGraceMs, terminateProcessGroup } from './terminateProcessGroup.ts';

/**
 * Ends a child. Resolves once it has had every signal it will get, which
 * includes no SIGKILL to its group after `ended` aborts.
 */
export async function terminateChild(
  child: ChildProcess,
  ended: AbortSignal,
): Promise<void> {
  // Never started, or exited already.
  if (!child.pid || child.exitCode !== null || child.signalCode !== null) {
    return;
  }
  try {
    if (process.platform !== 'win32') {
      await terminateProcessGroup(child.pid, ended);
    } else {
      child.kill('SIGTERM');
      await new Promise(resolve => setTimeout(resolve, killGraceMs));
    }
  } catch {
    // Child exited between abort delivery and the kill call.
  }
}
