#!/usr/bin/env python3
"""VideoToolbox 硬件 H.264 + 原生 RTP + WebRTC 预编码轨集成测试（macOS）。

覆盖：
1. Rust 原生 /h264/info、/h264（fMP4）、/h264/annexb（WebRTC 预编码帧）、/rtp（RFC 6184 RTP 包）；
2. Python 控制面代理 /h264/info 与 /h264 到原生 VideoToolbox 编码器；
3. aiortc WebRTC 环回：offer/answer + ICE + DTLS-SRTP，服务端轨道由 Rust VideoToolbox 预编码包直通，
   客户端收到并解码出 960x600 视频帧（验证不再经过 JPEG 解码 + libx264 重编码）。
"""
import asyncio, ctypes, json, os, platform, socket, struct, subprocess, sys, threading, time, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HELPER = os.path.join(ROOT, "plugins", "assist", "helper", "assist_helper.py")
NO_PROXY = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def find_native_serve():
    env = os.environ.get("STARDUST_NATIVE_SERVE")
    if env and os.path.isfile(env):
        return env
    for d in ("release", "debug"):
        p = os.path.join(ROOT, "target", d, "examples", "native_serve")
        if os.path.isfile(p):
            return p
    subprocess.run(["cargo", "build", "-q", "-p", "stardust-plugin-assist", "--example", "native_serve"], cwd=ROOT, check=True)
    return os.path.join(ROOT, "target", "debug", "examples", "native_serve")


class Wiggler:
    """CGDisplayStream 只在画面变化时推帧；轻微抖动鼠标以持续产生可编码帧。"""
    def __init__(self):
        self.stop_evt = threading.Event()
        self.cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
        cg = self.cg

        class CGPoint(ctypes.Structure):
            _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]
        self.CGPoint = CGPoint
        cg.CGEventCreate.restype = ctypes.c_void_p
        cg.CGEventGetLocation.argtypes = [ctypes.c_void_p]
        cg.CGEventGetLocation.restype = CGPoint
        cg.CGWarpMouseCursorPosition.argtypes = [CGPoint]
        self.orig = cg.CGEventGetLocation(cg.CGEventCreate(None))
        self.t = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        t0 = time.time()
        while not self.stop_evt.is_set():
            t = time.time() - t0
            self.cg.CGWarpMouseCursorPosition(self.CGPoint(self.orig.x + ((t * 10) % 80) * 5, self.orig.y + ((t * 7) % 40) * 5))
            time.sleep(0.01)

    def start(self):
        self.t.start()

    def stop(self):
        self.stop_evt.set()
        try:
            self.cg.CGWarpMouseCursorPosition(self.orig)
        except Exception:
            pass


def native_open(base, tok, path, method="GET", data=None, timeout=8):
    h = {"X-Stardust-Native": tok}
    if data is not None:
        h["Content-Type"] = "application/json"; data = json.dumps(data).encode()
    return NO_PROXY.open(urllib.request.Request(base + path, data=data, headers=h, method=method), timeout=timeout)


def read_exact(r, n):
    buf = b""
    while len(buf) < n:
        c = r.read(n - len(buf))
        if not c:
            raise EOFError("stream closed")
        buf += c
    return buf


def test_native_streams(base, tok):
    # 配置 960 宽、30fps、4Mbps
    r = native_open(base, tok, "/config", "POST", {"fps": 30, "max_width": 960, "bitrate_kbps": 4000})
    r.read(); r.close()
    info = None
    deadline = time.time() + 8
    while time.time() < deadline:
        r = native_open(base, tok, "/h264/info"); info = json.loads(r.read()); r.close()
        if info.get("ready"):
            break
        time.sleep(0.1)
    assert info and info.get("ready"), info
    assert info["native"] is True and info["mode"].startswith("videotoolbox-h264"), info
    assert info["codec"].startswith("avc1."), info
    assert info["width"] == 960 and info["height"] == 600, info
    assert set(info["transports"]) >= {"fmp4", "annexb", "rtp"}, info
    print("  /h264/info:", info["mode"], info["codec"], "hardware=", info["hardware"])

    # fMP4（MSE）
    r = native_open(base, tok, "/h264")
    assert r.status == 200 and r.headers.get("Content-Type") == "video/mp4"
    assert r.headers.get("X-Stardust-Encoder", "").startswith("videotoolbox-h264")
    data = r.read(65536); r.close()
    assert b"ftyp" in data[:64] and b"moov" in data and b"avcC" in data, data[:64]
    assert data.count(b"moof") >= 1 and data.count(b"mdat") >= 1
    print("  /h264: ftyp/moov/avcC + media moof/mdat ok,", len(data), "bytes")

    # Annex-B 预编码帧（WebRTC 轨）
    r = native_open(base, tok, "/h264/annexb")
    assert r.status == 200 and "annexb" in r.headers.get("Content-Type", "")
    flags, ln, pts = struct.unpack(">BIq", read_exact(r, 13))
    body = read_exact(r, ln); r.close()
    assert flags & 1 == 1, flags
    assert body.startswith(b"\x00\x00\x00\x01"), body[:8]
    nals = []
    i = 0
    while i + 4 <= len(body):
        if body[i:i + 4] == b"\x00\x00\x00\x01":
            nals.append(body[i + 4] & 0x1f); i += 4
        else:
            i += 1
    assert 7 in nals and 8 in nals and 5 in nals, nals
    print("  /h264/annexb: keyframe with SPS/PPS/IDR,", ln, "bytes")

    # 原生 RTP（RFC 6184：4 字节长度前缀 + RTP 头）
    r = native_open(base, tok, "/rtp")
    assert r.status == 200 and r.headers.get("Content-Type") == "application/x-stardust-rtp"
    assert r.headers.get("X-Stardust-Payload-Type") == "96"
    n = struct.unpack(">I", read_exact(r, 4))[0]
    pkt = read_exact(r, n); r.close()
    assert n >= 14 and pkt[0] == 0x80 and (pkt[1] & 0x7f) == 96, pkt[:4].hex()
    print("  /rtp: RTP packet ok,", n, "bytes, seq=", pkt[2] * 256 + pkt[3])


async def test_webrtc_loopback(port):
    from aiortc import RTCPeerConnection, RTCSessionDescription

    def post(path, obj, timeout=25):
        r = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=json.dumps(obj).encode(),
                                   headers={"Content-Type": "application/json"}, method="POST")
        return json.loads(NO_PROXY.open(r, timeout=timeout).read())

    pc = RTCPeerConnection()
    pc.addTransceiver("video", direction="recvonly")
    tracks = []
    dcs = {}
    pc.on("track", lambda t: tracks.append(t) if t.kind == "video" else None)
    dcs["input"] = pc.createDataChannel("input", ordered=False, maxRetransmits=2)
    dcs["clipboard"] = pc.createDataChannel("clipboard")
    offer = await pc.createOffer(); await pc.setLocalDescription(offer)
    ans = await asyncio.get_running_loop().run_in_executor(None, lambda: post("/rtc/offer", {
        "sdp": pc.localDescription.sdp, "type": pc.localDescription.type, "codec": "h264", "max_width": 960, "fps": 30}))
    assert ans.get("ok") and ans.get("sdp"), ans
    assert ans.get("engine") == "rust-webrtc", f"expected Rust native WebRTC engine, got {ans.get('engine')}"
    await pc.setRemoteDescription(RTCSessionDescription(sdp=ans["sdp"], type=ans.get("type") or "answer"))
    deadline = time.time() + 22
    got = []
    while time.time() < deadline and len(got) < 3:
        await asyncio.sleep(0.15)
        if tracks:
            try:
                fr = await asyncio.wait_for(tracks[0].recv(), timeout=4)
                got.append((fr.width, fr.height, fr.format.name))
            except Exception:
                continue
    assert len(got) >= 3, f"expected >=3 decoded WebRTC frames, got {got}"
    assert got[0][0] == 960 and got[0][1] == 600, got
    print("  WebRTC Rust engine loopback: decoded frames", got[:3], "engine=rust-webrtc")
    # DataChannel：input / clipboard（Rust 侧创建）
    deadline = time.time() + 8
    while time.time() < deadline and not {"input", "clipboard"} <= set(dcs):
        await asyncio.sleep(0.1)
    assert {"input", "clipboard"} <= set(dcs), f"missing data channels: {list(dcs)}"
    deadline = time.time() + 6
    while time.time() < deadline and any(d.readyState != "open" for d in dcs.values()):
        await asyncio.sleep(0.1)
    assert all(d.readyState == "open" for d in dcs.values()), {k: d.readyState for k, d in dcs.items()}
    dcs["input"].send(json.dumps({"type": "ping"}))  # 无副作用，验证 DataChannel 可发送
    reply_fut = asyncio.get_running_loop().create_future()
    def _on_clip(msg):
        if not reply_fut.done():
            try: reply_fut.set_result(json.loads(msg))
            except Exception as e: reply_fut.set_exception(e)
    dcs["clipboard"].on("message", _on_clip)
    dcs["clipboard"].send(json.dumps({"type": "get"}))
    reply = await asyncio.wait_for(reply_fut, timeout=4)
    assert reply and reply.get("type") == "clipboard" and isinstance(reply.get("text"), str), f"clipboard reply: {reply}"
    print("  Rust WebRTC DataChannels open: input/clipboard, clipboard text len=", len(reply.get("text", "")))
    await pc.close()


def main():
    if platform.system() != "Darwin":
        print("SKIP: VideoToolbox tests only on macOS")
        return
    native_bin = find_native_serve()
    nat = subprocess.Popen([native_bin], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    helper = None
    wig = Wiggler()
    try:
        line = nat.stdout.readline().strip()
        assert line, "native server did not start"
        base, tok = line.split()
        wig.start()
        print("VideoToolbox / native H264 tests")
        test_native_streams(base, tok)

        port = free_port()
        hlog = open(os.path.join(ROOT, "target", "assist_videotoolbox_test.log"), "w")
        helper = subprocess.Popen([sys.executable, HELPER, "--port", str(port), "--native-url", base, "--native-token", tok],
                                  stdout=subprocess.DEVNULL, stderr=hlog)
        deadline = time.time() + 8
        while time.time() < deadline:
            try:
                r = NO_PROXY.open(f"http://127.0.0.1:{port}/health", timeout=2); r.read(); r.close(); break
            except Exception:
                time.sleep(0.1)
        else:
            raise AssertionError("helper did not start")
        r = urllib.request.Request(f"http://127.0.0.1:{port}/config", data=json.dumps({"max_width": 960, "fps": 30, "bitrate": 4000}).encode(),
                                   headers={"Content-Type": "application/json"}, method="POST")
        rr = NO_PROXY.open(r, timeout=5); rr.read(); rr.close()
        r = NO_PROXY.open(f"http://127.0.0.1:{port}/h264/info", timeout=10); info = json.loads(r.read()); r.close()
        assert info.get("native") and info.get("ready") and info.get("width") == 960, info
        print("  helper /h264/info:", info)
        r = NO_PROXY.open(f"http://127.0.0.1:{port}/h264?max=960&fps=30", timeout=15)
        assert r.status == 200 and r.headers.get("Content-Type") == "video/mp4"
        assert r.headers.get("X-Stardust-Encoder", "").startswith("videotoolbox-h264"), dict(r.headers)
        data = r.read(65536); r.close()
        assert b"ftyp" in data and b"moov" in data and data.count(b"moof") >= 1
        print("  helper /h264 proxy:", r.headers.get("X-Stardust-Codec"), r.headers.get("X-Stardust-Encoder"))
        asyncio.run(test_webrtc_loopback(port))
        hlog.flush()
        try:
            log = open(os.path.join(ROOT, "target", "assist_videotoolbox_test.log")).read()
            assert "engine=rust-webrtc" in log, log[-500:]
        except FileNotFoundError:
            pass
        print("assist VideoToolbox H264 + native RTP/WebRTC tests passed")
    finally:
        wig.stop()
        for p in (helper, nat):
            if p is not None:
                try:
                    p.kill()
                except Exception:
                    pass
                try:
                    p.wait(timeout=3)
                except Exception:
                    pass


if __name__ == "__main__":
    main()
