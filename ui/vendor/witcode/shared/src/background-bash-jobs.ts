import {
  collectVisibleWitCodeBackgroundTaskControlItems,
  getWitCodeBackgroundTaskControlItemElapsedMs,
  isActiveWitCodeBackgroundTaskControlItem,
  parseWitCodeBackgroundTaskControlItems,
  type WitCodeBackgroundTaskControlItem,
  type WitCodeBackgroundTaskControlStatus,
} from "./background-task-controls.js";

export type WitCodeBackgroundBashJobStatus = WitCodeBackgroundTaskControlStatus;
export type WitCodeBackgroundBashJob = WitCodeBackgroundTaskControlItem & {
  taskKind: "bash";
};

export function parseWitCodeBackgroundBashJobs(value: unknown): WitCodeBackgroundBashJob[] {
  return parseWitCodeBackgroundTaskControlItems(value).filter(isBackgroundBashJob);
}

export function isActiveWitCodeBackgroundBashJob(job: WitCodeBackgroundBashJob): boolean {
  return isActiveWitCodeBackgroundTaskControlItem(job);
}

export function getWitCodeBackgroundBashJobElapsedMs(
  job: WitCodeBackgroundBashJob,
  now = Date.now(),
): number {
  return getWitCodeBackgroundTaskControlItemElapsedMs(job, now);
}

export function collectVisibleWitCodeBackgroundBashJobs(
  jobs: readonly WitCodeBackgroundBashJob[],
  now = Date.now(),
  thresholdMs = 30_000,
): Array<WitCodeBackgroundBashJob & { elapsedMs: number }> {
  return collectVisibleWitCodeBackgroundTaskControlItems(jobs, now, thresholdMs) as Array<
    WitCodeBackgroundBashJob & { elapsedMs: number }
  >;
}

function isBackgroundBashJob(job: WitCodeBackgroundTaskControlItem): job is WitCodeBackgroundBashJob {
  return job.taskKind === "bash";
}
