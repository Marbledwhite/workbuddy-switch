/**
 * 卡片凭据态的三级标识口径（2026-12-27）：
 *
 * - `accountRestricted`：账号级限制 / 封禁（深红）—— 只有上游给出账号级错误码/文案才写入；
 * - `sessionInvalidated`：会话被上游作废（红，文案明确「会话」而非账号）——
 *   裸 401 / 12153 触发，扫码重登即可恢复；
 * - `expired` / `needsRelogin`：既有的过期 / 一般需重登（红）；
 * - `null`：其余（由签到态接管徽章）。
 *
 * 优先级：账号受限 > 会话失效 > 过期 > 需重新登录。
 * 判据只看机器可读字段（`needsReloginReason === "session_revoked"`），不解析中文文案。
 */
import { SESSION_REVOKED_REASON, UNAUTHORIZED_REASON } from "@/lib/api";

export type CredentialBadgeKind =
  | "accountRestricted"
  | "sessionInvalidated"
  | "expired"
  | "needsRelogin";

export interface CredentialBadgeInput {
  needsRelogin?: boolean;
  needsReloginReason?: string | null;
  accountRestricted?: boolean;
  expiresAt?: number | null;
}

export function classifyCredentialBadge(
  input: CredentialBadgeInput,
  now: number = Date.now(),
): CredentialBadgeKind | null {
  if (input.accountRestricted === true) return "accountRestricted";
  if (
    input.needsRelogin === true &&
    input.needsReloginReason === SESSION_REVOKED_REASON
  ) {
    return "sessionInvalidated";
  }
  if (typeof input.expiresAt === "number" && input.expiresAt < now) return "expired";
  if (input.needsRelogin === true) return "needsRelogin";
  return null;
}

/**
 * 最近一次积分探测是否明确告诉我们「服务端拒绝了当前凭据」。
 *
 * 详情抽屉的「凭据」指标过去只看本地 `needsRelogin` / `expiresAt`，而卡片红字来自
 * **同一次积分探测**的 `unauthorized` / `session_revoked`。当 401 没有走 12153 吊销
 * 标记时，同一屏就会出现「被服务端拒绝」与「有效 / 可正常使用」互相打脸。
 * 这里只认机器可读的 `reason`，不解析 `error` 中文文案。
 */
export function creditRejectsCredential(
  credit?: { ok?: boolean; reason?: string | null } | null,
): boolean {
  if (!credit || credit.ok !== false) return false;
  return credit.reason === SESSION_REVOKED_REASON || credit.reason === UNAUTHORIZED_REASON;
}

/** 该会话存活时长（毫秒）：作废时刻 − 登录/最近刷新时刻；任一缺失或为负 ⇒ `null`。 */
export function sessionAliveMs(
  refreshedAt: number | null | undefined,
  revokedAt: number | null | undefined,
): number | null {
  if (typeof refreshedAt !== "number" || typeof revokedAt !== "number") return null;
  if (!Number.isFinite(refreshedAt) || !Number.isFinite(revokedAt)) return null;
  const delta = revokedAt - refreshedAt;
  return delta > 0 ? delta : null;
}

/** 把毫秒时长格式化成紧凑的 `7h06m` / `45m` / `2d3h`（用于「该会话存活 …」提示）。 */
export function formatSessionAlive(ms: number | null | undefined): string | null {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return null;
  const totalMinutes = Math.floor(ms / 60_000);
  if (totalMinutes < 1) return "<1m";
  const days = Math.floor(totalMinutes / 1440);
  const hours = Math.floor((totalMinutes % 1440) / 60);
  const minutes = totalMinutes % 60;
  if (days > 0) return `${days}d${hours}h`;
  if (hours > 0) return `${hours}h${String(minutes).padStart(2, "0")}m`;
  return `${minutes}m`;
}
