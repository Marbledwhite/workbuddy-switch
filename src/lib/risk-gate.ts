/**
 * 区分「账号真挂了」与「BS 自己的限流保护拦下了这次请求」。
 *
 * 页面约定（2026-12-27 用户要求）：
 * - 账号确实被上游吊销 / 需要重登 / 凭据不可用 ⇒ 红色（destructive）；
 * - BS 自身规则（并发、RPM、最小间隔、临时冷却）造成的拦截 ⇒ 黄色警告，
 *   不能让用户把自家限流误认成吊销。
 *
 * 目前后端在 credits / checkin 路径已不再做准入（不会产生这类报错）；本函数
 * 只作为兜底，识别历史或其它路径回传的「风控准入拦截：…」文案。
 */
export function isLocalRiskGateError(error: string | null | undefined): boolean {
  const text = error?.trim();
  if (!text) return false;
  return text.startsWith("风控准入拦截") || /rate limit reached|concurrency limit reached|account cooling until/i.test(text);
}
