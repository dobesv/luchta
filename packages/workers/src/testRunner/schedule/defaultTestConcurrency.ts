/**
 * One unit of capacity per spare CPU or per 2 GiB of RAM, whichever is scarcer,
 * and never below 4. Floored because Luchta takes subtask weights as u32, and a
 * weight derived from a fractional capacity gets the whole spawnSubtasks frame
 * rejected, so the package waits forever for grants.
 */
export const defaultTestConcurrency = (
  cpuCount: number,
  totalMemoryBytes: number,
): number => {
  const memorySlots = totalMemoryBytes / (1024 * 1024 * 1024 * 2);
  return Math.max(4, Math.floor(Math.min(cpuCount - 1, memorySlots)));
};
