#!/usr/bin/env python3
"""Stardust remote-desktop pairing relay (demo only, in-memory, no disk writes).

The relay never executes commands and never proxies to arbitrary URLs. It only
matches a home computer and a phone that know the same short random code, and
passes small signalling/input envelopes between them. Desktop video/audio is
carried peer-to-peer by WebRTC (H.264) after pairing.
"""
import argparse
import json
import re
import secrets
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CODE_RE = re.compile(r"^[A-Za-z0-9]{6,32}$")
ROOM_TTL = 1800.0
HOST_OFFLINE_AFTER = 45.0
MESSAGE_TTL = 120.0
MAX_ROOMS = 800
MAX_PEERS_PER_ROOM = 16
MAX_QUEUE = 256
MAX_MESSAGE_BYTES = 1024 * 1024
MAX_BODY_BYTES = 1280 * 1024
MAX_WAIT = 20.0
MAX_BATCH = 64

cv = threading.Condition()
rooms = {}


class Room:
    def __init__(self, code, host_token, host_name):
        self.code = code
        self.host_token = host_token
        self.host_name = host_name[:64]
        self.created = time.time()
        self.host_last = time.time()
        self.host_queue = []
        self.peers = {}


def host_online(room, now=None):
    now = now or time.time()
    return now - room.host_last <= HOST_OFFLINE_AFTER


def cleanup_locked(now=None):
    now = now or time.time()
    dead = []
    for code, room in rooms.items():
        # 房间只在电脑长时间离线后过期；只要家里电脑还在线，长会话不会中途被清理
        if now - room.host_last > ROOM_TTL:
            dead.append(code)
            continue
        for pid in list(room.peers.keys()):
            if now - room.peers[pid]["last"] > ROOM_TTL:
                del room.peers[pid]
    for code in dead:
        rooms.pop(code, None)


def trim_queue_locked(queue, now):
    queue[:] = [m for m in queue if now - m["ts"] <= MESSAGE_TTL]
    if len(queue) > MAX_QUEUE:
        del queue[: len(queue) - MAX_QUEUE]


def auth_room_locked(code, peer, token):
    room = rooms.get(code)
    if not room:
        return None, "编号不存在或已过期"
    if peer == "host":
        if not secrets.compare_digest(str(token), room.host_token):
            return None, "认证失败"
        return (room, "host"), None
    p = room.peers.get(peer)
    if not p or not secrets.compare_digest(str(token), p["token"]):
        return None, "认证失败"
    return (room, peer), None


def process(req):
    op = req.get("op")
    now = time.time()
    if op == "register":
        code = str(req.get("code") or "").strip()
        if not CODE_RE.match(code):
            return 400, {"ok": False, "error": "编号需为 6~32 位字母或数字"}
        name = str(req.get("name") or "home-pc")
        with cv:
            cleanup_locked(now)
            if code in rooms:
                return 409, {"ok": False, "error": "编号已被使用，请换一个"}
            if len(rooms) >= MAX_ROOMS:
                return 503, {"ok": False, "error": "配对服务繁忙，请稍后再试"}
            host_token = secrets.token_urlsafe(24)
            rooms[code] = Room(code, host_token, name)
            return 200, {"ok": True, "code": code, "host_token": host_token, "ttl_s": int(ROOM_TTL)}

    if op == "join":
        code = str(req.get("code") or "").strip()
        with cv:
            cleanup_locked(now)
            room = rooms.get(code)
            if not room or not host_online(room, now):
                return 404, {"ok": False, "error": "编号不存在或家里电脑不在线"}
            if len(room.peers) >= MAX_PEERS_PER_ROOM:
                return 429, {"ok": False, "error": "该编号连接数已满"}
            pid = "p-" + secrets.token_hex(6)
            ptoken = secrets.token_urlsafe(24)
            # 审批制：知道编号也只能进入“待确认”，必须由家里电脑的主人批准后才放行信令/输入。
            room.peers[pid] = {"token": ptoken, "last": now, "q": [], "approved": False, "denied": False}
            room.host_queue.append({
                "id": secrets.token_hex(8), "from": "system",
                "msg": {"kind": "join_request", "peer": pid,
                        "name": str(req.get("name") or "手机/远程查看器")[:48]},
                "ts": now,
            })
            trim_queue_locked(room.host_queue, now)
            cv.notify_all()
            return 200, {"ok": True, "code": code, "peer": pid, "peer_token": ptoken,
                         "pending": True, "host_name": room.host_name, "host_online": True}

    if op == "approve":
        code = str(req.get("code") or "")
        peer = str(req.get("peer") or "")
        token = str(req.get("token") or "")
        allow = bool(req.get("allow", True))
        with cv:
            auth, err = auth_room_locked(code, "host", token)
            if err:
                return 403, {"ok": False, "error": err}
            room, _ = auth
            target = room.peers.get(peer)
            if not target:
                return 404, {"ok": False, "error": "该连接请求已失效"}
            target["last"] = now
            if allow:
                target["approved"] = True
                target["denied"] = False
            else:
                target["denied"] = True
                target["approved"] = False
            cv.notify_all()
            return 200, {"ok": True, "peer": peer, "approved": allow}

    if op == "status":
        code = str(req.get("code") or "")
        peer = str(req.get("peer") or "")
        token = str(req.get("token") or "")
        with cv:
            auth, err = auth_room_locked(code, peer, token)
            if err:
                return 403, {"ok": False, "error": err}
            room, who = auth
            if who == "host":
                return 200, {"ok": True, "host_online": True}
            p = room.peers.get(who)
            if not p:
                return 404, {"ok": False, "error": "连接已结束"}
            p["last"] = now
            return 200, {"ok": True, "pending": not p["approved"] and not p["denied"],
                         "approved": p["approved"], "denied": p["denied"],
                         "host_online": host_online(room, now)}

    if op == "send":
        code = str(req.get("code") or "")
        peer = str(req.get("peer") or "")
        token = str(req.get("token") or "")
        to = str(req.get("to") or "")
        msg = req.get("msg")
        if not isinstance(msg, dict) or len(json.dumps(msg, ensure_ascii=False).encode("utf-8")) > MAX_MESSAGE_BYTES:
            return 400, {"ok": False, "error": "消息为空或过大"}
        with cv:
            cleanup_locked(now)
            auth, err = auth_room_locked(code, peer, token)
            if err:
                return 403, {"ok": False, "error": err}
            room, sender = auth
            if sender == "host":
                if to not in room.peers:
                    return 404, {"ok": False, "error": "对端已离开"}
                room.host_last = now
                q = room.peers[to]["q"]
            else:
                if to != "host":
                    return 403, {"ok": False, "error": "只能发送给配对的电脑"}
                p = room.peers[sender]
                if p.get("denied"):
                    return 403, {"ok": False, "error": "主人已拒绝本次连接"}
                if not p.get("approved"):
                    return 403, {"ok": False, "error": "等待主人确认连接", "pending": True}
                if not host_online(room, now):
                    return 404, {"ok": False, "error": "家里电脑已离线"}
                p["last"] = now
                q = room.host_queue
            q.append({"id": secrets.token_hex(8), "from": sender, "msg": msg, "ts": now})
            trim_queue_locked(q, now)
            cv.notify_all()
            return 200, {"ok": True}

    if op == "poll":
        code = str(req.get("code") or "")
        peer = str(req.get("peer") or "")
        token = str(req.get("token") or "")
        try:
            wait = min(MAX_WAIT, max(0.0, float(req.get("wait", 0))))
        except Exception:
            wait = 0.0
        deadline = time.time() + wait
        with cv:
            auth, err = auth_room_locked(code, peer, token)
            if err:
                return 403, {"ok": False, "error": err}
            room, who = auth
            if who == "host":
                room.host_last = time.time()
            else:
                room.peers[who]["last"] = time.time()
            if who != "host":
                p = room.peers.get(who)
                if not p:
                    return 404, {"ok": False, "error": "连接已结束"}
                while not p["approved"] and not p["denied"] and host_online(room, now):
                    rem = deadline - time.time()
                    if rem <= 0:
                        break
                    p["last"] = time.time()
                    cv.wait(timeout=min(rem, 1.0))
                if p["denied"]:
                    return 403, {"ok": False, "error": "主人已拒绝本次连接"}
                if not p["approved"]:
                    return 200, {"ok": True, "messages": [], "pending": True,
                                 "host_online": host_online(room, now), "peers": len(room.peers)}
            q = room.host_queue if who == "host" else room.peers[who]["q"]
            while True:
                trim_queue_locked(q, time.time())
                if q:
                    msgs = q[:MAX_BATCH]
                    del q[:MAX_BATCH]
                    break
                # 保持 host 在线心跳：长轮询期间也定期续期
                if who == "host":
                    room.host_last = time.time()
                else:
                    room.peers[who]["last"] = time.time()
                rem = deadline - time.time()
                if rem <= 0:
                    msgs = []
                    break
                cv.wait(timeout=min(rem, 2.0))
                if not host_online(room, time.time()) and who != "host":
                    # 电脑离线时仍可拿完已排队消息后尽快返回
                    if not q:
                        msgs = []
                        break
            if who == "host":
                room.host_last = time.time()
            else:
                room.peers[who]["last"] = time.time()
            return 200, {"ok": True, "messages": msgs, "host_online": host_online(room, time.time()),
                         "peers": len(room.peers)}

    if op == "leave":
        code = str(req.get("code") or "")
        peer = str(req.get("peer") or "")
        token = str(req.get("token") or "")
        with cv:
            auth, err = auth_room_locked(code, peer, token)
            if err:
                return 200, {"ok": True}
            room, who = auth
            if who == "host":
                rooms.pop(code, None)
            else:
                room.peers.pop(who, None)
            cv.notify_all()
            return 200, {"ok": True}

    if op == "health":
        with cv:
            cleanup_locked(now)
            return 200, {"ok": True, "service": "stardust-remote-relay", "rooms": len(rooms)}

    return 404, {"ok": False, "error": "unknown op"}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "StardustRelay/1"

    def log_message(self, fmt, *args):
        # 不记录编号、令牌或客户端地址；只保留极简错误诊断
        pass

    def _send(self, status, obj):
        raw = json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        try:
            self.wfile.write(raw)
        except BrokenPipeError:
            pass

    def do_OPTIONS(self):
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        if self.path == "/api/remote/health":
            status, obj = process({"op": "health"})
            self._send(status, obj)
            return
        self._send(404, {"ok": False, "error": "not found"})

    def do_POST(self):
        if self.path != "/api/remote/rpc":
            self._send(404, {"ok": False, "error": "not found"})
            return
        try:
            n = int(self.headers.get("Content-Length", "0") or "0")
        except ValueError:
            n = 0
        if n < 0 or n > MAX_BODY_BYTES:
            self._send(413, {"ok": False, "error": "请求体过大"})
            return
        raw = self.rfile.read(n)
        try:
            req = json.loads(raw.decode("utf-8"))
            if not isinstance(req, dict):
                raise ValueError("not object")
        except Exception:
            self._send(400, {"ok": False, "error": "非法 JSON"})
            return
        try:
            status, obj = process(req)
        except Exception:
            status, obj = 500, {"ok": False, "error": "内部错误"}
        self._send(status, obj)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--listen", default="127.0.0.1:9786")
    args = ap.parse_args()
    host, port = args.listen.rsplit(":", 1)
    srv = ThreadingHTTPServer((host, int(port)), Handler)
    srv.daemon_threads = True
    print(f"[relay] listening on {host}:{port}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
