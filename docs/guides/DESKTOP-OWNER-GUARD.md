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
| `desktop` + 客户端**离线** | BS | **仅标记不冻结**：签到、积分、任务、网关、刷新全部正常；刷新成功后回写桌面认证文件 |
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
- **切换钩子**：切号写入前先标记目标为 `desktop`，写完/重启后对账；旧桌面账号释放回 BS。
- **即时刷新**：守卫冻结集合变化时发 `desktop-guard-changed` 事件，前端自动静默刷新
  状态/账号/积分，无需手动点「刷新」。

## 与上游 #313 修复的关系

上游（PR #326，v2026.12.221952 起）已有：刷新前回捕本机客户端新代、轮换成功后向**未运行**
客户端回写、已吊销账号 6 小时退避、最近刷新节流。本分支保留这些逻辑，并额外提供：
客户端在线时**直接冻结**（不依赖「刷新后补救」）、离线标记与回写、前端事件刷新。
两套机制互补；升级上游时不要删掉任一侧。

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

## 更新检查与本地升级流程（v2 守卫专用）

- 自动检查间隔从上游的 30 分钟改为 **6 小时**（`src/lib/update-preference.ts`），
  设置页的开关与手动检查保留。
- 发现上游新版本时的弹窗**禁用「立即升级」**：官方安装包是未带守卫的官方版，安装会覆盖 v2 守卫。
  弹窗改为「复制同步指令」，复制后到 WorkBuddy 对话粘贴执行一键脚本。
- 一键脚本：`scripts/desktop-guard/sync-upstream-v2.sh`（用法与参数见 `docs/guides/UPGRADE-V2.md`）。
  流程：fetch 上游 → rebase v2 守卫（冲突则中止并提示）→ `desktop_guard` 单测 → tsc + vite 构建 →
  release 构建 → 导出 exe 到 `$DIST`（默认 `../dist/bs-fix`）并尝试覆盖安装目录（被占用时提示手动覆盖）→
  推送 fork 仓库 `main` 与标签 `<上游标签>-owner-guard-v2`（`--no-push` 可跳过推送）。
- 私有 fork 仓库不能直接作为 Tauri 自动更新源（私有 Release 资产需鉴权，updater 拉不到），
  因此更新始终走「本地跑脚本 + 手动/脚本覆盖 exe」；若你的 fork 是公开的，也可自行把 Release 设为更新源。
