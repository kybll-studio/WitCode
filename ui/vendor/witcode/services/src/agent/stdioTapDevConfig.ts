import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { WitCodeStdioTapDevState } from "@witcode/shared";
import { getAppConfigDir } from "#src/paths.js";
import { isEffectiveDevelopmentNodeEnv } from "#src/runtime-tools/nodeEnv.js";

interface WitCodeStdioTapStateFile {
  enabled?: boolean;
}

export function isWitCodeStdioTapDevVisible(): boolean {
  return isEffectiveDevelopmentNodeEnv();
}

export function getWitCodeStdioTapDevDir(): string {
  return join(getAppConfigDir(), "dev");
}

export function getWitCodeStdioTapDevLogDir(): string {
  return join(getWitCodeStdioTapDevDir(), "stdio-traffic");
}

export function getWitCodeStdioTapDevStatePath(): string {
  return join(getWitCodeStdioTapDevDir(), "witcode-stdio-tap.json");
}

function readStateFile(path: string): WitCodeStdioTapStateFile {
  if (!existsSync(path)) {
    return {};
  }

  try {
    const parsed = JSON.parse(readFileSync(path, "utf-8")) as unknown;
    return parsed && typeof parsed === "object" ? (parsed as WitCodeStdioTapStateFile) : {};
  } catch {
    return {};
  }
}

export function readWitCodeStdioTapDevState(): WitCodeStdioTapDevState {
  const visible = isWitCodeStdioTapDevVisible();
  const statePath = getWitCodeStdioTapDevStatePath();
  const fileState = readStateFile(statePath);
  return {
    enabled: visible && fileState.enabled === true,
    visible,
    logDir: getWitCodeStdioTapDevLogDir(),
    statePath,
  };
}

export function setWitCodeStdioTapDevEnabled(enabled: boolean): WitCodeStdioTapDevState {
  const visible = isWitCodeStdioTapDevVisible();
  const statePath = getWitCodeStdioTapDevStatePath();
  mkdirSync(getWitCodeStdioTapDevDir(), { recursive: true });
  writeFileSync(
    statePath,
    `${JSON.stringify(
      {
        // 开发态 stdio 抓包是高频原始协议帧，只能通过显式开关写旁路文件，避免误进生产日志。
        enabled: visible && enabled,
        updatedAt: new Date().toISOString(),
      },
      null,
      2,
    )}\n`,
  );
  return readWitCodeStdioTapDevState();
}
