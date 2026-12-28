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
#   * user-facing archives:
#       stardust-net-cli-<platform>.tar.gz|.zip
#       stardust-net-desktop-<platform>.tar.gz|.app.zip|.zip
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
}

zip_dir() { # $1 = source dir (its basename becomes the zip root), $2 = zip path
  local src="$1" zip="$2"
  if command -v zip >/dev/null 2>&1; then
    (cd "$(dirname "$src")" && zip -qry "$zip" "$(basename "$src")")
  else
    powershell.exe -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$src")' -DestinationPath '$(cygpath -w "$zip")' -Force"
  fi
}

if [ "$KIND" = "macos" ]; then
  # CLI tarball
  stage_cli "$WORK/cli/stardust-net-cli"
  tar -czf "$OUT/stardust-net-cli-$PLAT.tar.gz" -C "$WORK/cli" stardust-net-cli
  # Desktop: self-contained .app bundle
  APP_DIR="$WORK/app" APP_NAME="星尘之网.app" STARDUST_VERSION="$VERSION" bash "$ROOT/scripts/make-macos-app.sh" "$CORE_SRC" >/dev/null
  ditto -c -k --keepParent "$WORK/app/星尘之网.app" "$OUT/stardust-net-desktop-$PLAT.app.zip"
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
else
  # windows
  stage_cli "$WORK/cli/stardust-net-cli"
  zip_dir "$WORK/cli/stardust-net-cli" "$OUT/stardust-net-cli-$PLAT.zip"
  D="$WORK/desk/StardustNet"
  stage_cli "$D"
  printf '@echo off\r\nsetlocal\r\nset "DIR=%%~dp0"\r\nif not exist "%%USERPROFILE%%\\.stardust\\init.json" "%%DIR%%stardust.exe" init --agree-covenant\r\n"%%DIR%%stardust.exe" web\r\n' > "$D/Stardust Net.bat"
  zip_dir "$D" "$OUT/stardust-net-desktop-$PLAT.zip"
fi

echo "[ci-package] done -> $OUT"
ls -la "$OUT" | awk '{print "  " $5 "  " $9}' | grep -E 'stardust' || true
