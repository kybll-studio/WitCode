import type { WitCodeBackgroundTaskControlItem } from "./background-task-controls.js";

export function mergeWitCodeBackgroundTaskControlItems(
  current: readonly WitCodeBackgroundTaskControlItem[],
  updates: readonly WitCodeBackgroundTaskControlItem[],
): WitCodeBackgroundTaskControlItem[] {
  const jobsById = new Map(current.map((job) => [job.jobId, job] as const));
  for (const job of updates) {
    jobsById.set(job.jobId, job);
  }
  return Array.from(jobsById.values());
}
