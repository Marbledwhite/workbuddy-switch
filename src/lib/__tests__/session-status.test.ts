import { describe, expect, it } from "vitest";

import {
  classifyCredentialBadge,
  formatSessionAlive,
  sessionAliveMs,
} from "@/lib/session-status";

describe("classifyCredentialBadge —— 凭据态三级标识", () => {
  const now = 1_800_000_000_000;

  it("账号受限优先级最高（深红）", () => {
    expect(
      classifyCredentialBadge(
        {
          accountRestricted: true,
          needsRelogin: true,
          needsReloginReason: "session_revoked",
          expiresAt: now - 1,
        },
        now,
      ),
    ).toBe("accountRestricted");
  });

  it("会话失效只认机器可读 reason=session_revoked", () => {
    expect(
      classifyCredentialBadge(
        { needsRelogin: true, needsReloginReason: "session_revoked", expiresAt: now + 1 },
        now,
      ),
    ).toBe("sessionInvalidated");
    // 普通需重登 / 过期不算「会话失效」
    expect(
      classifyCredentialBadge({ needsRelogin: true, needsReloginReason: "刷新失败" }, now),
    ).toBe("needsRelogin");
    expect(classifyCredentialBadge({ expiresAt: now - 1 }, now)).toBe("expired");
    expect(classifyCredentialBadge({}, now)).toBeNull();
  });
});

describe("formatSessionAlive / sessionAliveMs", () => {
  it("按 天/时/分 紧凑输出", () => {
    expect(formatSessionAlive(7 * 3600_000 + 6 * 60_000)).toBe("7h06m");
    expect(formatSessionAlive(45 * 60_000)).toBe("45m");
    expect(formatSessionAlive(2 * 86400_000 + 3 * 3600_000)).toBe("2d3h");
    expect(formatSessionAlive(10_000)).toBe("<1m");
    expect(formatSessionAlive(null)).toBeNull();
    expect(formatSessionAlive(-5)).toBeNull();
  });

  it("存活时长 = 作废时刻 - 刷新时刻，负值/缺值不给", () => {
    expect(sessionAliveMs(1000, 5000)).toBe(4000);
    expect(sessionAliveMs(5000, 1000)).toBeNull();
    expect(sessionAliveMs(null, 5000)).toBeNull();
  });
});
