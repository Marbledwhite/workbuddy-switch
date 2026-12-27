#!/usr/bin/env bash
# 一键同步上游 + 重建 v2 桌面独占守卫版 exe
# 用法：bash scripts/desktop-guard/sync-upstream-v2.sh [--no-push]
# 步骤：fetch 上游 → rebase v2 守卫 → 单测 → 前端构建 → release 构建 → 导出 exe → 推送 fork 仓库
#
# 可选环境变量：
#   REPO            仓库根目录（默认：本脚本所在仓库）
#   DIST            产物输出目录（默认：$REPO/../dist/bs-fix）
#   UPSTREAM_REMOTE 上游 remote 名（默认：存在 upstream 则用 upstream，否则用 main）
#   FORK_REMOTE     推送目标 remote 名（默认：origin）
set -uo pipefail

REPO="${REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}"
DIST="${DIST:-$REPO/../dist/bs-fix}"
FORK_REMOTE="${FORK_REMOTE:-origin}"
PUSH=1
[ "${1:-}" = "--no-push" ] && PUSH=0

cd "$REPO" || { printf '\n!! 仓库不存在：%s\n' "$REPO" >&2; exit 1; }
UPSTREAM_REMOTE="${UPSTREAM_REMOTE:-$(git remote | grep -qx upstream && echo upstream || echo main)}"

export PATH="/c/msys64/usr/bin:$HOME/.cargo/bin:/c/msys64/ucrt64/bin:$PATH"
export OPENSSL_DIR="${OPENSSL_DIR:-C:/msys64/ucrt64}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target-gnu}"
unset WORKBUDDY_CONFIG_DIR || true
cargo_gnu() { cargo +stable-x86_64-pc-windows-gnu "$@"; }

log() { printf '\n==== %s ====\n' "$*"; }
die() { printf '\n!! %s\n' "$*" >&2; exit 1; }

VAULT_TOML="crates/buddy-switch-vault/Cargo.toml"
restore_tree() {
  git checkout -- "$VAULT_TOML" Cargo.lock 2>/dev/null || true
}
trap restore_tree EXIT
if [ -n "$(git status --porcelain)" ]; then
  die "工作区有未提交修改，请先 commit 再运行"
fi

log "1/7 拉取上游 main"
git fetch "$UPSTREAM_REMOTE" || die "fetch 上游失败（检查网络/代理 http.proxy=$(git config --get http.proxy || true)）"
UPSTREAM_REF="$UPSTREAM_REMOTE/main"
UPSTREAM_TAG="$(git describe --tags --abbrev=0 "$UPSTREAM_REF" 2>/dev/null || echo "v$(date +%Y.%m.%d)")"
BASE="$(git rev-parse --short "$UPSTREAM_REF")"
echo "上游：$UPSTREAM_TAG ($BASE)"

log "2/7 rebase v2 守卫到上游"
if ! git rebase "$UPSTREAM_REF"; then
  git rebase --abort 2>/dev/null || true
  die "rebase 冲突，已中止。请手工处理冲突（集中在 desktop_guard.rs 与少量钩子）后重跑"
fi

log "3/7 单测（buddy-switch-core desktop_guard）"
mkdir -p "$CARGO_TARGET_DIR/release/build/build" "$CARGO_TARGET_DIR/debug/build/build"
# 改用系统 OpenSSL（bundled-sqlcipher）避免每次从源码编译 vendored OpenSSL（约 20 分钟）
sed -i 's/bundled-sqlcipher-vendored-openssl/bundled-sqlcipher/' "$VAULT_TOML"
cargo_gnu test -p buddy-switch-core desktop_guard || die "守卫单测失败"

log "4/7 前端类型检查 + 构建"
# 上游新增的前端测试依赖 vitest 未装进本机 node_modules 时，只忽略 __tests__ 的缺模块报错
if [ -x ./node_modules/.bin/tsc ]; then
  TSC_OUT="$(./node_modules/.bin/tsc --noEmit 2>&1 || true)"
  TSC_BAD="$(printf '%s\n' "$TSC_OUT" | grep -v "Cannot find module 'vitest'" | grep -v '^src/lib/__tests__/' | grep -E 'error TS' || true)"
  if [ -n "$TSC_BAD" ]; then printf '%s\n' "$TSC_BAD" >&2; die "tsc 失败"; fi
fi
npm run build:fast || die "vite 构建失败"

log "5/7 release 构建 buddy-switch-rust"
if ! cargo_gnu build --release -p buddy-switch-rust; then
  restore_tree
  die "cargo build 失败"
fi
restore_tree
[ -z "$(git status --porcelain)" ] || echo "警告：工作区非干净，推送前请检查：$(git status --short | tr '\n' ' ')"

log "6/7 导出 exe"
SRC="$CARGO_TARGET_DIR/release/buddy-switch-rust.exe"
[ -f "$SRC" ] || die "找不到构建产物：$SRC"
GUARD_TAG="${UPSTREAM_TAG}-owner-guard-v2"
mkdir -p "$DIST"
cp -f "$SRC" "$DIST/buddy-switch-rust.exe" || die "复制 exe 到 dist 失败"
cp -f "$SRC" "$DIST/buddy-switch-rust-${GUARD_TAG}.exe" || true
echo "已导出：$DIST/buddy-switch-rust.exe（sha256 $(sha256sum "$DIST/buddy-switch-rust.exe" | cut -c1-16)…）"

LOCAL_APPDATA="${LOCALAPPDATA:+$(cygpath -u "$LOCALAPPDATA" 2>/dev/null || true)}"
LOCAL_APPDATA="${LOCAL_APPDATA:-$HOME/AppData/Local}"
INST="$LOCAL_APPDATA/BuddySwitch/buddy-switch-rust.exe"
if [ -f "$INST" ]; then
  if cp -f "$DIST/buddy-switch-rust.exe" "$INST" 2>/dev/null; then
    echo "已覆盖安装：$INST"
  else
    echo "安装目录 exe 被占用（Buddy Switch 正在运行）：退出 BS 后手动覆盖 $INST"
  fi
fi

if [ "$PUSH" = "1" ]; then
  log "7/7 推送 fork 仓库 main + 标签 $GUARD_TAG"
  git tag -f "$GUARD_TAG" >/dev/null
  if git push --force-with-lease "$FORK_REMOTE" main && git push -f "$FORK_REMOTE" "$GUARD_TAG"; then
    echo "已推送：$FORK_REMOTE $(git remote get-url "$FORK_REMOTE")"
  else
    echo "警告：推送失败（不阻塞本地构建，网络恢复后可手动 git push --force-with-lease $FORK_REMOTE main && git push -f $FORK_REMOTE $GUARD_TAG）"
  fi
else
  log "7/7 跳过推送（--no-push）"
fi

log "完成：上游 $UPSTREAM_TAG + v2 守卫"
