#!/usr/bin/env bash
# 双节点端到端冒烟测试（全部在临时目录，使用合成数据，不碰真实 ~/.stardust）：
#   1) 社交：公开频道发现/加入、文本消息、图片文件传输、匿名频道（化名）、头像同步
#   2) tunnel：A 暴露本机 HTTP 服务，B 经 P2P 转发访问
#   3) sync：A<->B 双向同步、新增、修改、删除
#   4) dedup：重复文件硬链接、空文件/临时文件入回收站
# 用法: bash scripts/e2e_smoke.sh [stardust 可执行文件路径]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$ROOT/target/debug/stardust}"
[ -x "$BIN" ] || { echo "找不到可执行文件 ${BIN}，请先 cargo build --workspace"; exit 1; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

D="$(mktemp -d "${TMPDIR:-/tmp}/stardust-e2e.XXXXXX")"
A="$D/a"; B="$D/b"
PIDS=()
cleanup() {
  "$BIN" --data-dir "$A" stop >/dev/null 2>&1 || true
  "$BIN" --data-dir "$B" stop >/dev/null 2>&1 || true
  for p in "${PIDS[@]:-}"; do kill "$p" >/dev/null 2>&1 || true; done
  sleep 0.5; rm -rf "$D"
}
trap cleanup EXIT

jqget() { python3 -c 'import sys,json;d=json.load(sys.stdin);print(eval(sys.argv[1],{"d":d}))' "$1"; }
step() { echo; echo "=== $* ==="; }
ok() { echo "  [OK] $*"; }
fail() { echo "  [FAIL] $*"; exit 1; }

step "0. 初始化两个节点（同意公约）"
"$BIN" --data-dir "$A" init --agree-covenant >/dev/null
"$BIN" --data-dir "$B" init --agree-covenant >/dev/null
ok "A/B 已初始化"

step "1. 启动守护进程并互连（--no-relay 直连）"
"$BIN" --data-dir "$A" daemon --no-relay > "$D/a.log" 2>&1 & PIDS+=($!)
sleep 2
"$BIN" --data-dir "$B" daemon --no-relay > "$D/b.log" 2>&1 & PIDS+=($!)
sleep 2
TICKET="$("$BIN" --data-dir "$A" status --json | jqget 'd["ticket"]')"
"$BIN" --data-dir "$B" peer add "$TICKET" >/dev/null
sleep 8
ONLINE="$("$BIN" --data-dir "$B" status --json | jqget 'd["peers_online"]')"
[ "$ONLINE" -ge 1 ] || { tail -20 "$D/b.log"; fail "B 未连上 A"; }
ok "B 已连上 A（在线节点 ${ONLINE}）"

step "2. 社交：创建/发现/加入公开频道 + 文本 + 图片"
"$BIN" --data-dir "$A" social channel create stardust-lab --desc "冒烟测试频道" >/dev/null
sleep 7
DISC="$("$BIN" --data-dir "$B" social discover --all | jqget 'len(d["channels"])')"
[ "$DISC" -ge 1 ] || fail "B 未发现公开频道"
ok "B 发现公开频道: $DISC 个"
"$BIN" --data-dir "$B" social channel join stardust-lab >/dev/null
sleep 5
"$BIN" --data-dir "$A" social send stardust-lab "你好，来自A" >/dev/null
sleep 3
TXT="$("$BIN" --data-dir "$B" social recv stardust-lab | jqget 'd["messages"][-1]["text"]')"
[ "$TXT" = "你好，来自A" ] || fail "文本未送达: $TXT"
ok "文本消息送达 B"

python3 - "$D/pic.png" <<'PY'
import struct, sys, zlib
w = h = 16
raw = b''.join(b'\x00' + bytes((x * 5) % 256 for x in range(w * 3)) for _ in range(h))
def chunk(t, d): return struct.pack('>I', len(d)) + t + d + struct.pack('>I', zlib.crc32(t + d) & 0xffffffff)
open(sys.argv[1], 'wb').write(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0)) + chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b''))
PY
"$BIN" --data-dir "$B" social send-file stardust-lab "$D/pic.png" --text "图片测试" >/dev/null
sleep 6
IMGPATH="$("$BIN" --data-dir "$A" social recv stardust-lab | jqget 'd["messages"][-1]["attachments"][0]["path"]')"
[ -f "$IMGPATH" ] || fail "图片未落盘"
cmp "$D/pic.png" "$IMGPATH" || fail "图片内容不一致"
ok "图片经 P2P 传输并落盘一致: $IMGPATH"

step "3. 社交：匿名频道（化名）+ 昵称/性别/头像"
"$BIN" --data-dir "$A" social profile set --nick "阿星" --gender m --avatar "$D/pic.png" >/dev/null
TOK="0123456789abcdef0123456789abcdef"
ANON="$("$BIN" --data-dir "$A" social channel create --anon --token "$TOK" | jqget 'd["channel"]')"
"$BIN" --data-dir "$B" social channel join --token "$TOK" --name secret-room >/dev/null
sleep 5
"$BIN" --data-dir "$A" social send "$ANON" "匿名频道你好" >/dev/null
sleep 3
NICK="$("$BIN" --data-dir "$B" social recv secret-room | jqget 'd["messages"][-1]["nickname"]')"
case "$NICK" in 匿·*) ok "匿名频道使用化名: $NICK";; *) fail "匿名频道昵称未匿名: $NICK";; esac
sleep 2
AV="$("$BIN" --data-dir "$B" social profile show >/dev/null 2>&1; ls "$B/data/social/avatars" 2>/dev/null | head -1 || true)"
[ -n "$AV" ] && ok "头像已按需同步到 B: $AV" || echo "  [WARN] B 尚未缓存头像（公开频道成员心跳后自动拉取）"

step "4. tunnel：A 暴露本机 HTTP，B 经 P2P 转发访问"
mkdir -p "$D/www"
echo "hello-from-A-intranet" > "$D/www/index.html"
python3 -m http.server 18879 --bind 127.0.0.1 --directory "$D/www" >/dev/null 2>&1 & HTTP_PID=$!
PIDS+=($HTTP_PID)
sleep 1
SVC="$("$BIN" --data-dir "$A" tunnel expose 127.0.0.1:18879 --name stardustweb | jqget 'd["name"]')"
sleep 4
FOUND="$("$BIN" --data-dir "$B" tunnel services | jqget 'len(d["remote"])')"
[ "$FOUND" -ge 1 ] || fail "B 未发现公开服务"
"$BIN" --data-dir "$B" tunnel open "$SVC" --listen 127.0.0.1:18099 >/dev/null
sleep 1
BODY="$(curl -sS -m 10 http://127.0.0.1:18099/index.html)"
[ "$BODY" = "hello-from-A-intranet" ] || fail "转发访问内容不符: $BODY"
ok "经 P2P 转发访问 $SVC 成功: $BODY"

step "5. sync：A<->B 双向同步、新增/修改/删除"
mkdir -p "$D/workA/docs" "$D/workB"
echo "# 项目计划" > "$D/workA/plan.md"
echo "home-work-result" > "$D/workA/docs/report.txt"
head -c 20000 /dev/urandom > "$D/workA/docs/blob.bin"
"$BIN" --data-dir "$A" sync add "$D/workA" --id work --secret s3cret-pass >/dev/null
"$BIN" --data-dir "$B" sync add "$D/workB" --id work --secret s3cret-pass >/dev/null
sleep 14
cmp "$D/workA/docs/blob.bin" "$D/workB/docs/blob.bin" || fail "A->B 二进制未同步"
[ -f "$D/workB/plan.md" ] && [ -f "$D/workB/docs/report.txt" ] || fail "A->B 文本未同步"
ok "A -> B 同步 3 个文件（含 20KB 二进制）一致"
echo "office-progress" > "$D/workB/office.txt"
sleep 6
[ "$(cat "$D/workA/office.txt" 2>/dev/null)" = "office-progress" ] || fail "B->A 新增文件未同步"
ok "B -> A 新增文件同步"
echo "modified on A" >> "$D/workA/plan.md"
sleep 6
grep -q "modified on A" "$D/workB/plan.md" || fail "修改未同步"
ok "A 修改文件同步到 B"
rm "$D/workA/docs/report.txt"
sleep 6
[ ! -f "$D/workB/docs/report.txt" ] || fail "删除未同步"
ok "A 删除文件同步到 B"

step "6. dedup：重复文件硬链接 + 空文件/临时文件入回收站（离线，无需守护进程）"
mkdir -p "$D/dup/sub"
echo "same content 123" > "$D/dup/a.txt"
echo "same content 123" > "$D/dup/sub/b.txt"
echo "same content 123" > "$D/dup/c.txt"
: > "$D/dup/empty.txt"
echo tmp > "$D/dup/x.tmp"
"$BIN" --data-dir "$A" dedup scan "$D/dup" --apply >/dev/null
I1="$(ls -i "$D/dup/a.txt" | awk '{print $1}')"; I2="$(ls -i "$D/dup/c.txt" | awk '{print $1}')"; I3="$(ls -i "$D/dup/sub/b.txt" | awk '{print $1}')"
[ "$I1" = "$I2" ] && [ "$I1" = "$I3" ] || fail "重复文件未硬链接到同一 inode"
[ ! -f "$D/dup/empty.txt" ] && [ ! -f "$D/dup/x.tmp" ] || fail "空文件/临时文件未移走"
TRASHED="$(find "$A/data/dedup/trash" -type f | wc -l | tr -d ' ')"
[ "$TRASHED" -ge 2 ] || fail "回收站中文件数不足: $TRASHED"
ok "重复文件共享 inode=${I1}；空文件与临时文件已入回收站（${TRASHED} 个）"

echo
echo "全部冒烟测试通过 ✅（临时目录 $D 将在退出时清理）"