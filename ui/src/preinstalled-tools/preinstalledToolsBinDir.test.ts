import { join } from "node:path";
import { describe, expect, it } from "vitest";
import {
  resolveLocalPreinstalledToolsBinDir,
  resolvePreinstalledToolsBinDir,
  resolvePreinstalledToolsBinDirFromEnvironment,
} from "@witcode/shared/preinstalled-tools/node";

describe("preinstalled tools bin directory resolution", () => {
  it("resolves release from WITCODE_RUNTIME_ENV with production/preview flavors", () => {
    expect(
      resolvePreinstalledToolsBinDirFromEnvironment({
        dataRoot: "/data",
        env: {},
        productFlavor: "production",
      }),
    ).toBe(resolvePreinstalledToolsBinDir({ dataRoot: "/data", release: "production" }));
    expect(
      resolvePreinstalledToolsBinDirFromEnvironment({
        dataRoot: "/data",
        env: {},
        productFlavor: "preview",
      }),
    ).toBe(join("/data", "preinstalled-tools", "preview", "bin"));
    expect(
      resolvePreinstalledToolsBinDirFromEnvironment({
        dataRoot: "/data",
        env: { WITCODE_RUNTIME_ENV: "development" },
        productFlavor: "production",
      }),
    ).toBe(join("/data", "preinstalled-tools", "development", "bin"));
  });

  it("prefers explicit desktop injection over data-root environment resolution", () => {
    expect(
      resolveLocalPreinstalledToolsBinDir({
        configuredBinDir: "  C:\\tools\\bin  ",
        dataRoot: "/ignored",
        env: {},
      }),
    ).toBe("C:\\tools\\bin");
    expect(
      resolveLocalPreinstalledToolsBinDir({
        env: {
          WITCODE_PREINSTALLED_TOOLS_DATA_ROOT: "/appdata",
          WITCODE_RUNTIME_ENV: "production",
        },
      }),
    ).toBe(join("/appdata", "preinstalled-tools", "production", "bin"));
    expect(
      resolveLocalPreinstalledToolsBinDir({
        dataRoot: "/explicit-root",
        env: {
          WITCODE_PREINSTALLED_TOOLS_DATA_ROOT: "/ignored",
          WITCODE_RUNTIME_ENV: "development",
        },
      }),
    ).toBe(join("/explicit-root", "preinstalled-tools", "development", "bin"));
    expect(resolveLocalPreinstalledToolsBinDir({ env: {} })).toBeUndefined();
    expect(resolveLocalPreinstalledToolsBinDir({ configuredBinDir: "   ", env: {} })).toBeUndefined();
  });
});
