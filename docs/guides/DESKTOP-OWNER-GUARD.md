# 桌面独占守卫（desktop-owner guard）

> 个人主线 `main` 的自定义功能（同步至 NextAgentX `main` 后 rebase 守卫提交），基于活跃主仓
> `NextAgentX/qoder-trae-workbuddy-switch` 的 `main`，不在上游 `main` 中。

## 解决的问题

WorkBuddy 桌面端与 BuddySwitch（BS）若同时持有**同一账号**的 refresh token，两边各自刷新
会触发上游 reuse 检测（`12153 refresh token revoked`），吊销整个 token 家族。
上游已提供「刷新前回捕客户端新代 / 刷新后向未运行客户端回写 / 已吊销 6 小时退避」；
本分支在此之上再做一层**归属独占**：同一账号同一时刻只允许一个刷新者。

## 状态机

| 状态 | 谁能刷新 / 使用 | BS 行为 |
| --- | --- | --- |
| `bs`（默认，无记录） | BS | 网关、签到、积分、保活、轮换全部正常 |
| `desktop` + 客户端**在线** | WorkBuddy 桌面端 | **冻结**：不进网关池、不刷新 token、不签到、不查积分；只读镜像桌面最新 token |
| `desktop` + 客户端**离线** | BS（后台任务）/ 桌面（网关保留） | 签到、积分、任务、刷新正常；**网关池默认保留该号、不参与路由**（避免之后桌面重开时两边共用登录态）；刷新成功后回写桌面认证文件 |
| `quarantine` | 无 | 隔离态，不参与刷新与网关，需手动恢复 |

在线判定：`desktop_client_online(region)` 用 Toolhelp 进程快照直接枚举进程名，CN 认
`WorkBuddy` / `WorkBuddy-app`，Global 认 `WorkBuddyAI` / `WorkBuddy AI` 其 `-app` 变体；
插件子进程与 BS 自身不计入。客户端关闭后认证文件仍在，此时仅保留 `online=false` 标记，
不冻结；下次启动客户端后 watcher 在 2.5s 内重新冻结。

## 关键行为

- **启动占位与确认**：启动先清空旧归属并写 `pending`，同一临界区现场确认后再冻结；
  桌面认证 `Unreadable`（半截 JSON / 域不匹配）保留原归属不释放；`Missing` 给 30s 宽限。
- **凭据镜像**：在线时只读认证文件并镜像 token；信封态先 `at_rest::unlock_account_for`
  解锁为明文，解不开则**跳过凭据字段**，绝不用密文覆盖账号库明文。
- **刷新拦截**：`refresh_account_token_for` 入口调用 `should_block_refresh`，冻结账号直接返回，
  不发起任何刷新请求；离线标记账号刷新成功后 `sync_back_to_desktop_auth` 回写桌面认证文件。
- **冻结过滤**：签到、活跃、旅行、猫猫、自动轮换、积分查询、保活、模型探针、网关选号/兜底
  全部跳过冻结账号（网关冻结 uid 合并进内存排除表，不写用户排除配置）。
- **桌面保留（网关默认排除）**：网关合并内存排除表时，除了冻结/隔离号，还会把
  **所有 `desktop` 归属账号（含客户端离线）**并入，备注 `desktop current account (reserved)`；
  池状态另发 `desktopReserved: true`，前端显示「桌面保留」且不提供「取消排除」。
  这避免「桌面暂时关着 → 网关把桌面号拿去用 → 用户随后打开 WorkBuddy」的同号共用窗口。
  要释放它，需先把桌面当前账号切到别的号（`reconcile_region` 会释放旧号）；离线桌面号的
  签到/积分/刷新行为不变。
- **切换钩子**：切号写入前先标记目标为 `desktop`，写完/重启后对账；旧桌面账号释放回 BS。
- **即时刷新**：守卫冻结集合变化时发 `desktop-guard-changed` 事件，前端自动静默刷新
  状态/账号/积分，无需手动点「刷新」。

## 与上游 #313 修复的关系

上游（PR #326，v2026.12.221952 起）已有：刷新前回捕本机客户端新代、轮换成功后向**未运行**
客户端回写、已吊销账号 6 小时退避、最近刷新节流。本分支保留这些逻辑，并额外提供：
客户端在线时**直接冻结**（不依赖「刷新后补救」）、离线标记与回写、前端事件刷新。
两套机制互补；升级上游时不要删掉任一侧。

上游 PR #390（v2026.12.301751 起）新增 `credential_holders` 统一凭据持有者层与跨进程刷新锁：
观测/回捕/广播覆盖 WorkBuddy 桌面端、CodeBuddy IDE（国内/国际）、VS Code 扩展、JetBrains 插件、
CodeBuddy CLI；同账号持有者正在运行时本轮跳过轮换。本分支保留该层，并继续在刷新入口保留
`should_block_refresh`、解冻首轮 `handoff_pending` 对齐校验、刷新响应丢失防重放与桌面回写；
回捕到更新代次时同步清除 `handoff_pending`。升级时两套机制都要保留。

## 上游同步（NextAgentX）

```bash
git remote -v   # origin = 你的 fork；upstream（或 main）= NextAgentX/qoder-trae-workbuddy-switch
git fetch upstream
git rebase upstream/main   # 或 merge；冲突集中在 desktop_guard.rs 与少量钩子
```

旧 `feat/desktop-owner-guard` 分支基于已停更的 Lizi 镜像（20261106.1.0），仅保留作备份与回滚。

## 构建（Windows / MSYS2 GNU）

依赖 `openssl-src` 构建 SQLCipher 时需要 `perl` 与 `make`：
`pacman -S make perl`，并把 `/c/msys64/usr/bin` 放入 `PATH`（优先于 Git 自带精简 perl）。

```bash
export PATH="/c/msys64/usr/bin:$HOME/.cargo/bin:/c/msys64/ucrt64/bin:$PATH"
export CARGO_TARGET_DIR="$PWD/target-gnu"
export OPENSSL_DIR=C:/msys64/ucrt64
npx tsc --noEmit && npx vite build
cargo +stable-x86_64-pc-windows-gnu test -p buddy-switch-core --lib desktop_guard -- --test-threads=1
cargo +stable-x86_64-pc-windows-gnu build --release -p buddy-switch-rust
```

运行单测前需 `unset WORKBUDDY_CONFIG_DIR`（否则 auth_file 会按环境变量指向真实配置根）。

## 产物

覆盖 `%LOCALAPPDATA%\BuddySwitch\buddy-switch-rust.exe`；随 exe 需要同目录的
`WebView2Loader.dll` 及 OpenSSL 运行库（按实际构建产物补全）。

## 更新检查与公开放布流程

- 自动检查间隔为 **6 小时**（`src/lib/update-preference.ts`），设置页的开关与手动检查保留。
- 默认更新源是本仓库 `Marbledwhite/workbuddy-switch`（后端 `update.rs`、前端 `src/lib/update.ts`、托盘入口一致），
  设置页仍可改 `github_config.json` 的 `owner/repo/proxy` 指向其它公开仓库。
- 发现新版本时，弹窗直接提供「立即升级」：Tauri updater 从本仓库最新 Release 读 `latest.json`，下载并校验
  签名后的 NSIS 安装包，覆盖安装到当前安装目录（保留账号与配置）。签名公钥内置在 `tauri.conf.json`，
  私钥保存在本机 `~/.buddy-switch/buddy-switch-updater.key`（不入库）。
- 「复制同步指令」保留两种模式：
  - **跟随本仓库（Marbledwhite）**：拉取本仓库最新 `main`，自行构建/发布；
  - **同步 NextAgentX 上游**：复制原一键脚本指令，走 `scripts/desktop-guard/sync-upstream-v2.sh`
    （fetch 上游 → rebase v2 守卫 → 单测 → 构建 → 导出 exe → 推送 `main` 与 tag）。
- 发布公开版：`bash scripts/desktop-guard/publish-release.sh <tag>`。脚本会签名打包、生成
  `latest.json` / `latest-windows-x86_64.json` / `release-notes.json`、推送 `main` 与 tag，并上传 GitHub Release。
  本机日常覆盖构建仍可继续用 `sync-upstream-v2.sh` 或手动替换 exe；公开发布只需在有新版本时跑发布脚本。
- 自动发布（无需手填 tag）：`bash scripts/desktop-guard/auto-publish.sh`。检测到本地有未推送提交（相对 `origin/main`）时自动完成：
  与远端同版本则用 `stamp-version` 递增并提交 → 以「上一个 tag → HEAD」的提交摘要生成 `docs/releases/<tag>.md/.json` →
  调用 `publish-release.sh` 构建签名、推送并上传。无待发布提交 / 工作区不干净 / 本地落后远端 / 网络失败时直接跳过（幂等）。
  tag 规则 `v<version>-owner-guard`；支持 `--dry-run`、`--skip-build`、`--no-push`；日志写入 `~/.buddy-switch/auto-publish.log`。
  配合 WorkBuddy 定时任务（每小时执行一次该脚本）即可实现「提交即发布」。
- 本地 `taskkill` 后替换 `%LOCALAPPDATA%\BuddySwitch\buddy-switch-rust.exe` 的流程不受影响；安装包安装位置同为
  `%LOCALAPPDATA%\BuddySwitch\`，并附带 `WebView2Loader.dll`、`libcrypto-4-x64.dll`、`libssl-3-x64.dll`。
- 版本号仍跟随上游基线（`package.json` / `src-tauri/Cargo.toml` / `tauri.conf.json` 三处一致）。同一上游基线
  再发修复版前，先用 `node scripts/stamp-version.mjs <新版本>` 递增版本号并提交，否则已安装用户收不到更新提示。
