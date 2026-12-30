import { describeValue, TestTaskError } from '../errors.ts';
import { isPositiveInteger } from '../schedule/readPositiveInteger.ts';
import { sortTestUnits } from '../schedule/sortTestUnits.ts';
import type {
  PackagePlan,
  RunnerContext,
  ScriptCommand,
  TestRunner,
  TestTask,
  TestUnit,
} from '../types.ts';
import { finishPlans, runnerFailure, type RunnerPlan } from './finishPlans.ts';
import type { WorkerSettings } from './workerSettings.ts';

/** A unit with its weights settled and the plan it came from. */
export interface PlannedUnit {
  file: string;
  weight: number;
  subtaskWeight: number;
  unit: TestUnit;
  plan: PackagePlan;
}

export interface PackageTests {
  /** In runner order. */
  plans: RunnerPlan[];
  /** Every plan's units together, the largest file first. */
  units: PlannedUnit[];
}

/** The largest weight Luchta's protocol can carry. */
const maxWeight = 2 ** 32 - 1;

const toPlannedUnit = (
  unit: TestUnit | null | undefined,
  index: number,
  { runnerName, plan }: RunnerPlan,
): PlannedUnit => {
  const invalid = (problem: string): TestTaskError =>
    new TestTaskError(`test runner ${runnerName}: ${problem}`);
  if (!unit) {
    throw invalid(`units[${index}] is ${unit}, not a unit`);
  }
  if (typeof unit.file !== 'string') {
    throw invalid(
      `units[${index}].file must be a string, got ${describeValue(unit.file)}`,
    );
  }
  const weight = unit.weight ?? 1;
  const subtaskWeight = unit.subtaskWeight ?? weight;
  // Luchta rejects a whole spawnSubtasks frame over one bad weight, and the
  // package would then wait forever for its grants.
  for (const [name, value] of Object.entries({ weight, subtaskWeight })) {
    if (!isPositiveInteger(value) || value > maxWeight) {
      throw invalid(
        `${unit.file}: ${name} must be a positive integer up to ${maxWeight}, got ${value}`,
      );
    }
  }
  return { file: unit.file, weight, subtaskWeight, unit, plan };
};

const planFrom = async (
  runner: TestRunner,
  task: TestTask,
  ctx: RunnerContext,
): Promise<PackagePlan | undefined> => {
  try {
    return await runner.plan(task, ctx);
  } catch (error) {
    throw new TestTaskError(runnerFailure(runner.name, 'plan', error), {
      cause: error,
    });
  }
};

const uncoveredMessage = (
  { scripts, scriptName }: TestTask,
  uncovered: readonly ScriptCommand[],
): string => {
  const script = scripts[scriptName];
  if (script === undefined) {
    return `The package has no script "${scriptName}"`;
  }
  const commands = uncovered
    .map(({ text, unsupportedSyntax: syntax }) =>
      syntax === undefined
        ? `"${text}"`
        : `"${text}" (its "${syntax}" isn't supported)`,
    )
    .join(', ');
  return commands === ''
    ? `The script "${scriptName}" (${script}) has no command to run`
    : `No test runner covers ${commands} in the script "${scriptName}" (${script})`;
};

/**
 * Asks every runner for its part of the task. Throws when a command is left
 * over, unless `unrecognized` is `'pass'`, so that a task can't pass without
 * having run what its script says. When it throws, it has finished the plans it
 * was given; otherwise that is the caller's to do.
 */
export const planPackageTests = async (
  task: TestTask,
  runners: readonly TestRunner[],
  unrecognized: WorkerSettings['unrecognized'],
  ctx: RunnerContext,
): Promise<PackageTests> => {
  const plans: RunnerPlan[] = [];
  try {
    for (const runner of runners) {
      const plan = await planFrom(runner, task, ctx);
      if (plan) {
        plans.push({ runnerName: runner.name, plan });
        if (plan.units.length === 0) {
          ctx.stderr(`${runner.name}: no test files matched`);
        }
      }
    }
    const covered = new Set(plans.flatMap(({ plan }) => plan.commands));
    const uncovered = task.commands.filter(command => !covered.has(command));
    // A runner's empty plan must not pass a missing or blank script.
    const nothingToRun =
      task.commands.length === 0 &&
      plans.every(({ plan }) => plan.units.length === 0);
    if (uncovered.length > 0 || plans.length === 0 || nothingToRun) {
      const message = uncoveredMessage(task, uncovered);
      if (unrecognized === 'fail') {
        const names = runners.map(({ name }) => name).join(', ') || 'none';
        throw new TestTaskError(`${message}. Runners asked: ${names}`);
      }
      ctx.stderr(`Skipping what no runner covers. ${message}`);
    }
    // `Array.from` doesn't skip the holes of a sparse array.
    const units = plans.flatMap(runnerPlan =>
      Array.from(runnerPlan.plan.units, (unit, index) =>
        toPlannedUnit(unit, index, runnerPlan),
      ),
    );
    return { plans, units: sortTestUnits(units) };
  } catch (error) {
    await finishPlans(ctx, plans);
    throw error;
  }
};
