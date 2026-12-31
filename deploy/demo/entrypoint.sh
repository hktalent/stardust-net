#!/bin/sh
# Stardust Net container entrypoint (demo + LAN shared-instance image).
#
# 1. initialise the data directory on first start (accept the covenant, generate
#    a random node identity — no accounts, no registration);
# 2. install the bundled submodule libraries into the data directory so the
#    console lists them as available modules (they are only *loaded* when the
#    user clicks "Load", which triggers the update check against sdn / GitHub /
#    P2P peers);
# 3. start the web console. By default it listens on loopback (the demo nginx
#    container shares this network namespace and publishes it). Set
#    STARDUST_WEB_ALLOW_LAN=1 and STARDUST_WEB_LISTEN=0.0.0.0:9787 to expose the
#    console directly to the LAN: every LAN user then connects with their own
#    token (STARDUST_WEB_USERS="alice:tok:user,bob:tok2:admin" or a mounted
#    web_users.json) and shares this single node instance.
set -eu

DATA="${STARDUST_DATA_DIR:-/data}"
TOKEN="${STARDUST_WEB_TOKEN:-${STARDUST_DEMO_TOKEN:-sd-demo-7f3a9c1e5b2d4a60}}"
PORT="${STARDUST_WEB_PORT:-9787}"
LISTEN="${STARDUST_WEB_LISTEN:-127.0.0.1:${PORT}}"
BIN=/opt/stardust/stardust
PLUGDIR=/opt/stardust/plugins

mkdir -p "$DATA"
if [ ! -f "$DATA/init.json" ]; then
  echo "[stardust] initialising a fresh node in $DATA"
  "$BIN" --data-dir "$DATA" init --agree-covenant
fi

for so in "$PLUGDIR"/libstardust_plugin_*.so; do
  [ -f "$so" ] || continue
  "$BIN" --data-dir "$DATA" plugin install "$so" >/dev/null 2>&1 || true
done

EXTRA=""
case "${STARDUST_WEB_ALLOW_LAN:-0}" in
  1|true|yes|TRUE|YES) EXTRA="--lan" ;;
esac

# 公网手机远程配对中继（仅内存、只读根文件系统可运行；听 127.0.0.1，由共享网络命名空间的 nginx 转发 /api/remote/）
if [ "${STARDUST_REMOTE_RELAY:-1}" = "1" ] && [ -f /opt/stardust/relay.py ]; then
  (python3 -B /opt/stardust/relay.py --listen 127.0.0.1:${STARDUST_RELAY_PORT:-9786} &) || true
fi

echo "[stardust] starting web console on ${LISTEN} (lan=${STARDUST_WEB_ALLOW_LAN:-0})"
# shellcheck disable=SC2086
exec "$BIN" --data-dir "$DATA" web --listen "$LISTEN" --no-open --token "$TOKEN" --plugin-dir "$PLUGDIR" $EXTRA
