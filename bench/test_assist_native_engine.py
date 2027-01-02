#!/usr/bin/env python3
"""Rust 原生媒体引擎接入测试：Python 控制面从原生 MJPEG 流取帧，并把输入事件交给原生引擎。"""
import base64, http.client, json, os, socket, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
CODE = "246812"
# 1x1 JPEG（仅用于验证分帧与透传）
JPEG = base64.b64decode(
    "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////2wBDAf//////////////////////////////////////////////////////////////////////////////////////wAARCAABAAEDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAX/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIQAxAAAAF//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABBQJ//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAwEBPwF//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAgEBPwF//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQAGPwJ//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPyF//9oADAMBAAIAAwAAABD/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oACAEDAQE/EH//xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oACAECAQE/EH//xAAUEAEAAAAAAAAAAAAAAAAAAAAA/9oACAEBAAE/EH//2Q=="
)

def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p

class MockNative(BaseHTTPRequestHandler):
    events = []
    configs = []
    def log_message(self, *a): pass
    def _json(self, code, obj):
        raw = json.dumps(obj).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(raw))); self.end_headers(); self.wfile.write(raw)
    def do_GET(self):
        if self.headers.get("X-Stardust-Native") != "tok-test":
            return self._json(403, {"ok": False, "error": "forbidden"})
        if self.path == "/health":
            return self._json(200, {"ok": True, "engine": "rust-native"})
        if self.path.startswith("/stream"):
            self.send_response(200)
            self.send_header("Content-Type", "multipart/x-mixed-replace; boundary=stardustframe")
            self.send_header("Connection", "close"); self.end_headers()
            try:
                for _ in range(120):
                    self.wfile.write(b"--stardustframe\r\nContent-Type: image/jpeg\r\nContent-Length: " + str(len(JPEG)).encode() + b"\r\n\r\n" + JPEG + b"\r\n")
                    self.wfile.flush(); time.sleep(0.04)
            except Exception:
                pass
            return
        self._json(404, {"ok": False})
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0") or 0)
        raw = self.rfile.read(n) if n else b"{}"
        if self.headers.get("X-Stardust-Native") != "tok-test":
            return self._json(403, {"ok": False, "error": "forbidden"})
        try: ev = json.loads(raw)
        except Exception: ev = {}
        if self.path == "/input":
            MockNative.events.append(ev); return self._json(200, {"ok": True, "error": ""})
        if self.path == "/config":
            MockNative.configs.append(ev); return self._json(200, {"ok": True, **ev})
        self._json(404, {"ok": False})

def req(port, method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    c.request(method, path, body=json.dumps(body) if body is not None else None, headers=headers or {})
    r = c.getresponse(); data = r.read(2 * 1024 * 1024); c.close(); return r.status, data

def main():
    nport = free_port()
    srv = ThreadingHTTPServer(("127.0.0.1", nport), MockNative); srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = free_port()
    p = subprocess.Popen([sys.executable, HELPER, "--port", str(port), "--bind", "127.0.0.1", "--mobile-code", CODE,
                          "--native-url", f"http://127.0.0.1:{nport}", "--native-token", "tok-test"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.time() + 8
        while time.time() < deadline:
            try:
                st, b = req(port, "GET", "/rtc/status?code=" + CODE)
                if st == 200: break
            except Exception: pass
            time.sleep(0.15)
        else:
            raise AssertionError("helper did not start")
        j = json.loads(b)
        assert j.get("engine") == "rust-native", j
        assert MockNative.configs, "native config was not pushed"
        # 原生 MJPEG 流 -> CAPTURE 最新帧 -> /frame 返回 JPEG
        deadline = time.time() + 5; frame = None
        while time.time() < deadline:
            st, fb = req(port, "GET", "/frame?code=" + CODE)
            if st == 200:
                frame = json.loads(fb); break
            time.sleep(0.15)
        assert frame and base64.b64decode(frame["jpeg"]).startswith(b"\xff\xd8"), "frame not fed from native stream"
        # 输入事件委托给 Rust 原生引擎
        st, ib = req(port, "POST", "/input?code=" + CODE, {"type": "click", "x": 0.25, "y": 0.75, "button": 0, "count": 1},
                     {"Content-Type": "application/json"})
        assert st == 200 and json.loads(ib).get("ok") is True, (st, ib)
        deadline = time.time() + 3
        while time.time() < deadline and not MockNative.events: time.sleep(0.05)
        assert MockNative.events and MockNative.events[-1]["type"] == "click" and MockNative.events[-1]["x"] == 0.25, MockNative.events
        print("assist rust-native engine integration tests passed")
    finally:
        p.terminate()
        try: p.wait(timeout=3)
        except Exception: p.kill()
        srv.shutdown(); srv.server_close()

if __name__ == "__main__":
    main()
