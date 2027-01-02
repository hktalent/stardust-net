#!/usr/bin/env python3
"""assist 手机权限模式：仅查看模式下只允许看画面/调画质，禁止输入注入、剪贴板与文件传输。"""
import http.client, json, os, socket, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
CODE = "246811"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def start(extra):
    port = free_port()
    p = subprocess.Popen([sys.executable, HELPER, "--port", str(port), "--bind", "127.0.0.1", "--mobile-code", CODE] + extra,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 8
    while time.time() < deadline:
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=1); c.request("GET", "/health"); r = c.getresponse(); r.read(); c.close()
            if r.status == 200: return p, port
        except Exception:
            time.sleep(0.15)
    p.kill(); raise RuntimeError("helper did not start")


def req(port, method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    c.request(method, path, body=json.dumps(body) if body is not None else None, headers=headers or {})
    r = c.getresponse(); data = r.read(4096); out = (r.status, data); c.close(); return out


def main():
    p, port = start(["--view-only"])
    try:
        q = "?code=" + CODE
        st, b = req(port, "GET", "/rtc/status" + q)
        j = json.loads(b); assert st == 200 and j.get("view_only") is True, (st, j)
        st, b = req(port, "GET", "/clipboard" + q); assert st == 403, (st, b)
        st, b = req(port, "POST", "/input" + q, {"type": "click", "x": 0.5, "y": 0.5}, {"Content-Type": "application/json"})
        assert st == 403 and "仅查看" in json.loads(b).get("error", ""), (st, b)
        st, b = req(port, "POST", "/clipboard" + q, {"text": "x"}, {"Content-Type": "application/json"}); assert st == 403, (st, b)
        st, b = req(port, "POST", "/file/init" + q, {"name": "a.txt", "size": 1, "sha256": ""}, {"Content-Type": "application/json"})
        assert st == 403, (st, b)
        # 调画质仍然允许（只影响编码，不影响控制权限）
        st, b = req(port, "POST", "/config" + q, {"fps": 6}, {"Content-Type": "application/json"})
        assert st == 200 and json.loads(b).get("ok") is True, (st, b)
        print("assist view-only permission tests passed")
    finally:
        p.terminate()
        try: p.wait(timeout=3)
        except Exception: p.kill()

    # 默认（可控制）模式：view_only 为 false，且输入接口不再被权限层拒绝（返回 200 或注入错误，而非 403）
    p, port = start([])
    try:
        q = "?code=" + CODE
        st, b = req(port, "GET", "/rtc/status" + q)
        assert st == 200 and json.loads(b).get("view_only") is False, (st, b)
        st, b = req(port, "POST", "/input" + q, {"type": "unknown"}, {"Content-Type": "application/json"})
        assert st == 200, (st, b)
        print("assist full-control permission tests passed")
    finally:
        p.terminate()
        try: p.wait(timeout=3)
        except Exception: p.kill()


if __name__ == "__main__":
    main()
