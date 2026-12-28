#!/usr/bin/env bash
# 自动发布：本地有新提交 → 自动 bump 版本、生成发布说明、构建签名 NSIS 安装包并发布到
# GitHub Release（供已安装用户的应用内自动更新）。
#
# 用法：
#   bash scripts/desktop-guard/auto-publish.sh [--dry-run] [--skip-build] [--no-push] [--no-fetch]
#
# 判定规则（幂等，可反复执行 / 交给定时任务）：
#   - 工作区有未提交改动        → 跳过（先 commit，下次再发）
#   - origin/main 已包含 HEAD   → 跳过（没有待发布提交）
#   - 本地落后 / 分叉于 origin/main → 跳过（先同步远端）
#   - 本地 version 与 origin/main 相同，或目标 tag 已存在于 origin
#                               → 用 stamp-version 生成新版本号并提交（否则已装用户收不到更新）
#   - 生成 docs/releases/<tag>.md / .json（自上一个 tag 到 HEAD 的提交摘要）
#   - 调 publish-release.sh：签名打包 → 生成清单 → 推 main 与 tag → 上传 Release
#
# 约定：
#   - 自动 tag 规则：v<version>-owner-guard（手工发布仍可用 v<version>-owner-guard-v2.x）
#   - 日志：~/.buddy-switch/auto-publish.log
#   - 退出码：0 = 已发布或无需发布；非 0 = 失败（下次运行自动重试）
#   - 仅调试用：--no-fetch 跳过 fetch；ORIGIN_REF 覆盖比对基准（默认 origin/main）
set -uo pipefail

REPO="${REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}"
OWNER="Marbledwhite"
GITHUB_REPO="workbuddy-switch"
ORIGIN_REF="${ORIGIN_REF:-origin/main}"

DRY=0
SKIP_BUILD=0
NO_PUSH=0
NO_FETCH=0
for a in "$@"; do
  case "$a" in
    --dry-run) DRY=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    --no-push) NO_PUSH=1 ;;
    --no-fetch) NO_FETCH=1 ;;
    -h|--help) sed -n '2,24p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "未知参数: $a（用 --help 查看用法）" >&2; exit 2 ;;
  esac
done

LOG_DIR="$HOME/.buddy-switch"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/auto-publish.log"
# 输出同时进终端与日志文件
exec > >(tee -a "$LOG") 2>&1

log() { printf '[%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"; }
die() { log "!! $*"; exit 1; }

# ---- 0. 环境 ----
for p in /c/msys64/usr/bin "$HOME/.cargo/bin" /c/msys64/ucrt64/bin; do
  [ -d "$p" ] && case ":$PATH:" in *":$p:"*) ;; *) PATH="$p:$PATH" ;; esac
done
export PATH
if ! command -v node >/dev/null 2>&1; then
  for d in "$HOME"/.workbuddy/binaries/node/versions/*/; do
    [ -x "${d%/}/node.exe" ] || [ -x "${d%/}/node" ] || continue
    PATH="${d%/}:$PATH"; export PATH; break
  done
fi
command -v node >/dev/null 2>&1 || die "找不到 node"
command -v gh >/dev/null 2>&1 || die "找不到 gh（GitHub CLI）"
command -v python >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1 || die "找不到 python"

if [ -z "${HTTPS_PROXY:-}" ]; then
  GIT_PROXY="$(git -C "$REPO" config --get http.proxy 2>/dev/null || true)"
  if [ -n "$GIT_PROXY" ]; then
    export HTTPS_PROXY="$GIT_PROXY" HTTP_PROXY="$GIT_PROXY"
  fi
fi

cd "$REPO" || die "仓库不存在：$REPO"

# ---- 1. 互斥锁（防并发构建/发布） ----
LOCK="$LOG_DIR/auto-publish.lock"
if ! mkdir "$LOCK" 2>/dev/null; then
  OLD_PID="$(cat "$LOCK/pid" 2>/dev/null || echo 0)"
  if [ "$OLD_PID" != "0" ] && kill -0 "$OLD_PID" 2>/dev/null; then
    log "已有发布进程在运行（pid=$OLD_PID），本次跳过"
    exit 0
  fi
  log "清理陈旧锁（pid=$OLD_PID 已不在）"
  rm -rf "$LOCK"
  mkdir "$LOCK" 2>/dev/null || { log "无法取得锁，跳过"; exit 0; }
fi
echo $$ > "$LOCK/pid"
trap 'rm -rf "$LOCK" 2>/dev/null || true' EXIT

log "开始检查（HEAD=$(git rev-parse --short HEAD) 分支=$(git rev-parse --abbrev-ref HEAD)）"

# ---- 2. 工作区必须干净 ----
if [ -n "$(git status --porcelain)" ]; then
  log "工作区有未提交改动，跳过本次自动发布（提交后下次再发）"
  exit 0
fi

# ---- 3. 刷新远端引用 ----
if [ "$NO_FETCH" = "0" ]; then
  FETCH_OK=0
  for i in 1 2 3; do
    if git fetch origin main --tags >/dev/null 2>&1; then FETCH_OK=1; break; fi
    log "git fetch origin 第 ${i} 次失败，重试…"
    sleep 4
  done
  if [ "$FETCH_OK" = "0" ]; then
    log "git fetch origin 失败（网络/代理），跳过本次，等待下次重试"
    exit 0
  fi
fi
git rev-parse -q --verify "$ORIGIN_REF" >/dev/null 2>&1 || die "找不到比对基准 $ORIGIN_REF"

HEAD_SHA="$(git rev-parse HEAD)"
ORIGIN_SHA="$(git rev-parse "$ORIGIN_REF")"

if ! git merge-base --is-ancestor "$ORIGIN_REF" HEAD; then
  log "本地分支未包含 $ORIGIN_REF（落后或分叉），跳过；请先同步远端"
  exit 0
fi
if [ "$HEAD_SHA" = "$ORIGIN_SHA" ]; then
  log "$ORIGIN_REF 已是最新（${HEAD_SHA:0:7}），没有待发布的提交"
  exit 0
fi

# ---- 4. 决定版本号与 tag ----
LOCAL_VERSION="$(node -p "require('./package.json').version")"
REMOTE_VERSION="$(git show "${ORIGIN_REF}:package.json" 2>/dev/null \
  | node -e "const s=require('fs').readFileSync(0,'utf8');try{process.stdout.write(String(JSON.parse(s).version||''))}catch(e){}" 2>/dev/null || true)"

NEED_BUMP=0
if [ -z "$REMOTE_VERSION" ] || [ "$LOCAL_VERSION" = "$REMOTE_VERSION" ]; then
  NEED_BUMP=1
else
  if git ls-remote --exit-code --tags origin "refs/tags/v${LOCAL_VERSION}-owner-guard" >/dev/null 2>&1; then
    NEED_BUMP=1
  fi
fi

if [ "$NEED_BUMP" = "1" ]; then
  NEW_VERSION="$(node scripts/stamp-version.mjs --print | tail -n1)"
  if [ "$NEW_VERSION" = "$LOCAL_VERSION" ]; then
    log "新版本戳与当前版本相同（$NEW_VERSION），等待下一分钟重新取"
    sleep 61
    NEW_VERSION="$(node scripts/stamp-version.mjs --print | tail -n1)"
  fi
  [ -n "$NEW_VERSION" ] || die "stamp-version 未返回新版本号"
  PLAN_VERSION="$NEW_VERSION"
  PLAN_NOTE="版本 $LOCAL_VERSION → $PLAN_VERSION（与远端相同或旧 tag 已存在，需递增）"
else
  PLAN_VERSION="$LOCAL_VERSION"
  PLAN_NOTE="沿用已递增的本地版本 $PLAN_VERSION（远端为 ${REMOTE_VERSION:-未知}）"
fi
TAG="v${PLAN_VERSION}-owner-guard"
AHEAD="$(git rev-list --count "$ORIGIN_REF..HEAD")"

if [ "$DRY" = "1" ]; then
  log "[dry-run] 已就绪：待推提交 ${AHEAD} 个（$ORIGIN_REF..HEAD），${PLAN_NOTE}，将发布 tag ${TAG}"
  git log --oneline "$ORIGIN_REF..HEAD" | sed 's/^/  /'
  exit 0
fi

if [ "$NEED_BUMP" = "1" ]; then
  log "$PLAN_NOTE"
  node scripts/stamp-version.mjs "$PLAN_VERSION" >/dev/null || die "stamp-version 失败"
  VERSION="$PLAN_VERSION"
else
  log "$PLAN_NOTE"
  VERSION="$PLAN_VERSION"
fi
TAG="v${VERSION}-owner-guard"

# 版本载体一致性（25 处）自检
node scripts/stamp-version.mjs --check >/dev/null || die "版本载体不一致（stamp-version --check 失败）"

# ---- 5. 生成发布说明（docs/releases/<tag>.md|.json） ----
MD="docs/releases/${TAG}.md"
JSONF="docs/releases/${TAG}.json"
if [ -f "$MD" ] && [ -f "$JSONF" ]; then
  log "已有发布说明：$MD / $JSONF"
else
  PREV_TAG="$(git describe --tags --abbrev=0 HEAD 2>/dev/null || true)"
  RANGE=""
  if [ -n "$PREV_TAG" ]; then RANGE="${PREV_TAG}..HEAD"; fi
  node - "$TAG" "$VERSION" "$RANGE" <<'NODE' || die "生成发布说明失败"
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const tag = process.argv[2];
const version = process.argv[3];
const range = process.argv[4] || "";
const args = ["log", "--no-merges", "--pretty=format:%h%x1f%s"];
if (range) args.push(range); else args.push("-n", "30");
const raw = execFileSync("git", args, { encoding: "utf8" });
const items = raw.split("\n").filter(Boolean).map((line) => {
  const [h, s] = line.split("\x1f");
  return { h, s };
});
const md = [
  `# ${tag}`,
  "",
  `自动发布（${items.length} 个提交）。`,
  "",
  "## 变更",
  "",
  ...items.map((i) => `- ${i.s} (${i.h})`),
  "",
].join("\n");
fs.writeFileSync(`docs/releases/${tag}.md`, md);
const now = new Date();
const pad = (n) => String(n).padStart(2, "0");
const off = -now.getTimezoneOffset();
const sign = off >= 0 ? "+" : "-";
const iso = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}T${pad(now.getHours())}:${pad(now.getMinutes())}:${pad(now.getSeconds())}${sign}${pad(Math.floor(Math.abs(off) / 60))}:${pad(Math.abs(off) % 60)}`;
const json = {
  version,
  publishedAt: iso,
  sections: [{ title: "变更", items: items.map((i) => i.s) }],
  history: [],
};
fs.writeFileSync(`docs/releases/${tag}.json`, JSON.stringify(json, null, 2) + "\n");
console.log(`已生成 docs/releases/${tag}.md / .json（${items.length} 项）`);
NODE
fi

# ---- 6. 提交发布准备（版本 + 发布说明） ----
git add -A
if ! git diff --cached --quiet; then
  git commit -m "chore(release): ${TAG}" >/dev/null || die "提交发布准备失败"
  log "已提交：$(git log --oneline -1)"
fi

# ---- 7. 调用发布脚本（构建、签名、推送、上传） ----
PUBLISH_ARGS="$TAG"
[ "$SKIP_BUILD" = "1" ] && PUBLISH_ARGS="$PUBLISH_ARGS --skip-build"
[ "$NO_PUSH" = "1" ] && PUBLISH_ARGS="$PUBLISH_ARGS --no-push"

log "调用 publish-release.sh $PUBLISH_ARGS"
bash scripts/desktop-guard/publish-release.sh $PUBLISH_ARGS
RC=$?
if [ "$RC" -ne 0 ]; then
  log "publish-release.sh 失败（exit=$RC），下次运行会自动重试"
  exit "$RC"
fi

log "发布完成：$TAG"
echo "Release: https://github.com/${OWNER}/${GITHUB_REPO}/releases/tag/${TAG}"
echo "latest.json: https://github.com/${OWNER}/${GITHUB_REPO}/releases/latest/download/latest.json"
