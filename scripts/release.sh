#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# release.sh — stage release artifacts and produce the signed trust manifest
# (`checksums.json`, optional `checksums.json.sig`) that every Stardust Net
# node verifies before installing a core or submodule update.
#
# The trust anchor is the GitHub Release of hktalent/stardust-net:
#   * `checksums.json` lists every artifact (core + submodule) with
#     kind / name / platform / file / size / sha256 / blake3 / version;
#   * `checksums.json.sig` (optional, recommended) is an Ed25519 signature
#     over the exact bytes of `checksums.json`. When `RELEASE_PUBKEY_HEX` in
#     crates/core/src/upgrade.rs (or STARDUST_UPDATE_PUBKEY) is set, nodes
#     refuse any manifest whose signature does not verify.
#
# Usage:
#   scripts/release.sh [--version X.Y.Z] [--out DIR] [--no-build]
#                      [--add kind:name:platform=/path/to/binary]... [--sign]
#                      [--docker-linux]
#
#   --version   release version (default: read from crates/core/Cargo.toml)
#   --out       staging directory (default: dist/v<version>)
#   --no-build  reuse existing target/release binaries
#   --add       add a prebuilt artifact (e.g. a cross-compiled or CI binary);
#               may be repeated
#   --sign      also write checksums.json.sig using STARDUST_RELEASE_KEY
#               (32/64-byte hex Ed25519 seed, or use --key FILE)
#   --docker-linux  also extract the linux submodule libraries from the demo
#               Docker image (requires docker + deploy/demo)
#   --key FILE  private key file instead of STARDUST_RELEASE_KEY
#
# After staging, create the GitHub release with the printed `gh` command and
# attach every file in the staging directory (including checksums.json[.sig]).
# ---------------------------------------------------------------------------
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

PLUGINS=(social tunnel sync dedup rcm mplay assist)
BUILD=1
SIGN=0
DOCKER_LINUX=0
KEY_SPEC=""
EXTRA=()

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --no-build) BUILD=0; shift ;;
    --add) EXTRA+=("$2"); shift 2 ;;
    --sign) SIGN=1; shift ;;
    --key) KEY_SPEC="$2"; shift 2 ;;
    --docker-linux) DOCKER_LINUX=1; shift ;;
    -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

VERSION="${VERSION:-$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)}"
OUT="${OUT:-$ROOT/dist/v$VERSION}"
mkdir -p "$OUT"

host_platform() {
  if [ "$(uname -s)" = "Darwin" ]; then
    rustc -vV | awk '/^host:/{print $2}'
  else
    case "$(uname -m)" in
      aarch64|arm64) echo aarch64-unknown-linux-gnu ;;
      x86_64) echo x86_64-unknown-linux-gnu ;;
      *) uname -m | sed 's/$/-unknown-linux-gnu/' ;;
    esac
  fi
}
host_ext() { case "$(uname -s)" in Darwin) echo dylib ;; *) echo so ;; esac; }
HOST="$(host_platform)"
EXT="$(host_ext)"

if [ "$BUILD" = 1 ]; then
  echo "[1/4] cargo build --release (core + submodules)"
  cargo build --release -p stardust-net -p stardust-plugin-social -p stardust-plugin-tunnel \
    -p stardust-plugin-sync -p stardust-plugin-dedup -p stardust-plugin-rcm -p stardust-plugin-mplay -p stardust-plugin-assist >/dev/null
fi

echo "[2/4] staging host artifacts ($HOST)"
CORE_EXE="$ROOT/target/release/stardust"
[ -f "$CORE_EXE" ] || { echo "missing $CORE_EXE (run without --no-build)" >&2; exit 1; }
cp "$CORE_EXE" "$OUT/stardust-$HOST"
for p in "${PLUGINS[@]}"; do
  src="$ROOT/target/release/libstardust_plugin_${p}.${EXT}"
  [ -f "$src" ] || { echo "missing $src" >&2; exit 1; }
  cp "$src" "$OUT/libstardust_plugin_${p}-${HOST}.${EXT}"
done

if [ "$DOCKER_LINUX" = 1 ]; then
  echo "[2b] extracting linux submodule libraries from the demo image"
  if ! command -v docker >/dev/null 2>&1; then
    echo "docker not found; skipping --docker-linux" >&2
  else
    docker compose -f deploy/demo/docker-compose.yml build stardust >/dev/null
    tmp="$(mktemp -d)"
    cid=$(docker create stardust-net-demo:local)
    docker cp "$cid:/opt/stardust/plugins/." "$tmp/" >/dev/null
    docker rm "$cid" >/dev/null
    mach=$(docker run --rm --entrypoint /bin/uname stardust-net-demo:local -m | tr -d '\r')
    case "$mach" in aarch64|arm64) lplat=aarch64-unknown-linux-gnu ;; x86_64) lplat=x86_64-unknown-linux-gnu ;; *) lplat="${mach}-unknown-linux-gnu" ;; esac
    for p in "${PLUGINS[@]}"; do
      if [ -f "$tmp/libstardust_plugin_${p}.so" ]; then
        cp "$tmp/libstardust_plugin_${p}.so" "$OUT/libstardust_plugin_${p}-${lplat}.so"
      fi
    done
    rm -rf "$tmp"
  fi
fi

# Extra artifacts: kind:name:platform=/path/to/binary
if [ ${#EXTRA[@]} -gt 0 ]; then
  for spec in "${EXTRA[@]}"; do
    meta="${spec%%=*}"; path="${spec#*=}"
    IFS=: read -r kind name plat <<<"$meta"
    if [ -z "$kind" ] || [ -z "$name" ] || [ -z "$plat" ] || [ ! -f "$path" ]; then
      echo "invalid --add: $spec" >&2; exit 2
    fi
    if [ "$kind" = "core" ]; then
      fname="stardust-$plat"
      case "$plat" in *windows*) fname="$fname.exe" ;; esac
    else
      case "$plat" in
        *apple-darwin*) ext=dylib ;;
        *windows*) ext=dll ;;
        *) ext=so ;;
      esac
      fname="libstardust_plugin_${name}-${plat}.${ext}"
    fi
    cp "$path" "$OUT/$fname"
  done
fi

echo "[3/4] generating checksums.json"
python3 - "$OUT" "$VERSION" "$PLUGINS" <<'PY'
import hashlib, json, os, re, sys
out, version, plugins = sys.argv[1], sys.argv[2], sys.argv[3].split()
names = set(plugins)
# try python blake3 module, else b3sum, else pure-python fallback marking blake3 empty (not allowed)
def blake3_hex(path):
    try:
        import blake3
        h = blake3.blake3()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    except Exception:
        pass
    import subprocess, shutil
    if shutil.which("b3sum"):
        return subprocess.check_output(["b3sum", "--no-names", path]).decode().split()[0]
    raise SystemExit("need python3 blake3 module or b3sum to compute BLAKE3")

def sha256_hex(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()

files = []
for fn in sorted(os.listdir(out)):
    if fn in ("checksums.json", "checksums.json.sig") or fn.startswith("."):
        continue
    path = os.path.join(out, fn)
    if not os.path.isfile(path):
        continue
    m_core = re.match(r"^stardust-([a-z0-9_]+-[a-z0-9-]+?)(\.exe)?$", fn)
    m_plug = re.match(r"^libstardust_plugin_([a-z0-9_]+)-([a-z0-9_]+-[a-z0-9-]+?)\.(dylib|so|dll)$", fn)
    if m_core and not fn.endswith(".d"):
        kind, name, plat = "core", "stardust", m_core.group(1)
    elif m_plug:
        kind, name, plat = "plugin", m_plug.group(1), m_plug.group(2)
    else:
        continue
    files.append({
        "kind": kind,
        "name": name,
        "platform": plat,
        "file": fn,
        "version": version,
        "size": os.path.getsize(path),
        "sha256": sha256_hex(path),
        "blake3": blake3_hex(path),
    })
if not any(f["kind"] == "core" for f in files):
    raise SystemExit("no core binary staged")
files.sort(key=lambda f: (f["kind"], f["name"], f["platform"]))
manifest = {"schema": 1, "version": version, "tag": f"v{version}", "files": files}
with open(os.path.join(out, "checksums.json"), "w") as f:
    json.dump(manifest, f, ensure_ascii=False, indent=1)
    f.write("\n")
print(f"  {len(files)} artifacts -> {os.path.join(out, 'checksums.json')}")
for f in files:
    print(f"   - {f['kind']:6s} {f['name']:8s} {f['platform']:28s} {f['size']:>10d}  {f['sha256'][:12]}…  {f['file']}")
PY

if [ "$SIGN" = 1 ]; then
  echo "[4/4] signing checksums.json (Ed25519)"
  BIN="${STARDUST_BIN:-$ROOT/target/release/stardust}"
  [ -x "$BIN" ] || BIN="$OUT/stardust-$HOST"
  key_args=()
  if [ -n "$KEY_SPEC" ]; then key_args=(--key "$KEY_SPEC"); fi
  # derive the public key first (a key file/pipe may only be readable once)
  PUB="$("$BIN" upgrade sign "${key_args[@]}" --pubkey | tail -1)"
  "$BIN" upgrade sign "$OUT/checksums.json" "${key_args[@]}" --out "$OUT/checksums.json.sig"
  echo "  public key (pin in RELEASE_PUBKEY_HEX): $PUB"
else
  echo "[4/4] skipping signature (pass --sign to create checksums.json.sig)"
fi

echo
echo "Staged in: $OUT"
echo "Publish with:"
echo "  gh release create v$VERSION $OUT/* --repo hktalent/stardust-net --title \"Stardust Net v$VERSION\" --notes-file <(echo 'See checksums.json for artifact hashes')"