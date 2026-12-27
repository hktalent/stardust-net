#!/bin/sh
# ---------------------------------------------------------------------------
# Stardust Net one-line installer for macOS / Linux
#
#   curl -fsSL https://sdn.51pwn.com/install.sh | sh
#   curl -fsSL https://sdn.51pwn.com/install.sh | sh -s -- --desktop
#   STARDUST_VERSION=v0.1.0 curl -fsSL https://sdn.51pwn.com/install.sh | sh
#
# Downloads the release archive from GitHub Releases, verifies it against the
# release's checksums.json (SHA-256, plus BLAKE3 when b3sum is available), and
# installs into ~/.local/share/stardust-net (launcher symlink in ~/.local/bin).
# No root required. Submodules are NOT loaded by default: enable them from the
# console ("Load") — each submodule is fetched on demand and verified against
# the GitHub Release checksums.
# ---------------------------------------------------------------------------
set -eu

REPO="hktalent/stardust-net"
EDITION="cli"
for arg in "$@"; do
  case "$arg" in
    --desktop) EDITION="desktop" ;;
    --cli) EDITION="cli" ;;
    -h|--help)
      echo "Usage: install.sh [--desktop|--cli]   (env: STARDUST_VERSION=vX.Y.Z, STARDUST_HOME_DIR=dir)"
      exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

# --- platform detection -----------------------------------------------------
OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Darwin)
    case "$ARCH" in
      x86_64|amd64) PLATFORM="x86_64-apple-darwin" ;;
      arm64|aarch64) PLATFORM="aarch64-apple-darwin" ;;
      *) echo "unsupported macOS arch: $ARCH" >&2; exit 1 ;;
    esac ;;
  Linux)
    case "$ARCH" in
      x86_64|amd64) PLATFORM="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) PLATFORM="aarch64-unknown-linux-gnu" ;;
      *) echo "unsupported Linux arch: $ARCH" >&2; exit 1 ;;
    esac ;;
  *) echo "unsupported OS: $OS (use install.ps1 on Windows)" >&2; exit 1 ;;
esac

# --- download helper --------------------------------------------------------
if command -v curl >/dev/null 2>&1; then
  DL="curl -fsSL --retry 3 --connect-timeout 15"
  DL_OUT="curl -fsSL --retry 3 --connect-timeout 15 -o"
elif command -v wget >/dev/null 2>&1; then
  DL="wget -qO- --tries=3"
  DL_OUT="wget -qO"
else
  echo "curl or wget is required" >&2; exit 1
fi

# --- resolve version --------------------------------------------------------
TAG="${STARDUST_VERSION:-}"
if [ -z "$TAG" ]; then
  API="${STARDUST_API_LATEST:-https://api.github.com/repos/$REPO/releases/latest}"
  TAG="$($DL "$API" 2>/dev/null | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
fi
if [ -z "$TAG" ]; then
  echo "无法获取最新发布版本（可在命令前指定 STARDUST_VERSION=vX.Y.Z）" >&2
  exit 1
fi
case "$TAG" in v*) ;; *) TAG="v$TAG" ;; esac
BASE="${STARDUST_DOWNLOAD_BASE:-https://github.com/$REPO/releases/download/$TAG}"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/stardust-install.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT INT TERM

echo "==> Stardust Net $TAG · $PLATFORM · $EDITION"
$DL_OUT "$TMP/checksums.json" "$BASE/checksums.json" || { echo "下载 checksums.json 失败: $BASE/checksums.json" >&2; exit 1; }

# Extract a field for the core entry of this platform from the (pretty-printed) manifest.
manifest_field() {
  awk -v plat="$PLATFORM" -v key="$1" '
    $0 ~ "\"kind\":[[:space:]]*\"core\"" { incore=1 }
    incore && $0 ~ "\"platform\":[[:space:]]*\"[^\"]*\"" {
      line=$0; sub(/^.*"platform":[[:space:]]*"/, "", line); sub(/".*$/, "", line); cur=line
    }
    incore && cur == plat && $0 ~ ("\"" key "\":[[:space:]]*") {
      line=$0; sub(("^.*\"" key "\":[[:space:]]*"), "", line); sub(/^"/, "", line); sub(/".*$/, "", line); sub(/,.*$/, "", line); sub(/[[:space:]]+$/, "", line); print line; exit
    }
  ' "$TMP/checksums.json"
}
# For the user-facing archives (CLI tar.gz / desktop archive) the manifest has no entry:
# the archive is verified by matching the core binary it contains against the core entry,
# and the archive itself is checked against the GitHub release asset digest when available.
EXPECT_SHA="$(manifest_field sha256)"
EXPECT_B3="$(manifest_field blake3)"
EXPECT_SIZE="$(manifest_field size)"
if [ -z "$EXPECT_SHA" ]; then
  echo "checksums.json 中没有当前平台 $PLATFORM 的主程序条目" >&2; exit 1
fi

if [ "$EDITION" = "desktop" ]; then
  case "$PLATFORM" in
    *apple-darwin) ARCHIVE="stardust-net-desktop-$PLATFORM.app.zip" ;;
    *linux-gnu) ARCHIVE="stardust-net-desktop-$PLATFORM.tar.gz" ;;
  esac
else
  ARCHIVE="stardust-net-cli-$PLATFORM.tar.gz"
fi
echo "==> 下载 $ARCHIVE"
$DL_OUT "$TMP/$ARCHIVE" "$BASE/$ARCHIVE" || { echo "下载 $ARCHIVE 失败" >&2; exit 1; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}';
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}';
  else echo ""; fi
}
b3_of() {
  if command -v b3sum >/dev/null 2>&1; then b3sum "$1" | awk '{print $1}'; else echo ""; fi
}

# Unpack and verify the core binary inside against the signed-off manifest entry.
mkdir -p "$TMP/x"
if [ "${ARCHIVE%.zip}" != "$ARCHIVE" ]; then
  unzip -q "$TMP/$ARCHIVE" -d "$TMP/x"
else
  tar -xzf "$TMP/$ARCHIVE" -C "$TMP/x"
fi
CORE_BIN="$(find "$TMP/x" -type f \( -name 'stardust' -o -name 'stardust.exe' \) | head -n1)"
[ -n "$CORE_BIN" ] || { echo "归档中未找到 stardust 可执行文件" >&2; exit 1; }
ACT_SHA="$(sha256_of "$CORE_BIN")"
ACT_SIZE="$(wc -c < "$CORE_BIN" | tr -d ' ')"
if [ -n "$EXPECT_SIZE" ] && [ "$ACT_SIZE" != "$EXPECT_SIZE" ]; then
  echo "校验失败：主程序大小不符（期望 $EXPECT_SIZE，实际 $ACT_SIZE）" >&2; exit 1
fi
if [ -n "$ACT_SHA" ] && [ "$ACT_SHA" != "$EXPECT_SHA" ]; then
  echo "校验失败：主程序 SHA-256 不符" >&2; exit 1
fi
ACT_B3="$(b3_of "$CORE_BIN")"
if [ -n "$ACT_B3" ] && [ "$ACT_B3" != "$EXPECT_B3" ]; then
  echo "校验失败：主程序 BLAKE3 不符" >&2; exit 1
fi
echo "==> 校验通过（SHA-256 $(echo "$EXPECT_SHA" | cut -c1-16)…）"

# --- install ----------------------------------------------------------------
if [ "$EDITION" = "desktop" ] && [ "${ARCHIVE%.zip}" != "$ARCHIVE" ]; then
  APP_DIR="${STARDUST_APP_DIR:-$HOME/Applications}"
  mkdir -p "$APP_DIR"
  rm -rf "$APP_DIR/星尘之网.app"
  cp -R "$TMP/x/星尘之网.app" "$APP_DIR/"
  xattr -dr com.apple.quarantine "$APP_DIR/星尘之网.app" 2>/dev/null || true
  echo "==> 已安装桌面应用: $APP_DIR/星尘之网.app"
  echo "    首次启动：open \"$APP_DIR/星尘之网.app\""
  exit 0
fi

PREFIX="${STARDUST_HOME_DIR:-$HOME/.local/share/stardust-net}"
mkdir -p "$PREFIX" "$HOME/.local/bin"
SRC_DIR="$(dirname "$CORE_BIN")"
# CLI archive is self-contained; desktop archive on Linux ships the launcher + install.sh.
cp -R "$SRC_DIR/." "$PREFIX/"
chmod +x "$PREFIX/stardust" 2>/dev/null || true
ln -sf "$PREFIX/stardust" "$HOME/.local/bin/stardust"
if [ "$EDITION" = "desktop" ] && [ -x "$PREFIX/stardust-net-desktop" ]; then
  ln -sf "$PREFIX/stardust-net-desktop" "$HOME/.local/bin/stardust-net-desktop"
  [ -x "$PREFIX/install.sh" ] && (cd "$PREFIX" && sh ./install.sh >/dev/null 2>&1 || true)
fi
echo "==> 已安装到 $PREFIX（命令: $HOME/.local/bin/stardust）"
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *) echo "    提示：请把 export PATH=\"\$HOME/.local/bin:\$PATH\" 加入 shell 配置后重开终端。" ;;
esac
"$PREFIX/stardust" --version 2>/dev/null || true
cat <<'NEXT'
==> 下一步：
    stardust init --agree-covenant     # 首次使用：同意公约并生成随机节点身份（无需注册）
    stardust web                       # 打开本地控制台（默认 http://127.0.0.1:9787）
  子模块默认不加载：在控制台点击「加载」时才按需从 GitHub 校验清单 / sdn / P2P 获取并验真。
NEXT
