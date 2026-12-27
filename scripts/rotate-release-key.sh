#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# rotate-release-key.sh — one-shot release key rotation + release publishing.
#
# What it does (in order):
#   1. back up the old local seed and generate a new 32-byte Ed25519 seed
#      (hex) at ~/.stardust-release.key (chmod 600, never printed/committed);
#   2. upload it as the repository secret STARDUST_RELEASE_KEY;
#   3. derive the matching public key and pin it into
#      crates/core/src/upgrade.rs::RELEASE_PUBKEY_HEX;
#   4. run the upgrade/signing unit tests (unless --skip-tests);
#   5. commit + push the new public key;
#   6. (unless --no-release) bump the workspace version, commit, push, tag
#      `v<version>` and push the tag — the GitHub Actions Release workflow then
#      builds Windows / macOS / Linux CLI + desktop, Docker and the signed
#      checksums.json; by default the script waits for the run and checks that
#      checksums.json + checksums.json.sig were published.
#
# Usage:
#   scripts/rotate-release-key.sh [options]
#
#   --key-file PATH   local seed file (default: ~/.stardust-release.key)
#   --repo OWNER/REPO repository (default: derived from the origin remote)
#   --no-release      rotate the key only (no version bump / tag / workflow)
#   --version X.Y.Z   release exactly this version (default: bump patch)
#   --bump patch|minor|major   version bump kind when --version is not given
#   --skip-tests      skip the release-key unit tests
#   --no-watch        push the tag but do not wait for the workflow
#   --force           allow rotating while GitHub Releases already exist
#                     (old published nodes only trust releases signed by their
#                     compile-time key, so rotating breaks auto-upgrade for them)
#   --dry-run         print the plan; touch nothing (no key, no secret, no git)
#   --yes             do not ask for confirmation
#   -h, --help        show this help
#
# Requirements: bash, git, gh (authenticated with repo + workflow scope),
# openssl, python3, cargo. Run from the repository root on a clean branch.
# ---------------------------------------------------------------------------
set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

KEY_FILE="$HOME/.stardust-release.key"
REPO=""
DO_RELEASE=1
VERSION=""
BUMP="patch"
SKIP_TESTS=0
WATCH=1
FORCE=0
DRY=0
ASSUME_YES=0

say()  { printf '\n\033[1;36m[rotate-key]\033[0m %s\n' "$*"; }
info() { printf '  • %s\n' "$*"; }
warn() { printf '\033[1;33m[rotate-key] %s\033[0m\n' "$*" >&2; }
die()  { printf '\033[1;31m[rotate-key] 错误: %s\033[0m\n' "$*" >&2; exit 1; }

usage() { awk 'NR>1 && /^#/ {sub(/^# ?/,""); print; next} NR>1 {exit}' "$0"; }

# macOS has no GNU `timeout` by default; fall back to plain execution when absent.
run_timeout() {
  local secs="$1"; shift
  if command -v timeout >/dev/null 2>&1; then timeout "$secs" "$@"
  elif command -v gtimeout >/dev/null 2>&1; then gtimeout "$secs" "$@"
  else "$@"; fi
}

while [ $# -gt 0 ]; do
  case "$1" in
    --key-file) KEY_FILE="$2"; shift 2 ;;
    --repo) REPO="$2"; shift 2 ;;
    --no-release) DO_RELEASE=0; shift ;;
    --version) VERSION="${2#v}"; shift 2 ;;
    --bump) BUMP="$2"; shift 2 ;;
    --skip-tests) SKIP_TESTS=1; shift ;;
    --no-watch) WATCH=0; shift ;;
    --force) FORCE=1; shift ;;
    --dry-run) DRY=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$BUMP" in patch|minor|major) ;; *) die "--bump 只能是 patch|minor|major" ;; esac
case "$KEY_FILE" in "~"*) KEY_FILE="$HOME${KEY_FILE#\~}" ;; esac

# ---------------------------------------------------------------- preconditions
say "0. 检查环境"
command -v git >/dev/null || die "缺少 git"
command -v gh >/dev/null || die "缺少 gh (GitHub CLI)"
command -v openssl >/dev/null || die "缺少 openssl"
command -v python3 >/dev/null || die "缺少 python3"
command -v cargo >/dev/null || die "缺少 cargo"
[ -d ".git" ] || die "请在 stardust-net 仓库根目录运行"
[ -f "crates/core/src/upgrade.rs" ] || die "找不到 crates/core/src/upgrade.rs"
[ -f "Cargo.toml" ] || die "找不到 Cargo.toml"

if [ -z "$REPO" ]; then
  REPO="$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)"
fi
[ -n "$REPO" ] || die "无法识别仓库，请用 --repo OWNER/REPO 指定"
gh auth status >/dev/null 2>&1 || die "gh 未登录：先执行 gh auth login"
if ! gh secret list -R "$REPO" >/dev/null 2>&1; then
  die "当前 gh 凭据无法访问 $REPO 的 Secrets（需要 repo 权限）"
fi

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
[ "$BRANCH" = "main" ] || die "当前在分支 ${BRANCH}，请切回 main 后重试"
if [ -n "$(git status --porcelain)" ]; then
  die "工作区不干净，请先提交或清理改动（git status --porcelain 有输出）"
fi
git remote get-url origin >/dev/null 2>&1 || die "没有 origin 远端"

REMOTE_URL="$(git remote get-url origin)"
EXPECT_SLUG="$(printf '%s' "$REMOTE_URL" | sed -E 's#\.git$##' | tr '/:' '  ' | awk '{print $(NF-1)"/"$NF}')"
if [ -n "$EXPECT_SLUG" ] && [ "$REPO" != "$EXPECT_SLUG" ]; then
  warn "origin 指向 ${EXPECT_SLUG}，但目标是 ${REPO}（以 --repo 为准）"
fi

EXISTING_RELEASES="$(gh release list -R "$REPO" --limit 1 2>/dev/null || true)"
if [ -n "$EXISTING_RELEASES" ] && [ "$FORCE" -ne 1 ]; then
  cat >&2 <<EOF

[rotate-key] 拒绝执行：$REPO 已存在 GitHub Release：
  $EXISTING_RELEASES
换密钥后，已发布节点（内置旧公钥）将无法验证用新私钥签名的更新。
如确认要轮换并发布新版本（旧节点需要手工重新安装一次新版本），请加 --force。
EOF
  exit 1
fi

CUR_VERSION="$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)"
[ -n "$CUR_VERSION" ] || die "无法从 Cargo.toml 读取当前版本"

bump_version() {
  local cur="$1" kind="$2"
  python3 - "$cur" "$kind" <<'PY'
import sys
cur, kind = sys.argv[1], sys.argv[2]
parts = (cur.split(".") + ["0", "0", "0"])[:3]
try:
    nums = [int(p) for p in parts]
except ValueError:
    raise SystemExit(f"无法解析版本号: {cur}")
maj, mn, pat = nums
if kind == "major": maj, mn, pat = maj + 1, 0, 0
elif kind == "minor": mn, pat = mn + 1, 0
else: pat += 1
print(f"{maj}.{mn}.{pat}")
PY
}

if [ "$DO_RELEASE" -eq 1 ]; then
  if [ -n "$VERSION" ]; then
    [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--version 必须是 X.Y.Z"
    NEW_VERSION="$VERSION"
    if [ "$(printf '%s\n%s\n' "$CUR_VERSION" "$NEW_VERSION" | sort -V | tail -1)" != "$NEW_VERSION" ] || [ "$NEW_VERSION" = "$CUR_VERSION" ]; then
      die "目标版本 $NEW_VERSION 必须大于当前版本 $CUR_VERSION"
    fi
  else
    NEW_VERSION="$(bump_version "$CUR_VERSION" "$BUMP")"
  fi
  TAG="v$NEW_VERSION"
  if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1 || [ -n "$(git ls-remote --tags origin "refs/tags/$TAG" 2>/dev/null)" ]; then
    die "tag $TAG 已存在（本地或远端）"
  fi
else
  NEW_VERSION=""
  TAG=""
fi

say "执行计划"
info "仓库: ${REPO}（分支 ${BRANCH}，工作区干净）"
info "私钥文件: ${KEY_FILE}（旧文件会备份为 ${KEY_FILE}.bak.<时间>）"
info "GitHub Secret: STARDUST_RELEASE_KEY（覆盖写入，不回显）"
info "固定公钥: crates/core/src/upgrade.rs :: RELEASE_PUBKEY_HEX"
info "单元测试: $([ "$SKIP_TESTS" -eq 1 ] && echo '跳过' || echo 'cargo test --release -p stardust-net --lib upgrade::')"
if [ "$DO_RELEASE" -eq 1 ]; then
  info "版本发布: $CUR_VERSION → ${NEW_VERSION}（tag ${TAG}，提交 → 推送 → 触发 Release 工作流）"
  info "等待工作流: $([ "$WATCH" -eq 1 ] && echo '是（完成并校验 checksums.json / checksums.json.sig）' || echo '否')"
else
  info "版本发布: 跳过（--no-release）"
fi

if [ "$DRY" -eq 1 ]; then
  say "dry-run：以上为计划，未做任何修改"
  exit 0
fi
if [ "$ASSUME_YES" -ne 1 ]; then
  printf '\n继续执行？[y/N] '
  read -r ans </dev/tty || ans=""
  case "$ans" in y|Y|yes|YES) ;; *) echo "已取消"; exit 1 ;; esac
fi

# ---------------------------------------------------------------- 1. new seed
say "1. 生成新的 Ed25519 发布私钥（32 字节种子 hex）"
mkdir -p "$(dirname "$KEY_FILE")"
if [ -f "$KEY_FILE" ]; then
  OLD_BACKUP="${KEY_FILE}.bak.$(date +%Y%m%d-%H%M%S)"
  cp -p "$KEY_FILE" "$OLD_BACKUP"
  chmod 600 "$OLD_BACKUP"
  info "旧私钥已备份: $OLD_BACKUP"
fi
TMP_SEED="$(mktemp "${KEY_FILE}.XXXXXX")"
trap 'rm -f "$TMP_SEED" 2>/dev/null || true' EXIT
openssl rand -hex 32 > "$TMP_SEED"
if ! grep -Eq '^[0-9a-f]{64}$' "$TMP_SEED"; then
  die "生成的种子格式异常"
fi
chmod 600 "$TMP_SEED"
mv -f "$TMP_SEED" "$KEY_FILE"
trap - EXIT
info "新私钥已写入 ${KEY_FILE}（0600，内容不输出）"

# ---------------------------------------------------------------- 2. secret
say "2. 更新仓库 Secret STARDUST_RELEASE_KEY"
gh secret set STARDUST_RELEASE_KEY -R "$REPO" < "$KEY_FILE" >/dev/null
gh secret list -R "$REPO" | grep -q '^STARDUST_RELEASE_KEY' || die "Secret 写入后未查到 STARDUST_RELEASE_KEY"
info "Secret 已更新（${REPO}）"

# ---------------------------------------------------------------- 3. pubkey
say "3. 推导公钥并固定到 RELEASE_PUBKEY_HEX"
BIN="$ROOT/target/release/stardust"
if [ ! -x "$BIN" ]; then
  info "未找到 ${BIN}，先构建主程序（cargo build --release -p stardust-net）…"
  cargo build --release -p stardust-net
fi
PUB="$(STARDUST_RELEASE_KEY="$(cat "$KEY_FILE")" "$BIN" upgrade sign --key env:STARDUST_RELEASE_KEY --pubkey | tr -d '\r\n')"
[ "${#PUB}" -eq 64 ] || die "推导出的公钥长度异常: ${#PUB}"
grep -Eq '^[0-9a-f]{64}$' <<<"$PUB" || die "推导出的公钥格式异常"
OLD_PUB="$(sed -n 's/^pub const RELEASE_PUBKEY_HEX: &str = "\(.*\)";$/\1/p' crates/core/src/upgrade.rs | head -1)"
python3 - "$PUB" <<'PY'
import re, sys
pub = sys.argv[1]
p = "crates/core/src/upgrade.rs"
s = open(p, encoding="utf-8").read()
pat = re.compile(r'^pub const RELEASE_PUBKEY_HEX: &str = "[^"]*";$', re.M)
if len(pat.findall(s)) != 1:
    raise SystemExit("upgrade.rs 中未找到唯一的 RELEASE_PUBKEY_HEX 定义")
s2 = pat.sub(f'pub const RELEASE_PUBKEY_HEX: &str = "{pub}";', s, count=1)
open(p, "w", encoding="utf-8").write(s2)
PY
if [ "$OLD_PUB" = "$PUB" ]; then
  warn "新公钥与旧公钥相同（理论上不可能），继续"
else
  info "公钥已更新: ${OLD_PUB:0:12}… → ${PUB:0:12}…（完整公钥: ${PUB}）"
fi

# ---------------------------------------------------------------- 4. lock/tests
say "4. 更新 Cargo.lock 并运行签名/升级相关单元测试"
cargo metadata --format-version 1 --offline >/dev/null 2>&1 || cargo metadata --format-version 1 >/dev/null
if [ "$SKIP_TESTS" -eq 0 ]; then
  cargo test --release -p stardust-net --lib upgrade:: 2>&1 | tail -15
  info "升级/签名测试通过"
else
  info "已跳过测试（--skip-tests）"
fi
# 让后续本地校验使用的是固定了新公钥的二进制
cargo build --release -p stardust-net 2>&1 | tail -2
PINNED="$("$BIN" upgrade info 2>/dev/null | python3 -c 'import sys,json; print(json.load(sys.stdin).get("trust_source",{}).get("pubkey_pinned"))' 2>/dev/null || echo unknown)"
[ "$PINNED" = "True" ] || die "构建后的二进制未显示 pubkey_pinned=true（实际: ${PINNED}）"
info "新二进制确认 pubkey_pinned=true"

# ---------------------------------------------------------------- 5. commit key
say "5. 提交并推送新的固定公钥"
git add crates/core/src/upgrade.rs Cargo.lock
if ! git diff --cached --quiet; then
  git commit -q -m "chore(release): rotate Ed25519 release signing key"
  git push -q origin "HEAD:main"
  info "已提交并推送: $(git log --oneline -1)"
else
  warn "没有可提交的变化（公钥未变？）"
fi

# ---------------------------------------------------------------- 6. release
if [ "$DO_RELEASE" -eq 1 ]; then
  say "6. 发布版本 $TAG"
  python3 - "$NEW_VERSION" <<'PY'
import re, sys
new = sys.argv[1]
p = "Cargo.toml"
s = open(p, encoding="utf-8").read()
m = re.search(r'(?ms)^\[workspace\.package\]\n(.*?)(?=^\[|\Z)', s)
if not m:
    raise SystemExit("Cargo.toml 缺少 [workspace.package]")
block = m.group(1)
nb = re.sub(r'(?m)^version = "[^"]*"$', f'version = "{new}"', block, count=1)
if nb == block:
    raise SystemExit("未能更新 [workspace.package].version")
s = s[:m.start(1)] + nb + s[m.end(1):]
open(p, "w", encoding="utf-8").write(s)
PY
  cargo metadata --format-version 1 --offline >/dev/null 2>&1 || cargo metadata --format-version 1 >/dev/null
  git add Cargo.toml Cargo.lock
  git commit -q -m "chore(release): $TAG"
  git push -q origin "HEAD:main"
  info "版本提交: $(git log --oneline -1)"
  git tag -a "$TAG" -m "Stardust Net $TAG"
  git push -q origin "refs/tags/$TAG"
  info "已推送 tag ${TAG}（触发 Release 工作流）"
  SHA="$(git rev-parse HEAD)"
  RUN_ID=""
  for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do
    RUN_ID="$(gh run list -R "$REPO" --workflow release.yml --event push --limit 5 --json databaseId,headSha --jq ".[] | select(.headSha==\"$SHA\") | .databaseId" 2>/dev/null | head -1 || true)"
    [ -n "$RUN_ID" ] && break
    sleep 5
  done
  if [ -z "$RUN_ID" ]; then
    warn "暂未找到对应工作流运行；稍后用 gh run list -R $REPO --workflow release.yml 查看"
  else
    info "工作流运行: https://github.com/$REPO/actions/runs/$RUN_ID"
    if [ "$WATCH" -eq 1 ]; then
      say "等待工作流完成（可用 --no-watch 跳过等待）"
      if ! gh run watch "$RUN_ID" -R "$REPO" --exit-status --interval 20 >/dev/null 2>&1; then
        warn "工作流失败，最近日志："
        gh run view "$RUN_ID" -R "$REPO" --log-failed 2>&1 | tail -40 || true
        die "Release 工作流失败: https://github.com/$REPO/actions/runs/$RUN_ID"
      fi
      info "工作流成功"
      say "7. 校验发布产物（checksums.json + 签名）"
      ASSETS=""
      for _ in 1 2 3 4 5 6; do
        ASSETS="$(gh release view "$TAG" -R "$REPO" --json assets --jq '.assets[].name' 2>/dev/null || true)"
        echo "$ASSETS" | grep -qx 'checksums.json' && echo "$ASSETS" | grep -qx 'checksums.json.sig' && break
        sleep 5
      done
      echo "$ASSETS" | grep -qx 'checksums.json' || die "Release $TAG 缺少 checksums.json"
      echo "$ASSETS" | grep -qx 'checksums.json.sig' || die "Release $TAG 缺少 checksums.json.sig（STARDUST_RELEASE_KEY Secret 未生效？）"
      TMPD="$(mktemp -d "${TMPDIR:-/tmp}/sd-release-verify.XXXXXX")"
      if gh release download "$TAG" -R "$REPO" --pattern 'checksums.json*' --dir "$TMPD" >/dev/null 2>&1; then
        SIGCHARS="$(tr -d '\r\n' < "$TMPD/checksums.json.sig" | wc -c | tr -d ' ')"
        [ "$SIGCHARS" = "128" ] || die "checksums.json.sig 长度异常（应为 128 个 hex 字符，实际 ${SIGCHARS}）"
        info "checksums.json.sig 已发布（128 位 hex 签名）"
      fi
      rm -rf "$TMPD"
      # 端到端：用固定了新公钥的本地二进制查询真实 Release 并验签
      VDATA="$(mktemp -d "${TMPDIR:-/tmp}/sd-upgrade-verify.XXXXXX")"
      "$BIN" --data-dir "$VDATA" init --agree-covenant >/dev/null 2>&1 || true
      VOUT="$(run_timeout 90 "$BIN" --data-dir "$VDATA" upgrade check 2>&1 || true)"
      "$BIN" --data-dir "$VDATA" stop >/dev/null 2>&1 || true
      pkill -9 -f "stardust --data-dir $VDATA" >/dev/null 2>&1 || true
      rm -rf "$VDATA"
      if echo "$VOUT" | grep -q '"source": "github-release:' && ! echo "$VOUT" | grep -q '签名校验失败'; then
        info "新二进制对真实 Release 验签通过（upgrade check: $(echo "$VOUT" | tr -d '\n' | grep -o '"latest": "[^"]*"' | head -1)）"
      else
        warn "本地 upgrade check 未确认成功（可能网络/发布同步延迟），输出片段："
        echo "$VOUT" | head -c 400; echo
      fi
    else
      info "已跳过等待（--no-watch）；查看进度: gh run watch $RUN_ID -R $REPO"
    fi
  fi
  say "完成"
  info "发布地址: https://github.com/$REPO/releases/tag/$TAG"
else
  say "完成（仅轮换密钥，未发布版本）"
fi
info "私钥备份: ${KEY_FILE}（0600）——请妥善保管，不要提交到仓库"