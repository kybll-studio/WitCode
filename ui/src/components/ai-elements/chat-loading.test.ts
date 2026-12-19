import { describe, expect, it } from "vitest";
import { ORB_POINT_COUNT, ORB_SPHERE, ORB_W_POINTS, ORB_W_TARGETS } from "./chat-loading.js";

type GridPoint = readonly [number, number];

const points: GridPoint[] = ORB_W_POINTS.map(([x, y]) => [x, y] as const);
const pointKey = (x: number, y: number) => `${x},${y}`;
const pointSet = new Set(points.map(([x, y]) => pointKey(x, y)));

function pointsAtRow(y: number): number[] {
  return points
    .filter(([, py]) => py === y)
    .map(([px]) => px)
    .sort((a, b) => a - b);
}

function columnTopY(x: number): number {
  return Math.min(...points.filter(([px]) => px === x).map(([, py]) => py));
}

describe("ChatLoadingOrbs 的 W 点阵几何", () => {
  it("落在与球心一致的 2 单位网格内且无重复点", () => {
    expect(points.length).toBe(22);
    expect(pointSet.size).toBe(points.length);
    for (const [x, y] of points) {
      expect(Number.isInteger(x)).toBe(true);
      expect(Number.isInteger(y)).toBe(true);
      // 网格沿用原字形：x=3..17 的奇数列、y=4..16 的偶数行，相邻点间距 2。
      expect(x).toBeGreaterThanOrEqual(3);
      expect(x).toBeLessThanOrEqual(17);
      expect(x % 2).toBe(1);
      expect(y).toBeGreaterThanOrEqual(4);
      expect(y).toBeLessThanOrEqual(16);
      expect(y % 2).toBe(0);
    }
  });

  it("关于 x=10 左右对称且包围盒以 (10, 10) 居中", () => {
    for (const [x, y] of points) {
      expect(pointSet.has(pointKey(20 - x, y))).toBe(true);
    }
    const xs = points.map(([x]) => x);
    const ys = points.map(([, y]) => y);
    expect(Math.min(...xs)).toBe(3);
    expect(Math.max(...xs)).toBe(17);
    expect(Math.min(...ys)).toBe(4);
    expect(Math.max(...ys)).toBe(16);
    expect(Math.min(...xs) + Math.max(...xs)).toBe(20);
    expect(Math.min(...ys) + Math.max(...ys)).toBe(20);
  });

  it("底部只有两个对称低点，中间有高于底部的局部峰", () => {
    const bottomRow = pointsAtRow(16);
    expect(bottomRow).toEqual([7, 13]);
    expect(bottomRow).toHaveLength(2);
    expect(bottomRow.filter((x) => x < 10)).toHaveLength(1);
    expect(bottomRow.filter((x) => x > 10)).toHaveLength(1);

    // 中间双峰 (9,6)/(11,6)：是中间两列的最高点，且高于底部低点。
    expect(pointsAtRow(6)).toEqual([3, 9, 11, 17]);
    expect(columnTopY(9)).toBe(6);
    expect(columnTopY(11)).toBe(6);
    expect(columnTopY(9)).toBeLessThan(columnTopY(7));
    expect(columnTopY(11)).toBeLessThan(columnTopY(13));

    // 两侧外顶点最高（y=4），与品牌 W 中间峰略低于两侧顶点的比例一致。
    expect(pointsAtRow(4)).toEqual([3, 17]);
  });

  it("四笔画结构逐行收拢，不是 Z 的横杠+斜线", () => {
    // y=6..12 每行各 4 点（左右各两条笔画），y=14..16 已汇合到底部两点。
    expect(pointsAtRow(6)).toHaveLength(4);
    expect(pointsAtRow(8)).toEqual([5, 9, 11, 15]);
    expect(pointsAtRow(10)).toEqual([5, 9, 11, 15]);
    expect(pointsAtRow(12)).toEqual([5, 7, 13, 15]);
    expect(pointsAtRow(14)).toEqual([7, 13]);
    expect(pointsAtRow(16)).toEqual([7, 13]);
    // 原 Z 的顶行 y=4 有 7 个连续点；W 顶行只剩左右外侧顶点，没有横向长杠。
    expect(pointsAtRow(4)).toHaveLength(2);
  });
});

describe("ORB_W_TARGETS 目标索引映射", () => {
  it("每个目标索引都落在 0..104 内且唯一", () => {
    const keys = [...ORB_W_TARGETS.keys()];
    expect(keys).toHaveLength(points.length);
    expect(new Set(keys).size).toBe(points.length);
    for (const key of keys) {
      expect(Number.isInteger(key)).toBe(true);
      expect(key).toBeGreaterThanOrEqual(0);
      expect(key).toBeLessThan(ORB_POINT_COUNT);
      expect(key).toBeLessThanOrEqual(104);
    }
    // 索引随点序严格递增，保证映射规则未被破坏。
    for (let index = 1; index < keys.length; index += 1) {
      expect(keys[index]).toBeGreaterThan(keys[index - 1]!);
    }
  });

  it("按原规则 floor(i * 105 / N) 映射并完整覆盖所有 W 点", () => {
    ORB_W_POINTS.forEach((point, index) => {
      const key = Math.floor((index * ORB_POINT_COUNT) / ORB_W_POINTS.length);
      expect(ORB_W_TARGETS.get(key)).toBe(point);
    });
    const mapped = new Set(
      [...ORB_W_TARGETS.values()].map(([x, y]) => pointKey(x, y)),
    );
    expect(mapped).toEqual(pointSet);
    expect(mapped.size).toBe(points.length);
  });
});

describe("ORB_SPHERE 球面几何保持不变", () => {
  it("仍为 105 个单位球面点", () => {
    expect(ORB_POINT_COUNT).toBe(105);
    expect(ORB_SPHERE).toHaveLength(105);
    for (const [x, y, z] of ORB_SPHERE) {
      expect(x * x + y * y + z * z).toBeCloseTo(1, 9);
      expect(y).toBeGreaterThanOrEqual(-1);
      expect(y).toBeLessThanOrEqual(1);
    }
    expect(ORB_SPHERE[0]![1]).toBe(1);
    expect(ORB_SPHERE[ORB_SPHERE.length - 1]![1]).toBe(-1);
  });
});
