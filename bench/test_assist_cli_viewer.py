#!/usr/bin/env python3
"""命令行远程协助查看器：按对码加入本地模拟中继、经中继访问桌面接口、快捷键映射（合成数据）。"""
import importlib.util
import json
import os
import socket
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RELAY = os.path.join(ROOT, "deploy", "demo", "relay.py")
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
VIEWER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_viewer.py")
CODE = "35792468"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def wait_file(path, timeout=15):
    end = time.time() + timeout
    while time.time() < end:
        if os.path.exists(path): return True
        time.sleep(0.1)
    return False


class FakeEvent:
    def __init__(self, keysym, char="", state=0):
        self.keysym = keysym; self.char = char; self.state = state


def main():
    spec = importlib.util.spec_from_file_location("assist_viewer", VIEWER)
    mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
    # 快捷键映射：macOS 上 state 0x8 为 Command、0x10 为 Option；其他平台 0x8 为 Alt
    assert mod.key_spec(FakeEvent("c", "", state=0x4)) == "ctrl+c"
    assert mod.key_spec(FakeEvent("Tab", "", state=0x8 | 0x10)) == ("cmd+alt+tab" if mod.IS_MAC else "alt+tab")
    if mod.IS_MAC:
        assert mod.key_spec(FakeEvent("c", "", state=0x8)) == "cmd+c"
    assert mod.key_spec(FakeEvent("Return", "", state=0)) == "enter"
    assert mod.key_spec(FakeEvent("F5", "", state=0)) == "f5"
    assert mod.key_spec(FakeEvent("A", "A", state=0x1 if not mod.IS_MAC else 0)) == "A"
    assert mod.key_spec(FakeEvent("exclam", "!", state=0x1)) == "!"
    assert mod.key_spec(FakeEvent("1", "1", state=0x4)) == "ctrl+1"

    rport, hport = free_port(), free_port()
    relay = subprocess.Popen([sys.executable, "-B", RELAY, "--listen", f"127.0.0.1:{rport}"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    sf = os.path.join("/tmp", f"sd-cli-viewer-{os.getpid()}.json")
    ctl_dir = os.path.join("/tmp", f"sd-cli-viewer-ctl-{os.getpid()}")
    import shutil
    shutil.rmtree(ctl_dir, ignore_errors=True); os.makedirs(ctl_dir, exist_ok=True)
    try:
        for _ in range(80):
            try:
                import urllib.request
                urllib.request.urlopen(f"http://127.0.0.1:{rport}/api/remote/health", timeout=1).read(); break
            except Exception: time.sleep(0.1)
        try: os.remove(sf)
        except FileNotFoundError: pass
        helper = subprocess.Popen([
            sys.executable, "-B", HELPER, "--port", str(hport), "--bind", "127.0.0.1",
            "--mobile-code", CODE, "--relay-url", f"http://127.0.0.1:{rport}",
            "--relay-code", CODE, "--relay-status-file", sf, "--relay-ctl-dir", ctl_dir,
        ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            assert wait_file(sf, 15), "helper did not register"
            assert json.load(open(sf)).get("ok") is True
            c = mod.RelayClient(f"http://127.0.0.1:{rport}", CODE)
            try:
                # 主人审批：等待助手写出待确认请求后写入批准命令，再调用桌面接口
                pend_file = os.path.join(ctl_dir, "relay-pending.json")
                ok = False; end = time.time() + 8
                while time.time() < end:
                    try:
                        if any(p.get("peer") == c.peer for p in (json.load(open(pend_file)).get("pending") or [])): ok = True; break
                    except Exception: pass
                    time.sleep(0.15)
                assert ok, "pending request not delivered"
                tmp = os.path.join(ctl_dir, f"cmd-{c.peer}.json.tmp")
                json.dump({"peer": c.peer, "allow": True}, open(tmp, "w")); os.replace(tmp, os.path.join(ctl_dir, f"cmd-{c.peer}.json"))
                end = time.time() + 8
                while time.time() < end:
                    try:
                        r = c.call("/rtc/status", "GET", None, timeout=10.0)
                        if r.get("status") == 200: break
                    except RuntimeError as e:
                        if "等待" not in str(e): raise
                    time.sleep(0.25)
                assert r.get("status") == 200 and r["body"].get("ok") is True and r["body"].get("webrtc") is True, r
            finally:
                c.close()
            # 错误对码无法加入
            try:
                mod.RelayClient(f"http://127.0.0.1:{rport}", "00000000")
                raise AssertionError("wrong code should fail")
            except RuntimeError:
                pass
            print("assist cli viewer relay + keymap tests passed")
        finally:
            helper.kill(); helper.wait(timeout=3)
    finally:
        relay.kill(); relay.wait(timeout=3)
        try: os.remove(sf)
        except OSError: pass
        shutil.rmtree(ctl_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
