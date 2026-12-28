#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# build-demo.sh — stage the submodule distribution index served by
# https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json
#
# What it does:
#   1. ensures the host release build of the four submodule cdylibs;
#   2. builds the demo Docker image and extracts the linux/<arch> submodule
#      libraries from it;
#   3. copies both the host (macOS) and the linux builds into
#      deploy/demo/site/stardust/plugins/ together with their JSON descriptors
#      and an index.json consumed by the landing page;
#   4. prints the resulting rows.
#
# Requirements: cargo, docker (with compose), and one of: b3sum | python3+blake3.
# ---------------------------------------------------------------------------
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SITE="$ROOT/deploy/demo/site/stardust/plugins"
VERSION="0.1.0"
PUBLIC_BASE="https://sdn.51pwn.com/stardust/plugins"
PLUGINS=(social tunnel sync dedup rcm mplay assist)

hash_file() {
  if command -v b3sum >/dev/null 2>&1; then
    b3sum --no-names "$1" | awk '{print $1}'
  elif python3 -c "import blake3" >/dev/null 2>&1; then
    python3 -c 'import blake3,sys;print(blake3.blake3(open(sys.argv[1],"rb").read()).hexdigest())' "$1"
  elif [ -x /tmp/b3venv/bin/python ]; then
    /tmp/b3venv/bin/python -c 'import blake3,sys;print(blake3.blake3(open(sys.argv[1],"rb").read()).hexdigest())' "$1"
  else
    echo "need b3sum or python3 blake3 module to hash $1" >&2; exit 1
  fi
}

host_platform() {
  if [ "$(uname -s)" = "Darwin" ]; then
    echo "$(rustc -vV | awk '/^host:/{print $2}')"
  else
    case "$(uname -m)" in aarch64|arm64) echo aarch64-unknown-linux-gnu;; x86_64) echo x86_64-unknown-linux-gnu;; *) uname -m;; esac
  fi
}
host_ext() { if [ "$(uname -s)" = "Darwin" ]; then echo dylib; else echo so; fi; }

stage_dir="$(mktemp -d)"
trap 'rm -rf "$stage_dir"' EXIT
ROWS="$stage_dir/rows.jsonl"
: > "$ROWS"

stage_one() { # $1=plugin  $2=binary path  $3=platform  $4=ext
  local name="$1" bin="$2" plat="$3" ext="$4"
  local dir="$SITE/$name" file="libstardust_plugin_${name}-${plat}.${ext}"
  mkdir -p "$dir"
  cp "$bin" "$dir/$file"
  local size bl url
  size=$(wc -c < "$dir/$file" | tr -d ' ')
  bl=$(hash_file "$dir/$file")
  url="$PUBLIC_BASE/$name/$file"
  cat > "$dir/$plat.json" <<JSON
{
  "name": "$name",
  "platform": "$plat",
  "version": "$VERSION",
  "blake3": "$bl",
  "size": $size,
  "url": "$url",
  "notes": "Stardust Net submodule $name $VERSION ($plat), built from the repository Dockerfile / release build."
}
JSON
  printf '{"name":"%s","platform":"%s","version":"%s","size":%s,"blake3":"%s","file":"%s","url":"%s"}\n' \
    "$name" "$plat" "$VERSION" "$size" "$bl" "$file" "$url" >> "$ROWS"
}

echo "[1/4] host build of submodules"
cargo build --release -p stardust-plugin-social -p stardust-plugin-tunnel -p stardust-plugin-sync -p stardust-plugin-dedup -p stardust-plugin-rcm -p stardust-plugin-mplay -p stardust-plugin-assist >/dev/null

echo "[2/4] docker build of the demo image"
docker compose -f deploy/demo/docker-compose.yml build stardust

echo "[3/4] extract linux submodule libraries from the image"
cid=$(docker create stardust-net-demo:local)
docker cp "$cid:/opt/stardust/plugins/." "$stage_dir/linux/"
docker rm "$cid" >/dev/null
mach=$(docker run --rm --entrypoint /bin/uname stardust-net-demo:local -m | tr -d '\r')
case "$mach" in aarch64|arm64) linux_plat=aarch64-unknown-linux-gnu;; x86_64) linux_plat=x86_64-unknown-linux-gnu;; *) linux_plat="${mach}-unknown-linux-gnu";; esac

echo "[4/4] stage descriptors"
rm -rf "$SITE"; mkdir -p "$SITE"
darwin_plat="$(host_platform)"; darwin_ext="$(host_ext)"
for p in "${PLUGINS[@]}"; do
  if [ -f "$ROOT/target/release/libstardust_plugin_${p}.${darwin_ext}" ]; then
    stage_one "$p" "$ROOT/target/release/libstardust_plugin_${p}.${darwin_ext}" "$darwin_plat" "$darwin_ext"
  fi
  if [ -f "$stage_dir/linux/libstardust_plugin_${p}.so" ]; then
    stage_one "$p" "$stage_dir/linux/libstardust_plugin_${p}.so" "$linux_plat" "so"
  fi
done

# index.json consumed by the landing page
python3 - "$ROWS" "$SITE/index.json" "$VERSION" <<'PY'
import json, sys, time
rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
rows.sort(key=lambda r: (r["name"], r["platform"]))
idx = {
    "updated": time.strftime("%Y-%m-%d %H:%M:%S UTC", time.gmtime()),
    "version": sys.argv[3],
    "plugins": sorted({r["name"] for r in rows}),
    "platforms": sorted({r["platform"] for r in rows}),
    "rows": rows,
}
json.dump(idx, open(sys.argv[2], "w"), ensure_ascii=False, indent=1)
PY

echo
echo "staged into $SITE"
find "$SITE" -type f | sort | sed "s|$ROOT/||"