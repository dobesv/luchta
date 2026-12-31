import { appendFileSync } from 'node:fs';

/**
 * One local-queue event for a test unit.
 *
 * `capacity` is the budget the unit was admitted against: the queue's
 * concurrency, or the weight Luchta granted to the unit's subtask in subtask
 * mode.
 */
export interface TraceEvent {
  event: 'eligible' | 'started' | 'finished';
  mode: 'local' | 'subtask';
  package: string;
  file?: string;
  kind: string;
  weight: number;
  capacity: number;
  /** Local queue only: weight in flight right after this event. */
  inFlightWeight?: number;
  /** Subtask mode only: the subtask key the unit belongs to. */
  key?: string;
}

export type Trace = (unit: object, event: TraceEvent) => void;

/**
 * A trace that appends a JSONL event per call to the file at `path`, and does
 * nothing without one.
 *
 * Lines follow the local-trace format that Luchta's
 * `scripts/sched-trace-analyze.py --local-trace` reads: `t` (epoch seconds),
 * `ev` (`unit_eligible`, `unit_started`, `unit_finished`), `unit`, `weight`,
 * `capacity` and `scope`. The scope is one queue: the worker process for the
 * local queue, or one granted subtask in subtask mode. Other fields are extra
 * context the script ignores.
 */
export const createTrace = (path: string | undefined): Trace => {
  if (!path) {
    return () => {};
  }
  let failed = false;
  let nextUnitId = 0;
  const unitIds = new WeakMap<object, string>();

  // Units are identified by object, not by file, because several units can
  // share a path.
  const unitId = (unit: object): string => {
    let id = unitIds.get(unit);
    if (id === undefined) {
      nextUnitId += 1;
      id = `${process.pid}:${nextUnitId}`;
      unitIds.set(unit, id);
    }
    return id;
  };

  return (unit, { event, ...details }) => {
    const scope =
      details.mode === 'local'
        ? String(process.pid)
        : `${process.pid}:${details.package}#${details.key ?? ''}`;
    const record = {
      t: (performance.timeOrigin + performance.now()) / 1000,
      ev: `unit_${event}`,
      unit: unitId(unit),
      scope,
      ...details,
    };
    try {
      appendFileSync(path, `${JSON.stringify(record)}\n`);
    } catch (error) {
      // Tracing is diagnostic only; a bad path must not fail the tests.
      if (!failed) {
        failed = true;
        process.stderr.write(`test trace write failed: ${String(error)}\n`);
      }
    }
  };
};
