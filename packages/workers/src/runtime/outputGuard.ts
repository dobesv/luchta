export interface OutputGuard {
  // Write a fully-formed protocol line to the real stdout. The ONLY path
  // allowed to touch fd 1.
  protocolWrite(text: string): void;
  // Patch process.stdout/process.stderr.write so stray writes from library
  // code go to the err sink (worker diagnostics) instead of corrupting the
  // JSON protocol channel on fd 1.
  redirectGlobals(): void;
}

export const createOutputGuard = (
  realOut: (text: string) => void,
  realErr: (text: string) => void,
): OutputGuard => ({
  protocolWrite(text: string): void {
    realOut(text);
  },
  redirectGlobals(): void {
    const toErr = (
      chunk: string | Uint8Array,
      encoding?: unknown,
      callback?: unknown,
    ): boolean => {
      realErr(
        typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString(),
      );
      const cb = typeof encoding === 'function' ? encoding : callback;
      if (typeof cb === 'function') {
        (cb as () => void)();
      }
      return true;
    };
    process.stdout.write = toErr;
    process.stderr.write = toErr;
  },
});

// Build a guard whose real sinks are the process's true fd 1 / fd 2, captured
// before redirectGlobals() rewires them.
export const createProcessOutputGuard = (): OutputGuard => {
  const realStdout = process.stdout.write.bind(process.stdout);
  const realStderr = process.stderr.write.bind(process.stderr);
  return createOutputGuard(
    text => {
      realStdout(text);
    },
    text => {
      realStderr(text);
    },
  );
};
