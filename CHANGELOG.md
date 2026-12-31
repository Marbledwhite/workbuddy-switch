# Changelog

本仓库的发布线：**基于 [NextAgentX/qoder-trae-workbuddy-switch](https://github.com/NextAgentX/qoder-trae-workbuddy-switch) `main` 的本地加固版**。
标签命名：`v<上游基线或日期>-owner-guard-v2`。本文件遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 风格。

## [v2026.12.312143-owner-guard] — 2027-01-01

上游基线同步到 NextAgentX `v2026.12.312143`（合入 6 个上游提交：PR #400 / #401），并保留/适配桌面独占守卫 V2 与网关加固。

### Added

- **「重新登录」入口（上游 PR #401 / #397）**：账号卡「更多」菜单与详情抽屉新增扫码重登录，不必删号重加；新凭据覆盖现有记录并清除「需重新登录」标记；账号页、聚合账号页均已接入。
- **外部平台作用域显示账号名（#398）**：豆包 / Loomy / 小浣熊 / MiniMax 作用域在顶栏显示账号展示名。

### Fixed

- **回收站恢复后残留 `needs_relogin`（#397）**：恢复并覆盖凭据后清掉旧标记，并带入本次扫码的 `refreshedAt`。
- **自动签到默认值统一为 opt-in 关闭（#398）**：WorkBuddy 自动签到默认改为关闭，与 Trae / Qoder 对齐；已有配置中的显式值不变。
- **401 会话吊销归因（#351）**：网关 401 且响应头 `www-authenticate` 含 `Session has been revoked` 时，错误信息带上该标记便于日志/台账归因；仍保守走短冷却、不判死账号。fork 的熔断器仍按裸 401/403/12153 计数，不受影响。

### 守卫适配

- `schedule.rs` 合并冲突：保留本 fork 的抖动默认 10 分钟（按账号错峰）与全部 `desktop_guard` 钩子，采用上游 `checkin_enabled: false` 默认；相关单测显式打开签到并继续关闭抖动以保持确定性。
- 版本号（`package.json` / `src-tauri/tauri.conf.json` / workspace crates）随上游升至 `2026.12.312143`。

## [v2026.12.301751-owner-guard] — 2026-12-31

上游基线同步到 NextAgentX `v2026.12.301751`（合入 54 个上游提交），并保留/适配桌面独占守卫 V2 与网关加固。

### Added

- **统一多客户端凭据持有者（上游 PR #390）**：`credential_holders` 统一层覆盖 WorkBuddy 桌面端、CodeBuddy IDE（国内/国际）、VS Code 扩展、JetBrains 插件、CodeBuddy CLI（文件/env）；刷新前统一观测与回捕、轮换后广播所有同 uid 持有者；刷新链路加入跨进程文件锁并在锁内重读最新代次；同账号持有者正在运行时本轮跳过轮换。
- **Codex 进度消息自动补救推理**：`BUDDY_SWITCH_CODEX_CONTINUATION=auto|prompt|off`，流式响应仅有进度承诺而无工具调用时追加一次推理（工具声明/参数校验、同轮同参去重、`write_stdin` 只读轮询限制）。
- **外部平台与聚合账号**：Loomy 每日签到对齐官方 workspace 接口并支持随机延迟/洗牌/错峰；豆包签到失败当天可重试；小浣熊接入官方当日积分消耗；聚合账号页新增商汤小浣熊；外部平台网关限流换号与错误归因优化（PR #389）。

### Fixed

- **外部平台刷新**：刷新余额后停用账号开关被误显示为启用（PR #396）；刷新接口补齐 `error` 与诊断字段，避免合并后残留旧状态。
- **WorkBuddy / CodeBuddy 会话**：关联预览批量查行与摘要缓存（#381）；复制补齐目标账号 space 并归一 cwd（#375）；支持 CodeBuddy CN 会话复制；CodeBuddy 限流信息显示在客户端限流列表。
- **其它**：定时任务抖动加入设备盐并细化到毫秒（#308）；备份导入隔离损坏账号库（#383）；最后一把 API Key 二次确认；Trae agent v3 `available_tool_list` 固定 16 项（#367）；更新弹窗页头拆分（#284）。
- **V2 守卫适配**：保留桌面独占守卫（冻结/离线回写/网关桌面保留/切换钩子）与网关加固（吊销熔断、按 uid 连接池、刷新响应丢失防重放、心跳新鲜跳过保活、每账号 CN 指纹与错峰积分、设备令牌）；刷新链路同时保留 `should_block_refresh`、`handoff_pending` 对齐校验与桌面回写，并与上游 `credential_holders` 统一层合并。
- **测试**：修正脱敏手机号测试期望（`13800138000 → 138****8000`、`13900139000 → 139****9000`），与实现一致。

### 说明

- DSH 的 `dsh-connect-workbuddy` 插件是独立进程与独立凭据库，不在 BS 桌面守卫控制范围内；同时使用请使用不同账号，并各自遵守对应工具的只读/冻结说明。
- 发布安装包为脱敏构建：仅打包程序本体、前端资源、运行时 DLL 与更新清单，不含开发机账号数据、凭据、日志、配置或本机路径。

## [v2026.12.292342-owner-guard] — 2026-12-29

网关账号池默认保留 WorkBuddy 桌面当前账号：客户端离线也不参与路由，号池明确显示「桌面保留」。

### Fixed

- **桌面当前账号在 WorkBuddy 客户端离线时仍被号池当作「可用 / 可路由」**：`desktop_guard` 原先只在客户端主进程在线时冻结账号，离线后桌面号恢复为普通池号；若桌面暂时关闭，网关可能把桌面号拿去给其他 agent 用，随后打开桌面就出现两边共用同一登录态的窗口。现在网关合并排除表时改为「冻结/隔离号 + 所有桌面当前账号（含离线）」，池状态新增 `desktopReserved`；号池行显示「已排除」+「桌面保留」，不再提供无效的「取消排除」按钮。要释放桌面号，需先把桌面当前账号切到别的号。
- **风险说明**：WorkBuddy 桌面端与 BS 网关同时持有同一账号时，两边各自续期可能触发上游一次性 refresh token 轮换 + reuse detection，导致整族令牌被吊销（12153）。多个 agent 若都走同一个本地网关，它们共享 BS 这一个凭据持有者，不会额外多出一个 refresh token 持有者；真正要避免的是桌面客户端与网关同时直连同号。本次默认保留桌面号正是为关闭该窗口。

### 说明

- 本次只改变网关账号池的路由资格：桌面客户端离线时，BS 的签到 / 旅行 / 积分 / 刷新仍照旧使用桌面号并在刷新后回写桌面认证；客户端在线时按既有桌面独占守卫全部冻结。若连后台自动化也不想碰桌面号，可在账号上「暂停自动任务」。
- 桌面保留不写入用户手动排除文件，手动排除保持不变；`desktopReserved` 是只读派生字段。
- 发布安装包为脱敏构建：仅打包程序本体、前端资源与运行时 DLL，不含开发机账号库、日志、配置或本机路径。

## [v2026.12.292246-owner-guard] — 2026-12-29

凭据状态一致性修复：服务端拒绝凭据后，不再出现「卡片报被拒、详情仍显示有效」；持续 401 的心跳会回写「会话已失效」。

### Fixed

- **详情页「凭据有效 / 可正常使用」与卡片红字矛盾**：详情指标此前只看本地 `needsRelogin` 与 `expiresAt`；当积分查询遇到裸 401/403（`reason=unauthorized`，尚未落 `needs_relogin`）时，左侧卡片已经显示「该账号的登录凭据被服务端拒绝」，右侧却仍显示「有效」。现在详情页按 `credit.ok === false` 且 `reason` 为 `unauthorized` / `session_revoked` 显示「需重登 / 先重新登录」，并同步关闭签到入口与凭据不可用态。新增 `creditRejectsCredential` 及 8 个分支用例。
- **会话心跳持续 401 不回写账号状态**：`session_presence.rs` 在「该账号此前心跳成功过 + 本地明文 access_token 未过期 + 连续两次心跳 401」时，调用 `account::mark_session_revoked_by_uid_for` 落 `needs_relogin=true`、`needs_relogin_reason=session_revoked` 与 `session_revoked_at`，让卡片徽标、筛选项和网关选号一起排除已失效账号。单次 401、5xx、404/501、本地已过期或从未成功过的端点都不触发，避免误标与重复刷新。

### 说明

- 积分探测的裸 401/403 仍只作为「本次不可用」的展示证据，不直接写 `needs_relogin`（可能是短暂鉴权失败）；是否永久标记由后续心跳的连续 401 + 本地未过期条件决定，或由网关实际请求拿到 401 后按既有单号隔离逻辑处理。
- 恢复方式不变：在 BuddySwitch 内用 OAuth / 扫码重新登录，或在本机官方客户端已登录同一账号时「从客户端导入」；不要在 WorkBuddy 桌面端用「切换账号」加号，桌面切走会注销上一个账号的服务端会话。
- 发布安装包为脱敏构建：仅打包程序本体、前端资源与运行时 DLL，不含开发机账号库、日志、配置或本机路径。

## [v2026.12.292057-owner-guard] — 2026-12-29

登录态保全与防风控加固：短窗连续吊销止损熔断、账号独立出站连接池、刷新响应丢失防重放、后台任务错峰。

### Added

- **连续吊销止损熔断门**（`crates/buddy-switch-gateway/src/revocation_breaker.rs`）
  - 短窗（默认 120 秒）内**不同账号**出现 ≥2 次吊销型鉴权失败（裸 401 / 12153 / 200 信封内鉴权失败）⇒ 熔断 120 秒。
  - 熔断期间 LLM 对话请求在入口直接 `503 auth_circuit_open`（含 `Retry-After`），不发上游、不消耗任何账号；当前请求触发后立即停止换号并收敛为 503。
  - 配置：`revocation_breaker_ms`（默认 `120000`，`0` = 关）、`revocation_breaker_window_ms`（默认 `120000`）、`revocation_breaker_threshold`（默认 `2`）。
- **按账号隔离出站连接池**（`upstream.rs`）：新增 `ClientPoolConfig` 与 `UpstreamClient::with_isolated_pools`，每个 uid 独立 `reqwest::Client`（独立 TCP/TLS 连接池、`pool_max_idle_per_host = 6`）。
- **刷新响应丢失防重放**（`refresh.rs`）：刷新请求传输层错误且形态为超时 / 连接重置 / EOF / 读失败时，记录该枚 refresh_token 指纹，30 分钟内不重放同一枚旧 rt（防 reuse detection → 12153）；换新令牌或重登立即解除。
- **后台错峰**：会话心跳首轮按 uid 加 0–45 秒相位（`session_presence.rs`）；签到 / 旅行 / 活跃 / 保活默认抖动 10 分钟且按账号独立偏移（老配置显式 `0` 保持 `0`）。

### Fixed

- **测试隔离泄漏导致 WorkBuddy 桌面掉登录**：`HomeOverrideGuard` / 集成测试隔离守卫现在会临时清除宿主继承的 `WORKBUDDY_CONFIG_DIR`（drop 时恢复），防止 `cargo test` 把 `u-good` / 「好账号」夹具写进真实的 `~/.workbuddy/auth/workbuddy-desktop.info`；`account_strategy_envelope` 测试同步清理该变量。新增回归测试 `home_override_guard_neutralizes_ambient_workbuddy_config_dir`；定时排程结构单测显式关闭抖动，避免与默认 10 分钟错峰冲突。

### 说明

- 多客户端凭据持有者（官方客户端运行中不刷新 / 桌面独占守卫 / 客户端代次回捕）沿用已有实现（#313 / #335 / #390 方向），未重复改造。
- device-token 评估结论：继续使用本机官方 `turing-sdk` 设备级令牌，按真实设备令牌使用，不按 uid 伪造/派生、不落盘。
- 发布安装包为脱敏构建：仅打包程序本体、前端资源与运行时 DLL，不含开发机账号库、日志、配置或本机路径。

### 致谢（设计思路借鉴，代码为本仓库独立重写）

本次特性参考了社区公开项目与上游讨论的设计思路，**未复制其源码**；各项目遵循其自身许可（其中 workbuddy2api-panel 为 AGPL-3.0）：

- [NextAgentX/qoder-trae-workbuddy-switch](https://github.com/NextAgentX/qoder-trae-workbuddy-switch) 上游与社区：#389 @zouanbing（网关换号冷却/错误归因/反风控错峰）、#390 @Cooky0606（统一多客户端凭据持有者）、#366 / #361 / #351 / #317 的公开分析。
- [yreidev/workbuddy2api-panel](https://github.com/yreidev/workbuddy2api-panel)（@yreidev）：短窗 12153 熔断门、按账号独立连接池、按号签到错峰。
- [niyouqianma/workbuddy2api-hub](https://github.com/niyouqianma/workbuddy2api-hub)（@niyouqianma）：按 UID 隔离连接池、刷新引擎区分「未发出 vs 响应丢失」；PR #277 @daviesjoin-afk、issue #278 @9191god。
- [ithtelab/workbuddy-manager](https://github.com/ithtelab/workbuddy-manager)（@ithtelab）：有效期与刷新处理等工程细节参考。

## [v2026.12.272336-owner-guard-v2.3] — 2026-12-28

公开版分发与自动更新补齐：安装包直接发布在本仓库 Release，应用内可一键升级到 Marbledwhite 加固版。

### Added

- **公开发布与自动更新**：默认更新源切换为 `Marbledwhite/workbuddy-switch`（`update.rs`、`src/lib/update.ts`、托盘入口）；
  升级弹窗恢复「立即升级」（Tauri updater 下载本仓库 Release 的签名 NSIS 安装包并覆盖安装，数据不受影响）；
  「复制同步指令」保留两种模式：跟随本仓库（Marbledwhite）或同步 NextAgentX 上游。
- **发布脚本** `scripts/desktop-guard/publish-release.sh`：release 构建并签名 → 生成 `latest.json` /
  `latest-windows-x86_64.json` / `release-notes.json` → 推送 `main` 与 tag → 上传 GitHub Release 资产。
- **updater 配置**：`src-tauri/tauri.conf.json` 切换为本仓库公钥与 endpoints，publisher 改为 Marbledwhite；
  打包时由临时配置把 `libcrypto-4-x64.dll`、`libssl-3-x64.dll`、`WebView2Loader.dll` 装入安装目录。

### 说明

- 签名私钥保存在本机 `~/.buddy-switch/buddy-switch-updater.key`，不进入仓库。
- 版本号仍跟随上游基线（本版为 `2026.12.272336`）；同一基线再次发布修复前需递增版本号，
  否则已安装用户收不到更新提示（updater 按 semver 比较，与 tag 后缀无关）。

## [v2026.12.272336-owner-guard-v2.2] — 2026-12-28

接入本机 WorkBuddy 的 `turing-sdk` 生成 `X-Device-Token`，把 CN 请求形态对齐官方 5.13.2，并新增会话上报/心跳保活。

### Added

- **设备令牌模块**（`crates/buddy-switch-core/src/modules/device_token.rs`）
  - 自动发现本机 WorkBuddy 安装（优先 `versions/` 下版本化主程序及 `resources/app.asar.unpacked/native/turing-sdk`，也支持 `WORKBUDDY_TURING_SDK_DIR` 指定）。
  - 通过 `ELECTRON_RUN_AS_NODE=1` 子进程调用 SDK，取回 `v3:` 前缀设备令牌；4 分钟刷新一次，失败指数退避（30s 起，上限 300s），输出长度/前缀诊断。
  - 只接受 `domestic` 变体；从本机 `cli/product.json` 读取 `channelId=109144`、产品名与版本。
- **请求头注入**：CN 的 chat（`account.rs`）、refresh（`refresh.rs` / `upstream.rs`）、models（`upstream.rs`）请求在拿到令牌时附加 `X-Device-Token`；空值等同缺失。
- **官方 CN 形态对齐**（`identity.rs`、`refresh.rs`）
  - UA 与 `X-IDE-Version` 收敛为本机安装版本（`5.13.2`，CLI `2.185.0`），不再按 uid 分散版本号。
  - CN 刷新 URL 与请求头集合对齐官方（`WorkBuddy/5.13.2 ... CLI/2.185.0`、`X-Auth-Refresh-Source: plugin`、`X-Product: SaaS`、`X-Domain`、`X-User-Id`、`X-Refresh-Token`、`X-Device-Token`）。
- **会话上报与心跳**（`crates/buddy-switch-core/src/modules/session_presence.rs`）
  - `POST /v2/plugin/auth/sessions/report` 与 `/sessions/heartbeat`，按上游 issue #361 规格带齐官方头（`X-Client-*`、`X-Request-Id`、`X-Device-*`、`X-Device-Token`）。
  - 设备指纹 `deviceId|deviceName|uid|enterpriseId` 变化时才重新上报；`next_heartbeat_seconds` 夹到 10–3600s，失败按 30s×2^(n-1) 退避（上限 300s，404/501 固定 1800s）；状态落盘 `session_presence.json`。
  - 保活循环中，2 小时内有过新鲜心跳的 CN 账号跳过无条件 refresh。
- **后台任务**：`background.rs` 新增 `TaskKind::SessionPresence`（30s 周期），桌面端与服务端两宿主均实现。
- **诊断**：`GET /health` 增加 `deviceToken` 实时状态（`available` / `tokenLength` / `tokenPrefix` / `sdk` / `failures` / `lastError`）；诊断包增加静态 `deviceToken` 信息。

### Fixed

- SDK 发现逻辑修复：启动器 `WorkBuddy.exe` 同目录无 `resources` 时，回退扫描 `versions/*` 按版本降序选取。

### 说明

- CN 版本固定值与官方安装版本绑定；更换 WorkBuddy 版本后会自动跟随本机 `cli/package.json` 与目录名。
- 令牌仅在进程内缓存，不落盘。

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
