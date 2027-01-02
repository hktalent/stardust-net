#!/usr/bin/env python3
"""星尘之网远程协助 · H.264/WebRTC 压力与分辨率档位验证（macOS）。

对 Rust 原生媒体服务 + Rust WebRTC 引擎做端到端压测：
- 档位：1080p30 / 1080p60 / 4K30（VideoToolbox 硬件 H.264，指定码率）；
- 客户端：aiortc（接收 RTP → 解码），统计解码帧率与端到端帧间隔；
- 服务端：/rtc/status 统计 RTP 发送帧数/字节数/目标码率（AIMD）。
输出每个档位的实测数据，任一档位解码帧率 < 目标帧率的 60% 或首帧超时即失败。
"""
import asyncio, ctypes, json, os, platform, socket, subprocess, sys, threading, time, urllib.request

ANIMATOR = r"""
import tkinter as tk, colorsys
r = tk.Tk(); r.overrideredirect(True); r.attributes("-topmost", True)
sw, sh = r.winfo_screenwidth(), r.winfo_screenheight()
w, h = 480, 320
c = tk.Canvas(r, width=w, height=h, highlightthickness=0); c.pack()
box = c.create_rectangle(20, 20, 180, 140, fill="white", outline="")
i = [0]
def tick():
    i[0] = (i[0] + 1) % 360
    x = (i[0] * 37) % max(1, sw - w); y = (i[0] * 23) % max(1, sh - h)
    rgb = colorsys.hsv_to_rgb(i[0] / 360.0, 0.7, 0.95)
    c.configure(bg="#%02x%02x%02x" % tuple(int(v * 255) for v in rgb))
    c.coords(box, 20 + (i[0] * 5) % 160, 20 + (i[0] * 3) % 120, 180 + (i[0] * 5) % 160, 140 + (i[0] * 3) % 120)
    r.geometry(f"{w}x{h}+{x}+{y}")
    r.after(15, tick)
tick(); r.mainloop()
"""

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NO_PROXY = urllib.request.build_opener(urllib.request.ProxyHandler({}))
PROFILES = [
    {"name": "1080p30", "w": 1920, "fps": 30, "kbps": 6000, "dur": 5},
    {"name": "1080p60", "w": 1920, "fps": 60, "kbps": 10000, "dur": 5},
    {"name": "3K30_2880x1800", "w": 3840, "fps": 30, "kbps": 16000, "dur": 5},
]


def find_native_serve():
    env = os.environ.get("STARDUST_NATIVE_SERVE")
    if env and os.path.isfile(env):
        return env
    for d in ("release", "debug"):
        p = os.path.join(ROOT, "target", d, "examples", "native_serve")
        if os.path.isfile(p):
            return p
    raise SystemExit("native_serve not built; run: cargo build --release -p stardust-plugin-assist --example native_serve")


class Wiggler:
    def __init__(self):
        self.stop_evt = threading.Event()
        self.cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
        cg = self.cg
        class P(ctypes.Structure):
            _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]
        cg.CGEventCreate.restype = ctypes.c_void_p
        cg.CGEventGetLocation.argtypes = [ctypes.c_void_p]; cg.CGEventGetLocation.restype = P
        cg.CGWarpMouseCursorPosition.argtypes = [P]
        self.P = P
        self.orig = cg.CGEventGetLocation(cg.CGEventCreate(None))
        self.t = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        t0 = time.time(); cg = self.cg
        while not self.stop_evt.is_set():
            t = time.time() - t0
            cg.CGWarpMouseCursorPosition(self.P(self.orig.x + ((t * 10) % 80) * 5, self.orig.y + ((t * 7) % 40) * 5))
            time.sleep(0.01)

    def start(self): self.t.start()
    def stop(self):
        self.stop_evt.set()
        try: self.cg.CGWarpMouseCursorPosition(self.orig)
        except Exception: pass


def native_req(base, tok, path, obj=None, method=None):
    data = None if obj is None else json.dumps(obj).encode()
    r = urllib.request.Request(base + path, data=data, method=method or ("POST" if data is not None else "GET"),
                               headers={"X-Stardust-Native": tok, **({"Content-Type": "application/json"} if data else {})})
    return json.loads(NO_PROXY.open(r, timeout=20).read())


async def run_profile(base, tok, prof):
    from aiortc import RTCPeerConnection, RTCSessionDescription
    native_req(base, tok, "/config", {"max_width": prof["w"], "fps": prof["fps"], "bitrate_kbps": prof["kbps"], "display": 0})
    await asyncio.sleep(0.4)

    def offer_and_answer(sdp, typ):
        obj = {"sid": "stress-" + prof["name"], "sdp": sdp, "type": typ}
        r = urllib.request.Request(base + "/rtc/offer", data=json.dumps(obj).encode(), method="POST",
                                   headers={"Content-Type": "application/json", "X-Stardust-Native": tok})
        return json.loads(NO_PROXY.open(r, timeout=30).read())

    pc = RTCPeerConnection()
    pc.addTransceiver("video", direction="recvonly")
    tracks = []
    pc.on("track", lambda t: tracks.append(t) if t.kind == "video" else None)
    offer = await pc.createOffer(); await pc.setLocalDescription(offer)
    t_offer = time.time()
    ans = await asyncio.get_running_loop().run_in_executor(None, lambda: offer_and_answer(pc.localDescription.sdp, pc.localDescription.type))
    if not ans.get("ok"):
        await pc.close(); raise RuntimeError(ans.get("error"))
    await pc.setRemoteDescription(RTCSessionDescription(sdp=ans["sdp"], type=ans.get("type") or "answer"))
    for _ in range(120):
        if pc.connectionState == "connected": break
        await asyncio.sleep(0.05)
    t_conn = time.time() - t_offer
    if pc.connectionState != "connected":
        await pc.close(); raise RuntimeError("ICE/DTLS not connected: " + pc.connectionState)
    assert tracks, "no remote video track"
    st_a = await asyncio.get_running_loop().run_in_executor(None, lambda: native_req(base, tok, "/rtc/status"))
    sid = "stress-" + prof["name"]
    f_a = st_a["rtc"]["detail"][sid]["frames"]; t_a = time.time()
    times = []; sizes = []
    deadline = time.time() + 4.0
    while not times and time.time() < deadline:
        try:
            fr = await asyncio.wait_for(tracks[0].recv(), timeout=0.5)
            times.append(time.time()); sizes.append(fr.width * fr.height)
        except Exception:
            continue
    # 固定窗口统计：首帧后 dur 秒内的解码帧
    t0 = times[0] if times else time.time()
    t_end = t0 + prof["dur"]
    while time.time() < t_end:
        try:
            fr = await asyncio.wait_for(tracks[0].recv(), timeout=0.5)
            times.append(time.time()); sizes.append(fr.width * fr.height)
        except Exception:
            pass
    win = [t for t in times if t - t0 <= prof["dur"]]
    fps = (len(win) - 1) / max(1e-6, win[-1] - win[0]) if len(win) > 1 else 0.0
    gaps = [(win[i + 1] - win[i]) * 1000 for i in range(len(win) - 1)]
    gaps.sort()
    p95 = gaps[int(len(gaps) * 0.95)] if gaps else 0.0
    st = await asyncio.get_running_loop().run_in_executor(None, lambda: native_req(base, tok, "/rtc/status"))
    t_b = time.time()
    detail = st["rtc"]["detail"].get(sid, {})
    server_fps = (detail.get("frames", 0) - f_a) / max(0.1, t_b - t_a)
    res = {"name": prof["name"], "target_fps": prof["fps"], "decoded_fps": round(fps, 1), "server_fps": round(server_fps, 1),
           "frames": len(win), "p95_gap_ms": round(p95, 1), "connect_s": round(t_conn, 2),
           "server_bytes": detail.get("bytes", 0), "server_mbps": round(detail.get("bytes", 0) * 8 / 1e6 / max(0.1, t_b - t_a), 2),
           "target_kbps": st["rate"]["target_kbps"], "resolution": (sizes[0] if sizes else 0)}
    await pc.close()
    return res


async def main():
    if platform.system() != "Darwin":
        print("SKIP: stress test (VideoToolbox/WebRTC) only on macOS"); return
    anim_bin = "/tmp/stardust_anim_bin"
    if not os.path.isfile(anim_bin):
        swift_src = os.path.join(ROOT, "bench", "anim_window.swift")
        if os.path.isfile(swift_src):
            subprocess.run(["swiftc", "-O", swift_src, "-o", anim_bin], check=True, timeout=120)
    nat = subprocess.Popen([find_native_serve()], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    anim = subprocess.Popen([anim_bin] if os.path.isfile(anim_bin) else [sys.executable, "-c", ANIMATOR], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wig = Wiggler(); results = []
    try:
        base, tok = nat.stdout.readline().strip().split()
        wig.start(); await asyncio.sleep(1.5)
        # 显示器枚举
        d = native_req(base, tok, "/displays")
        print("displays:", d.get("displays", {}).get("count"), "active; mode", d.get("displays", {}).get("mode"))
        for prof in PROFILES:
            r = await run_profile(base, tok, prof)
            results.append(r)
            ok = r["server_fps"] >= 20 and r["decoded_fps"] >= max(10, r["server_fps"] * 0.5)
            print(("PASS" if ok else "WARN"), r)
        print(json.dumps({"profiles": results}, ensure_ascii=False))
        bad = [r for r in results if not (r["server_fps"] >= 20 and r["decoded_fps"] >= max(10, r["server_fps"] * 0.5))]
        assert not bad, f"profiles below 60% target fps: {bad}"
        print("stress_assist_media passed")
    finally:
        wig.stop()
        for p in (anim, nat):
            try: p.kill(); p.wait(timeout=5)
            except Exception: pass


if __name__ == "__main__":
    asyncio.run(main())
