import { describe, expect, it } from "vitest";

import { creditStaggerDelayMs } from "@/stores/accounts";

/**
 * C 类改造：批量取积分的起步错峰。
 *
 * 旧行为 `Promise.all(toFetch.map(...))` 会在同一毫秒把所有账号打向上游
 * （日志里「同秒 3 个号 × 3 次积分查询」）。现在按 index 拉开起步时间，
 * 上限封顶，避免账号很多时拖慢 UI。
 */
describe("creditStaggerDelayMs —— 批量积分查询起步错峰", () => {
  it("第一个账号不延迟，后续按固定步长递增", () => {
    expect(creditStaggerDelayMs(0)).toBe(0);
    expect(creditStaggerDelayMs(1)).toBe(1200);
    expect(creditStaggerDelayMs(2)).toBe(2400);
    expect(creditStaggerDelayMs(3)).toBe(3600);
  });

  it("延迟封顶在 4500ms，账号再多也不会无限拖长", () => {
    expect(creditStaggerDelayMs(4)).toBe(4500);
    expect(creditStaggerDelayMs(50)).toBe(4500);
  });

  it("非法下标退化到 0（不产生 NaN / 负延时）", () => {
    expect(creditStaggerDelayMs(-3)).toBe(0);
    expect(creditStaggerDelayMs(Number.NaN)).toBe(0);
  });
});
