#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# ci-package-mobile.sh — build the "mobile edition" (mobile web / PWA) bundle.
#
# Usage: scripts/ci-package-mobile.sh <version> <zip-out-dir|-> [unpacked-dir]
#
#   <zip-out-dir>  directory to write `stardust-net-mobile-<version>.zip` into;
#                  pass `-` to skip the zip (used when embedding into another package).
#   [unpacked-dir] optional: also copy the unpacked PWA files there
#                  (ci-package.sh embeds them as `mobile/` inside the intranet-web archive).
#
# The bundle is a static PWA (installable web app) that connects to any Stardust
# Net node (desktop / intranet web / Docker shared instance):
#   index.html             connection guide: enter node address + access token → opens the console;
#                          auto-resumes a saved connection when launched from the home screen.
#   manifest.webmanifest   standalone display, icons, theme.
#   sw.js                  offline shell cache (never touches /api/* on the node).
#   icons/                 app icons.
#
# The same assets are embedded in the core binary and served by every node at
#   /mobile   (guide)   /manifest.webmanifest   /sw.js   /icons/*   /apple-touch-icon.png
# so a node can serve phones directly on the LAN even without this bundle.
# ---------------------------------------------------------------------------
set -euo pipefail

VERSION="${1:?version}"; OUT="${2:?zip out dir or -}"; UNPACKED="${3:-}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/crates/core/src/assets"
[ -f "$SRC/mobile.html" ] || { echo "missing $SRC/mobile.html" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
M="$WORK/mobile"
mkdir -p "$M/icons"

# index.html: same guide page as the node-served /mobile, with relative asset URLs
sed -e 's#href="/manifest.webmanifest"#href="./manifest.webmanifest"#' \
    -e 's#href="/icons/icon.svg"#href="./icons/icon.svg"#' \
    -e 's#href="/apple-touch-icon.png"#href="./apple-touch-icon.png"#' \
    "$SRC/mobile.html" > "$M/index.html"

cp "$SRC/icon.svg" "$SRC/icon-192.png" "$SRC/icon-512.png" "$SRC/icon-maskable-512.png" "$M/icons/"
cp "$SRC/icon-maskable-512.png" "$M/apple-touch-icon.png"
cp "$SRC/icon-192.png" "$M/icon-192.png"
cp "$SRC/icon-512.png" "$M/icon-512.png"

cat > "$M/manifest.webmanifest" <<'JSON'
{
  "name": "星尘之网 · Stardust Net",
  "short_name": "星尘之网",
  "description": "去中心化、匿名、加密的 P2P 办公协作控制台（移动端 / 内网 Web 版）",
  "id": "./",
  "start_url": "./index.html",
  "scope": "./",
  "display": "standalone",
  "display_override": ["standalone", "minimal-ui"],
  "orientation": "any",
  "background_color": "#0b0e17",
  "theme_color": "#0b0e17",
  "lang": "zh-CN",
  "dir": "ltr",
  "icons": [
    { "src": "./icons/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any" },
    { "src": "./icons/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any" },
    { "src": "./icons/icon-maskable-512.png", "sizes": "512x512", "type": "image/png", "purpose": "maskable" },
    { "src": "./icons/icon.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any" },
    { "src": "./apple-touch-icon.png", "sizes": "180x180", "type": "image/png", "purpose": "any" }
  ]
}
JSON

cat > "$M/sw.js" <<SW
/* Stardust Net mobile bundle offline shell (version ${VERSION}). Never caches node /api/*. */
const CACHE = 'stardust-mobile-${VERSION}';
const SHELL = ['./', './index.html', './manifest.webmanifest', './icons/icon.svg', './icons/icon-192.png', './icons/icon-512.png', './apple-touch-icon.png'];
self.addEventListener('install', (e) => { e.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL).catch(() => undefined)).then(() => self.skipWaiting())); });
self.addEventListener('activate', (e) => { e.waitUntil(caches.keys().then((ks) => Promise.all(ks.filter((k) => k.startsWith('stardust-mobile-') && k !== CACHE).map((k) => caches.delete(k)))).then(() => self.clients.claim())); });
self.addEventListener('fetch', (e) => {
  const req = e.request;
  if (req.method !== 'GET') return;
  if (new URL(req.url).origin !== self.location.origin) return;
  e.respondWith(fetch(req).then((res) => { const copy = res.clone(); caches.open(CACHE).then((c) => c.put(req, copy)).catch(() => undefined); return res; }).catch(() => caches.match(req)));
});
SW

cat > "$M/README.txt" <<TXT
Stardust Net · Mobile edition (mobile web / PWA) v${VERSION}
星尘之网 · 移动端（移动 Web / PWA）v${VERSION}

Ways to use it / 使用方式：
1) Simplest: any running node already serves the mobile guide itself —
   最简单：任何正在运行的节点都自带手机访问页：
     Desktop : http://<computer-lan-ip>:9787/mobile
     Intranet web / Docker : http://<server-lan-ip>:9787/mobile
   Open it on the phone, enter the node address + your access token, then
   "Add to Home Screen" / 添加到主屏幕.

2) Host this folder on any static web server (HTTPS recommended) and open
   index.html on the phone. It remembers the node address + token and opens the
   console; when launched from the home screen it resumes automatically.
   也可把本目录放到任意静态站点（建议 HTTPS），手机打开 index.html。

Notes / 说明：
- Over plain intranet HTTP, iOS runs full-screen from the home screen and Android
  creates a shortcut. For the full offline shell (Service Worker) use HTTPS.
- The token is stored only in the phone browser (localStorage); nothing is sent
  anywhere except to the node address you enter.
TXT

if [ "$OUT" != "-" ]; then
  mkdir -p "$OUT"
  OUT="$(cd "$OUT" && pwd)"
  ZIP="$OUT/stardust-net-mobile-$VERSION.zip"
  rm -f "$ZIP"
  if command -v zip >/dev/null 2>&1; then
    (cd "$M" && zip -qry "$ZIP" .)
  else
    powershell.exe -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$M")\\*' -DestinationPath '$(cygpath -w "$ZIP")' -Force"
  fi
  echo "[ci-package-mobile] wrote $ZIP ($(wc -c < "$ZIP" | tr -d ' ') bytes)"
fi
if [ -n "$UNPACKED" ]; then
  mkdir -p "$UNPACKED"
  cp -R "$M/." "$UNPACKED/"
  echo "[ci-package-mobile] unpacked into $UNPACKED"
fi