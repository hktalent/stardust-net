#!/usr/bin/env bash
# 生成 macOS 桌面包装应用「星尘之网.app」：双击即启动本地 Web 控制台并自动打开默认浏览器。
# 用法：APP_DIR=<输出目录> bash scripts/make-macos-app.sh [stardust 可执行文件路径]
# 默认把仓库内的可执行文件与四个子程序动态库一起打进 .app（自包含，可整体拷走/压缩分发）；
# 安装到 ~/Applications/星尘之网.app。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$ROOT/target/release/stardust}"
[ -x "$BIN" ] || { echo "找不到可执行文件：$BIN（请先 cargo build --release --workspace）" >&2; exit 1; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
BINDIR="$(dirname "$BIN")"
VERSION="${STARDUST_VERSION:-$(awk -F'"' '/^version *=/{print $2; exit}' "$ROOT/Cargo.toml")}"
APP_DIR="${APP_DIR:-$HOME/Applications}"
APP_NAME="${APP_NAME:-星尘之网.app}"
APP="$APP_DIR/$APP_NAME"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP_DIR"

# 自包含：主程序 + 子程序动态库全部放进 Contents/MacOS（主程序会从可执行文件同目录查找插件）
cp "$BIN" "$APP/Contents/MacOS/stardust"
chmod 0755 "$APP/Contents/MacOS/stardust"
for lib in "$BINDIR"/libstardust_plugin_*.dylib; do
  [ -f "$lib" ] && cp "$lib" "$APP/Contents/MacOS/"
done

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>net.stardust.desktop</string>
  <key>CFBundleName</key><string>星尘之网</string>
  <key>CFBundleDisplayName</key><string>星尘之网</string>
  <key>CFBundleExecutable</key><string>launch-stardust-web</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST

cat > "$APP/Contents/MacOS/launch-stardust-web" <<'SH'
#!/usr/bin/env bash
# 由 scripts/make-macos-app.sh 生成。双击后：确保节点已初始化 → 启动（或复用）本地 Web 控制台 → 打开默认浏览器。
set -u
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/stardust"
DATA="${STARDUST_HOME:-$HOME/.stardust}"
PORT="${STARDUST_WEB_PORT:-9787}"
mkdir -p "$DATA"
LOG="$DATA/web.log"
URLFILE="$DATA/web.url"
BASE="http://127.0.0.1:$PORT"

# 已在运行：直接打开上次的控制台地址
if curl -fsS --max-time 1 "$BASE/api/health" >/dev/null 2>&1 && [ -s "$URLFILE" ]; then
  open "$(cat "$URLFILE")"
  exit 0
fi

# 首次使用：同意公约并生成随机身份（无需注册）
if [ ! -f "$DATA/init.json" ]; then
  "$BIN" --data-dir "$DATA" init --agree-covenant >>"$LOG" 2>&1
fi

TOKEN="sd$(openssl rand -hex 16)"
nohup "$BIN" --data-dir "$DATA" web --listen "127.0.0.1:$PORT" --no-open --token "$TOKEN" >>"$LOG" 2>&1 &

for _ in $(seq 1 60); do
  if curl -fsS --max-time 1 "$BASE/api/health" >/dev/null 2>&1; then break; fi
  sleep 0.5
done

URL="$BASE/?token=$TOKEN"
umask 077
printf '%s\n' "$URL" > "$URLFILE"
open "$URL"
SH
chmod +x "$APP/Contents/MacOS/launch-stardust-web"
echo "已生成：$APP"
echo "双击启动，或在终端执行：open \"$APP\""
