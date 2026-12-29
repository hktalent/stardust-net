#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# demo-autoupdate-install.sh — install (or reinstall) the macOS launchd agent
# that runs scripts/demo-autoupdate.sh watch for the local sdn.51pwn.com demo.
#
#   scripts/demo-autoupdate-install.sh            # install + start + kick an update
#   scripts/demo-autoupdate-install.sh --uninstall
#
# The generated plist embeds this checkout's absolute path, so it is written
# at install time instead of being committed to the repository.
# ---------------------------------------------------------------------------
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LABEL="com.stardust-net.demo-autoupdate"
AGENT="$HOME/Library/LaunchAgents/$LABEL.plist"
STATE_DIR="$ROOT/deploy/demo/.autoupdate"
mkdir -p "$STATE_DIR"

if [ "${1:-}" = "--uninstall" ]; then
  launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
  rm -f "$AGENT"
  echo "已卸载 $LABEL"
  exit 0
fi

SCRIPT="$ROOT/scripts/demo-autoupdate.sh"
[ -x "$SCRIPT" ] || chmod +x "$SCRIPT"

cat >"$AGENT" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/bash</string>
    <string>$SCRIPT</string>
    <string>watch</string>
  </array>
  <key>WorkingDirectory</key><string>$ROOT</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>$HOME/.cargo/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>HOME</key><string>$HOME</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$STATE_DIR/launchd.out.log</string>
  <key>StandardErrorPath</key><string>$STATE_DIR/launchd.err.log</string>
</dict>
</plist>
PLIST

launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
launchctl bootstrap "gui/$(id -u)" "$AGENT"
launchctl enable "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
echo "已安装并启动 $LABEL → $SCRIPT watch"
echo "查看日志: tail -f $STATE_DIR/autoupdate.log"
