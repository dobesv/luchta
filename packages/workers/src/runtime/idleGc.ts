export interface IdleManagerOptions {
  idleMs: number;
  onIdle: () => void | Promise<void>;
  // When the last in-flight job finishes, run onIdle immediately — instead of
  // waiting out the idle timer — if this returns true. Used to reclaim memory
  // at a safe point (no jobs running) while still under pressure during a
  // continuously-busy run.
  shouldPurgeOnDrain?: () => boolean;
}

export interface IdleManager {
  jobStarted(): void;
  jobFinished(): void;
  touch(): void;
  stop(): void;
}

export const createIdleManager = (options: IdleManagerOptions): IdleManager => {
  let active = 0;
  let stopped = false;
  let timer: NodeJS.Timeout | undefined;

  const clear = (): void => {
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
  };

  // Invoke the idle hook (a cache purge) without letting a synchronous throw or
  // a rejected promise escape: either would reach the worker's
  // uncaughtException/unhandledRejection handlers and kill the process — the
  // opposite of what purge-on-drain is for. Awaiting inside the try also turns
  // a synchronous throw from onIdle() into a caught rejection.
  const safePurge = async (): Promise<void> => {
    try {
      await options.onIdle();
    } catch {
      // Purge failures are non-fatal; drop them and keep serving jobs.
    }
  };

  const arm = (): void => {
    clear();
    if (active > 0 || stopped || !(options.idleMs > 0)) {
      return;
    }
    // Keep collecting while still idle: re-arm after each purge settles.
    timer = setTimeout(
      () => void safePurge().finally(() => arm()),
      options.idleMs,
    );
    // Never keep the process alive just to GC; the worker exits on stdin EOF.
    timer.unref();
  };

  return {
    jobStarted(): void {
      active += 1;
      clear();
    },
    jobFinished(): void {
      active = Math.max(0, active - 1);
      // Nothing else is running now, so it's safe to reclaim heavy per-job
      // caches. Under memory pressure do it immediately rather than waiting out
      // the idle timer (which a busy run would never reach).
      if (active === 0 && options.shouldPurgeOnDrain?.()) {
        clear();
        void safePurge().finally(() => arm());
        return;
      }
      arm();
    },
    touch(): void {
      arm();
    },
    stop(): void {
      stopped = true;
      clear();
    },
  };
};
