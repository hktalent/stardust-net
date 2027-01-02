#!/usr/bin/env python3
"""星尘之网 · 原生窗口远程协助查看器（命令行版）。

用法：stardust assist join <对码> [--server https://sdn.51pwn.com]

与浏览器页相比，它是独立的 Tk 窗口，能捕获应用级快捷键（Ctrl+C/V/X/Z/A/S/W/T、
Cmd+... 中除系统全局保留键外的组合键），并通过公网 Demo 配对中继转发到家里电脑的助手。
系统级保留键（macOS Cmd+Tab/Cmd+Space、Windows Ctrl+Alt+Del/Alt+Tab）仍可能被本机系统拦截。
"""
import argparse
import base64
import json
import os
import platform
import queue
import re
import secrets
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

try:
    import tkinter as tk
except Exception as e:  # pragma: no cover
    sys.stderr.write("需要 Python tkinter 才能启动命令行窗口: %r\n" % (e,))
    raise

UA = "StardustNet/1.0"
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
IS_MAC = platform.system() == "Darwin"


def find_ffmpeg():
    cands = [shutil.which("ffmpeg"), "/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg",
             "/usr/bin/ffmpeg", "/opt/local/bin/ffmpeg"]
    for c in cands:
        if c and os.path.exists(c):
            return c
    return ""


FFMPEG = find_ffmpeg()


def rpc(base, payload, timeout=15.0):
    req = urllib.request.Request(
        base.rstrip("/") + "/api/remote/rpc",
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "application/json", "User-Agent": UA},
        method="POST",
    )
    try:
        with OPENER.open(req, timeout=timeout) as r:
            raw = r.read()
            try:
                return r.status, json.loads(raw.decode("utf-8"))
            except Exception:
                return r.status, {"ok": False, "error": raw.decode("utf-8", "replace")[:200]}
    except urllib.error.HTTPError as e:
        raw = e.read() if hasattr(e, "read") else b""
        try:
            return e.code, json.loads(raw.decode("utf-8"))
        except Exception:
            return e.code, {"ok": False, "error": "HTTP %s" % e.code}


class RelayClient:
    """按对码加入 Demo 配对中继，作为手机/桌面查看方（peer）与家里电脑助手通信。"""

    def __init__(self, server, code):
        self.base = server.rstrip("/")
        self.code = code
        self.peer = ""
        self.token = ""
        self.host_name = "远程电脑"
        self.pending = {}
        self.lock = threading.Lock()
        self.alive = True
        self.last_error = ""
        self.join()
        threading.Thread(target=self._poll_loop, daemon=True).start()

    def _rpc(self, payload, timeout=15.0):
        return rpc(self.base, payload, timeout=timeout)

    def join(self):
        st, j = self._rpc({"op": "join", "code": self.code, "name": "桌面查看器（CLI）"})
        if st != 200 or not j.get("ok"):
            raise RuntimeError(str(j.get("error") or ("HTTP %s" % st)))
        self.peer = j["peer"]
        self.token = j["peer_token"]
        self.host_name = j.get("host_name") or "远程电脑"
        return j

    def _poll_loop(self):
        while self.alive:
            try:
                st, j = self._rpc({"op": "poll", "code": self.code, "peer": self.peer,
                                   "token": self.token, "wait": 2}, timeout=10.0)
                if st in (403, 404):
                    try:
                        self.join()
                        continue
                    except Exception as e:
                        self.last_error = str(e)[:120]
                        time.sleep(1.0)
                        continue
                if st == 200 and j.get("ok"):
                    if j.get("pending"):
                        self.last_error = "等待家里电脑主人确认连接"
                        time.sleep(0.6)
                        continue
                    self.last_error = ""
                    for m in j.get("messages") or []:
                        msg = m.get("msg") if isinstance(m.get("msg"), dict) else {}
                        rid = msg.get("rid")
                        if not rid:
                            continue
                        with self.lock:
                            q = self.pending.pop(rid, None)
                        if q is not None:
                            q.put(msg)
                else:
                    self.last_error = str(j.get("error") or ("HTTP %s" % st))[:120]
                    time.sleep(0.5)
            except Exception as e:
                self.last_error = str(e)[:120]
                time.sleep(0.8)

    def call(self, path, method="GET", body=None, timeout=8.0):
        rid = secrets.token_hex(6)
        q = queue.Queue(maxsize=1)
        with self.lock:
            self.pending[rid] = q
        try:
            st, j = self._rpc({
                "op": "send", "code": self.code, "peer": self.peer, "token": self.token,
                "to": "host", "msg": {"rid": rid, "method": method, "path": path, "body": body},
            }, timeout=min(timeout, 10.0))
            if st != 200 or not j.get("ok"):
                raise RuntimeError(str(j.get("error") or ("HTTP %s" % st)))
            return q.get(timeout=timeout)
        finally:
            with self.lock:
                self.pending.pop(rid, None)

    def close(self):
        self.alive = False
        try:
            self._rpc({"op": "leave", "code": self.code, "peer": self.peer, "token": self.token}, timeout=3.0)
        except Exception:
            pass


def jpeg_to_ppm(jpg):
    if not FFMPEG or not jpg:
        return b""
    try:
        p = subprocess.run(
            [FFMPEG, "-hide_banner", "-loglevel", "error", "-f", "image2pipe", "-i", "pipe:0",
             "-frames:v", "1", "-f", "image2pipe", "-vcodec", "ppm", "pipe:1"],
            input=jpg, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=6,
        )
        return p.stdout if p.returncode == 0 else b""
    except Exception:
        return b""


KEY_NAMES = {
    "Return": "enter", "KP_Enter": "enter", "Escape": "esc", "Tab": "tab",
    "BackSpace": "delete", "Delete": "forwarddelete", "space": "space",
    "Up": "up", "Down": "down", "Left": "left", "Right": "right",
    "Home": "home", "End": "end", "Prior": "pageup", "Next": "pagedown", "Insert": "insert",
}


def key_spec(ev):
    mods = []
    st = int(getattr(ev, "state", 0) or 0)
    if st & 0x4:
        mods.append("ctrl")
    if IS_MAC:
        if st & 0x8:
            mods.append("cmd")
        if st & 0x10:
            mods.append("alt")
    else:
        if st & 0x8:
            mods.append("alt")
    if st & 0x1:
        mods.append("shift")
    ks = str(getattr(ev, "keysym", "") or "")
    ch = str(getattr(ev, "char", "") or "")
    cmd_like = ("ctrl" in mods) or ("cmd" in mods) or ("alt" in mods)
    if ks in KEY_NAMES:
        key = KEY_NAMES[ks]
    elif re.match(r"^F([1-9]|1[0-2])$", ks):
        key = ks.lower()
    elif cmd_like and len(ks) == 1 and ks.isalpha():
        key = ks.lower()
    elif len(ch) == 1 and ch.isprintable():
        key = ch
        # 普通字符里的 Shift 已经体现在字符本身（如 ! / A），不再重复加 shift
        mods = [m for m in mods if m != "shift"] if not cmd_like else mods
    elif len(ks) == 1:
        key = ks
    else:
        return ""
    return "+".join(mods + [key])


class Viewer:
    def __init__(self, client, code):
        self.client = client
        self.code = code
        self.running = True
        self.frames = queue.Queue(maxsize=2)
        self.input_q = queue.Queue()
        self.img_size = (0, 0)
        self.last_move = 0.0
        self.root = tk.Tk()
        self.root.title("星尘远程 · 命令行版 · 对码 %s · %s" % (code, client.host_name))
        self.root.geometry("1100x720")
        self.root.configure(bg="#05070d")
        self.label = tk.Label(self.root, bg="#05070d", fg="#8b96b0", text="正在连接画面…", font=("Helvetica", 14))
        self.label.pack(fill="both", expand=True)
        bar = tk.Frame(self.root, bg="#121829")
        bar.pack(fill="x", side="bottom")
        self.status = tk.Label(bar, text="键盘已启用：点击画面后直接按快捷键；文字可在此输入", bg="#121829", fg="#c7d3ea", anchor="w")
        self.status.pack(side="left", padx=8, pady=6)
        self.entry = tk.Entry(bar, bg="#0b0f1a", fg="#e8ebf5", insertbackground="#e8ebf5", relief="flat", width=28)
        self.entry.pack(side="right", padx=6, pady=6)
        self.entry.bind("<Return>", self.send_entry)
        self.label.bind("<Button-1>", lambda e: self.click(e, 0, 1))
        self.label.bind("<Double-Button-1>", lambda e: self.click(e, 0, 2))
        for btn in ("Button-2", "Button-3"):
            self.label.bind("<%s>" % btn, lambda e: self.click(e, 2, 1))
        self.label.bind("<Motion>", self.move)
        self.label.bind("<B1-Motion>", self.move)
        self.root.bind("<KeyPress>", self.on_key)
        self.root.protocol("WM_DELETE_WINDOW", self.close)
        self.frame_thread = threading.Thread(target=self.frame_loop, daemon=True)
        self.frame_thread.start()
        self.send_thread = threading.Thread(target=self.input_loop, daemon=True)
        self.send_thread.start()
        self.root.after(80, self.pump)
        # 调整远端采集宽度，避免过大帧；失败不致命
        self.after_start_config()

    def after_start_config(self):
        def work():
            try:
                self.client.call("/config", "POST", {"max_width": 1280, "fps": 6}, timeout=6.0)
            except Exception:
                pass
        threading.Thread(target=work, daemon=True).start()

    def norm(self, ev):
        lw = max(1, self.label.winfo_width())
        lh = max(1, self.label.winfo_height())
        iw, ih = self.img_size
        if iw <= 0 or ih <= 0:
            return 0.5, 0.5
        ox, oy = (lw - iw) // 2, (lh - ih) // 2
        return max(0.0, min(1.0, (ev.x - ox) / float(iw))), max(0.0, min(1.0, (ev.y - oy) / float(ih)))

    def send_input(self, ev):
        self.input_q.put(ev)

    def input_loop(self):
        while self.running:
            try:
                ev = self.input_q.get(timeout=0.5)
            except queue.Empty:
                continue
            try:
                self.client.call("/input", "POST", ev, timeout=6.0)
            except Exception:
                pass

    def click(self, ev, button, count):
        try:
            self.label.focus_set()
        except Exception:
            pass
        x, y = self.norm(ev)
        self.send_input({"type": "click", "x": x, "y": y, "button": button, "count": count})

    def move(self, ev):
        now = time.time()
        if now - self.last_move < 0.10:
            return
        self.last_move = now
        x, y = self.norm(ev)
        self.send_input({"type": "move", "x": x, "y": y})

    def send_entry(self, _ev=None):
        text = self.entry.get()
        if text:
            self.send_input({"type": "type", "text": text})
            self.entry.delete(0, tk.END)
        self.label.focus_set()
        return "break"

    def on_key(self, ev):
        if self.root.focus_get() is self.entry:
            return None
        spec = key_spec(ev)
        if not spec:
            return None
        self.send_input({"type": "key", "key": spec})
        self.status.config(text="已发送按键：%s" % spec)
        return "break"

    def frame_loop(self):
        errors = 0
        while self.running:
            try:
                r = self.client.call("/frame", "GET", None, timeout=6.0)
                body = r.get("body") if isinstance(r.get("body"), dict) else {}
                if r.get("status") == 200 and body.get("ok") and body.get("jpeg"):
                    jpg = base64.b64decode(body["jpeg"])
                    ppm = jpeg_to_ppm(jpg)
                    if ppm:
                        while not self.frames.empty():
                            try:
                                self.frames.get_nowait()
                            except queue.Empty:
                                break
                        self.frames.put(ppm)
                        errors = 0
                else:
                    errors += 1
            except Exception:
                errors += 1
            if errors >= 3:
                msg = self.client.last_error or "对端暂无画面（请确认家里电脑已授权屏幕录制且远程协助仍开启）"
                self.after(lambda: self.status.config(text=msg))
            time.sleep(0.14)

    def after(self, fn):
        try:
            self.root.after(0, fn)
        except Exception:
            pass

    def pump(self):
        if not self.running:
            return
        ppm = None
        while not self.frames.empty():
            try:
                ppm = self.frames.get_nowait()
            except queue.Empty:
                break
        if ppm:
            try:
                photo = tk.PhotoImage(data=ppm)
                lw = max(320, self.label.winfo_width())
                lh = max(200, self.label.winfo_height())
                iw, ih = photo.width(), photo.height()
                sub = max(1, (iw + lw - 1) // lw, (ih + lh - 1) // lh)
                if sub > 1:
                    photo = photo.subsample(sub, sub)
                self.img_size = (photo.width(), photo.height())
                self.label.configure(image=photo, text="")
                self.label.image = photo
            except Exception:
                pass
        self.root.after(70, self.pump)

    def close(self):
        self.running = False
        try:
            self.client.close()
        except Exception:
            pass
        try:
            self.root.destroy()
        except Exception:
            pass

    def run(self):
        self.root.mainloop()


def main():
    ap = argparse.ArgumentParser(description="星尘之网 命令行远程协助查看器（按对码连接家里电脑）")
    ap.add_argument("--code", required=True, help="家里电脑上显示的远程协助对码")
    ap.add_argument("--server", default="https://sdn.51pwn.com", help="配对中继地址，默认 https://sdn.51pwn.com")
    a = ap.parse_args()
    code = str(a.code).strip()
    if not (6 <= len(code) <= 32) or not code.isalnum():
        sys.stderr.write("对码应为 6~32 位字母或数字\n")
        sys.exit(2)
    try:
        client = RelayClient(a.server, code)
    except Exception as e:
        sys.stderr.write("连接配对中继失败: %s\n" % e)
        # 也弹一个原生提示，避免从桌面双击启动时看不到错误
        try:
            r = tk.Tk(); r.withdraw()
            import tkinter.messagebox as mb
            mb.showerror("星尘远程", "连接失败：%s\n请确认对码正确且家里电脑已开启公网手机远程。" % e)
            r.destroy()
        except Exception:
            pass
        sys.exit(1)
    Viewer(client, code).run()


if __name__ == "__main__":
    main()
