# 升级到最新上游 + V2 桌面独占守卫（通用 SOP）

> 本仓库是一个非官方 fork：`main` = 上游 `NextAgentX/qoder-trae-workbuddy-switch` 的 `main` + V2 守卫与网关加固提交。
> 发布历史见 [CHANGELOG](../../CHANGELOG.md)，使用前请阅读 [DISCLAIMER](../../DISCLAIMER.md)。

## 1. 前置条件

| 依赖 | 要求 | 说明 |
| --- | --- | --- |
| Rust 工具链 | `stable-x86_64-pc-windows-gnu` | MSYS2 UCRT64 GNU 环境（不是 MSVC） |
| MSYS2 工具 | `make`、`perl` | `pacman -S make perl`；`/c/msys64/usr/bin` 必须排在 Git 自带 perl 之前 |
| OpenSSL | `OPENSSL_DIR=C:/msys64/ucrt64` | 构建 `openssl-src` / SQLCipher 用 |
| 系统 OpenSSL 开关 | 临时把 `crates/buddy-switch-vault/Cargo.toml` 的 `bundled-sqlcipher-vendored-openssl` 改为 `bundled-sqlcipher` | 避免每次从源码编译 vendored OpenSSL（约多花 20 分钟）；脚本会临时修改并在退出时还原 |
| 远程 | `upstream`（或名为 `main` 的上游 remote）+ `origin`（你的 fork） | 脚本默认自动探测上游 remote；可用 `UPSTREAM_REMOTE` / `FORK_REMOTE` 覆盖 |
| GitHub 授权 | token 需 `repo`（推送 workflow 文件还需 `workflow` scope） | 缺 scope 时执行 `gh auth refresh -h github.com -s workflow` |
| 工作区 | 必须干净 | 脚本启动时检测 `git status --porcelain`，有改动直接中止 |

构建环境变量（脚本已内置，可用同名环境变量覆盖）：

```bash
export PATH="/c/msys64/usr/bin:$HOME/.cargo/bin:/c/msys64/ucrt64/bin:$PATH"
export OPENSSL_DIR="C:/msys64/ucrt64"
export CARGO_TARGET_DIR="$REPO/target-gnu"
unset WORKBUDDY_CONFIG_DIR   # 否则单测会读真实配置根
```

## 2. 一键脚本流程

```bash
bash scripts/desktop-guard/sync-upstream-v2.sh            # 完整流程并推送 fork
bash scripts/desktop-guard/sync-upstream-v2.sh --no-push  # 只本地构建，不推送
```

固定 7 步：

1. `git fetch <upstream> main`
2. `git rebase <upstream>/main`（冲突自动中止并提示）
3. `desktop_guard` 单测
4. `tsc --noEmit` + `vite build`（`build:fast`）
5. `cargo build --release -p buddy-switch-rust`
6. 导出 exe 到 `$DIST`（默认 `../dist/bs-fix`），并尝试覆盖安装目录
7. 打标签 `<上游标签>-owner-guard-v2` 并 `--force-with-lease` 推送 `origin`（`--no-push` 可跳过）

> 说明：本仓库当前发布线使用独立标签（如 `v2026.12.27-owner-guard-v2`），脚本沿用「上游标签 + 后缀」规则生成后续标签；
> 发布前请把新条目补进 `CHANGELOG.md`。

## 3. 手动流程（与脚本等价）

```bash
git fetch upstream --tags
git rebase upstream/main
unset WORKBUDDY_CONFIG_DIR
cargo +stable-x86_64-pc-windows-gnu test -p buddy-switch-core desktop_guard
npx tsc --noEmit && npx vite build
cargo +stable-x86_64-pc-windows-gnu build --release -p buddy-switch-rust
```

## 4. 验收清单

- [ ] 设置页显示上游新版本号，自动检查说明为「每 6 小时检查一次」。
- [ ] 有新版弹窗中**没有**「立即升级」，显示 v2 提示条 +「复制同步指令」+「稍后升级」。
- [ ] 启动 WorkBuddy 客户端后约 2.5s，对应账号显示已冻结（桌面独占）。
- [ ] 关闭客户端后约 2.5s 自动解冻，界面无需手动刷新。
- [ ] 不再出现「加密信封态」红字误报；国际版（`WorkBuddyAI-app.exe`）能正常解锁。
- [ ] 运行日志无 `12153 refresh token revoked` 新增记录。

## 5. 常见问题

| 现象 | 原因 | 处理 |
| --- | --- | --- |
| `refusing to allow ... without workflow scope` | GitHub token 缺 `workflow` scope | `gh auth refresh -h github.com -s workflow` 后重推 |
| `fetch` 超时 / 502 | 代理/网络问题 | 检查 `git config http.proxy` 或改用可用的网络出口 |
| `cargo test` 编译特别慢（约 20 分钟） | 用了 vendored OpenSSL | 临时把 vault 的 rusqlite 特性改为 `bundled-sqlcipher`（脚本已处理） |
| tsc 报 `Cannot find module 'vitest'` | 上游新增测试依赖未安装 | 仅 `src/lib/__tests__` 相关报错可忽略，其余报错必须修 |
| 单测读错配置文件 | 环境变量 `WORKBUDDY_CONFIG_DIR` 指向真实配置 | 运行前 `unset WORKBUDDY_CONFIG_DIR` |
| 新 exe 已覆盖但界面版本没变 | 旧进程仍在运行 | 退出 BS（含托盘）后重新启动 |
| 推送报 non-fast-forward | rebase 改写了 `main` | 用 `--force-with-lease`（脚本已内置）或先同步 fork |

## 6. 相关文件

- 守卫原理与状态机：`docs/guides/DESKTOP-OWNER-GUARD.md`
- 一键脚本：`scripts/desktop-guard/sync-upstream-v2.sh`
- 更新记录：`CHANGELOG.md`
- 运行状态目录：`%USERPROFILE%\.buddy-switch\`（`desktop_guard.json`、`accounts.json`、`logs/runtime-YYYY-MM-DD.log`）
