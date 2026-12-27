import { describe, expect, it } from "vitest";

import { isLocalRiskGateError } from "@/lib/risk-gate";

describe("isLocalRiskGateError —— BS 自身限流拦截识别", () => {
  it("识别风控准入拦截文案", () => {
    expect(isLocalRiskGateError("风控准入拦截：per-account concurrency limit reached")).toBe(true);
    expect(isLocalRiskGateError("风控准入拦截：request rate limit reached")).toBe(true);
  });

  it("识别英文限流/冷却原因", () => {
    expect(isLocalRiskGateError("request rate limit reached")).toBe(true);
    expect(isLocalRiskGateError("account cooling until 1798357069364: 服务端返回 HTML 错误页")).toBe(true);
  });

  it("账号故障类错误不算本地限流", () => {
    expect(isLocalRiskGateError("需要重新登录")).toBe(false);
    expect(isLocalRiskGateError("session_revoked")).toBe(false);
    expect(isLocalRiskGateError("")).toBe(false);
    expect(isLocalRiskGateError(null)).toBe(false);
  });
});
