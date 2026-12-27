#!/bin/sh
# Stardust Net demo container entrypoint.
#
# 1. initialise the data directory on first start (accept the covenant, generate
#    a random node identity — no accounts, no registration);
# 2. install the bundled submodule libraries into the data directory so the
#    console lists them as available modules (they are only *loaded* when the
#    user clicks "Load", which triggers the update check against sdn / GitHub /
#    P2P peers);
# 3. start the local web console on loopback (the nginx container shares this
#    network namespace and publishes it).
set -eu

DATA="${STARDUST_DATA_DIR:-/data}"
TOKEN="${STARDUST_DEMO_TOKEN:-sd-demo-7f3a9c1e5b2d4a60}"
PORT="${STARDUST_WEB_PORT:-9787}"
BIN=/opt/stardust/stardust
PLUGDIR=/opt/stardust/plugins

mkdir -p "$DATA"
if [ ! -f "$DATA/init.json" ]; then
  echo "[stardust-demo] initialising a fresh node in $DATA"
  "$BIN" --data-dir "$DATA" init --agree-covenant
fi

for so in "$PLUGDIR"/libstardust_plugin_*.so; do
  [ -f "$so" ] || continue
  "$BIN" --data-dir "$DATA" plugin install "$so" >/dev/null 2>&1 || true
done

echo "[stardust-demo] starting web console on 127.0.0.1:${PORT}"
exec "$BIN" --data-dir "$DATA" web --listen "127.0.0.1:${PORT}" --no-open --token "$TOKEN" --plugin-dir "$PLUGDIR"