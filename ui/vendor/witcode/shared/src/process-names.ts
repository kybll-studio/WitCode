const WITCODE_PROCESS_PREFIX = "witcode";
const MAX_PROCESS_NAME_SEGMENT_LENGTH = 24;

function sanitizeProcessNameSegment(value: string | null | undefined): string | null {
  if (!value) {
    return null;
  }

  const normalized = value
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  if (!normalized) {
    return null;
  }

  return normalized.slice(0, MAX_PROCESS_NAME_SEGMENT_LENGTH);
}

function joinWitCodeProcessName(...segments: Array<string | null | undefined>): string {
  const sanitizedSegments = segments
    .map((segment) => sanitizeProcessNameSegment(segment))
    .filter((segment): segment is string => Boolean(segment));
  return [WITCODE_PROCESS_PREFIX, ...sanitizedSegments].join("-");
}

function pickWorkspaceTag(workspacePath: string | null | undefined): string | undefined {
  const trimmedPath = workspacePath?.trim();
  if (!trimmedPath) {
    return undefined;
  }

  const parts = trimmedPath.split(/[\\/]+/).filter(Boolean);
  return parts.at(-1) ?? trimmedPath;
}

export function formatWitCodeMainProcessName(): string {
  return joinWitCodeProcessName("main");
}

export function formatWitCodeGpuProcessName(): string {
  return joinWitCodeProcessName("gpu");
}

export function formatWitCodeHostProcessName(label?: string): string {
  return joinWitCodeProcessName("host", label);
}

export function formatWitCodeRendererProcessName(windowTitle?: string): string {
  const normalizedTitle = windowTitle?.trim();
  if (!normalizedTitle || normalizedTitle === "WitCode") {
    return joinWitCodeProcessName("renderer", "main");
  }

  if (normalizedTitle === "Resource Manager") {
    return joinWitCodeProcessName("renderer", "resource-manager");
  }

  const remoteWindowPrefix = "WitCode - ";
  if (normalizedTitle.startsWith(remoteWindowPrefix)) {
    return joinWitCodeProcessName(
      "renderer",
      "remote",
      normalizedTitle.slice(remoteWindowPrefix.length),
    );
  }

  return joinWitCodeProcessName("renderer", normalizedTitle);
}

export function formatWitCodeAgentProcessName(provider: string, workspacePath?: string): string {
  return joinWitCodeProcessName("agent", provider, pickWorkspaceTag(workspacePath));
}

export function formatWitCodeUtilityProcessName(name?: string, type = "utility"): string {
  return joinWitCodeProcessName(type, name);
}
