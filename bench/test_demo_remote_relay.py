#!/usr/bin/env python3
"""Demo 公网手机远程配对中继：随机编号登记/加入、信令转发、白名单拦截、离开清理（合成数据，本地临时端口）。"""
import http.client
import json
import os
import socket
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RELAY = os.path.join(ROOT, "deploy", "demo", "relay.py")
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
CODE = "24681357"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def rpc(port, payload, timeout=10):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    c.request("POST", "/api/remote/rpc", body=json.dumps(payload), headers={"Content-Type": "application/json"})
    r = c.getresponse(); raw = r.read(); c.close()
    try: return r.status, json.loads(raw)
    except Exception: return r.status, {"raw": raw[:200]}


def wait_health(port, timeout=8):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            c.request("GET", "/api/remote/health"); r = c.getresponse(); r.read(); c.close()
            if r.status == 200: return True
        except Exception:
            time.sleep(0.1)
    return False


def main():
    rport = free_port(); hport = free_port()
    relay = subprocess.Popen([sys.executable, "-B", RELAY, "--listen", f"127.0.0.1:{rport}"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    status_file = os.path.join("/tmp", f"sd-relay-test-{os.getpid()}.json")
    try:
        assert wait_health(rport), "relay did not start"
        try: os.remove(status_file)
        except FileNotFoundError: pass
        helper = subprocess.Popen([
            sys.executable, "-B", HELPER, "--port", str(hport), "--bind", "127.0.0.1",
            "--mobile-code", CODE, "--relay-url", f"http://127.0.0.1:{rport}",
            "--relay-code", CODE, "--relay-status-file", status_file,
        ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            deadline = time.time() + 15
            while time.time() < deadline and not os.path.exists(status_file):
                time.sleep(0.1)
            assert os.path.exists(status_file), "helper relay registration did not finish"
            state = json.load(open(status_file))
            assert state.get("ok") is True, state
            # 错误编号被拒绝
            st, j = rpc(rport, {"op": "join", "code": "00000000"})
            assert st == 404 and not j.get("ok"), (st, j)
            # 手机加入并转发 /rtc/status 到家里电脑助手
            st, j = rpc(rport, {"op": "join", "code": CODE})
            assert st == 200 and j.get("ok"), (st, j)
            peer, tok = j["peer"], j["peer_token"]
            # 手机不能直接向其他手机发消息
            st, j = rpc(rport, {"op": "send", "code": CODE, "peer": peer, "token": tok, "to": "other", "msg": {"rid": "x"}})
            assert st == 403, (st, j)
            rid = "relay-test-1"
            rpc(rport, {"op": "send", "code": CODE, "peer": peer, "token": tok, "to": "host",
                        "msg": {"rid": rid, "method": "GET", "path": "/rtc/status", "body": None}})
            got = None; deadline = time.time() + 15
            while time.time() < deadline:
                _, j = rpc(rport, {"op": "poll", "code": CODE, "peer": peer, "token": tok, "wait": 2})
                for m in j.get("messages") or []:
                    if (m.get("msg") or {}).get("rid") == rid: got = m
                if got: break
            assert got and got["msg"]["status"] == 200 and got["msg"]["body"].get("ok") is True, got
            # 家里电脑助手只允许白名单接口：/file 被 403 拦截
            rid2 = "relay-test-2"
            rpc(rport, {"op": "send", "code": CODE, "peer": peer, "token": tok, "to": "host",
                        "msg": {"rid": rid2, "method": "GET", "path": "/file", "body": None}})
            got2 = None; deadline = time.time() + 10
            while time.time() < deadline:
                _, j = rpc(rport, {"op": "poll", "code": CODE, "peer": peer, "token": tok, "wait": 2})
                for m in j.get("messages") or []:
                    if (m.get("msg") or {}).get("rid") == rid2: got2 = m
                if got2: break
            assert got2 and got2["msg"]["status"] == 403, got2
            # 手机离开后编号仍由家里电脑占用，不能重复注册
            st, _ = rpc(rport, {"op": "register", "code": CODE, "name": "dup"})
            assert st == 409, st
            st, j = rpc(rport, {"op": "leave", "code": CODE, "peer": peer, "token": tok})
            assert st == 200 and j.get("ok"), (st, j)
            print("demo remote relay pairing tests passed")
        finally:
            try: helper.kill(); helper.wait(timeout=3)
            except Exception: pass
    finally:
        try: relay.kill(); relay.wait(timeout=3)
        except Exception: pass
        try: os.remove(status_file)
        except OSError: pass


if __name__ == "__main__":
    main()
