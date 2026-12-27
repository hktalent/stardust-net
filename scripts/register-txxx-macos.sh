#!/usr/bin/env bash
# 示例：在 macOS 上注册 txxx:// URL 协议（点击 txxx://<服务名> 链接时调用 stardust 打开 P2P 转发）。
# 注意：需要自行准备一个最小 .app 包装脚本并把 STARDUST_BIN 指向你的 stardust 可执行文件。
# 本脚本只做演示，不会自动执行；请审阅后再运行。
set -euo pipefail
STARDUST_BIN="${STARDUST_BIN:-$(command -v stardust || true)}"
[ -x "$STARDUST_BIN" ] || { echo "请先设置 STARDUST_BIN=/path/to/stardust"; exit 1; }
APP="$HOME/Applications/StardustTxxx.app"
mkdir -p "$APP/Contents/MacOS"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>net.stardust.txxx</string>
  <key>CFBundleName</key><string>StardustTxxx</string>
  <key>CFBundleExecutable</key><string>open-txxx</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLName</key><string>txxx</string>
    <key>CFBundleURLSchemes</key><array><string>txxx</string></array>
  </dict></array>
</dict></plist>
PLIST
cat > "$APP/Contents/MacOS/open-txxx" <<SH
#!/usr/bin/env bash
# 接收 txxx://<服务名> URL，调用 stardust tunnel browse 打开本地转发并在浏览器中访问
url="\${1:-}"
[ -n "\$url" ] && "$STARDUST_BIN" tunnel browse "\$url" >> "\$HOME/.stardust/txxx.log" 2>&1 &
SH
chmod +x "$APP/Contents/MacOS/open-txxx"
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP"
echo "已注册 txxx:// -> $APP（示例应用，使用前请确认内容安全）"
