import { afterEach, describe, expect, it, vi } from "vitest";
import {
  getProfileAvatarColorIndex,
  getProfileAvatarColors,
  getProfileAvatarInitial,
  PROFILE_AVATAR_PALETTE,
  readCachedComputerUsername,
  resolveComputerUsername,
  resolveProfileAvatar,
  resolveSidebarProfileDisplay,
  sanitizeComputerUsername,
  setCachedComputerUsernameForTest,
} from "@/lib/profileAvatar.js";

function relativeLuminance(hex: string): number {
  const channels = hex
    .slice(1)
    .match(/../g)!
    .map((pair) => parseInt(pair, 16) / 255)
    .map((value) => (value <= 0.03928 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4));
  return 0.2126 * channels[0]! + 0.7152 * channels[1]! + 0.0722 * channels[2]!;
}

function contrastRatio(first: string, second: string): number {
  const firstLuminance = relativeLuminance(first);
  const secondLuminance = relativeLuminance(second);
  const lighter = Math.max(firstLuminance, secondLuminance);
  const darker = Math.min(firstLuminance, secondLuminance);
  return (lighter + 0.05) / (darker + 0.05);
}

describe("profileAvatar palette", () => {
  it("provides 8–10 distinct color pairs", () => {
    expect(PROFILE_AVATAR_PALETTE.length).toBeGreaterThanOrEqual(8);
    expect(PROFILE_AVATAR_PALETTE.length).toBeLessThanOrEqual(10);
    const backgrounds = new Set(PROFILE_AVATAR_PALETTE.map((entry) => entry.background));
    expect(backgrounds.size).toBe(PROFILE_AVATAR_PALETTE.length);
  });

  it("keeps text and surface contrast readable in light and dark themes", () => {
    for (const entry of PROFILE_AVATAR_PALETTE) {
      expect(contrastRatio(entry.foreground, entry.background)).toBeGreaterThanOrEqual(4.5);
      // 深色主题侧栏背景约 #18181b，头像圆形需要保持可见的图形对比度。
      expect(contrastRatio(entry.background, "#18181b")).toBeGreaterThanOrEqual(3);
    }
  });
});

describe("getProfileAvatarInitial", () => {
  it("uses the first letter of the display name, uppercasing ASCII", () => {
    expect(getProfileAvatarInitial("admin")).toBe("A");
    expect(getProfileAvatarInitial("  alice")).toBe("A");
    expect(getProfileAvatarInitial("Bob")).toBe("B");
  });

  it("keeps the first CJK character", () => {
    expect(getProfileAvatarInitial("张三")).toBe("张");
    expect(getProfileAvatarInitial("  李四")).toBe("李");
  });

  it("skips punctuation/symbols and falls back when no letter or digit exists", () => {
    expect(getProfileAvatarInitial("_admin")).toBe("A");
    expect(getProfileAvatarInitial("😀 Alice")).toBe("A");
    expect(getProfileAvatarInitial("!!!", "?")).toBe("?");
    expect(getProfileAvatarInitial("😀", "?")).toBe("?");
    expect(getProfileAvatarInitial("   ", "?")).toBe("?");
    expect(getProfileAvatarInitial(null, "W")).toBe("W");
    expect(getProfileAvatarInitial(undefined, "W")).toBe("W");
  });

  it("handles non-ASCII case expansion deterministically", () => {
    expect(getProfileAvatarInitial("ß")).toBe("S");
  });
});

describe("profile avatar color mapping", () => {
  it("is deterministic and keyed by the initial", () => {
    const first = getProfileAvatarColors("Admin");
    const second = getProfileAvatarColors("Admin");
    expect(first).toEqual(second);
    expect(getProfileAvatarColors("alice")).toEqual(getProfileAvatarColors("Admin"));
    expect(getProfileAvatarColors("Bob")).not.toEqual(getProfileAvatarColors("Admin"));
  });

  it("spreads the first ten Latin initials across all palette colors", () => {
    const used = new Set<string>();
    for (let index = 0; index < PROFILE_AVATAR_PALETTE.length; index += 1) {
      const letter = String.fromCharCode(65 + index);
      used.add(getProfileAvatarColors(letter).background);
      expect(getProfileAvatarColorIndex(letter)).toBeGreaterThanOrEqual(0);
      expect(getProfileAvatarColorIndex(letter)).toBeLessThan(PROFILE_AVATAR_PALETTE.length);
    }
    expect(used.size).toBe(PROFILE_AVATAR_PALETTE.length);
  });

  it("maps CJK and fallback names deterministically into the palette", () => {
    const backgrounds = new Set(PROFILE_AVATAR_PALETTE.map((entry) => entry.background));
    expect(backgrounds.has(getProfileAvatarColors("张三").background)).toBe(true);
    expect(getProfileAvatarColors("张三")).toEqual(getProfileAvatarColors("张三"));
    expect(resolveProfileAvatar("", "W")).toEqual({
      initial: "W",
      colors: getProfileAvatarColors("W"),
    });
    expect(resolveProfileAvatar("   ", "?")).toEqual({
      initial: "?",
      colors: getProfileAvatarColors("?"),
    });
  });
});

describe("sanitizeComputerUsername", () => {
  it("trims, strips control/format characters and collapses whitespace", () => {
    expect(sanitizeComputerUsername("  Admin \t\r\n")).toBe("Admin");
    expect(sanitizeComputerUsername("bad\u0000\u202ename\n")).toBe("badname");
    expect(sanitizeComputerUsername("John   Doe")).toBe("John Doe");
    expect(sanitizeComputerUsername("\u200b\ufeff \n")).toBe("");
    expect(sanitizeComputerUsername("张三")).toBe("张三");
  });

  it("rejects invalid values and limits length", () => {
    expect(sanitizeComputerUsername(null)).toBe("");
    expect(sanitizeComputerUsername(undefined)).toBe("");
    expect(sanitizeComputerUsername(42)).toBe("");
    expect(sanitizeComputerUsername("a".repeat(200))).toBe("a".repeat(128));
  });
});

describe("resolveSidebarProfileDisplay", () => {
  const base = {
    loginHidden: true,
    authRestoring: false,
    loggedOutLabel: "本地使用",
  };

  it("uses account display name or username, falling back to WitCode", () => {
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        user: { id: "u1", username: "lin", displayName: "Lin Tao" },
      }),
    ).toMatchObject({
      kind: "account",
      badge: "Lin Tao",
      avatar: { initial: "L", colors: getProfileAvatarColors("L") },
    });
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        user: { id: "u2", username: "lin", displayName: "  " },
      }),
    ).toMatchObject({ kind: "account", badge: "lin" });
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        user: { id: "u3", username: " ", displayName: "" },
      }),
    ).toMatchObject({
      kind: "account",
      badge: "WitCode",
      avatar: { initial: "W" },
    });
  });

  it("shows the computer username instead of the local-mode label when logged out", () => {
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        computerUsername: "Admin",
        loggedOutLabel: "本地使用",
      }),
    ).toEqual({
      kind: "local",
      badge: "Admin",
      avatar: { initial: "A", colors: getProfileAvatarColors("A") },
    });
  });

  it("keeps a stable pending state while the username is being loaded", () => {
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        computerUsername: null,
        usernameLoading: true,
      }),
    ).toEqual({ kind: "pending", badge: "" });
  });

  it("keeps the OAuth restore loading state ahead of the computer username", () => {
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        computerUsername: "Admin",
        authRestoring: true,
      }),
    ).toEqual({ kind: "restoring", badge: "本地使用" });
  });

  it("falls back to the logged-out label when the username is unavailable or login is restored", () => {
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        computerUsername: "",
        usernameLoading: false,
      }),
    ).toEqual({ kind: "logged-out", badge: "本地使用" });
    expect(
      resolveSidebarProfileDisplay({
        ...base,
        loginHidden: false,
        computerUsername: "Admin",
        loggedOutLabel: "连接使用",
      }),
    ).toEqual({ kind: "logged-out", badge: "连接使用" });
  });
});

describe("resolveComputerUsername", () => {
  afterEach(() => {
    setCachedComputerUsernameForTest(null);
  });

  it("sanitizes the platform result and caches it across calls", async () => {
    setCachedComputerUsernameForTest(null);
    const getComputerUsername = vi.fn(async () => "  Admin\r\n ");
    const platform = { getComputerUsername };

    await expect(resolveComputerUsername(platform)).resolves.toBe("Admin");
    expect(readCachedComputerUsername()).toBe("Admin");
    await expect(resolveComputerUsername(platform)).resolves.toBe("Admin");
    expect(getComputerUsername).toHaveBeenCalledTimes(1);
  });

  it("shares one in-flight request across concurrent callers", async () => {
    setCachedComputerUsernameForTest(null);
    let resolveRequest!: (value: string) => void;
    const getComputerUsername = vi.fn(
      () =>
        new Promise<string>((resolve) => {
          resolveRequest = resolve;
        }),
    );
    const platform = { getComputerUsername };

    const first = resolveComputerUsername(platform);
    const second = resolveComputerUsername(platform);
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    resolveRequest("Alice");
    await expect(Promise.all([first, second])).resolves.toEqual(["Alice", "Alice"]);
    expect(getComputerUsername).toHaveBeenCalledTimes(1);
  });

  it("returns null for missing capabilities, invalid values and failures without caching", async () => {
    setCachedComputerUsernameForTest(null);
    await expect(resolveComputerUsername(null)).resolves.toBeNull();
    await expect(resolveComputerUsername({})).resolves.toBeNull();
    await expect(
      resolveComputerUsername({ getComputerUsername: async () => null as unknown as string }),
    ).resolves.toBeNull();
    expect(readCachedComputerUsername()).toBeNull();
    await expect(
      resolveComputerUsername({
        getComputerUsername: async () => {
          throw new Error("bridge unavailable");
        },
      }),
    ).resolves.toBeNull();
    expect(readCachedComputerUsername()).toBeNull();
    await expect(
      resolveComputerUsername({ getComputerUsername: async () => "  Bob " }),
    ).resolves.toBe("Bob");
  });
});
