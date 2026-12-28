#!/usr/bin/env bash
# 发布公开版 Windows 安装包到 GitHub Release（带签名 updater 资产，供应用内自动更新）
#
# 用法：
#   bash scripts/desktop-guard/publish-release.sh <tag> [--skip-build] [--no-push]
#
# 例：
#   bash scripts/desktop-guard/publish-release.sh v2026.12.272336-owner-guard-v2.3
#
# 做什么：
#   1. 校验工作区干净、版本号取自 package.json（并确认 tag 指向 HEAD）；
#   2. 用本机私钥签名，`tauri build --bundles nsis` 产出安装包与 .sig（GNU 工具链）；
#   3. 生成 latest-windows-x86_64.json / latest.json（tauri updater 清单）；
#   4. 推送 main 与 tag，创建/更新 GitHub Release 并上传：
#        BuddySwitch_<ver>_x64-setup.exe (+.sig)
#        latest.json、latest-windows-x86_64.json
#        release-notes.json（docs/releases/<tag>.json，缺省回退 src/data/release-notes.json）
#   5. 已安装旧版的用户点击「立即升级」即从本仓库 Release 拉取签名包自动更新。
#
# 前提：
#   - 私钥：~/.buddy-switch/buddy-switch-updater.key（或环境变量 TAURI_SIGNING_PRIVATE_KEY；
#     密码默认 buddy-switch-dev，可用 TAURI_SIGNING_PRIVATE_KEY_PASSWORD 覆盖）。私钥不入库。
#   - 运行时 DLL（libcrypto-4-x64.dll、libssl-3-x64.dll、WebView2Loader.dll）必须存在
#     于 src-tauri/（本机 git 忽略，不随仓库分发）；打包时由临时配置打进安装目录。
#   - gh 已登录；访问 GitHub 需要代理时: export HTTPS_PROXY=http://127.0.0.1:24332
#     （未显式设置时回退读 `git config --get http.proxy`）。
#   - Release 正文：优先 docs/releases/<tag>.md，否则从 CHANGELOG.md 同名小节截取。
#
# 版本约定：
#   本 fork 跟随上游基线版本号（如 2026.12.272336）。同一基线上再次发布修复时，
#   需先用 `node scripts/stamp-version.mjs <新版本>` 递增版本号并提交，否则已安装用户
#   不会收到更新提示（tauri updater 比较的是 semver，与 tag 后缀无关）。
set -euo pipefail

REPO="${REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}"
OWNER="Marbledwhite"
GITHUB_REPO="workbuddy-switch"

TAG="${1:-}"
if [ -z "$TAG" ] || [ "${TAG#-}" != "$TAG" ]; then
  echo "用法: bash scripts/desktop-guard/publish-release.sh <tag> [--skip-build] [--no-push]" >&2
  exit 1
fi
shift
SKIP_BUILD=0
PUSH=1
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    --no-push) PUSH=0 ;;
    *) echo "未知参数: $arg" >&2; exit 1 ;;
  esac
done
case "$TAG" in
  v*) ;;
  *) TAG="v$TAG" ;;
esac

log() { printf '\n==== %s ====\n' "$*"; }
die() { printf '\n!! %s\n' "$*" >&2; exit 1; }

cd "$REPO"

# ---- 0. 环境 ----
if ! command -v node >/dev/null 2>&1; then
  for d in "$HOME"/.workbuddy/binaries/node/versions/*/; do
    if [ -x "${d%/}/node.exe" ] || [ -x "${d%/}/node" ]; then
      PATH="${d%/}:$PATH"; export PATH; break
    fi
  done
fi
command -v node >/dev/null 2>&1 || die "找不到 node（可把 node 加入 PATH 或安装到 ~/.workbuddy/binaries/node/versions/*）"
command -v python >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1 || die "找不到 python（merge-update-manifests.py 需要）"
command -v gh >/dev/null 2>&1 || die "找不到 gh（GitHub CLI）"

if [ -z "${HTTPS_PROXY:-}" ]; then
  GIT_PROXY="$(git config --get http.proxy || true)"
  if [ -n "$GIT_PROXY" ]; then
    export HTTPS_PROXY="$GIT_PROXY" HTTP_PROXY="$GIT_PROXY"
  fi
fi

log "1/6 校验仓库状态"
DIRTY="$(git status --porcelain)"
[ -z "$DIRTY" ] || die "工作区有未提交修改，请先 commit：
$DIRTY"
HEAD_SHA="$(git rev-parse HEAD)"
if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
  TAG_SHA="$(git rev-parse "${TAG}^{commit}")"
  [ "$TAG_SHA" = "$HEAD_SHA" ] || die "tag $TAG 指向 $TAG_SHA，而 HEAD 是 $HEAD_SHA；请先让 tag 与 HEAD 对齐"
else
  git tag -a "$TAG" -m "owner-guard: $TAG"
  echo "已创建 tag $TAG -> $HEAD_SHA"
fi

VERSION="$(node -p "require('./package.json').version")"
echo "版本（package.json）：$VERSION"
echo "tag：$TAG"

BUNDLE_DIR="${BUNDLE_DIR:-$REPO/target-gnu/release/bundle/nsis}"
INSTALLER="$BUNDLE_DIR/BuddySwitch_${VERSION}_x64-setup.exe"
SIG="$INSTALLER.sig"

# 运行时 DLL（构建时打进安装目录）
for dll in libcrypto-4-x64.dll libssl-3-x64.dll WebView2Loader.dll; do
  [ -f "$REPO/src-tauri/$dll" ] || die "缺少 src-tauri/$dll（运行时 DLL，不入库；请先从本机安装目录或构建产物复制）"
done

# ---- 1. 构建（NSIS + 签名） ----
TMP_CFG=""
restore_tree() {
  git checkout -- crates/buddy-switch-vault/Cargo.toml Cargo.lock 2>/dev/null || true
  [ -n "$TMP_CFG" ] && rm -f "$TMP_CFG" 2>/dev/null || true
}
trap restore_tree EXIT

if [ "$SKIP_BUILD" = "0" ]; then
  log "2/6 构建并签名 NSIS 安装包（GNU 工具链）"
  KEY_FILE="$HOME/.buddy-switch/buddy-switch-updater.key"
  if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
    [ -f "$KEY_FILE" ] || die "缺少签名私钥 $KEY_FILE（用 tauri signer generate 生成，或设置 TAURI_SIGNING_PRIVATE_KEY）"
    export TAURI_SIGNING_PRIVATE_KEY="$(cat "$KEY_FILE")"
  fi
  export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-buddy-switch-dev}"

  export PATH="/c/msys64/usr/bin:$HOME/.cargo/bin:/c/msys64/ucrt64/bin:$PATH"
  export OPENSSL_DIR="${OPENSSL_DIR:-C:/msys64/ucrt64}"
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target-gnu}"
  export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable-x86_64-pc-windows-gnu}"
  unset WORKBUDDY_CONFIG_DIR || true

  # SQLCipher：本机/CI 未带 OpenSSL 源码构建条件时用系统 OpenSSL（与日常构建一致）
  sed -i 's/bundled-sqlcipher-vendored-openssl/bundled-sqlcipher/' crates/buddy-switch-vault/Cargo.toml

  TMP_CFG="$REPO/target-gnu/publish-tauri-config.json"
  cat > "$TMP_CFG" <<'JSON'
{
  "build": { "beforeBuildCommand": "npm run build:fast" },
  "bundle": {
    "resources": {
      "libcrypto-4-x64.dll": "libcrypto-4-x64.dll",
      "libssl-3-x64.dll": "libssl-3-x64.dll",
      "WebView2Loader.dll": "WebView2Loader.dll"
    }
  }
}
JSON

  rm -f "$BUNDLE_DIR/latest.json" "$BUNDLE_DIR"/latest-*.json 2>/dev/null || true
  node_modules/.bin/tauri build --bundles nsis --config "$TMP_CFG"
else
  log "2/6 跳过构建（--skip-build）"
fi

restore_tree
TMP_CFG=""
[ -f "$INSTALLER" ] || die "找不到安装包 $INSTALLER"
[ -f "$SIG" ] || die "找不到签名 $SIG"
echo "安装包：$INSTALLER ($(du -h "$INSTALLER" | cut -f1))"

# ---- 2. updater 清单 ----
log "3/6 生成 updater 清单"
rm -f "$BUNDLE_DIR/latest.json" "$BUNDLE_DIR"/latest-*.json 2>/dev/null || true
UPDATE_OS=windows UPDATE_ARCH=x86_64 UPDATE_VERSION="$VERSION" BUNDLE_DIR="$BUNDLE_DIR" \
  "${BASH:-bash}" scripts/gen-update-json.sh "$OWNER" "$GITHUB_REPO"
if command -v python >/dev/null 2>&1; then
  python scripts/merge-update-manifests.py "$BUNDLE_DIR"
else
  python3 scripts/merge-update-manifests.py "$BUNDLE_DIR"
fi
MANIFEST_MERGED="$BUNDLE_DIR/latest.json"
MANIFEST_WIN="$BUNDLE_DIR/latest-windows-x86_64.json"
[ -f "$MANIFEST_MERGED" ] || die "合并清单未生成：$MANIFEST_MERGED"
grep -q "\"version\": \"$VERSION\"" "$MANIFEST_MERGED" || die "latest.json 版本不是 $VERSION"
grep -q "BuddySwitch_${VERSION}_x64-setup.exe" "$MANIFEST_MERGED" || die "latest.json 未指向本次安装包"

# ---- 3. 版本说明资产 ----
NOTES_JSON="docs/releases/${TAG}.json"
if [ -f "$NOTES_JSON" ]; then
  cp "$NOTES_JSON" "$BUNDLE_DIR/release-notes.json"
else
  cp src/data/release-notes.json "$BUNDLE_DIR/release-notes.json"
  if ! grep -q "\"version\": \"$VERSION\"" "$BUNDLE_DIR/release-notes.json"; then
    die "缺少 docs/releases/${TAG}.json，且内置说明版本不是 $VERSION"
  fi
fi
RELEASE_NOTES_ASSET="$BUNDLE_DIR/release-notes.json"

# ---- 4. Release 正文 ----
NOTES_MD=""
if [ -f "docs/releases/${TAG}.md" ]; then
  NOTES_MD="docs/releases/${TAG}.md"
else
  NOTES_MD="$BUNDLE_DIR/release-body.md"
  awk -v tag="$TAG" '
    index($0, "## [" tag "]") == 1 {flag=1; print "## " substr($0, 4); next}
    flag && index($0, "## [") == 1 {exit}
    flag {print}
  ' CHANGELOG.md > "$NOTES_MD"
  [ -s "$NOTES_MD" ] || die "找不到 Release 正文：请创建 docs/releases/${TAG}.md 或在 CHANGELOG.md 添加 ## [${TAG}] 小节"
fi
echo "Release 正文：$NOTES_MD"

# ---- 5. 推送 ----
if [ "$PUSH" = "1" ]; then
  log "4/6 推送 main 与 tag"
  git push origin HEAD:main
  git push origin "refs/tags/$TAG"
else
  log "4/6 跳过推送（--no-push）"
fi

# ---- 6. 上传 Release ----
log "5/6 创建/更新 GitHub Release 并上传资产"
GH_REPO="$OWNER/$GITHUB_REPO"
if gh release view "$TAG" -R "$GH_REPO" >/dev/null 2>&1; then
  gh release edit "$TAG" -R "$GH_REPO" --title "$TAG" --notes-file "$NOTES_MD" --latest 2>/dev/null \
    || gh release edit "$TAG" -R "$GH_REPO" --title "$TAG" --notes-file "$NOTES_MD"
  gh release upload "$TAG" -R "$GH_REPO" --clobber \
    "$INSTALLER" "$SIG" "$MANIFEST_MERGED" "$MANIFEST_WIN" "$RELEASE_NOTES_ASSET"
else
  gh release create "$TAG" -R "$GH_REPO" --title "$TAG" --notes-file "$NOTES_MD" \
    --latest --verify-tag \
    "$INSTALLER" "$SIG" "$MANIFEST_MERGED" "$MANIFEST_WIN" "$RELEASE_NOTES_ASSET"
fi

log "6/6 完成"
echo "Release: https://github.com/$GH_REPO/releases/tag/$TAG"
echo "latest.json: https://github.com/$GH_REPO/releases/latest/download/latest.json"
echo "安装包: https://github.com/$GH_REPO/releases/tag/$TAG"
