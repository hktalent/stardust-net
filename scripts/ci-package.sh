#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# ci-package.sh — package one platform's release outputs (used by the GitHub
# Actions release workflow, also runnable locally).
#
# Usage: scripts/ci-package.sh <platform> <target-triple> <linux|macos|windows> <version> <out-dir>
#
# Produces in <out-dir>:
#   * canonical update assets consumed by `checksums.json` / self-upgrade:
#       stardust-<platform>[.exe]
#       libstardust_plugin_<name>-<platform>.<so|dylib|dll>
#   * user-facing archives (three editions, see docs/PACKAGING.zh-CN.md):
#       stardust-net-cli-<platform>.tar.gz|.zip            CLI 命令行版
#       stardust-net-desktop-<platform>.tar.gz|.app.zip|.zip  桌面版（Windows / macOS / Linux）
#       stardust-net-intranet-web-<platform>.tar.gz|.zip   内网 Web 版（单实例多用户共用，0.0.0.0 监听 + 移动端引导页）
#     (移动端 PWA 独立发行包 `stardust-net-mobile-<version>.zip` 由 scripts/ci-package-mobile.sh 生成，
#      本脚本只把同一套 PWA 资源内嵌为 intranet-web 归档里的 `mobile/` 目录。)
#
# Env: STARDUST_BIN_DIR overrides the build output directory
#      (default: target/<target>/release).
# ---------------------------------------------------------------------------
set -euo pipefail

PLAT="${1:?platform}"; TARGET="${2:?target}"; KIND="${3:?os kind}"; VERSION="${4:?version}"; OUT="${5:?out dir}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
SRC="${STARDUST_BIN_DIR:-$ROOT/target/$TARGET/release}"
PLUGINS=(social tunnel sync dedup rcm mplay assist)
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

case "$KIND" in
  linux)
    CORE_SRC="$SRC/stardust"; PLUG_PREFIX="libstardust_plugin_"; PLUG_EXT=so
    CORE_NAME="stardust-$PLAT"; CANON_PREFIX="libstardust_plugin_"; ;;
  macos)
    CORE_SRC="$SRC/stardust"; PLUG_PREFIX="libstardust_plugin_"; PLUG_EXT=dylib
    CORE_NAME="stardust-$PLAT"; CANON_PREFIX="libstardust_plugin_"; ;;
  windows)
    CORE_SRC="$SRC/stardust.exe"; PLUG_PREFIX="stardust_plugin_"; PLUG_EXT=dll
    CORE_NAME="stardust-$PLAT.exe"; CANON_PREFIX="libstardust_plugin_"; ;;
  *) echo "unknown os kind: $KIND" >&2; exit 2 ;;
esac

[ -f "$CORE_SRC" ] || { echo "missing core binary: $CORE_SRC" >&2; exit 1; }
cp "$CORE_SRC" "$OUT/$CORE_NAME"
chmod +x "$OUT/$CORE_NAME" 2>/dev/null || true
for p in "${PLUGINS[@]}"; do
  src="$SRC/${PLUG_PREFIX}${p}.${PLUG_EXT}"
  [ -f "$src" ] || { echo "missing plugin library: $src" >&2; exit 1; }
  cp "$src" "$OUT/${CANON_PREFIX}${p}-${PLAT}.${PLUG_EXT}"
done
echo "[ci-package] canonical assets staged for $PLAT ($KIND $VERSION)"
ls -la "$OUT" | awk '{print "  " $5 "  " $9}' | grep -E 'stardust' || true

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

stage_cli() { # $1 = dir to populate
  local d="$1"
  mkdir -p "$d"
  if [ "$KIND" = windows ]; then cp "$CORE_SRC" "$d/stardust.exe"; else cp "$CORE_SRC" "$d/stardust"; chmod +x "$d/stardust"; fi
  for p in "${PLUGINS[@]}"; do cp "$SRC/${PLUG_PREFIX}${p}.${PLUG_EXT}" "$d/${PLUG_PREFIX}${p}.${PLUG_EXT}"; done
  [ -f README.md ] && cp README.md "$d/README.md"
  [ -f README.zh-CN.md ] && cp README.zh-CN.md "$d/README.zh-CN.md"
  [ -f LICENSE ] && cp LICENSE "$d/LICENSE" || true
  [ -f THIRD_PARTY_NOTICES.md ] && cp THIRD_PARTY_NOTICES.md "$d/THIRD_PARTY_NOTICES.md" || true
}

zip_dir() { # $1 = source dir (its basename becomes the zip root), $2 = zip path
  local src="$1" zip="$2"
  if command -v zip >/dev/null 2>&1; then
    (cd "$(dirname "$src")" && zip -qry "$zip" "$(basename "$src")")
  else
    powershell.exe -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$src")' -DestinationPath '$(cygpath -w "$zip")' -Force"
  fi
}

# ---- 内网 Web 版（单实例多用户共用）：主程序 + 插件 + 局域网启动脚本 + 移动端 PWA 静态资源 ----
stage_intranet_web() { # $1 = dir to populate
  local d="$1"
  stage_cli "$d"
  bash "$ROOT/scripts/ci-package-mobile.sh" "$VERSION" - "$d/mobile" >/dev/null
  if [ "$KIND" = windows ]; then
    cat > "$d/Start Intranet Web.bat" <<'BAT'
@echo off
rem Stardust Net - Intranet Web edition (single instance, many LAN users).
setlocal
set "DIR=%~dp0"
if "%STARDUST_HOME%"=="" (set "DATA=%DIR%data") else (set "DATA=%STARDUST_HOME%")
if not exist "%DATA%\init.json" "%DIR%stardust.exe" --data-dir "%DATA%" init --agree-covenant
if "%STARDUST_WEB_TOKEN%"=="" (
  echo Set STARDUST_WEB_TOKEN to a strong admin token before exposing this instance to the LAN.
  set "STARDUST_WEB_TOKEN=change-me-admin-token"
)
if "%STARDUST_WEB_PORT%"=="" set "STARDUST_WEB_PORT=9787"
echo Admin console : http://<this-pc-lan-ip>:%STARDUST_WEB_PORT%/?token=%STARDUST_WEB_TOKEN%
echo Phone / mobile: http://<this-pc-lan-ip>:%STARDUST_WEB_PORT%/mobile
echo Add user      : "%DIR%stardust.exe" --data-dir "%DATA%" web-user add <name>
"%DIR%stardust.exe" --data-dir "%DATA%" web --listen "0.0.0.0:%STARDUST_WEB_PORT%" --no-open --lan --token "%STARDUST_WEB_TOKEN%" --plugin-dir "%DIR%"
BAT
  else
    cat > "$d/start-intranet-web.sh" <<'SH'
#!/usr/bin/env bash
# 星尘之网 · 内网 Web 版：单实例、局域网多用户共用（默认监听 0.0.0.0:9787，开启 --lan）
set -u
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/stardust"
DATA="${STARDUST_HOME:-$DIR/data}"
PORT="${STARDUST_WEB_PORT:-9787}"
mkdir -p "$DATA"
if [ ! -f "$DATA/init.json" ]; then "$BIN" --data-dir "$DATA" init --agree-covenant >/dev/null 2>&1 || true; fi
TOKEN="${STARDUST_WEB_TOKEN:-}"
if [ -z "$TOKEN" ]; then
  TOKENFILE="$DATA/intranet-web-admin.token"
  if [ ! -s "$TOKENFILE" ]; then
    umask 077
    printf 'sd%s\n' "$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')" > "$TOKENFILE"
  fi
  TOKEN="$(cat "$TOKENFILE")"
fi
IP="$( (hostname -I 2>/dev/null | awk '{print $1}') || true )"
if [ -z "$IP" ] && command -v ipconfig >/dev/null 2>&1; then IP="$(ipconfig getifaddr en0 2>/dev/null || true)"; fi
[ -n "$IP" ] || IP="<本机局域网IP>"
echo "星尘之网 · 内网 Web 版已启动（单实例，局域网多用户共用）"
echo "  管理员控制台 : http://$IP:$PORT/?token=$TOKEN"
echo "  手机 / 移动端: http://$IP:$PORT/mobile"
echo "  新增用户令牌 : \"$BIN\" --data-dir \"$DATA\" web-user add <用户名>"
echo "  数据目录     : $DATA"
exec "$BIN" --data-dir "$DATA" web --listen "0.0.0.0:$PORT" --no-open --lan --token "$TOKEN" --plugin-dir "$DIR"
SH
    chmod +x "$d/start-intranet-web.sh"
  fi
  cat > "$d/README-intranet-web.txt" <<TXT
Stardust Net · Intranet Web edition v${VERSION}
星尘之网 · 内网 Web 版 v${VERSION}

What it is / 是什么
  One node instance on a server or office PC, shared by many LAN users in their
  browsers (desktop, tablet or phone). Each user gets their own access token and
  role; admins keep full control.
  在内网一台服务器/办公电脑上运行 1 个节点实例，局域网内多人在浏览器（电脑、平板、手机）
  共用这个实例；每位用户使用自己的访问令牌，管理员保留完整权限。

Start / 启动
  Linux / macOS : ./start-intranet-web.sh          (env: STARDUST_WEB_PORT, STARDUST_WEB_TOKEN, STARDUST_HOME)
  Windows       : double-click "Start Intranet Web.bat"
  Docker        : docker compose -f docker-compose.yml up -d   (see docker/ bundle / deploy/docker/)

Access / 访问
  Admin console : http://<server-lan-ip>:9787/?token=<admin token>
  Phone / mobile: http://<server-lan-ip>:9787/mobile   (add to home screen)
  Per-user token: stardust --data-dir <data> web-user add <name>

The mobile/ folder holds the same PWA assets the node serves at /mobile, for
hosting on a static site if needed.
TXT
}

if [ "$KIND" = "macos" ]; then
  # CLI tarball
  stage_cli "$WORK/cli/stardust-net-cli"
  tar -czf "$OUT/stardust-net-cli-$PLAT.tar.gz" -C "$WORK/cli" stardust-net-cli
  # Desktop: self-contained .app bundle
  APP_DIR="$WORK/app" APP_NAME="星尘之网.app" STARDUST_VERSION="$VERSION" bash "$ROOT/scripts/make-macos-app.sh" "$CORE_SRC" >/dev/null
  ditto -c -k --keepParent "$WORK/app/星尘之网.app" "$OUT/stardust-net-desktop-$PLAT.app.zip"
  stage_intranet_web "$WORK/web/stardust-net-intranet-web"
  tar -czf "$OUT/stardust-net-intranet-web-$PLAT.tar.gz" -C "$WORK/web" stardust-net-intranet-web
elif [ "$KIND" = "linux" ]; then
  stage_cli "$WORK/cli/stardust-net-cli"
  tar -czf "$OUT/stardust-net-cli-$PLAT.tar.gz" -C "$WORK/cli" stardust-net-cli
  # Desktop: launcher script + freedesktop entry + installer
  D="$WORK/desk/stardust-net-desktop"
  stage_cli "$D"
  cat > "$D/stardust-net-desktop" <<'LAUNCH'
#!/usr/bin/env bash
# Stardust Net desktop launcher: starts (or reuses) the local web console in the default browser.
set -u
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/stardust"
DATA="${STARDUST_HOME:-$HOME/.stardust}"
PORT="${STARDUST_WEB_PORT:-9787}"
mkdir -p "$DATA"
[ -f "$DATA/init.json" ] || "$BIN" --data-dir "$DATA" init --agree-covenant >/dev/null 2>&1 || true
exec "$BIN" --data-dir "$DATA" web --listen "127.0.0.1:$PORT" --plugin-dir "$DIR"
LAUNCH
  chmod +x "$D/stardust-net-desktop"
  cat > "$D/stardust-net.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=Stardust Net
Name[zh_CN]=星尘之网
Comment=Decentralized, anonymous, encrypted P2P desktop console (local web UI)
Exec=sh -c 'cd "\$HOME/.local/share/stardust-net-desktop" && exec ./stardust-net-desktop'
Terminal=false
Categories=Network;Utility;
DESK
  cat > "$D/install.sh" <<'INST'
#!/usr/bin/env sh
# Install Stardust Net desktop launcher for the current user (no root required).
set -eu
SRC="$(cd "$(dirname "$0")" && pwd)"
DEST="$HOME/.local/share/stardust-net-desktop"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications" "$DEST"
cp -r "$SRC/." "$DEST/"
chmod +x "$DEST/stardust" "$DEST/stardust-net-desktop"
ln -sf "$DEST/stardust-net-desktop" "$HOME/.local/bin/stardust-net-desktop"
cp "$DEST/stardust-net.desktop" "$HOME/.local/share/applications/stardust-net.desktop"
echo "Installed. Launch 'Stardust Net' from your application menu, or run: stardust-net-desktop"
INST
  chmod +x "$D/install.sh"
  tar -czf "$OUT/stardust-net-desktop-$PLAT.tar.gz" -C "$WORK/desk" stardust-net-desktop
  stage_intranet_web "$WORK/web/stardust-net-intranet-web"
  tar -czf "$OUT/stardust-net-intranet-web-$PLAT.tar.gz" -C "$WORK/web" stardust-net-intranet-web
else
  # windows
  stage_cli "$WORK/cli/stardust-net-cli"
  zip_dir "$WORK/cli/stardust-net-cli" "$OUT/stardust-net-cli-$PLAT.zip"
  D="$WORK/desk/StardustNet"
  stage_cli "$D"
  printf '@echo off\r\nsetlocal\r\nset "DIR=%%~dp0"\r\nif not exist "%%USERPROFILE%%\\.stardust\\init.json" "%%DIR%%stardust.exe" init --agree-covenant\r\n"%%DIR%%stardust.exe" web\r\n' > "$D/Stardust Net.bat"
  zip_dir "$D" "$OUT/stardust-net-desktop-$PLAT.zip"
  stage_intranet_web "$WORK/web/stardust-net-intranet-web"
  zip_dir "$WORK/web/stardust-net-intranet-web" "$OUT/stardust-net-intranet-web-$PLAT.zip"
fi

echo "[ci-package] done -> $OUT"
ls -la "$OUT" | awk '{print "  " $5 "  " $9}' | grep -E 'stardust' || true
