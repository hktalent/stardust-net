#!/usr/bin/env python3
"""assist 手机远程访问：配对码鉴权、Cookie 会话、限速与移动端压缩码流自动化测试。"""
import http.client, json, os, socket, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
CODE = "246810"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def start(code=CODE):
    port = free_port()
    p = subprocess.Popen([sys.executable, HELPER, "--port", str(port), "--bind", "127.0.0.1", "--mobile-code", code],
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
    r = c.getresponse(); data = r.read(4096); out = (r.status, dict(r.getheaders()), data); c.close(); return out


def main():
    p, port = start()
    try:
        st, h, b = req(port, "GET", "/m")
        assert st == 200 and "手机控制" in b.decode("utf-8") and "配对码" in b.decode("utf-8"), "mobile page missing"
        # 未登录禁止访问画面与状态接口
        st, _, _ = req(port, "GET", "/rtc/status"); assert st == 401, st
        st, _, _ = req(port, "GET", "/stream?mobile=1&max=240&q=12&fps=4"); assert st == 401, st
        st, _, _ = req(port, "POST", "/input", {"type": "click", "x": 0.5, "y": 0.5}); assert st == 401, st
        # 错误配对码
        st, _, _ = req(port, "POST", "/m/auth", {"code": "000000"}, {"Content-Type": "application/json"}); assert st == 401, st
        # 正确配对码登录 → HttpOnly Cookie
        st, h, b = req(port, "POST", "/m/auth", {"code": CODE}, {"Content-Type": "application/json"})
        assert st == 200 and json.loads(b).get("ok") is True, (st, b)
        cookie = h.get("Set-Cookie", "")
        assert "sdm=" in cookie and "HttpOnly" in cookie and "SameSite=Strict" in cookie, cookie
        ck = cookie.split(";", 1)[0]
        st, _, b = req(port, "GET", "/rtc/status", headers={"Cookie": ck})
        assert st == 200 and json.loads(b).get("ok") is True, (st, b)
        # 移动端压缩 MJPEG 流：返回 multipart 头
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        c.request("GET", "/stream?mobile=1&max=240&q=12&fps=4", headers={"Cookie": ck})
        r = c.getresponse()
        assert r.status == 200 and "multipart/x-mixed-replace" in r.getheader("Content-Type", ""), r.getheader("Content-Type")
        c.close()
        # 带 code 的链接：自动登录并 302 去掉查询串
        st, h, _ = req(port, "GET", "/m?code=" + CODE)
        assert st == 302 and h.get("Location") == "/m" and "sdm=" in h.get("Set-Cookie", ""), (st, h)
        print("assist mobile pairing/auth/stream tests passed")
    finally:
        p.terminate()
        try: p.wait(timeout=3)
        except Exception: p.kill()

    # 连续错误 5 次后触发限速
    p, port = start()
    try:
        for _ in range(5):
            st, _, _ = req(port, "POST", "/m/auth", {"code": "999999"}, {"Content-Type": "application/json"})
            assert st == 401, st
        st, _, _ = req(port, "POST", "/m/auth", {"code": CODE}, {"Content-Type": "application/json"})
        assert st == 429, st
        print("assist mobile rate limit test passed")
    finally:
        p.terminate()
        try: p.wait(timeout=3)
        except Exception: p.kill()


if __name__ == "__main__":
    main()
