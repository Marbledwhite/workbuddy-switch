import { describe, expect, it } from "vitest";

import { normalizeGatewayPoolAccounts } from "@/lib/gateway";

describe("normalizeGatewayPoolAccounts —— 桌面保留标记", () => {
  it("保留 desktopReserved，缺省按 false，且不吞掉 excluded", () => {
    const rows = normalizeGatewayPoolAccounts([
      {
        uid: "u-desktop",
        name: "桌面号",
        status: "excluded",
        excluded: true,
        excludedNote: "desktop current account (reserved)",
        desktopReserved: true,
        credits: 3231,
        realm: "cn",
      },
      {
        uid: "u-other",
        name: "普通号",
        status: "available",
        credits: 2099,
        realm: "cn",
      },
    ]);

    expect(rows).toHaveLength(2);
    expect(rows[0].desktopReserved).toBe(true);
    expect(rows[0].excluded).toBe(true);
    expect(rows[1].desktopReserved).toBe(false);
    // 旧后端没有 desktopReserved 字段时不能把普通号误标成桌面保留。
    expect(rows[1].excluded).toBe(false);
  });
});
