#!/usr/bin/env bash
# 构建主程序与四个子程序（release），并把子程序登记进数据目录。
# 用法: bash scripts/build_plugins.sh [数据目录，默认 ~/.stardust]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA_DIR="${1:-${STARDUST_HOME:-$HOME/.stardust}}"
cd "$ROOT"

echo "==> cargo build --release --workspace"
cargo build --release --workspace

case "$(uname -s)" in
  Darwin) PREFIX="lib"; EXT="dylib" ;;
  Linux)  PREFIX="lib"; EXT="so" ;;
  MINGW*|MSYS*|CYGWIN*) PREFIX=""; EXT="dll" ;;
  *) echo "未识别的系统: $(uname -s)"; exit 1 ;;
esac

BIN="$ROOT/target/release/stardust"
[ -x "$BIN" ] || BIN="$ROOT/target/release/stardust.exe"

for name in social tunnel sync dedup rcm mplay assist; do
  lib="$ROOT/target/release/${PREFIX}stardust_plugin_${name}.${EXT}"
  if [ -f "$lib" ]; then
    echo "==> stardust plugin install $lib"
    "$BIN" --data-dir "$DATA_DIR" plugin install "$lib"
  else
    echo "缺少产物: $lib" >&2
    exit 1
  fi
done

echo "完成。子程序已登记到 $DATA_DIR/plugins/ ，运行中的守护进程可用: stardust plugin load <social|tunnel|sync|dedup|rcm|mplay|assist>"