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
    # 手机页必须呈现“等待主人确认”，而不是输入编号后直接进入桌面
    mhtml = open(os.path.join(ROOT, "deploy", "demo", "site", "m.html"), encoding="utf-8").read()
    assert "等待家里电脑主人确认连接" in mhtml and "waitApproval" in mhtml
    uijs = open(os.path.join(ROOT, "plugins", "assist", "ui", "ui.js"), encoding="utf-8").read()
    assert "assistMobileApprove" in uijs and "mobile-approve" in uijs
    rport = free_port(); hport = free_port()
    relay = subprocess.Popen([sys.executable, "-B", RELAY, "--listen", f"127.0.0.1:{rport}"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    status_file = os.path.join("/tmp", f"sd-relay-test-{os.getpid()}.json")
    ctl_dir = os.path.join("/tmp", f"sd-relay-ctl-{os.getpid()}")
    import shutil
    shutil.rmtree(ctl_dir, ignore_errors=True); os.makedirs(ctl_dir, exist_ok=True)
    try:
        assert wait_health(rport), "relay did not start"
        try: os.remove(status_file)
        except FileNotFoundError: pass
        helper = subprocess.Popen([
            sys.executable, "-B", HELPER, "--port", str(hport), "--bind", "127.0.0.1",
            "--mobile-code", CODE, "--relay-url", f"http://127.0.0.1:{rport}",
            "--relay-code", CODE, "--relay-status-file", status_file,
            "--relay-ctl-dir", ctl_dir,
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
            assert j.get("pending") is True, j
            # 手机不能直接向其他手机发消息
            st, j = rpc(rport, {"op": "send", "code": CODE, "peer": peer, "token": tok, "to": "other", "msg": {"rid": "x"}})
            assert st == 403, (st, j)
            # 未获主人批准前，手机不能发信令/输入（只知道编号也无法连接）
            st, j = rpc(rport, {"op": "send", "code": CODE, "peer": peer, "token": tok, "to": "host",
                                "msg": {"rid": "early", "method": "GET", "path": "/rtc/status", "body": None}})
            assert st == 403 and j.get("pending") is True, (st, j)
            # 家里电脑助手收到待确认请求并写入审批列表
            pend_file = os.path.join(ctl_dir, "relay-pending.json")
            pending = []; deadline = time.time() + 8
            while time.time() < deadline:
                try:
                    pending = json.load(open(pend_file)).get("pending") or []
                except Exception:
                    pending = []
                if any(p.get("peer") == peer for p in pending): break
                time.sleep(0.15)
            assert any(p.get("peer") == peer for p in pending), (pending, peer)
            # 所有者批准
            tmp = os.path.join(ctl_dir, f"cmd-{peer}.json.tmp")
            json.dump({"peer": peer, "allow": True}, open(tmp, "w")); os.replace(tmp, os.path.join(ctl_dir, f"cmd-{peer}.json"))
            approved = False; deadline = time.time() + 10
            while time.time() < deadline:
                st, sj = rpc(rport, {"op": "status", "code": CODE, "peer": peer, "token": tok})
                if st == 200 and sj.get("approved"): approved = True; break
                time.sleep(0.2)
            assert approved, "peer was not approved in time"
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
        shutil.rmtree(ctl_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
