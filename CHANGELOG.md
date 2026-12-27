# Changelog

本仓库的发布线：**基于 [NextAgentX/qoder-trae-workbuddy-switch](https://github.com/NextAgentX/qoder-trae-workbuddy-switch) `main` 的本地加固版**。
标签命名：`v<上游基线或日期>-owner-guard-v2`。本文件遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 风格。

## [v2026.12.272330-owner-guard-v2] — 2026-12-27

裸 401/403 的处置从「整池暂停」改为「单号隔离」，并给账号卡片加上三级凭据态。

### Changed

- **裸 401/403 单号隔离**（`crates/buddy-switch-gateway/src/routes/relay.rs`）：不再整池暂停 15 分钟。
  仅把当前账号标记 `needs_relogin` + `needs_relogin_reason=session_revoked` + `session_revoked_at`，
  网关池按 `needs_relogin` 硬过滤只跳过该号；本请求仍不换号，其它账号照常可用。
  配置键 `auth_reject_pool_cooldown_ms` 仍被解析（兼容旧配置），但不再触发整池暂停。
- **12153 / Offline user session**：同样落 `session_revoked_at`（单号隔离 + 卡片可显示存活时长）。

### Added

- **账号级受限 / 封禁**（保守判定）：仅当上游 401/403 拒绝体命中明确账号级短语（如 `account banned`、
  `账号已被封禁`）才写 `account_restricted` + `account_restricted_reason`，卡片走深红「账号受限」态；
  APISIX 裸 401 HTML / 12153 仍视为会话级。
- **账号元数据**：`account_meta` 新增 `sessionRevokedAt`、`accountRestricted`、`accountRestrictedReason`；
  刷新成功 / 重登 / 桌面镜像恢复时清理 `session_revoked_at`。
- **卡片三级凭据态**（`src/lib/session-status.ts`）：账号受限（深红）> 会话已失效（红）> 过期 > 需重登；
  会话失效时显示作废时间、该会话存活时长（`refreshedAt` → `sessionRevokedAt`）与「立即重登」入口。
  附 vitest 用例 `src/lib/__tests__/session-status.test.ts`。

## [v2026.12.27-owner-guard-v2] — 2026-12-27

首个公开版本。基线：上游 `main` @ `c985474c`（上游发布 `v2026.12.261518`）。仓库已重写为「上游历史 + 单个整理提交」，历史中的个人路径/账号昵称已清理。

### Added

- **桌面独占守卫 v2**（`crates/buddy-switch-core/src/modules/desktop_guard.rs` 及相关钩子）
  - WorkBuddy 桌面端在线时**冻结**账号：不刷新 token、不进网关池、不签到、不积分、不探测；退出桌面端约 2.5s 自动解冻并推送前端刷新事件。
  - 离线时只标记不冻结；刷新成功后回写桌面认证文件（带代次保护，客户端认证文件更新时跳过回写）。
  - 启动占位与确认、凭据只读镜像/信封解锁、切换钩子与对账。
- **更新流程加固**：自动检查更新间隔 30 分钟 → 6 小时；发现上游新版本时弹窗禁用官方「立即升级」（会覆盖守卫），改为「复制同步指令」+「稍后升级」；配套一键同步脚本 `scripts/desktop-guard/sync-upstream-v2.sh`。
- **网关加固**
  - `auth_reject_pool_cooldown_ms`（默认 `900000`，可配置，0=关闭）：收到裸 401/403 时**整池暂停** 15 分钟，不再自动换号扩散（换号对会话级回收无效，只会把同批账号一起送走）。
  - 限速/并发/间隔类准入失败改为等待重试（`admit_request_with_wait`，每 250ms 重试最多 60s），超时才回 429；`AuthRejected` 不再触发请求内换号。
  - 恢复账号级失败（额度/限流/模型封禁/上游抖动/会话失效）请求内换号。
- **签到/积分**：绕过网关风险准入（`checkin` / `credits` 不再被限速门槛拦成「风控拦截」误报），仍记录平台响应用于冷却判断。
- **界面**：真故障（需重登 / 过期 / 会话吊销 / 上游 401）保持红色；BS 自身限流/暂停/并发保护改为**橙黄警告**（`src/lib/risk-gate.ts`），避免与账号失效混淆。
- **文档**：`DISCLAIMER.md`、`SECURITY.md`、`CHANGELOG.md`、`docs/guides/UPGRADE-V2.md`、`docs/guides/DESKTOP-OWNER-GUARD.md`。

### Changed

- 账号卡片显示脱敏绑定手机号、凭据刷新节律提示（基于上游后续提交）。
- 首页/账号页展示桌面冲突标记与守卫冻结状态。

### 说明

- 本仓库不包含任何账号、密钥或 token。证书/更新签名等密钥不在仓库内。
- 使用前请阅读 [DISCLAIMER.md](./DISCLAIMER.md)；商业使用不被许可（PolyForm Noncommercial 1.0.0）。
- 本版本仅为个人学习与自有账号管理场景下的技术实验，与上游及任何产品官方无关。
