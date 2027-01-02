#!/usr/bin/env python3
"""
星尘之网 · 远程协助本地网关（assist 子模块内置）

由 assist 子模块在本机随机端口启动，只监听 127.0.0.1：
- GET  /                浏览器查看器（实时画面 + 鼠标/键盘操作 + 文件传输）
- GET  /stream          MJPEG 实时画面流（兼容）
- GET  /h264            H.264 低带宽画面流（ffmpeg ultrafast/zerolatency，fragmented MP4）
- GET  /file            列出/下载对方文件（支持 Range 断点续传）
- POST /file/init       分片上传初始化（返回 upload_id + chunk_size）
- POST /file/chunk      分片上传（?upload=<id>&offset=<n>，支持断点续传）
- POST /file/complete   完成上传（校验大小与 SHA-256，原子落盘）
- POST /file/cancel     取消上传并清理临时文件
- POST /input           注入鼠标/键盘事件
- GET  /clipboard       读取被协助机器剪贴板文本
- POST /clipboard       写入被协助机器剪贴板文本
- GET  /rtc/status      WebRTC 能力 / ICE 配置 / 抓屏管线状态
- POST /rtc/offer|/rtc/candidates|/rtc/close  WebRTC 信令（Offer/Answer + Trickle ICE）
- POST /config          调整画质（最大宽度 / 帧率 / 码率）
- GET  /health          就绪探测

画面管线：单个共享抓屏管线 ScreenCapture（macOS 优先 ffmpeg avfoundation 连续抓屏，Linux
x11grab，Windows gdigrab，失败自动回退到逐帧抓屏），MJPEG / H.264(fMP4) / WebRTC 三条出口共用
同一份最新帧，避免多个消费者同时重复抓屏导致卡顿。

WebRTC 视频轨优先协商 H.264（aiortc setCodecPreferences，constrained baseline 42001f 优先），
可在 /rtc/offer 中传 codec=vp8 切回 VP8；浏览器端 WebRTC 8 秒内未连通会自动回退到经加密 P2P
隧道传输的 H.264·MSE。

文件传输：默认单文件上限 = 当前磁盘空闲空间的 2/3（STARDUST_ASSIST_MAX_BYTES /
STARDUST_ASSIST_DISK_PERCENT 可覆盖），分片 1 MiB、断开可续传、SHA-256 校验、重名自动改名。

安全：仅绑定回环地址；外部只能通过星尘之网 assist 子模块的加密 P2P 流（会话 sid + 一次性 token 校验）访问。
"""
import argparse
import hashlib
import hmac
import io
import json
import os
import socket
import struct
import platform
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import urllib.error
import ssl
from fractions import Fraction
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SYS = platform.system()
LOCK = threading.Lock()
XFER_DIR = os.environ.get("STARDUST_ASSIST_DIR") or os.path.join(os.path.expanduser("~"), "Downloads", "StardustAssist")
# 文件大小默认上限：当前磁盘空闲空间的 2/3；可用 STARDUST_ASSIST_MAX_BYTES 或 STARDUST_ASSIST_DISK_PERCENT 修改。
XFER_DISK_PERCENT = int(os.environ.get("STARDUST_ASSIST_DISK_PERCENT", "66") or "66")
CHUNK_SIZE = 1024 * 1024
UPLOAD_TTL = 2 * 3600


def find_ffmpeg():
    p = shutil.which("ffmpeg")
    if p:
        return p
    for c in ("/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg",
              os.path.expanduser("~/anaconda3/bin/ffmpeg"), os.path.expanduser("~/miniconda3/bin/ffmpeg")):
        if os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    return None


def max_xfer_bytes():
    env = os.environ.get("STARDUST_ASSIST_MAX_BYTES", "").strip()
    if env:
        try:
            v = int(env)
            if v > 0:
                return v
        except Exception:
            pass
    try:
        free = shutil.disk_usage(xfer_dir()).free
        pct = max(1, min(100, XFER_DISK_PERCENT))
        return max(1, free * pct // 100)
    except Exception:
        return 8 * 1024 * 1024 * 1024


def free_bytes():
    try:
        return shutil.disk_usage(xfer_dir()).free
    except Exception:
        return 0


def xfer_dir():
    os.makedirs(XFER_DIR, exist_ok=True)
    return XFER_DIR


def safe_xfer_name(name):
    raw = str(name or "").replace("\\", "/").split("/")[-1].strip()
    if not raw or raw in (".", "..") or "\x00" in raw:
        return None
    if len(raw.encode("utf-8")) > 240:
        return None
    return raw


# 精度/帧率/码率可调：默认 8 FPS、原始分辨率、1200 kbps；可通过环境变量或 /config 调整。
CFG = {
    "max_width": int(os.environ.get("STARDUST_ASSIST_MAX_WIDTH", "0") or "0"),
    "fps": float(os.environ.get("STARDUST_ASSIST_FPS", "8") or "8"),
    "quality": int(os.environ.get("STARDUST_ASSIST_QUALITY", "0") or "0"),
    "bitrate": int(os.environ.get("STARDUST_ASSIST_BITRATE", "1200") or "1200"),
    "rtc_codec": os.environ.get("STARDUST_ASSIST_RTC_CODEC", "h264") or "h264",
}
CFG_LOCK = threading.Lock()


def cfg_get(k, default=None):
    with CFG_LOCK:
        return CFG.get(k, default)


def cfg_update(**kw):
    with CFG_LOCK:
        for k, v in kw.items():
            if v is not None:
                CFG[k] = v
        return dict(CFG)

# ---------------------------------------------------------------------------
# 手机远程访问（移动端配对码 + 会话 Cookie + 独立压缩码流）
# ---------------------------------------------------------------------------
MOBILE_CODE = ""
# 权限模式：True 时手机只能看画面，不能注入鼠标键盘、改剪贴板或上传/下载文件。
MOBILE_VIEW_ONLY = False
# 公网配对中继模式：由本机助手主动连接 demo 的中继服务，手机无需能直连家里电脑。
RELAY_INTERNAL_TOKEN = secrets.token_hex(24)
LOCAL_NO_PROXY = urllib.request.build_opener(urllib.request.ProxyHandler({}))
# Rust 原生媒体引擎（抓屏/JPEG 编码/输入注入）：由主程序插件启动并通过 --native-url 注入。
NATIVE_URL = ""
NATIVE_TOKEN = ""
_NATIVE_CFG_SENT = None
_NATIVE_CFG_LOCK = threading.Lock()


def native_enabled():
    return bool(NATIVE_URL)


def _native_request(path, method="GET", obj=None, timeout=6.0):
    data = None
    headers = {"X-Stardust-Native": NATIVE_TOKEN}
    if obj is not None:
        data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(NATIVE_URL.rstrip("/") + path, data=data, headers=headers, method=method)
    try:
        with LOCAL_NO_PROXY.open(req, timeout=timeout) as r:
            raw = r.read()
            try:
                return r.status, json.loads(raw.decode("utf-8"))
            except Exception:
                return r.status, {"ok": r.status == 200, "raw": raw[:200]}
    except urllib.error.HTTPError as e:
        raw = e.read(4096) if hasattr(e, "read") else b""
        try:
            return e.code, json.loads(raw.decode("utf-8"))
        except Exception:
            return e.code, {"ok": False, "error": "HTTP %s" % e.code}
    except Exception as e:
        return 0, {"ok": False, "error": str(e)[:160]}


_NATIVE_H264_CACHE = {"at": 0.0, "info": None}
_NATIVE_H264_LOCK = threading.Lock()


def native_video_config(fps=None, max_width=None, bitrate_kbps=None):
    """更新 Rust 原生引擎的编码参数（帧率/最大宽度/码率）。"""
    if not NATIVE_URL:
        return False
    payload = {}
    try:
        if fps is not None:
            payload["fps"] = int(max(1, min(60, int(round(float(fps))))))
        if max_width is not None:
            payload["max_width"] = int(max(0, min(3840, int(max_width))))
        if bitrate_kbps is not None:
            payload["bitrate_kbps"] = int(max(200, min(60000, int(bitrate_kbps))))
    except Exception:
        return False
    st, _ = _native_request("/config", "POST", payload, timeout=2.0)
    return st == 200


def native_h264_info(force=False, fps=None, max_width=None):
    """查询原生 H.264 编码器状态；首次会触发 VideoToolbox 会话创建。"""
    if not NATIVE_URL:
        return {"ok": True, "native": False, "ready": False, "codec": "avc1.42E01E"}
    with _NATIVE_H264_LOCK:
        now = time.time()
        if not force and _NATIVE_H264_CACHE["info"] and now - _NATIVE_H264_CACHE["at"] < 2.0:
            return _NATIVE_H264_CACHE["info"]
        # 始终把当前助手画质配置同步给原生编码器，避免只改 /config 后原生仍用旧分辨率/帧率
        try:
            use_fps = fps if fps is not None else float(cfg_get("fps", 8) or 8)
            use_mw = max_width if max_width is not None else int(cfg_get("max_width", 0) or 0)
            bitrate = max(800, int(cfg_get("bitrate", 1200) or 1200))
            native_video_config(fps=use_fps, max_width=use_mw, bitrate_kbps=bitrate)
        except Exception:
            pass
        st, j = _native_request("/h264/info", "GET", None, timeout=3.0)
        if st != 200 or not isinstance(j, dict):
            j = {"ok": False, "native": False, "ready": False, "codec": "avc1.42E01E", "error": "native h264 unavailable"}
        _NATIVE_H264_CACHE["at"] = time.time()
        _NATIVE_H264_CACHE["info"] = j
        return j


def native_h264_ready(fps=None, max_width=None):
    j = native_h264_info(force=True, fps=fps, max_width=max_width)
    return bool(j.get("ready"))


def _proxy_native_h264(handler, max_w, fps):
    """把 Rust 原生 VideoToolbox fMP4 流转发给浏览器；失败返回 False 由 ffmpeg 回退。"""
    if not NATIVE_URL:
        return False
    try:
        native_video_config(fps=fps, max_width=max_w, bitrate_kbps=max(800, int(cfg_get("bitrate", 1200) or 1200)))
        url = NATIVE_URL.rstrip("/") + "/h264?fps=%d" % int(max(1, min(60, fps)))
        req = urllib.request.Request(url, headers={"X-Stardust-Native": NATIVE_TOKEN})
        # 先拿到响应头再向浏览器发 200，避免原生引擎未就绪时误发成功状态
        r = LOCAL_NO_PROXY.open(req, timeout=12.0)
        if r.status != 200:
            try:
                r.read(512)
                r.close()
            except Exception:
                pass
            return False
        handler.send_response(200)
        handler.send_header("Content-Type", r.headers.get("Content-Type", "video/mp4"))
        handler.send_header("Cache-Control", "no-store")
        handler.send_header("Connection", "close")
        codec = r.headers.get("X-Stardust-Codec", "")
        enc = r.headers.get("X-Stardust-Encoder", "")
        if codec:
            handler.send_header("X-Stardust-Codec", codec)
        if enc:
            handler.send_header("X-Stardust-Encoder", enc)
        handler.end_headers()
        try:
            while True:
                chunk = r.read(65536)
                if not chunk:
                    break
                handler.wfile.write(chunk)
                handler.wfile.flush()
        except Exception:
            pass
        finally:
            try:
                r.close()
            except Exception:
                pass
        return True
    except Exception as e:
        try:
            sys.stderr.write("[assist h264] native proxy fallback: %r\n" % (e,))
        except Exception:
            pass
        return False


def native_input(event):
    """把输入事件交给 Rust 原生引擎；返回 (ok, err)。"""
    if not NATIVE_URL:
        return None
    st, j = _native_request("/input", "POST", event, timeout=4.0)
    if st == 200:
        return bool(j.get("ok")), str(j.get("error") or "")
    return False, str(j.get("error") or ("原生输入服务不可用（HTTP %s）" % st))


def _sync_native_config():
    global _NATIVE_CFG_SENT
    if not NATIVE_URL:
        return
    try:
        fps = int(max(1, min(30, int(round(float(cfg_get("fps", 8) or 8))))))
    except Exception:
        fps = 8
    mw = int(cfg_get("max_width", 0) or 0)
    try:
        q = int(cfg_get("quality", 0) or 0)
    except Exception:
        q = 0
    q = max(2, min(20, q if q > 0 else 6))
    # 把 ffmpeg qscale(2..20) 映射为 JPEG 质量百分比；原生默认抓屏档位更清晰，后续缩放/重编码由客户端参数决定
    quality = int(max(35, min(95, 100 - q * 4)))
    key = (fps, mw, quality)
    with _NATIVE_CFG_LOCK:
        if key == _NATIVE_CFG_SENT:
            return
        _NATIVE_CFG_SENT = key
    try:
        bitrate = int(cfg_get("bitrate", 1200) or 1200)
    except Exception:
        bitrate = 1200
    _native_request("/config", "POST", {"fps": max(fps, 15), "max_width": mw, "quality": quality, "bitrate_kbps": max(800, bitrate)}, timeout=3.0)
AUTH_TOKENS = set()
AUTH_FAILS = {}
AUTH_LOCK = threading.Lock()
MOBILE_COOKIE = "sdm"


def set_mobile_code(code):
    global MOBILE_CODE
    MOBILE_CODE = str(code or "").strip()
    if MOBILE_CODE:
        AUTH_TOKENS.clear()
        AUTH_FAILS.clear()


def check_mobile_code(code):
    if not MOBILE_CODE:
        return False
    try:
        return hmac.compare_digest(str(code or ""), MOBILE_CODE)
    except Exception:
        return False


def new_auth_token():
    t = secrets.token_hex(24)
    with AUTH_LOCK:
        if len(AUTH_TOKENS) > 128:
            AUTH_TOKENS.clear()
        AUTH_TOKENS.add(t)
    return t


def token_valid(tok):
    if not tok:
        return False
    with AUTH_LOCK:
        return tok in AUTH_TOKENS


def cookie_token(handler):
    raw = handler.headers.get("Cookie", "") or ""
    for part in raw.split(";"):
        if "=" in part:
            k, v = part.split("=", 1)
            if k.strip() == MOBILE_COOKIE:
                return v.strip()
    return ""


def _client_ip(handler):
    return handler.client_address[0] if getattr(handler, "client_address", None) else "?"


def auth_locked(ip):
    now = time.time()
    with AUTH_LOCK:
        rec = AUTH_FAILS.get(ip)
        if rec and rec[1] > now and rec[0] >= 5:
            return int(rec[1] - now)
    return 0


def note_auth_fail(ip):
    now = time.time()
    with AUTH_LOCK:
        cnt = AUTH_FAILS.get(ip, (0, 0))[0] if (AUTH_FAILS.get(ip) and AUTH_FAILS[ip][1] > now) else 0
        cnt += 1
        AUTH_FAILS[ip] = (cnt, now + 60 if cnt >= 5 else now + 60)


def auth_request_ok(handler, path, qs):
    """配对码开启时校验：本机中继内部令牌 / Cookie 会话 token / 一次性的 ?code=。"""
    if path in ("/m", "/m/auth", "/health"):
        return True
    internal = handler.headers.get("X-Stardust-Internal", "") or ""
    if internal and hmac.compare_digest(internal, RELAY_INTERNAL_TOKEN):
        return True
    if not MOBILE_CODE:
        return True
    if token_valid(cookie_token(handler)):
        return True
    code = qs.get("code", "")
    return bool(code) and check_mobile_code(code)


# ---------------------------------------------------------------------------
# 共享抓屏管线：所有画面出口（MJPEG / H.264 fMP4 / WebRTC）共用最新一帧
# ---------------------------------------------------------------------------
def _split_jpeg(buf):
    """从字节流中切出完整 JPEG 帧。返回 (frames, 剩余字节)。"""
    frames = []
    i = 0
    n = len(buf)
    while True:
        s = buf.find(b"\xff\xd8", i)
        if s < 0:
            # 未找到帧头：保留末尾 1 字节防止 SOI 被截断
            rest = buf[-1:] if n else b""
            return frames, rest
        e = buf.find(b"\xff\xd9", s + 2)
        if e < 0:
            return frames, buf[s:]
        frames.append(buf[s:e + 2])
        i = e + 2
        if i >= n:
            return frames, b""


def _avf_screen_index(ff):
    try:
        p = subprocess.run([ff, "-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""],
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=8)
        txt = p.stdout.decode("utf-8", "replace")
    except Exception:
        return None
    for line in txt.splitlines():
        if "Capture screen" in line:
            m = re.search(r"\[(\d+)\]", line)
            if m:
                return int(m.group(1))
    return None


class ScreenCapture:
    def __init__(self):
        self.cond = threading.Condition()
        self.jpeg = b""
        self.seq = 0
        self.ts = 0.0
        self.mode = "none"
        self._started = False
        self._stop = threading.Event()
        self._proc = None
        self._proc_lock = threading.Lock()

    def start(self):
        with self.cond:
            if self._started:
                return
            self._started = True
        threading.Thread(target=self._loop, name="assist-capture", daemon=True).start()

    def set_frame(self, data):
        if not data:
            return
        with self.cond:
            self.jpeg = data
            self.seq += 1
            self.ts = time.time()
            self.cond.notify_all()

    def latest(self, after_seq=-1, timeout=1.0, max_age=8.0):
        """等待并返回 (jpeg, seq)。after_seq 给定时等待新帧；超时返回当前帧或空。"""
        deadline = time.time() + timeout
        with self.cond:
            while True:
                fresh = bool(self.jpeg) and (time.time() - self.ts) <= max_age
                if fresh and self.seq > after_seq:
                    return self.jpeg, self.seq
                remain = deadline - time.time()
                if remain <= 0:
                    return (self.jpeg, self.seq) if fresh else (b"", 0)
                self.cond.wait(min(0.25, remain))

    def reconfigure(self):
        """画质/帧率变更后重启底层抓屏进程。"""
        global _NATIVE_CFG_SENT
        with _NATIVE_CFG_LOCK:
            _NATIVE_CFG_SENT = None
        with self._proc_lock:
            p = self._proc
        if p is not None:
            try:
                p.kill()
            except Exception:
                pass

    def _ffmpeg_input_args(self, ff):
        """输入参数。macOS avfoundation 屏幕设备只接受固定帧率（30/60），输出侧再用 fps 滤镜限速。"""
        fps = max(1, min(15, int(round(float(cfg_get("fps", 8) or 8)))))
        if SYS == "Darwin":
            idx = _avf_screen_index(ff)
            if idx is None:
                return None
            # 屏幕设备通常只支持 30fps（部分机型 60fps）；用 30 采集、输出侧 fps 滤镜节流
            return ["-f", "avfoundation", "-capture_cursor", "1", "-framerate", "30", "-i", "%d:none" % idx]
        if SYS == "Linux":
            disp = os.environ.get("DISPLAY", ":0")
            return ["-f", "x11grab", "-framerate", str(fps), "-i", disp]
        if SYS == "Windows":
            return ["-f", "gdigrab", "-framerate", str(fps), "-i", "desktop"]
        return None

    def _ffmpeg_capture(self, ff):
        args = self._ffmpeg_input_args(ff)
        if args is None:
            return False
        q = int(cfg_get("quality", 0) or 0)
        q = max(2, min(20, q if q > 0 else 6))
        cmd = [ff, "-hide_banner", "-loglevel", "error"] + args
        mw = int(cfg_get("max_width", 0) or 0)
        out_fps = max(1, min(15, int(round(float(cfg_get("fps", 8) or 8)))))
        vf = ["fps=%d" % out_fps]
        if mw > 0:
            vf.append("scale='min(%d,iw)':-2" % mw)
        cmd += ["-vf", ",".join(vf)]
        cmd += ["-c:v", "mjpeg", "-q:v", str(q), "-f", "image2pipe", "-"]
        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
        except Exception:
            return False
        with self._proc_lock:
            self._proc = proc
        self.mode = "ffmpeg-" + SYS.lower()
        buf = b""
        got = False
        first = threading.Event()

        def _watchdog():
            # 4 秒内没有出帧（如系统屏幕录制权限未授予）则放弃 ffmpeg，回退逐帧抓屏
            if not first.wait(4.0):
                try:
                    proc.kill()
                except Exception:
                    pass

        threading.Thread(target=_watchdog, name="assist-capture-wd", daemon=True).start()
        try:
            while not self._stop.is_set():
                chunk = proc.stdout.read(65536)
                if not chunk:
                    break
                buf += chunk
                frames, buf = _split_jpeg(buf)
                for fr in frames:
                    if not first.is_set():
                        first.set()
                    got = True
                    self.set_frame(fr)
        except Exception as e:
            try:
                sys.stderr.write("[assist capture] %r\n" % (e,))
            except Exception:
                pass
        finally:
            with self._proc_lock:
                if self._proc is proc:
                    self._proc = None
            try:
                proc.kill()
            except Exception:
                pass
            try:
                proc.wait(timeout=2)
            except Exception:
                pass
        return got

    def _native_loop(self):
        """从 Rust 原生媒体引擎读取 MJPEG 流，喂给现有共享抓屏管线。"""
        got = False
        fails = 0
        while not self._stop.is_set():
            try:
                _sync_native_config()
                try:
                    fps = int(max(1, min(30, int(round(float(cfg_get("fps", 8) or 8))))))
                except Exception:
                    fps = 8
                url = NATIVE_URL.rstrip("/") + "/stream?fps=%d" % fps
                req = urllib.request.Request(url, headers={"X-Stardust-Native": NATIVE_TOKEN})
                with LOCAL_NO_PROXY.open(req, timeout=10.0) as r:
                    if r.status != 200:
                        raise RuntimeError("native stream HTTP %s" % r.status)
                    ctype = r.headers.get("Content-Type", "")
                    if "multipart" not in ctype:
                        raise RuntimeError("native stream returned %s" % ctype[:60])
                    self.mode = "rust-native"
                    fails = 0
                    buf = b""
                    while not self._stop.is_set():
                        chunk = r.read(65536)
                        if not chunk:
                            raise RuntimeError("native stream closed")
                        buf += chunk
                        if len(buf) > 4 * 1024 * 1024:
                            buf = buf[-1024 * 1024:]
                        frames, buf = _split_jpeg(buf)
                        for fr in frames:
                            got = True
                            fails = 0
                            self.set_frame(fr)
            except Exception as e:
                if self._stop.is_set():
                    break
                fails += 1
                self.mode = "rust-native-reconnect"
                try:
                    sys.stderr.write("[assist capture] rust-native stream error (%d): %s\n" % (fails, str(e)[:160]))
                    sys.stderr.flush()
                except Exception:
                    pass
                if fails >= 3 and not got:
                    return False
                self._stop.wait(min(1.5, 0.25 * fails))
        return got or self._stop.is_set()

    def _fallback_loop(self):
        self.mode = "screencapture" if SYS == "Darwin" else "fallback"
        fps = max(1.0, min(30.0, float(cfg_get("fps", 8) or 8)))
        while not self._stop.is_set():
            t0 = time.time()
            mw = int(cfg_get("max_width", 0) or 0)
            data, _, _ = grab_frame(mw)
            if data:
                self.set_frame(data)
            dt = 1.0 / fps - (time.time() - t0)
            if dt > 0:
                self._stop.wait(dt)
            else:
                time.sleep(0.05)

    def _loop(self):
        while not self._stop.is_set() and NATIVE_URL:
            if self._native_loop():
                if self._stop.is_set():
                    break
                time.sleep(0.1)
                continue
            if self._stop.is_set():
                break
            # 原生引擎连续失败且从未出帧：回退到 ffmpeg / 系统抓屏
            break
        ff = find_ffmpeg()
        while not self._stop.is_set():
            if ff:
                try:
                    if self._ffmpeg_capture(ff):
                        if self._stop.is_set():
                            break
                        time.sleep(0.1)
                        continue
                except Exception as e:
                    try:
                        sys.stderr.write("[assist capture] ffmpeg failed: %r\n" % (e,))
                    except Exception:
                        pass
                ff = None
            self._fallback_loop()
        self.mode = "stopped"


CAPTURE = ScreenCapture()


def grab_frame(max_width=0):
    """抓取一帧屏幕 JPEG（逐帧回退路径），返回 (bytes, w, h)。w/h 为 0 表示未知。"""
    if SYS == "Darwin":
        fd, path = tempfile.mkstemp(suffix=".jpg", prefix="star-assist-")
        os.close(fd)
        try:
            rc, _ = run(["screencapture", "-x", "-t", "jpg", path], timeout=5)
            if rc == 0 and os.path.exists(path):
                _shrink_mac(path, max_width)
                with open(path, "rb") as f:
                    data = f.read()
                if data:
                    return data, 0, 0
        finally:
            try:
                os.remove(path)
            except OSError:
                pass
        return b"", 0, 0
    if SYS == "Linux":
        if shutil.which("scrot"):
            fd, path = tempfile.mkstemp(suffix=".jpg", prefix="star-assist-")
            os.close(fd)
            try:
                rc, _ = run(["scrot", "-o", "-t", "60", "-e", "true", path], timeout=5)
                if rc == 0 and os.path.exists(path):
                    with open(path, "rb") as f:
                        return f.read(), 0, 0
            finally:
                try:
                    os.remove(path)
                except OSError:
                    pass
        if shutil.which("import"):
            rc, data = run(["import", "-window", "root", "-quality", "60", "jpg:-"], timeout=5)
            if rc == 0 and data:
                return data, 0, 0
        return b"", 0, 0
    if SYS == "Windows":
        ps = (
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing;"
            "$b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds;"
            "$bmp=New-Object System.Drawing.Bitmap $b.Width,$b.Height;"
            "$g=[System.Drawing.Graphics]::FromImage($bmp);"
            "$g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size);"
            "$ms=New-Object System.IO.MemoryStream;"
            "$bmp.Save($ms,[System.Drawing.Imaging.ImageFormat]::Jpeg);"
            "[Console]::OpenStandardOutput().Write($ms.ToArray(),0,$ms.Length)"
        )
        rc, data = run(["powershell", "-NoProfile", "-Command", ps], timeout=5)
        if rc == 0 and data:
            return data, 0, 0
        return b"", 0, 0
    return b"", 0, 0


def run(cmd, timeout=4, input_bytes=None):
    try:
        p = subprocess.run(cmd, input=input_bytes, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=timeout)
        return p.returncode, p.stdout
    except Exception:
        return -1, b""


def _shrink_mac(path, max_width):
    """可选降采样/灰度化（仅 macOS 自带 sips）：max_width>0 时限制最大宽度，quality>0 时调 JPEG 质量。"""
    if SYS != "Darwin" or not shutil.which("sips"):
        return
    args = ["sips"]
    if max_width > 0:
        args += ["-Z", str(int(max_width))]
    q = int(cfg_get("quality", 0) or 0)
    if q > 0:
        args += ["-s", "formatOptions", str(max(10, min(100, q)))]
    if len(args) > 1:
        args += [path]
        run(args, timeout=4)


def screen_size():
    """返回主屏像素尺寸 (w, h)。"""
    if SYS == "Darwin":
        rc, out = run(["osascript", "-e", 'tell application "Finder" to get bounds of window of desktop'], timeout=3)
        try:
            parts = [int(float(x.strip())) for x in out.decode(errors="ignore").split(",")]
            if len(parts) == 4:
                return parts[2], parts[3]
        except Exception:
            pass
    if SYS == "Linux":
        rc, out = run(["xdotool", "getdisplay", "--screen", "0", "--pixels"], timeout=2)
        try:
            s = out.decode().strip().split("x")
            if len(s) == 2:
                return int(s[0]), int(s[1])
        except Exception:
            pass
    if SYS == "Windows":
        ps = "Add-Type -AssemblyName System.Windows.Forms;$b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds;\"$($b.Width),$($b.Height)\""
        rc, out = run(["powershell", "-NoProfile", "-Command", ps], timeout=3)
        try:
            s = out.decode().strip().split(",")
            if len(s) == 2:
                return int(s[0]), int(s[1])
        except Exception:
            pass
    return 1920, 1080


SCREEN = {"w": 0, "h": 0}


def dims():
    if not SCREEN["w"] or not SCREEN["h"]:
        w, h = screen_size()
        SCREEN["w"], SCREEN["h"] = w or 1920, h or 1080
    return SCREEN["w"], SCREEN["h"]


def inject_mouse(x, y, button=0, count=1):
    native = native_input({"type": "click", "x": float(x), "y": float(y), "button": int(button), "count": int(count)})
    if native is not None:
        return native
    px, py = int(x * dims()[0]), int(y * dims()[1])
    if SYS == "Darwin":
        if shutil.which("cliclick"):
            act = "rc" if button == 2 else ("dc" if count >= 2 else "c")
            run(["cliclick", f"{act}:{px},{py}"], timeout=3)
            return True, ""
        # AppleScript System Events（需要辅助功能权限）
        script = (
            'tell application "System Events" to click at {%d, %d}' % (px, py)
            if button != 2 else
            'tell application "System Events" to click at {%d, %d} with right button' % (px, py)
        )
        rc, _ = run(["osascript", "-e", script], timeout=4)
        return rc == 0, ("" if rc == 0 else "osascript 注入失败（请为终端/星尘之网开启 辅助功能 权限，或安装 cliclick）")
    if SYS == "Linux":
        if shutil.which("xdotool"):
            btn = "3" if button == 2 else "1"
            run(["xdotool", "mousemove", str(px), str(py)], timeout=2)
            cmd = ["xdotool", "click"]
            if count >= 2:
                cmd.append("--repeat")
                cmd.append("2")
                cmd.append("--delay")
                cmd.append("80")
            cmd.append(btn)
            rc, _ = run(cmd, timeout=3)
            return rc == 0, ("" if rc == 0 else "xdotool 注入失败")
        return False, "未安装 xdotool，无法注入输入"
    if SYS == "Windows":
        ps = (
            "Add-Type -Namespace W -Name U -MemberDefinition '"
            "[DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int x,int y);"
            "[DllImport(\"user32.dll\")] public static extern void mouse_event(uint f,uint dx,uint dy,uint d,UIntPtr e);';"
            "[W.U]::SetCursorPos(%d,%d)|Out-Null;"
            "$f=%d; for($i=0;$i -lt %d;$i++){ [W.U]::mouse_event($f,0,0,0,[UIntPtr]::Zero); Start-Sleep -Milliseconds 60 }"
        )
        flags = 8 if button == 2 else (2 if button == 1 else 6)
        rc, _ = run(["powershell", "-NoProfile", "-Command", ps % (px, py, flags, max(1, count))], timeout=4)
        return rc == 0, ("" if rc == 0 else "PowerShell 输入注入失败")
    return False, "不支持的平台"


def inject_move(x, y):
    if native_input({"type": "move", "x": float(x), "y": float(y)}) is not None:
        return
    px, py = int(x * dims()[0]), int(y * dims()[1])
    if SYS == "Darwin" and shutil.which("cliclick"):
        run(["cliclick", f"m:{px},{py}"], timeout=2)
    elif SYS == "Linux" and shutil.which("xdotool"):
        run(["xdotool", "mousemove", str(px), str(py)], timeout=2)
    elif SYS == "Windows":
        ps = "Add-Type -Namespace W -Name U -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int x,int y);';[W.U]::SetCursorPos(%d,%d)|Out-Null" % (px, py)
        run(["powershell", "-NoProfile", "-Command", ps], timeout=2)


_KEY_ALIASES = {
    "return": "enter", "escape": "esc", "backspace": "delete", "del": "forwarddelete",
    "spacebar": "space", "arrowup": "up", "arrowdown": "down", "arrowleft": "left",
    "arrowright": "right", "pgup": "pageup", "pgdn": "pagedown", "ins": "insert",
}


def _parse_chord(spec):
    """把 'ctrl+shift+tab' / 'cmd+space' / 'enter' 解析为 (修饰键列表, 主键)。"""
    raw = str(spec or "").strip()
    if not raw:
        return [], ""
    mods, key = [], ""
    for part in (p.strip().lower() for p in raw.split("+") if p.strip()):
        if part in ("cmd", "command", "meta", "super", "win", "windows"):
            if "cmd" not in mods:
                mods.append("cmd")
        elif part in ("ctrl", "control"):
            if "ctrl" not in mods:
                mods.append("ctrl")
        elif part in ("alt", "option", "opt"):
            if "alt" not in mods:
                mods.append("alt")
        elif part == "shift":
            if "shift" not in mods:
                mods.append("shift")
        else:
            key = _KEY_ALIASES.get(part, part)
    return mods, key


def inject_key(key):
    """注入单个按键或组合键。返回 (ok, err)。"""
    native = native_input({"type": "key", "key": str(key)})
    if native is not None:
        return native
    mods, k = _parse_chord(key)
    if not k:
        return False, "空按键"
    if SYS == "Darwin":
        codes = {
            "enter": 36, "esc": 53, "tab": 48, "delete": 51, "forwarddelete": 117,
            "space": 49, "up": 126, "down": 125, "left": 123, "right": 124,
            "home": 115, "end": 119, "pageup": 116, "pagedown": 121,
            "f1": 122, "f2": 120, "f3": 99, "f4": 118, "f5": 96, "f6": 97,
            "f7": 98, "f8": 100, "f9": 101, "f10": 109, "f11": 103, "f12": 111,
        }
        using = ""
        if mods:
            names = {"cmd": "command", "ctrl": "control", "alt": "option", "shift": "shift"}
            using = " using {" + ", ".join(names[m] + " down" for m in mods if m in names) + "}"
        if k in codes:
            script = f'tell application "System Events" to key code {codes[k]}{using}'
        elif len(k) == 1:
            safe = k.replace("\\", "\\\\").replace('"', '\\"')
            script = f'tell application "System Events" to keystroke "{safe}"{using}'
        else:
            return False, f"不支持的按键: {k}"
        rc, _ = run(["osascript", "-e", script], timeout=3)
        return rc == 0, ("" if rc == 0 else "按键注入失败（需要辅助功能权限）")
    if SYS == "Linux" and shutil.which("xdotool"):
        xmap = {
            "enter": "Return", "esc": "Escape", "tab": "Tab", "delete": "BackSpace",
            "forwarddelete": "Delete", "space": "space", "up": "Up", "down": "Down",
            "left": "Left", "right": "Right", "home": "Home", "end": "End",
            "pageup": "Prior", "pagedown": "Next",
        }
        keypart = xmap.get(k, k.upper() if k.startswith("f") and k[1:].isdigit() else k)
        xmods = {"cmd": "super", "ctrl": "ctrl", "alt": "alt", "shift": "shift"}
        combo = "+".join([xmods[m] for m in mods if m in xmods] + [keypart])
        rc, _ = run(["xdotool", "key", combo], timeout=2)
        return rc == 0, ("" if rc == 0 else "xdotool 按键注入失败")
    if SYS == "Windows":
        if "cmd" in mods:
            return False, "Windows 不支持 Cmd/Win 组合键，请改用 Ctrl"
        prefix = ("^" if "ctrl" in mods else "") + ("%" if "alt" in mods else "") + ("+" if "shift" in mods else "")
        wmap = {
            "enter": "{ENTER}", "esc": "{ESC}", "tab": "{TAB}", "delete": "{BACKSPACE}",
            "forwarddelete": "{DELETE}", "space": " ", "up": "{UP}", "down": "{DOWN}",
            "left": "{LEFT}", "right": "{RIGHT}", "home": "{HOME}", "end": "{END}",
            "pageup": "{PGUP}", "pagedown": "{PGDN}",
        }
        if k in wmap:
            body = wmap[k]
        elif len(k) == 1:
            body = ("{" + k + "}") if k in "+^%~(){}" else k
        elif k.startswith("f") and k[1:].isdigit():
            body = "{" + k.upper() + "}"
        else:
            return False, f"不支持的按键: {k}"
        send = (prefix + body).replace("'", "''")
        ps = "Add-Type -AssemblyName System.Windows.Forms;[System.Windows.Forms.SendKeys]::SendWait('%s')" % send
        rc, _ = run(["powershell", "-NoProfile", "-Command", ps], timeout=3)
        return rc == 0, ("" if rc == 0 else "PowerShell 按键注入失败")
    return False, "不支持的平台"

def inject_text(text):
    text = str(text or "")[:2000]
    if not text:
        return False, ""
    native = native_input({"type": "type", "text": text})
    if native is not None:
        return native
    if SYS == "Darwin":
        safe = text.replace("\\", "\\\\").replace('"', '\\"')
        # 中文等非 ASCII 通过剪贴板 + Cmd-V 注入更可靠
        rc, _ = run(["osascript", "-e", f'tell application "System Events" to keystroke "{safe}"'], timeout=4)
        if rc == 0:
            return True, ""
        try:
            subprocess.run(["pbcopy"], input=text.encode("utf-8"), timeout=2)
            run(["osascript", "-e", 'tell application "System Events" to keystroke "v" using command down'], timeout=3)
            return True, ""
        except Exception:
            return False, "键盘文字注入失败（需要辅助功能权限）"
    if SYS == "Linux" and shutil.which("xdotool"):
        rc, _ = run(["xdotool", "type", "--delay", "20", "--", text], timeout=10)
        return rc == 0, ("" if rc == 0 else "xdotool type 失败")
    if SYS == "Windows":
        safe = text.replace("'", "''").replace("\n", " ")
        ps = "Add-Type -AssemblyName System.Windows.Forms;[System.Windows.Forms.SendKeys]::SendWait('%s')" % safe
        rc, _ = run(["powershell", "-NoProfile", "-Command", ps], timeout=6)
        return rc == 0, ("" if rc == 0 else "SendKeys 失败")
    return False, "不支持的平台"


def get_clipboard():
    try:
        if SYS == "Darwin":
            rc, out = run(["pbpaste"], timeout=2)
            return (rc == 0), out.decode("utf-8", errors="replace")[:65536]
        if SYS == "Windows":
            rc, out = run(["powershell", "-NoProfile", "-Command", "Get-Clipboard -Raw"], timeout=3)
            return (rc == 0), out.decode("utf-8", errors="replace")[:65536]
        for cmd in (["wl-paste", "-n"], ["xclip", "-selection", "clipboard", "-o"], ["xsel", "--clipboard", "--output"]):
            if shutil.which(cmd[0]):
                rc, out = run(cmd, timeout=2)
                if rc == 0:
                    return True, out.decode("utf-8", errors="replace")[:65536]
        return False, "未找到可用的剪贴板读取工具（xclip/xsel/wl-paste）"
    except Exception as e:
        return False, str(e)


def set_clipboard(text):
    data = text[:65536].encode("utf-8", errors="replace")
    try:
        if SYS == "Darwin":
            rc, _ = run(["pbcopy"], timeout=2, input_bytes=data)
            return rc == 0, "" if rc == 0 else "pbcopy 失败"
        if SYS == "Windows":
            # 通过 stdin 传给 Set-Clipboard，避免命令行转义问题
            ps = "Set-Clipboard -Value ([Console]::In.ReadToEnd())"
            rc, _ = run(["powershell", "-NoProfile", "-Command", ps], timeout=3, input_bytes=data)
            return rc == 0, "" if rc == 0 else "Set-Clipboard 失败"
        for cmd in (["wl-copy"], ["xclip", "-selection", "clipboard", "-i"], ["xsel", "--clipboard", "--input"]):
            if shutil.which(cmd[0]):
                rc, _ = run(cmd, timeout=2, input_bytes=data)
                if rc == 0:
                    return True, ""
        return False, "未找到可用的剪贴板写入工具（xclip/xsel/wl-copy）"
    except Exception as e:
        return False, str(e)


# ---------------------------------------------------------------------------
# 文件传输：分片上传（断点续传 + SHA-256 校验）+ Range 下载
# ---------------------------------------------------------------------------
UPLOADS = {}
UPLOADS_LOCK = threading.Lock()


def _cleanup_uploads():
    now = time.time()
    with UPLOADS_LOCK:
        dead = [k for k, u in UPLOADS.items() if now - u["ts"] > UPLOAD_TTL]
        for k in dead:
            u = UPLOADS.pop(k)
            try:
                os.remove(u["tmp"])
            except OSError:
                pass


def _unique_dest(name):
    dest = os.path.join(xfer_dir(), name)
    if not os.path.exists(dest):
        return dest, name
    stem, ext = os.path.splitext(name)
    for i in range(1, 1000):
        cand = "%s (%d)%s" % (stem, i, ext)
        p = os.path.join(xfer_dir(), cand)
        if not os.path.exists(p):
            return p, cand
    return None, None


def file_init(name, size, sha256=""):
    safe = safe_xfer_name(name)
    if not safe:
        return None, "invalid file name"
    try:
        size = int(size)
    except Exception:
        return None, "bad size"
    if size < 0:
        return None, "bad size"
    limit = max_xfer_bytes()
    if size > limit:
        return None, "file too large (%d > limit %d bytes)" % (size, limit)
    _cleanup_uploads()
    with UPLOADS_LOCK:
        if len(UPLOADS) >= 16:
            return None, "too many concurrent uploads"
        uid = secrets.token_hex(12)
        tmp = os.path.join(xfer_dir(), ".upload-" + uid + ".part")
        with open(tmp, "wb"):
            pass
        UPLOADS[uid] = {
            "name": safe,
            "size": size,
            "tmp": tmp,
            "received": 0,
            "sha256": str(sha256 or "").strip().lower()[:64],
            "hasher": hashlib.sha256(),
            "ts": time.time(),
        }
    return {"upload_id": uid, "chunk_size": CHUNK_SIZE, "offset": 0}, None


def file_chunk(uid, offset, data):
    with UPLOADS_LOCK:
        u = UPLOADS.get(uid)
        if not u:
            return 404, {"ok": False, "error": "unknown upload_id"}
        if offset != u["received"]:
            return 409, {"ok": False, "error": "offset mismatch", "expected": u["received"]}
        if len(data) == 0:
            return 200, {"ok": True, "received": u["received"], "size": u["size"]}
        if u["received"] + len(data) > u["size"]:
            return 400, {"ok": False, "error": "chunk exceeds declared size"}
        with open(u["tmp"], "ab") as f:
            f.write(data)
        u["received"] += len(data)
        u["hasher"].update(data)
        u["ts"] = time.time()
        return 200, {"ok": True, "received": u["received"], "size": u["size"]}


def file_complete(uid):
    with UPLOADS_LOCK:
        u = UPLOADS.get(uid)
        if not u:
            return 404, {"ok": False, "error": "unknown upload_id"}
        if u["received"] != u["size"]:
            return 400, {"ok": False, "error": "incomplete", "received": u["received"], "size": u["size"]}
        digest = u["hasher"].hexdigest()
        if u["sha256"] and u["sha256"] != digest:
            try:
                os.remove(u["tmp"])
            except OSError:
                pass
            UPLOADS.pop(uid, None)
            return 400, {"ok": False, "error": "sha256 mismatch", "sha256": digest}
        dest, final = _unique_dest(u["name"])
        if not dest:
            return 500, {"ok": False, "error": "cannot allocate destination name"}
        try:
            os.replace(u["tmp"], dest)
        except Exception as e:
            return 500, {"ok": False, "error": str(e)}
        UPLOADS.pop(uid, None)
        return 200, {"ok": True, "name": final, "size": u["size"], "sha256": digest}


def file_cancel(uid):
    with UPLOADS_LOCK:
        u = UPLOADS.pop(uid, None)
    if not u:
        return 404, {"ok": False, "error": "unknown upload_id"}
    try:
        os.remove(u["tmp"])
    except OSError:
        pass
    return 200, {"ok": True}


def parse_range(header, total):
    """解析单段 Range: bytes=start-end / bytes=start- / bytes=-suffix。返回 (start, end) 或 None（非法/不可满足时返回 'bad'）。"""
    if not header:
        return None
    m = re.match(r"^\s*bytes=(\d*)-(\d*)\s*$", header)
    if not m:
        return "bad"
    a, b = m.group(1), m.group(2)
    if a == "" and b == "":
        return "bad"
    if a == "":
        n = int(b)
        if n <= 0:
            return "bad"
        start = max(0, total - n)
        end = total - 1
    else:
        start = int(a)
        end = int(b) if b != "" else total - 1
    if start > end or start >= total:
        return "bad"
    end = min(end, total - 1)
    return start, end


# ---------------------------------------------------------------------------
# H.264 fMP4 流（MSE 用）
# ---------------------------------------------------------------------------
def h264_stream(handler, max_w, fps):
    """H.264 fragmented MP4 输出：优先 Rust VideoToolbox 原生硬件编码，失败回退 ffmpeg/libx264。"""
    if _proxy_native_h264(handler, max_w, fps):
        return True
    ff = find_ffmpeg()
    if not ff:
        return False
    fps = max(1.0, min(30.0, float(fps)))
    handler.send_response(200)
    handler.send_header("Content-Type", "video/mp4")
    handler.send_header("Cache-Control", "no-store")
    handler.send_header("Connection", "close")
    handler.end_headers()
    bitrate = max(200, min(12000, int(cfg_get("bitrate", 1200) or 1200)))
    cmd = [ff, "-hide_banner", "-loglevel", "error", "-f", "image2pipe", "-vcodec", "mjpeg", "-framerate", str(fps),
           "-fflags", "nobuffer", "-flags", "low_delay", "-i", "-"]
    if max_w and max_w > 0:
        cmd += ["-vf", "scale='min(%d,iw)':-2" % int(max_w)]
    cmd += ["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "baseline", "-level", "3.1",
            "-pix_fmt", "yuv420p", "-g", str(max(1, int(fps * 2))), "-b:v", "%dk" % bitrate,
            "-movflags", "frag_keyframe+empty_moov+default_base_moof", "-frag_duration", "200000",
            "-flush_packets", "1", "-f", "mp4", "pipe:1"]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    stop = threading.Event()
    CAPTURE.start()

    def feeder():
        last = -1
        try:
            while not stop.is_set():
                t0 = time.time()
                data, seq = CAPTURE.latest(after_seq=last, timeout=max(0.3, 1.0 / fps))
                if data and seq != last:
                    last = seq
                    proc.stdin.write(data)
                    proc.stdin.flush()
                dt = 1.0 / fps - (time.time() - t0)
                if dt > 0:
                    stop.wait(dt)
        except Exception as e:
            try:
                sys.stderr.write("[assist h264 feeder] %r\n" % (e,))
            except Exception:
                pass
        finally:
            try:
                proc.stdin.close()
            except Exception:
                pass

    threading.Thread(target=feeder, daemon=True).start()
    try:
        while True:
            chunk = os.read(proc.stdout.fileno(), 65536)
            if not chunk:
                break
            handler.wfile.write(chunk)
            handler.wfile.flush()
    except Exception:
        pass
    finally:
        stop.set()
        try:
            proc.terminate()
        except Exception:
            pass
    return True



def scaled_mjpeg_stream(handler, max_w, quality, fps):
    """手机端专用：把共享抓屏最新帧按目标宽度和 JPEG 质量重新编码为 MJPEG。
    默认参数（max_w=480, q=9, fps=6）相比原画可减少约 80% 流量，且每连接独立，不影响桌面端。"""
    ff = find_ffmpeg()
    if not ff:
        return False
    max_w = max(160, min(1280, int(max_w or 480)))
    quality = max(2, min(31, int(quality or 9)))
    fps = max(1.0, min(30.0, float(fps or 6)))
    handler.send_response(200)
    handler.send_header("Content-Type", "multipart/x-mixed-replace; boundary=stardustframe")
    handler.send_header("Cache-Control", "no-store")
    handler.send_header("Connection", "close")
    handler.send_header("X-Accel-Buffering", "no")
    handler.end_headers()
    cmd = [ff, "-hide_banner", "-loglevel", "error", "-f", "image2pipe", "-vcodec", "mjpeg",
           "-framerate", str(int(round(fps))), "-i", "-",
           "-vf", "scale='min(%d,iw)':-2" % max_w, "-c:v", "mjpeg", "-q:v", str(quality),
           "-f", "image2pipe", "pipe:1"]
    try:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except Exception:
        return False
    stop = threading.Event()
    CAPTURE.start()

    def feeder():
        last = -1
        last_sent = 0.0
        try:
            while not stop.is_set():
                data, seq = CAPTURE.latest(after_seq=last, timeout=max(0.25, 1.0 / fps))
                if data and seq != last:
                    last = seq
                    now = time.time()
                    if now - last_sent >= 1.0 / fps:
                        last_sent = now
                        proc.stdin.write(data)
                        proc.stdin.flush()
        except Exception:
            pass
        finally:
            try:
                proc.stdin.close()
            except Exception:
                pass

    threading.Thread(target=feeder, daemon=True).start()
    rest = b""
    try:
        while not stop.is_set():
            chunk = os.read(proc.stdout.fileno(), 65536)
            if not chunk:
                break
            frames, rest = _split_jpeg(rest + chunk)
            for fr in frames:
                handler.wfile.write(b"--stardustframe\r\nContent-Type: image/jpeg\r\nContent-Length: " + str(len(fr)).encode() + b"\r\n\r\n")
                handler.wfile.write(fr)
                handler.wfile.write(b"\r\n")
            handler.wfile.flush()
    except Exception:
        pass
    finally:
        stop.set()
        try:
            proc.terminate()
        except Exception:
            pass
    return True


# ---------------------------------------------------------------------------
# WebRTC：信令（Offer/Answer + Trickle ICE）与真实视频轨道（aiortc）
# ---------------------------------------------------------------------------
try:
    import asyncio as _asyncio
    from aiortc import (RTCPeerConnection as _RTCPeerConnection, RTCSessionDescription as _RTCSessionDescription,
                        RTCIceCandidate as _RTCIceCandidate, VideoStreamTrack as _VideoStreamTrack,
                        RTCConfiguration as _RTCConfiguration, RTCIceServer as _RTCIceServer)
    import av as _av
    HAS_WEBRTC = True
    _RTC_IMPORT_ERR = ""
except Exception as _rtc_err:  # aiortc 是可选的：未安装时退化为仅信令/ICE 交换
    HAS_WEBRTC = False
    _RTC_IMPORT_ERR = repr(_rtc_err)


def ice_server_urls():
    raw = os.environ.get("STARDUST_ASSIST_ICE_SERVERS", "stun:stun.cloudflare.com:3478,stun:stun.l.google.com:19302")
    return [u.strip() for u in raw.split(",") if u.strip()]


def ice_servers_browser():
    urls = ice_server_urls()
    if not urls:
        return []
    user = os.environ.get("STARDUST_ASSIST_TURN_USER", "")
    pwd = os.environ.get("STARDUST_ASSIST_TURN_PASS", "")
    out = {"urls": urls}
    if user:
        out["username"] = user
    if pwd:
        out["credential"] = pwd
    return [out]


def ice_servers_cfg():
    """ICE 服务器来自环境变量 STARDUST_ASSIST_ICE_SERVERS（逗号分隔的 stun:/turn: URL）；
    TURN 凭据来自 STARDUST_ASSIST_TURN_USER / STARDUST_ASSIST_TURN_PASS。"""
    urls = ice_server_urls()
    out = []
    if urls and HAS_WEBRTC:
        user = os.environ.get("STARDUST_ASSIST_TURN_USER", "")
        pwd = os.environ.get("STARDUST_ASSIST_TURN_PASS", "")
        try:
            out.append(_RTCIceServer(urls=urls, username=user or None, credential=pwd or None))
        except Exception:
            out.append(_RTCIceServer(urls=urls))
    return out


NATIVE_RTC_SIDS = set()


def ice_servers_json():
    urls = ice_server_urls()
    if not urls:
        return []
    return [{
        "urls": urls,
        "username": os.environ.get("STARDUST_ASSIST_TURN_USER", ""),
        "credential": os.environ.get("STARDUST_ASSIST_TURN_PASS", ""),
    }]


if HAS_WEBRTC:
    class ScreenTrack(_VideoStreamTrack):
        """把共享抓屏管线的最新帧作为 WebRTC 视频轨道：JPEG -> av.VideoFrame -> 浏览器 <video>。"""
        kind = "video"

        def __init__(self, max_width=None, fps=None):
            super().__init__()
            self._stopped = threading.Event()
            self._max_w = int(max_width if max_width is not None else (cfg_get("max_width", 0) or 0))
            self._fps = max(1.0, min(30.0, float(fps if fps is not None else (cfg_get("fps", 8) or 8))))
            self._last = -1
            CAPTURE.start()

        async def recv(self):
            while True:
                if self._stopped.is_set():
                    raise Exception("track stopped")
                t0 = time.time()
                data, seq = CAPTURE.latest(after_seq=self._last, timeout=max(0.05, 1.0 / max(self._fps, 1.0)), max_age=5.0)
                if not data or seq == self._last:
                    await _asyncio.sleep(0.02)
                    continue
                self._last = seq
                try:
                    with _av.open(io.BytesIO(data)) as container:
                        frame = next(container.decode(video=0))
                        frame = frame.reformat(format="yuv420p")
                except Exception:
                    await _asyncio.sleep(0.05)
                    continue
                delay = 1.0 / self._fps - (time.time() - t0)
                if delay > 0:
                    await _asyncio.sleep(delay)
                return frame

        def stop(self):
            self._stopped.set()


    class NativeScreenTrack(_VideoStreamTrack):
        """Rust VideoToolbox 预编码 H.264 轨道：直接把 Annex-B NAL 作为 av.Packet 交给 aiortc 的
        H264 打包器（RTP FU-A），不再做 JPEG 解码 + libx264 重编码。"""
        kind = "video"

        def __init__(self, max_width=None, fps=None):
            super().__init__()
            self._stopped = threading.Event()
            self._max_w = int(max_width if max_width is not None else (cfg_get("max_width", 0) or 0))
            self._fps = max(1.0, min(60.0, float(fps if fps is not None else (cfg_get("fps", 8) or 8))))
            self._resp = None
            self._opened = False
            self._first_pts = None

        def open(self):
            if self._opened:
                return
            if not NATIVE_URL:
                raise RuntimeError("native engine not configured")
            bitrate = max(800, int(cfg_get("bitrate", 1200) or 1200))
            native_video_config(fps=self._fps, max_width=self._max_w, bitrate_kbps=bitrate)
            url = NATIVE_URL.rstrip("/") + "/h264/annexb"
            req = urllib.request.Request(url, headers={"X-Stardust-Native": NATIVE_TOKEN})
            r = LOCAL_NO_PROXY.open(req, timeout=8.0)
            ctype = r.headers.get("Content-Type", "")
            if r.status != 200 or "annexb" not in ctype:
                try:
                    r.read(512)
                    r.close()
                except Exception:
                    pass
                raise RuntimeError("native h264 stream unavailable (HTTP %s)" % r.status)
            self._resp = r
            self._opened = True

        def _read_exact(self, n):
            buf = b""
            while len(buf) < n:
                chunk = self._resp.read(n - len(buf))
                if not chunk:
                    raise EOFError("native h264 stream closed")
                buf += chunk
            return buf

        def _read_packet(self):
            hdr = self._read_exact(13)
            flags, length, pts_ms = struct.unpack(">BIq", hdr)
            if length <= 0 or length > 32 * 1024 * 1024:
                raise RuntimeError("bad native h264 frame length: %d" % length)
            data = self._read_exact(length)
            pkt = _av.Packet(data)
            ts = int(pts_ms * 90)
            if self._first_pts is None:
                self._first_pts = ts
            pkt.pts = max(0, ts - self._first_pts)
            pkt.dts = pkt.pts
            pkt.time_base = Fraction(1, 90000)
            return pkt

        async def recv(self):
            if not self._opened:
                await _asyncio.get_running_loop().run_in_executor(None, self.open)
            while True:
                if self._stopped.is_set():
                    raise Exception("track stopped")
                try:
                    pkt = await _asyncio.get_running_loop().run_in_executor(None, self._read_packet)
                except Exception as e:
                    if self._stopped.is_set():
                        raise Exception("track stopped")
                    raise
                if pkt is not None:
                    return pkt

        def stop(self):
            self._stopped.set()
            r = self._resp
            self._resp = None
            if r is not None:
                try:
                    r.close()
                except Exception:
                    pass


class RtcSessions:
    """管理 WebRTC PeerConnection：每个 sid 一个 PC；信令由 HTTP 端点收发，ICE 走 Trickle。"""

    def __init__(self):
        self.loop = _asyncio.new_event_loop()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        self.lock = threading.Lock()
        self.sessions = {}

    def _run(self):
        _asyncio.set_event_loop(self.loop)
        self.loop.run_forever()

    def submit(self, coro, timeout=20):
        fut = _asyncio.run_coroutine_threadsafe(coro, self.loop)
        return fut.result(timeout=timeout)

    @staticmethod
    def _apply_codec_preference(pc, codec):
        """在 createAnswer 前设置视频编解码偏好：默认 H264（constrained baseline 42001f 优先）。"""
        codec = (codec or "h264").lower()
        if codec not in ("h264", "vp8", "auto"):
            codec = "h264"
        try:
            from aiortc.codecs import get_capabilities
            caps = get_capabilities("video").codecs
            h264 = [c for c in caps if c.mimeType == "video/H264"]
            vp8 = [c for c in caps if c.mimeType == "video/VP8"]
            rtx = [c for c in caps if c.mimeType == "video/rtx"]
            if codec == "vp8":
                prefs = vp8 + h264 + rtx
            else:
                prefs = h264 + vp8 + rtx
            for tr in pc.getTransceivers():
                try:
                    if tr.kind == "video":
                        tr.setCodecPreferences(prefs)
                except Exception:
                    pass
        except Exception as e:
            sys.stderr.write("[assist rtc] codec preference failed: %r\n" % (e,))

    async def _offer(self, sid, sdp, typ, codec=None, max_width=None, fps=None):
        old = self.sessions.get(sid)
        if old is not None:
            await old.close()
        pc = _RTCPeerConnection(configuration=_RTCConfiguration(iceServers=ice_servers_cfg()))
        self.sessions[sid] = pc
        candidates = []
        pc.on("icecandidate", lambda c: candidates.append(c))

        def _on_state():
            st = pc.connectionState
            if st in ("failed", "closed"):
                sys.stderr.write("[assist rtc] %s state=%s\n" % (sid, st))

        pc.on("connectionstatechange", _on_state)
        track = None
        # 优先使用 Rust VideoToolbox 预编码 H.264 轨（硬件编码 + aiortc RTP 打包/DTLS-SRTP/ICE）
        if NATIVE_URL:
            nt = None
            try:
                info = await _asyncio.get_running_loop().run_in_executor(
                    None, lambda: native_h264_info(force=True, fps=fps, max_width=max_width))
                if info.get("ready"):
                    nt = NativeScreenTrack(max_width=max_width, fps=fps)
                    await _asyncio.get_running_loop().run_in_executor(None, nt.open)
                    track = nt
                    sys.stderr.write("[assist rtc] video track: rust-videotoolbox-h264 (%s, hw=%s)\n" % (info.get("codec"), info.get("hardware")))
            except Exception as e:
                sys.stderr.write("[assist rtc] native h264 track unavailable, fallback to jpeg track: %r\n" % (e,))
                try:
                    if nt is not None:
                        nt.stop()
                except Exception:
                    pass
                track = None
        if track is None:
            track = ScreenTrack(max_width=max_width, fps=fps)
            sys.stderr.write("[assist rtc] video track: python-jpeg-av\n")
        pc.addTrack(track)
        self._apply_codec_preference(pc, codec or cfg_get("rtc_codec", "h264"))
        await pc.setRemoteDescription(_RTCSessionDescription(sdp=sdp, type=typ or "offer"))
        ans = await pc.createAnswer()
        await pc.setLocalDescription(ans)
        # 等待 ICE 候选收集（最多 3 秒），把候选直接嵌进 Answer SDP；同时保留 Trickle 端点
        for _ in range(30):
            if pc.iceGatheringState == "complete":
                break
            await _asyncio.sleep(0.1)
        return sid, self.sessions[sid].localDescription.sdp

    def offer(self, sid, sdp, typ="offer", codec=None, max_width=None, fps=None):
        return self.submit(self._offer(sid, sdp, typ, codec, max_width, fps))

    async def _add_candidates(self, sid, cands):
        pc = self.sessions.get(sid)
        if pc is None:
            return 0
        n = 0
        for c in cands or []:
            try:
                await pc.addIceCandidate(_RTCIceCandidate(candidate=c["candidate"], sdpMid=c.get("sdpMid"), sdpMLineIndex=c.get("sdpMLineIndex")))
                n += 1
            except Exception:
                pass
        return n

    def add_candidates(self, sid, cands):
        return self.submit(self._add_candidates(sid, cands))

    async def _close(self, sid):
        pc = self.sessions.pop(sid, None)
        if pc is not None:
            await pc.close()

    def close(self, sid):
        return self.submit(self._close(sid))


_rtc = RtcSessions() if HAS_WEBRTC else None


VIEWER_HTML = r"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>星尘之网 · 远程协助</title>
<style>
:root{color-scheme:dark}
body{margin:0;background:#0b0f1a;color:#e8ebf5;font:13px/1.4 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;height:100vh;display:flex;flex-direction:column}
header{display:flex;align-items:center;gap:10px;padding:8px 12px;background:#121829;border-bottom:1px solid #26304a;flex:none;flex-wrap:wrap}
header b{font-size:14px}.dot{width:8px;height:8px;border-radius:50%;background:#f5b942}.dot.ok{background:#3ddc97}
#stage{flex:1;min-height:0;display:grid;place-items:center;background:#05070d;overflow:hidden;position:relative;outline:none}
#stage:focus{box-shadow:inset 0 0 0 2px #4a3fd6}
#capBtn.on{background:#2b8a5b!important;border-color:#3ddc97!important}
#screen{max-width:100%;max-height:100%;object-fit:contain;cursor:crosshair;user-select:none;-webkit-user-drag:none}
#msg{position:absolute;left:50%;top:50%;transform:translate(-50%,-50%);color:#8b96b0;font-size:14px}
#kb{padding:8px 12px;display:flex;gap:8px;align-items:center;background:#121829;border-top:1px solid #26304a;flex:none;flex-wrap:wrap}
#kb input,#kb select{flex:1;min-width:0;background:#0b0f1a;border:1px solid #26304a;border-radius:8px;color:#e8ebf5;padding:7px 9px;font-size:13px}
#kb button{background:#4a3fd6;border:none;color:#fff;border-radius:8px;padding:7px 14px;cursor:pointer}
#kb button.ghost{background:#1c2438;border:1px solid #2c3854}
#kb button:disabled{opacity:.55;cursor:default}
#xferbox{flex:1;min-width:0;display:flex;flex-direction:column;gap:4px}
#xferrow{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
#xferrow select{flex:1;min-width:120px}
#upwrap{display:none;height:6px;background:#0b0f1a;border-radius:4px;overflow:hidden}
#upbar{height:100%;width:0;background:#3ddc97;transition:width .15s linear}
a{color:#8ea8ff}
.hint{color:#8b96b0;font-size:12px}
</style></head><body>
<header><b>星尘之网 · 远程协助</b><span class="dot" id="dot"></span><span class="hint" id="state">正在连接画面…</span><span style="margin-left:auto" class="hint">左键点击 / 双击 / 右键；键盘快捷键请用下方「键盘捕获」或「组合键发送」</span></header>
<div id="stage" tabindex="0"><img id="screen" alt="" draggable="false"><video id="screen-v" autoplay muted playsinline style="display:none;max-width:100%;max-height:100%;object-fit:contain;cursor:crosshair;user-select:none"></video><div id="msg">等待对方画面…</div></div>
<div id="kb"><span class="hint">画面：</span><button onclick="setMode('mjpeg')">MJPEG（兼容）</button><button onclick="setMode('h264')">H.264（低带宽）</button><button onclick="setMode('mse')">H.264·MSE</button><button onclick="setMode('rtc')">WebRTC·H.264（低延迟）</button><span class="hint" id="codec">MJPEG</span>
<span class="hint" style="margin-left:8px">画质：</span><select id="res"><option value="0">原始分辨率</option><option value="1920">1080p</option><option value="1280" selected>720p</option><option value="960">540p</option></select><span class="hint">帧率：</span><select id="fps"><option value="4">4</option><option value="8" selected>8</option><option value="15">15</option><option value="30">30</option></select><button class="ghost" onclick="applyCfg()">应用</button></div>
<div id="kb"><span class="hint">键盘输入：</span><input id="text" placeholder="输入文字后回车发送到对方系统（中文/批量文字用这里）"><button onclick="sendText()">发送</button><button class="ghost" onclick="sendSpecial('enter')">回车</button><button class="ghost" onclick="sendSpecial('esc')">Esc</button></div>
<div id="kb" style="border-top:none"><button id="capBtn" class="ghost" onclick="toggleCapture()">键盘捕获：关</button><span class="hint">开启后点击画面区再按快捷键，会直接发到对方电脑（浏览器/系统保留的组合键请用右侧发送）</span></div>
<div id="kb" style="border-top:none"><span class="hint">组合键发送（可绕过浏览器快捷键冲突）：</span>
<button class="ghost" onclick="sendCombo('ctrl+c')">Ctrl+C</button><button class="ghost" onclick="sendCombo('ctrl+v')">Ctrl+V</button><button class="ghost" onclick="sendCombo('ctrl+x')">Ctrl+X</button><button class="ghost" onclick="sendCombo('ctrl+z')">Ctrl+Z</button><button class="ghost" onclick="sendCombo('ctrl+a')">Ctrl+A</button><button class="ghost" onclick="sendCombo('ctrl+s')">Ctrl+S</button><button class="ghost" onclick="sendCombo('alt+tab')">Alt+Tab</button><button class="ghost" onclick="sendCombo('cmd+tab')">Cmd/Win+Tab</button>
<input id="combo" placeholder="自定义：如 ctrl+shift+tab / cmd+space / f5 / alt+f4" style="flex:0 1 300px"><button onclick="sendCombo()">发送组合键</button><span class="hint" id="capLast"></span></div>
<div id="kb" style="border-top:none"><span class="hint">剪贴板：</span><input id="clip" placeholder="读取/发送文本到对方剪贴板"><button onclick="getClip()">读取对方</button><button onclick="setClip()">发送到对方</button></div>
<div id="kb" style="border-top:none"><div id="xferbox">
<div id="xferrow"><span class="hint">文件传输：</span><input id="file" type="file" multiple style="flex:0 1 240px"><button onclick="enqueueFiles(document.getElementById('file').files);document.getElementById('file').value=''">发送到对方</button><button class="ghost" id="cancelUp" onclick="cancelUpload()" disabled>取消上传</button><span class="hint" id="upStatus"></span></div>
<div id="upwrap"><div id="upbar"></div></div>
<div id="xferrow"><span class="hint">对方文件：</span><select id="remoteFiles" style="flex:1;min-width:100px"><option value="">对方文件（点击刷新）</option></select><button class="ghost" onclick="listFiles()">刷新</button><button onclick="downloadFile()">下载所选</button><span class="hint" id="downStatus"></span></div>
</div></div>
<script>
const img=document.getElementById('screen');
const dot=document.getElementById('dot'), st=document.getElementById('state'), msg=document.getElementById('msg');
img.onload=()=>{ msg.style.display='none'; dot.classList.add('ok'); st.textContent='实时画面已连接（鼠标点击可操作对方桌面）'; };
img.onerror=()=>{ st.textContent='画面流重连中…'; };
const vid=document.getElementById('screen-v'), codecEl=document.getElementById('codec');
let mode='mjpeg', mseAbort=null, mseTimer=null, rtcPc=null, rtcSid=null, rtcFallbackTimer=null, rtcInput=null, rtcClip=null;
function qs(){ const r=document.getElementById('res').value||'0', f=document.getElementById('fps').value||'8'; return {max:parseInt(r,10)||0, fps:parseFloat(f)||8}; }
function streamUrl(base,extra){ const q=qs(); return base+'?max='+q.max+'&fps='+q.fps+'&ts='+Date.now()+(extra||''); }
function stopMse(){ if(mseAbort){ mseAbort.abort(); mseAbort=null; } if(mseTimer){ clearTimeout(mseTimer); mseTimer=null; } }
function stopRtc(){ if(rtcFallbackTimer){ clearTimeout(rtcFallbackTimer); rtcFallbackTimer=null; } rtcInput=null; rtcClip=null; if(rtcPc){ try{ rtcPc.close(); }catch(e){} rtcPc=null; } if(rtcSid){ fetch('/rtc/close',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:rtcSid})}).catch(()=>{}); rtcSid=null; } }
function stopAll(){ stopMse(); stopRtc(); }
function setMode(m){
  stopAll();
  if(m==='mjpeg'){ mode='mjpeg'; vid.dataset.on=''; vid.style.display='none'; vid.srcObject=null; img.style.display=''; codecEl.textContent='MJPEG'; st.textContent='正在连接 MJPEG…'; img.src=streamUrl('/stream'); }
  else if(m==='h264'){ mode='h264'; img.style.display='none'; vid.dataset.on='1'; vid.style.display=''; vid.srcObject=null; codecEl.textContent='H.264'; st.textContent='正在连接 H.264…'; vid.src=streamUrl('/h264'); vid.onloadeddata=()=>{ msg.style.display='none'; dot.classList.add('ok'); st.textContent='H.264 实时画面已连接'; }; }
  else if(m==='mse'){ useMSE(); }
  else if(m==='rtc'){ useRTC(); }
}
async function useMSE(){
  if(!window.MediaSource){ st.textContent='当前浏览器不支持 MSE'; return; }
  let codec='avc1.42E01E', nativeH264=false, hw=false, encMode='';
  try{
    const info=await fetch(streamUrl('/h264/info')).then(x=>x.json());
    if(info && info.codec) codec=info.codec;
    nativeH264=!!(info && info.native && info.ready); hw=!!(info && info.hardware); encMode=(info && info.mode)||'';
  }catch(e){}
  stopAll(); mode='mse'; img.style.display='none'; vid.dataset.on='1'; vid.style.display=''; vid.srcObject=null;
  codecEl.textContent='H.264·MSE'+(nativeH264?('·'+(hw?'VideoToolbox':'Native')):'');
  const ms=new MediaSource(), url=URL.createObjectURL(ms);
  vid.src=url; vid.muted=true; vid.play().catch(()=>{});
  ms.addEventListener('sourceopen',()=>{
    const candidates=[codec,'avc1.42E01E','avc1.42C01F','avc1.42C028','avc1.4D401F','avc1.640028'];
    let sb=null, lastErr='';
    for(const c of candidates){ try{ sb=ms.addSourceBuffer('video/mp4; codecs="'+c+'"'); codecEl.textContent=codecEl.textContent.replace(/·[A-Za-z0-9]+$/,'')+'·'+c; break; }catch(e){ lastErr=e; } }
    if(!sb){ st.textContent='MSE 不支持 H.264: '+lastErr; return; }
    const queue=[]; let busy=false;
    function pump(){ if(busy||!queue.length||sb.updating) return; busy=true; try{ sb.appendBuffer(queue.shift()); }catch(e){ busy=false; st.textContent='MSE 追加失败，重连中'; return; } }
    sb.addEventListener('updateend',()=>{ busy=false; try{ if(!sb.buffered.length || vid.currentTime < sb.buffered.end(sb.buffered.length-1)-2){ vid.currentTime=Math.max(0,sb.buffered.end(sb.buffered.length-1)-1.2); } }catch(e){} pump(); });
    (async function loop(){
      mseAbort=new AbortController();
      try{
        const r=await fetch(streamUrl('/h264'),{signal:mseAbort.signal});
        if(!r.ok||!r.body) throw new Error('HTTP '+r.status);
        msg.style.display='none'; dot.classList.add('ok'); st.textContent='H.264·MSE 已连接（MediaSource 分片播放）';
        const rd=r.body.getReader();
        while(true){ const {done,value}=await rd.read(); if(done) break; queue.push(value); if(queue.length>16) queue.shift(); pump(); }
      }catch(e){ if(e.name!=='AbortError'){ st.textContent='MSE 流中断，3 秒后重连…'; } }
      if(mode==='mse' && mseAbort){ mseTimer=setTimeout(()=>{ try{ms.endOfStream();}catch(e){} if(mode==='mse') useMSE(); },3000); }
    })();
  });
}
function turnIce(){
  // 发起方内置 TURN 中继：由 assist 子模块经第二条 P2P 流映射到本机，地址与一次性凭证通过 URL 参数传入
  try{
    const p=new URLSearchParams(location.search); const t=p.get('turn'); if(!t) return [];
    return [{urls:['turn:'+t+'?transport=tcp'], username:p.get('tu')||'', credential:p.get('tp')||''}];
  }catch(e){ return []; }
}
async function rtcIce(){ let base=[]; try{ const r=await fetch('/rtc/status').then(x=>x.json()); base=r.ice_servers||[]; }catch(e){} return base.concat(turnIce()); }
// WebRTC：/rtc/offer 完成 SDP 信令 + Trickle ICE，远端屏幕作为真实视频轨道到达 <video>；H.264 优先。
// 若 8 秒内 ICE 未连通（跨 NAT/防火墙），自动回退到经加密 P2P 隧道传输的 H.264·MSE。
async function useRTC(){
  stopAll(); mode='rtc'; img.style.display='none'; vid.dataset.on='1'; vid.style.display=''; vid.srcObject=null; codecEl.textContent='WebRTC·H.264';
  try{
    const ice=await rtcIce();
    const pc=new RTCPeerConnection({iceServers:ice,bundlePolicy:'max-bundle'}); rtcPc=pc;
    const tr=pc.addTransceiver('video',{direction:'recvonly'});
    try{
      const caps=(RTCRtpReceiver.getCapabilities&&RTCRtpReceiver.getCapabilities('video'))
        ? RTCRtpReceiver.getCapabilities('video').codecs : [];
      const h264=caps.filter(c=>/H264/i.test(c.mimeType));
      if(h264.length && tr.setCodecPreferences) tr.setCodecPreferences(h264);
    }catch(e){}
    pc.ontrack=e=>{ vid.srcObject=e.streams[0]||new MediaStream([e.track]); vid.play().catch(()=>{}); msg.style.display='none'; dot.classList.add('ok'); st.textContent='WebRTC 实时画面已连接（H.264，ICE 直连/中继）'; };
    pc.ondatachannel=e=>{ const dc=e.channel;
      if(dc.label==='input'){ rtcInput=dc; dc.onclose=()=>{ if(rtcInput===dc) rtcInput=null; }; }
      else if(dc.label==='clipboard'){ rtcClip=dc; dc.onopen=()=>{ try{ dc.send(JSON.stringify({type:'get'})); }catch(e){} };
        dc.onmessage=ev=>{ try{ const m=JSON.parse(ev.data); if(m.type==='clipboard'){ const c=document.getElementById('clip'); if(c && document.activeElement!==c) c.value=m.text||''; try{ if(m.text) navigator.clipboard.writeText(m.text); }catch(e){} st.textContent='WebRTC 已同步对方剪贴板'; } }catch(e){} };
        dc.onclose=()=>{ if(rtcClip===dc) rtcClip=null; }; }
    };
    pc.onconnectionstatechange=()=>{
      const cs=pc.connectionState;
      if(cs==='connected'){ if(rtcFallbackTimer){ clearTimeout(rtcFallbackTimer); rtcFallbackTimer=null; } st.textContent='WebRTC 已连接（H.264）'; }
      else if(cs==='failed'){ st.textContent='WebRTC 无法直连，自动回退 H.264·MSE（经加密 P2P）…'; if(mode==='rtc') useMSE(); }
      else st.textContent='WebRTC 状态: '+cs;
    };
    try{ rtcInput=pc.createDataChannel('input',{ordered:false,maxRetransmits:2}); rtcInput.onclose=()=>{ rtcInput=null; }; }catch(e){}
    try{ rtcClip=pc.createDataChannel('clipboard'); rtcClip.onmessage=ev=>{ try{ const m=JSON.parse(ev.data); if(m.type==='clipboard'){ const c=document.getElementById('clip'); if(c && document.activeElement!==c) c.value=m.text||''; try{ if(m.text) navigator.clipboard.writeText(m.text); }catch(e){} st.textContent='WebRTC 已同步对方剪贴板'; } }catch(e){} }; rtcClip.onopen=()=>{ try{ rtcClip.send(JSON.stringify({type:'get'})); }catch(e){} }; rtcClip.onclose=()=>{ rtcClip=null; }; }catch(e){}
    const cands=[];
    pc.onicecandidate=e=>{ if(e.candidate){ cands.push({candidate:e.candidate.candidate,sdpMid:e.candidate.sdpMid,sdpMLineIndex:e.candidate.sdpMLineIndex}); if(rtcSid){ fetch('/rtc/candidates',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:rtcSid,candidates:[cands[cands.length-1]]})}).catch(()=>{}); } } };
    const offer=await pc.createOffer(); await pc.setLocalDescription(offer);
    await new Promise(res=>{ let n=0; const t=setInterval(()=>{ if(pc.iceGatheringState==='complete'||++n>30){ clearInterval(t); res(); } },100); });
    const q=qs();
    const r=await fetch('/rtc/offer',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sdp:pc.localDescription.sdp,type:pc.localDescription.type,codec:'h264',max_width:q.max,fps:q.fps})}).then(x=>x.json());
    if(!r.ok) throw new Error(r.error||'信令失败');
    rtcSid=r.sid;
    await pc.setRemoteDescription({type:r.type,sdp:r.sdp});
    if(cands.length) await fetch('/rtc/candidates',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:r.sid,candidates:cands})}).catch(()=>{});
    st.textContent='WebRTC 信令完成，等待 ICE 连通…';
    if(rtcFallbackTimer) clearTimeout(rtcFallbackTimer);
    rtcFallbackTimer=setTimeout(()=>{ if(mode==='rtc' && rtcPc && rtcPc.connectionState!=='connected'){ st.textContent='WebRTC 8 秒内未连通，自动回退 H.264·MSE（经加密 P2P）…'; useMSE(); } },8000);
  }catch(e){ st.textContent='WebRTC 失败: '+(e.message||e)+'，回退 H.264·MSE'; if(mode==='rtc') setTimeout(()=>{ if(mode==='rtc') useMSE(); },1200); }
}
async function applyCfg(){
  const q=qs();
  try{ await fetch('/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({max_width:q.max,fps:q.fps})}); }catch(e){}
  setMode(mode);
}
function send(ev){ if(rtcInput && rtcInput.readyState==='open'){ try{ rtcInput.send(JSON.stringify(ev)); return Promise.resolve(); }catch(e){} } return fetch('/input',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(ev)}).catch(()=>{}); }
function norm(e){ const el=(vid.dataset.on==='1')?vid:img; const r=el.getBoundingClientRect(); return {x:Math.max(0,Math.min(1,(e.clientX-r.left)/r.width)),y:Math.max(0,Math.min(1,(e.clientY-r.top)/r.height))}; }
for(const el of [img,vid]){
el.addEventListener('click',e=>{ const p=norm(e); send({type:'click',x:p.x,y:p.y,button:e.button,count:1}); });
el.addEventListener('dblclick',e=>{ const p=norm(e); send({type:'click',x:p.x,y:p.y,button:0,count:2}); });
el.addEventListener('contextmenu',e=>{ e.preventDefault(); const p=norm(e); send({type:'click',x:p.x,y:p.y,button:2,count:1}); });
let mv=0; el.addEventListener('mousemove',e=>{ const now=Date.now(); if(now-mv<120) return; mv=now; const p=norm(e); send({type:'move',x:p.x,y:p.y}); });
}
function sendText(){ const el=document.getElementById('text'); const v=el.value; if(!v) return; send({type:'type',text:v}); el.value=''; }
function sendSpecial(k){ send({type:'key',key:k}); }
// 键盘捕获：普通按键/快捷键在浏览器层 preventDefault 后按组合键发给远端；浏览器/系统保留组合键用上面的按钮发送。
let capOn=false;
function setCapUi(){ const b=document.getElementById('capBtn'); if(b){ b.textContent='键盘捕获：'+(capOn?'开（点画面后按键）':'关'); b.classList.toggle('on',capOn); } if(capOn){ const stg=document.getElementById('stage'); if(stg) stg.focus(); } }
function toggleCapture(){ capOn=!capOn; setCapUi(); }
function sendCombo(v){
  const el=document.getElementById('combo'); const spec=String(v||(el&&el.value)||'').trim();
  if(!spec) return;
  send({type:'key',key:spec});
  const last=document.getElementById('capLast'); if(last) last.textContent='已发送：'+spec;
  if(!v && el) el.value='';
}
function normKeyEvent(e){
  const mods=[]; if(e.ctrlKey) mods.push('ctrl'); if(e.altKey) mods.push('alt'); if(e.metaKey) mods.push('cmd');
  const named={Escape:'esc',Enter:'enter',Tab:'tab',Backspace:'delete',Delete:'forwarddelete',ArrowUp:'up',ArrowDown:'down',ArrowLeft:'left',ArrowRight:'right',Home:'home',End:'end',PageUp:'pageup',PageDown:'pagedown',Insert:'insert'};
  let key='';
  if(e.key===' ') key='space';
  else if(e.key.length===1){
    const ch=e.key;
    if(/[A-Za-z]/.test(ch)){
      if(e.shiftKey){ key=ch.toLowerCase(); mods.push('shift'); }
      else key=ch===' '?'space':ch;
    } else key=ch;
  } else if(named[e.key]) { key=named[e.key]; if(e.shiftKey) mods.push('shift'); }
  else if(/^F([1-9]|1[0-2])$/.test(e.key)) { key=e.key.toLowerCase(); if(e.shiftKey) mods.push('shift'); }
  else return '';
  // 防止顺序变成如 ctrl+shift+c 以外的重复修饰
  return mods.concat([key]).join('+');
}
function onCaptureKey(e){
  if(!capOn || e.isComposing) return;
  const t=e.target; if(t && /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName)) return;
  if(['Control','Shift','Alt','Meta','CapsLock'].includes(e.key)) return;
  const spec=normKeyEvent(e); if(!spec) return;
  e.preventDefault(); e.stopPropagation();
  send({type:'key',key:spec});
  const last=document.getElementById('capLast'); if(last) last.textContent='已发送：'+spec;
}
window.addEventListener('keydown', onCaptureKey, true);
document.getElementById('stage').addEventListener('click',()=>{ if(capOn) document.getElementById('stage').focus(); });
document.getElementById('combo').addEventListener('keydown',e=>{ if(e.key==='Enter'){ e.preventDefault(); sendCombo(); } });
async function getClip(){ try{ const r=await fetch('/clipboard').then(x=>x.json()); if(r.ok){ document.getElementById('clip').value=r.text||''; try{ await navigator.clipboard.writeText(r.text||''); }catch(e){} st.textContent='已读取对方剪贴板（并尝试写入本地剪贴板）'; }else st.textContent='读取失败: '+(r.error||''); }catch(e){ st.textContent='读取失败'; } }
async function setClip(){ const v=document.getElementById('clip').value; if(rtcClip && rtcClip.readyState==='open'){ try{ rtcClip.send(JSON.stringify({type:'set',text:v})); st.textContent='已通过 WebRTC 发送到对方剪贴板'; return; }catch(e){} } try{ const r=await fetch('/clipboard',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({text:v})}).then(x=>x.json()); st.textContent=r.ok?'已发送到对方剪贴板':'发送失败: '+(r.error||''); }catch(e){ st.textContent='发送失败'; } }
async function listFiles(){ try{ const r=await fetch('/file').then(x=>x.json()); const sel=document.getElementById('remoteFiles'); const cur=sel.value; sel.innerHTML='<option value="">对方文件（点击刷新）</option>'; (r.files||[]).forEach(f=>{ const o=document.createElement('option'); o.value=f.name; o.textContent=f.name+' ('+fmtSize(f.size)+')'; sel.appendChild(o); }); if(cur) sel.value=cur; st.textContent='对方文件 '+(r.files||[]).length+' 个，上限 '+fmtSize(r.max_bytes||0); }catch(e){ st.textContent='刷新失败'; } }
function fmtSize(n){ n=Number(n)||0; if(n<1024) return n+' B'; if(n<1048576) return (n/1024).toFixed(1)+' KB'; if(n<1073741824) return (n/1048576).toFixed(1)+' MB'; return (n/1073741824).toFixed(2)+' GB'; }
function fmtRate(bps){ return fmtSize(bps)+'/s'; }
// ----- 上传：1 MiB 分片 + 断点续传 + SHA-256（浏览器支持时）+ 进度/速度/取消 -----
let upQueue=[], upAbort=false, upActive=null;
function enqueueFiles(files){ if(!files||!files.length) return; for(const f of files) upQueue.push(f); if(!upActive) pumpUpload(); }
function cancelUpload(){ upAbort=true; if(upActive&&upActive.xhr){ try{ upActive.xhr.abort(); }catch(e){} } upQueue=[]; setStatus('upStatus','已取消上传'); setBar(0,false); document.getElementById('cancelUp').disabled=true; }
function setBar(p,show){ const w=document.getElementById('upwrap'), b=document.getElementById('upbar'); w.style.display=show?'block':'none'; b.style.width=Math.max(0,Math.min(100,p*100)).toFixed(1)+'%'; }
function setStatus(id,t){ document.getElementById(id).textContent=t; }
async function sha256Hex(buf){ try{ const h=await crypto.subtle.digest('SHA-256',buf); return Array.from(new Uint8Array(h)).map(b=>b.toString(16).padStart(2,'0')).join(''); }catch(e){ return ''; } }
function xhrChunk(url,blob,onProgress){ return new Promise((resolve,reject)=>{ const x=new XMLHttpRequest(); upActive={xhr:x}; x.open('POST',url); x.setRequestHeader('Content-Type','application/octet-stream'); x.upload.onprogress=e=>{ if(e.lengthComputable&&onProgress) onProgress(e.loaded,e.total); }; x.onload=()=>{ let j=null; try{ j=JSON.parse(x.responseText); }catch(e){} resolve({status:x.status,j:j}); }; x.onerror=()=>reject(new Error('网络错误')); x.onabort=()=>reject(new Error('aborted')); x.send(blob); }); }
async function pumpUpload(){
  upAbort=false; const cancelBtn=document.getElementById('cancelUp'); cancelBtn.disabled=false;
  while(upQueue.length && !upAbort){
    const f=upQueue.shift();
    try{ await uploadOne(f); }catch(e){ if(!upAbort) setStatus('upStatus','发送失败: '+(e.message||e)); }
  }
  upActive=null; cancelBtn.disabled=true; if(!upAbort) setBar(0,false); listFiles();
}
async function uploadOne(f){
  setStatus('upStatus','准备 '+f.name+' ('+fmtSize(f.size)+')…'); setBar(0,true);
  // 大文件直接跳过浏览器端整文件哈希（避免内存占用）；小于 64 MiB 计算 SHA-256 供对方校验
  const wantHash = f.size<=64*1024*1024;
  const sha = wantHash ? await sha256Hex(await f.arrayBuffer()) : '';
  const init=await fetch('/file/init',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({name:f.name,size:f.size,sha256:sha})}).then(x=>x.json());
  if(!init.ok) throw new Error(init.error||'init 失败');
  const uid=init.upload_id, cs=init.chunk_size||1048576; let off=Math.max(0,init.offset||0);
  const t0=performance.now(); let lastT=t0, sentAtLast=off;
  setStatus('upStatus','发送 '+f.name+'… 0%');
  while(off<f.size && !upAbort){
    const slice=f.slice(off,Math.min(f.size,off+cs));
    let res;
    try{ res=await xhrChunk('/file/chunk?upload='+encodeURIComponent(uid)+'&offset='+off,slice,null); }
    catch(e){ if(upAbort){ await fetch('/file/cancel',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({upload_id:uid})}).catch(()=>{}); throw e; } throw e; }
    if(res.status===409 && res.j && typeof res.j.expected==='number'){ off=res.j.expected; continue; }
    if(!res.j || !res.j.ok) throw new Error((res.j&&res.j.error)||('HTTP '+res.status));
    off=res.j.received;
    const now=performance.now(); const p=off/Math.max(1,f.size); setBar(p,true);
    const dt=(now-t0)/1000, sp=dt>0?off/dt:0;
    setStatus('upStatus','发送 '+f.name+'… '+(p*100).toFixed(0)+'%  '+fmtSize(off)+'/'+fmtSize(f.size)+'  '+fmtRate(sp));
  }
  if(upAbort) throw new Error('aborted');
  const done=await fetch('/file/complete',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({upload_id:uid})}).then(x=>x.json());
  if(!done.ok) throw new Error(done.error||'complete 失败');
  const sec=(performance.now()-t0)/1000;
  setStatus('upStatus','已发送 '+done.name+' ('+fmtSize(done.size)+', '+sec.toFixed(1)+'s)'+(done.sha256?' · SHA-256 已校验':''));
}
function downloadFile(){
  const sel=document.getElementById('remoteFiles'); const name=sel.value;
  if(!name){ setStatus('downStatus','请先刷新并选择文件'); return; }
  const a=document.createElement('a'); a.href='/file?name='+encodeURIComponent(name); a.download=name; document.body.appendChild(a); a.click(); a.remove();
  setStatus('downStatus','已开始下载 '+name);
}
document.getElementById('text').addEventListener('keydown',e=>{ if(e.key==='Enter'){ e.preventDefault(); sendText(); } });
// 拖放文件到窗口任意位置即可发送到对方
window.addEventListener('dragover',e=>{ e.preventDefault(); });
window.addEventListener('drop',e=>{ e.preventDefault(); if(e.dataTransfer&&e.dataTransfer.files&&e.dataTransfer.files.length) enqueueFiles(e.dataTransfer.files); });
msg.textContent='等待对方画面…';
img.src=streamUrl('/stream');
listFiles();
</script></body></html>"""


MOBILE_HTML = r"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<meta name="theme-color" content="#0b1020">
<title>星尘远程 · 手机控制</title>
<style>
*{box-sizing:border-box;-webkit-tap-highlight-color:transparent}
html,body{margin:0;height:100%;background:#070b14;color:#e8edf7;font:14px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;overscroll-behavior:none}
#login{height:100%;display:flex;align-items:center;justify-content:center;padding:20px}
.box{width:100%;max-width:360px;background:#111827;border:1px solid #263147;border-radius:16px;padding:22px}
.box h1{font-size:19px;margin:0 0 6px}.box p{color:#93a1bd;font-size:13px;margin:0 0 16px}
input{width:100%;padding:13px 14px;border-radius:10px;border:1px solid #334155;background:#0b1220;color:#fff;font-size:18px;letter-spacing:2px;text-align:center;outline:none}
button{border:0;border-radius:10px;background:#4f7cff;color:#fff;font-size:15px;padding:12px 14px;font-weight:600}
button:disabled{opacity:.5}
#loginBtn{width:100%;margin-top:12px}
#err{color:#ff8b8b;font-size:13px;margin-top:10px;min-height:18px;text-align:center}
#app{display:none;height:100%;flex-direction:column;background:#000}
#stage{position:relative;flex:1;min-height:0;display:flex;align-items:center;justify-content:center;overflow:hidden;touch-action:none}
#screen{display:block;max-width:100%;max-height:100%;width:auto;height:auto;user-select:none;-webkit-user-drag:none;background:#000}
#bar{position:fixed;left:0;right:0;bottom:0;display:flex;gap:6px;align-items:center;padding:8px 10px calc(8px + env(safe-area-inset-bottom));background:rgba(10,15,28,.92);backdrop-filter:blur(8px);border-top:1px solid #1e293b}
#bar button{padding:10px 10px;font-size:13px;flex:1;background:#1e293b}
#bar button.on{background:#4f7cff}
#bar select{background:#1e293b;color:#e8edf7;border:1px solid #334155;border-radius:10px;padding:10px 6px;font-size:13px;flex:1.3}
#status{position:fixed;top:0;left:0;right:0;padding:6px 12px;font-size:12px;color:#9fb0cc;background:linear-gradient(#000c,#0000);z-index:4;display:flex;justify-content:space-between;pointer-events:none;padding-top:calc(6px + env(safe-area-inset-top))}
#dots{position:fixed;inset:0;display:none;align-items:center;justify-content:center;color:#9fb0cc;pointer-events:none}
.keypad{position:fixed;left:0;right:0;bottom:64px;display:none;gap:6px;padding:8px;background:rgba(10,15,28,.95);border-top:1px solid #1e293b}
.keypad input{flex:1;font-size:15px;letter-spacing:0;text-align:left;padding:10px}
.keypad button{flex:none;padding:10px 14px}
</style></head><body>
<div id="login"><div class="box">
  <h1>星尘远程 · 手机控制</h1>
  <p>输入家中电脑上设置的配对码，即可查看并操作桌面。</p>
  <input id="code" inputmode="numeric" autocomplete="one-time-code" placeholder="配对码" maxlength="32">
  <button id="loginBtn">进入桌面</button>
  <div id="err"></div>
</div></div>
<div id="app">
  <div id="status"><span id="st">连接中…</span><span id="net"></span></div>
  <div id="stage" tabindex="0"><img id="screen" alt="远程桌面" draggable="false"></div>
  <div id="dots">正在连接画面…</div>
  <div class="keypad" id="keypad"><input id="txt" placeholder="输入要发送到电脑的文字" autocomplete="off"><button id="sendTxt">发送</button><button id="closeTxt">×</button></div>
  <div id="bar">
    <select id="q" title="画质"><option value="360,12,4">省流</option><option value="480,9,6" selected>均衡</option><option value="720,6,8">高清</option></select>
    <button id="kb">⌨️</button>
    <button id="rc">🖱️右键</button>
    <button id="full">⛶</button>
  </div>
</div>
<script>
const $=id=>document.getElementById(id);
let quality=[480,9,6], rightMode=false, img=$('screen'), streamAbort=null;
function post(ev){ return fetch('/input',{method:'POST',credentials:'include',headers:{'Content-Type':'application/json'},body:JSON.stringify(ev)}).catch(()=>{}); }
async function login(){
  const code=$('code').value.trim(); $('err').textContent='';
  if(!code){ $('err').textContent='请输入配对码'; return; }
  $('loginBtn').disabled=true;
  try{
    const r=await fetch('/m/auth',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({code})});
    const j=await r.json().catch(()=>({}));
    if(!r.ok || !j.ok){ $('err').textContent=j.error||('登录失败（'+r.status+'）'); return; }
    location.replace('/m');
  }catch(e){ $('err').textContent='网络错误：'+e.message; }
  finally{ $('loginBtn').disabled=false; }
}
$('loginBtn').onclick=login; $('code').addEventListener('keydown',e=>{ if(e.key==='Enter') login(); });
async function startStream(){
  const [w,q,f]=quality; const url='/stream?mobile=1&max='+w+'&q='+q+'&fps='+f+'&t='+Date.now();
  $('st').textContent='连接画面中…'; $('dots').style.display='flex';
  img.onload=()=>{ $('dots').style.display='none'; $('st').textContent='已连接 · '+w+'px'; };
  img.onerror=async()=>{
    const r=await fetch('/rtc/status',{credentials:'include'}).catch(()=>null);
    if(r && r.status===401){ $('app').style.display='none'; $('login').style.display='flex'; $('err').textContent='配对码已失效，请重新输入'; return; }
    $('st').textContent='画面重连中…'; setTimeout(()=>{ img.src=url+'&r='+Math.random(); },1500);
  };
  img.src=url;
}
function fitStage(){ const st=$('stage'), pad=0; const iw=img.naturalWidth||1280, ih=img.naturalHeight||720;
  const aw=st.clientWidth, ah=st.clientHeight; const s=Math.min(aw/iw, ah/ih);
  img.style.width=Math.max(1,Math.floor(iw*s))+'px'; img.style.height=Math.max(1,Math.floor(ih*s))+'px';
}
img.addEventListener('load',fitStage); window.addEventListener('resize',fitStage);
function norm(t){ const r=img.getBoundingClientRect(); return [Math.max(0,Math.min(1,(t.clientX-r.left)/r.width)), Math.max(0,Math.min(1,(t.clientY-r.top)/r.height))]; }
let start=null, lastMove=0, moved=false, lastTap=0, lp=null;
img.addEventListener('touchstart',e=>{ e.preventDefault(); if(e.touches.length>=2){ const t=e.touches[0]; const [x,y]=norm(t); if(start){ post({type:'click',x,y,button:2,count:1}); start=null; moved=true; } return; }
  const t=e.touches[0]; start={x:t.clientX,y:t.clientY}; moved=false; const [nx,ny]=norm(t);
  lp=setTimeout(()=>{ if(!moved && start){ const [x,y]=norm(t); post({type:'click',x,y,button:2,count:1}); moved=true; } },600);
},{passive:false});
img.addEventListener('touchmove',e=>{ e.preventDefault(); if(!start||!e.touches[0]) return; const t=e.touches[0];
  if(Math.hypot(t.clientX-start.x,t.clientY-start.y)>8){ moved=true; clearTimeout(lp); }
  const now=Date.now(); if(moved && now-lastMove>=60){ lastMove=now; const [x,y]=norm(t); post({type:'move',x,y}); }
},{passive:false});
img.addEventListener('touchend',e=>{ e.preventDefault(); clearTimeout(lp); if(!start) return; const t=e.changedTouches[0]; const [x,y]=norm(t);
  const now=Date.now(); const dbl=now-lastTap<280; lastTap=now;
  if(moved){ post({type:'click',x,y,button:rightMode?2:0,count:1}); }
  else { post({type:'click',x,y,button:rightMode?2:0,count:dbl?2:1}); }
  start=null; moved=false;
},{passive:false});
img.addEventListener('contextmenu',e=>e.preventDefault());
$('q').onchange=()=>{ const p=$('q').value.split(',').map(Number); quality=p; startStream(); };
$('kb').onclick=()=>{ const k=$('keypad'); const show=k.style.display!=='flex'; k.style.display=show?'flex':'none'; $('kb').classList.toggle('on',show); if(show) $('txt').focus(); };
$('closeTxt').onclick=()=>{ $('keypad').style.display='none'; $('kb').classList.remove('on'); };
$('sendTxt').onclick=async()=>{ const v=$('txt').value; if(!v) return; await post({type:'type',text:v}); $('txt').value=''; };
$('txt').addEventListener('keydown',e=>{ if(e.key==='Enter'){ e.preventDefault(); $('sendTxt').click(); } });
$('rc').onclick=()=>{ rightMode=!rightMode; $('rc').classList.toggle('on',rightMode); };
$('full').onclick=()=>{ const el=document.documentElement; if(!document.fullscreenElement){ el.requestFullscreen&&el.requestFullscreen().catch(()=>{}); } else { document.exitFullscreen&&document.exitFullscreen(); } };
(async function(){
  try{
    const r=await fetch('/rtc/status',{credentials:'include'});
    if(r.status!==401){ $('login').style.display='none'; $('app').style.display='flex'; startStream(); return; }
  }catch(e){}
  $('login').style.display='flex';
})();
</script></body></html>"""


def _qs_dict(path):
    qs = {}
    if "?" in path:
        for kv in path.split("?", 1)[1].split("&"):
            if "=" in kv:
                k, v = kv.split("=", 1)
                qs[urllib.parse.unquote(k)] = urllib.parse.unquote(v)
    return qs


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send(self, code, ctype, body, extra=None):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if extra:
            for k, v in extra.items():
                self.send_header(k, v)
        self.end_headers()
        try:
            self.wfile.write(body)
        except Exception:
            pass

    def _json(self, code, obj, extra=None):
        self._send(code, "application/json", json.dumps(obj).encode("utf-8"), extra)

    def _read_json(self, limit=2 * 1024 * 1024):
        n = int(self.headers.get("Content-Length", "0") or 0)
        if n < 0 or n > limit:
            raise ValueError("body too large")
        return json.loads(self.rfile.read(n).decode("utf-8") or "{}")

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        qs = _qs_dict(self.path)
        if path == "/m":
            if MOBILE_CODE and check_mobile_code(qs.get("code", "")):
                tok = new_auth_token()
                self.send_response(302)
                self.send_header("Location", "/m")
                self.send_header("Set-Cookie", "%s=%s; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400" % (MOBILE_COOKIE, tok))
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self._send(200, "text/html; charset=utf-8", MOBILE_HTML.encode("utf-8"), {"Referrer-Policy": "no-referrer", "X-Frame-Options": "DENY"})
            return
        if not auth_request_ok(self, path, qs):
            self._json(401, {"ok": False, "error": "pairing code required"})
            return
        if path == "/rtc/status":
            self._json(200, {
                "ok": True, "webrtc": HAS_WEBRTC, "ice_servers": ice_servers_browser(),
                "sessions": len(_rtc.sessions) if _rtc else 0,
                "capture": CAPTURE.mode, "engine": "rust-native" if (NATIVE_URL and CAPTURE.mode.startswith("rust-native")) else "python",
                "native_h264": native_h264_info() if NATIVE_URL else {"native": False, "ready": False},
                "native_rtc": (_native_request("/rtc/status", timeout=1.5)[1] if NATIVE_URL else {"ok": False}),
                "view_only": MOBILE_VIEW_ONLY, "config": {"max_width": cfg_get("max_width", 0), "fps": cfg_get("fps", 8), "bitrate": cfg_get("bitrate", 1200)},
            })
            return
        if path == "/clipboard":
            if MOBILE_VIEW_ONLY:
                self._json(403, {"ok": False, "error": "当前为仅查看模式，剪贴板不可用"})
                return
            ok, text = get_clipboard()
            self._json(200 if ok else 500, {"ok": ok, "text": text if ok else "", "error": "" if ok else text})
            return
        if path == "/file":
            name = qs.get("name", "")
            if not name:
                files = []
                try:
                    for n in os.listdir(xfer_dir()):
                        fp = os.path.join(xfer_dir(), n)
                        if os.path.isfile(fp) and not n.startswith(".upload-"):
                            files.append({"name": n, "size": os.path.getsize(fp), "mtime": int(os.path.getmtime(fp) * 1000)})
                except Exception:
                    pass
                files.sort(key=lambda x: x["name"])
                self._json(200, {"ok": True, "dir": xfer_dir(), "files": files, "max_bytes": max_xfer_bytes(), "free_bytes": free_bytes(), "chunk_size": CHUNK_SIZE})
                return
            safe = safe_xfer_name(name)
            fp = os.path.join(xfer_dir(), safe) if safe else None
            if not fp or not os.path.isfile(fp):
                self._json(404, {"ok": False, "error": "file not found"})
                return
            try:
                size = os.path.getsize(fp)
                rng = parse_range(self.headers.get("Range", ""), size)
                if rng == "bad":
                    self._send(416, "application/json", b'{"ok":false,"error":"range not satisfiable"}', {"Content-Range": "bytes */%d" % size})
                    return
                if rng is None:
                    start, end, code = 0, size - 1, 200
                else:
                    start, end, code = rng[0], rng[1], 206
                length = max(0, end - start + 1)
                self.send_response(code)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(length))
                self.send_header("Accept-Ranges", "bytes")
                if code == 206:
                    self.send_header("Content-Range", "bytes %d-%d/%d" % (start, end, size))
                self.send_header("Content-Disposition", "attachment; filename*=UTF-8''" + urllib.parse.quote(safe))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                remaining = length
                with open(fp, "rb") as fh:
                    fh.seek(start)
                    while remaining > 0:
                        chunk = fh.read(min(65536, remaining))
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                        remaining -= len(chunk)
            except Exception:
                pass
            return
        if path == "/health":
            self._json(200, {"ok": True, "platform": SYS, "capture": CAPTURE.mode, "native_engine": native_enabled()})
            return
        if path == "/frame":
            # 低带宽回退：取共享抓屏管线最新一帧 JPEG（供无 WebRTC/aiortc 环境的手机页轮询）
            import base64
            CAPTURE.start()
            data, seq = CAPTURE.latest(after_seq=-1, timeout=2.0)
            if not data:
                self._json(503, {"ok": False, "error": "暂时没有画面"})
                return
            if len(data) > 180 * 1024:
                ff = find_ffmpeg()
                if ff:
                    try:
                        p = subprocess.run([ff, "-hide_banner", "-loglevel", "error", "-f", "image2pipe", "-i", "-",
                                            "-vf", "scale='min(480,iw)':-2", "-c:v", "mjpeg", "-q:v", "12",
                                            "-f", "image2pipe", "pipe:1"], input=data, stdout=subprocess.PIPE, timeout=4)
                        if p.returncode == 0 and p.stdout:
                            data = p.stdout
                    except Exception:
                        pass
            if len(data) > 420 * 1024:
                self._json(503, {"ok": False, "error": "画面过大，无法在低带宽模式传输"})
                return
            self._json(200, {"ok": True, "seq": seq, "jpeg": base64.b64encode(data).decode("ascii")})
            return
        if path == "/":
            self._send(200, "text/html; charset=utf-8", VIEWER_HTML.encode("utf-8"))
            return
        if path == "/h264/info":
            info = native_h264_info(force=True) if NATIVE_URL else {"ok": True, "native": False, "ready": False, "codec": "avc1.42E01E"}
            self._json(200, {
                "ok": True, "native": bool(info.get("native")), "ready": bool(info.get("ready")),
                "codec": info.get("codec") or "avc1.42E01E",
                "hardware": bool(info.get("hardware")), "mode": info.get("mode") or ("videotoolbox-h264" if info.get("native") else "libx264"),
                "width": info.get("width") or 0, "height": info.get("height") or 0,
                "transports": info.get("transports") or [],
            })
            return
        if path == "/h264":
            try:
                max_w = int(qs.get("max", cfg_get("max_width", 0)) or 0)
                fps = float(qs.get("fps", cfg_get("fps", 8)) or 8)
            except Exception:
                max_w, fps = 0, 8.0
            max_w = max(0, min(3840, max_w))
            if not h264_stream(self, max_w, fps):
                self._json(503, {"ok": False, "error": "ffmpeg/libx264 unavailable"})
            return
        if path == "/stream":
            try:
                max_w = int(qs.get("max", cfg_get("max_width", 0)) or 0)
                max_w = max(0, min(3840, max_w))
            except Exception:
                max_w = 0
            try:
                fps = float(qs.get("fps", cfg_get("fps", 8)) or 8)
                fps = max(1.0, min(30.0, fps))
            except Exception:
                fps = 8.0
            if (qs.get("mobile") == "1" or MOBILE_CODE) and (max_w > 0 or qs.get("q")):
                try:
                    qv = int(qs.get("q", 9) or 9)
                except Exception:
                    qv = 9
                if scaled_mjpeg_stream(self, max_w or 480, qv, fps):
                    return
            CAPTURE.start()
            self.send_response(200)
            self.send_header("Content-Type", "multipart/x-mixed-replace; boundary=stardustframe")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.end_headers()
            prev = b""
            last = -1
            try:
                while True:
                    data, seq = CAPTURE.latest(after_seq=last, timeout=1.5)
                    if data and seq != last:
                        last = seq
                        # 静态画面去重：与上一帧字节相同则不再写网络，显著降低静默桌面带宽。
                        if data != prev:
                            prev = data
                            self.wfile.write(b"--stardustframe\r\nContent-Type: image/jpeg\r\nContent-Length: " + str(len(data)).encode() + b"\r\n\r\n")
                            self.wfile.write(data)
                            self.wfile.write(b"\r\n")
                            self.wfile.flush()
                        time.sleep(max(0.0, 1.0 / fps - 0.0) if fps < 4 else 0)
                    else:
                        time.sleep(0.2)
            except Exception:
                return
        self._json(404, {"ok": False, "error": "not found"})

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        qs = _qs_dict(self.path)
        if path == "/m/auth":
            ip = _client_ip(self)
            lock = auth_locked(ip)
            if lock > 0:
                self._json(429, {"ok": False, "error": "尝试次数过多，请 %d 秒后再试" % lock})
                return
            try:
                ev = self._read_json(limit=4096)
                code = str(ev.get("code", ""))
            except Exception:
                code = ""
            if check_mobile_code(code):
                tok = new_auth_token()
                self._json(200, {"ok": True, "ttl": 86400}, {"Set-Cookie": "%s=%s; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400" % (MOBILE_COOKIE, tok)})
            else:
                note_auth_fail(ip)
                time.sleep(0.15)
                self._json(401, {"ok": False, "error": "配对码不正确"})
            return
        if not auth_request_ok(self, path, qs):
            self._json(401, {"ok": False, "error": "pairing code required"})
            return
        if MOBILE_VIEW_ONLY and (path in ("/input", "/clipboard") or path == "/file" or path.startswith("/file/")):
            # 读掉请求体，避免 keep-alive 连接上残留数据影响下一次请求
            try:
                n = int(self.headers.get("Content-Length", "0") or 0)
                if 0 < n <= 8 * 1024 * 1024:
                    self.rfile.read(n)
            except Exception:
                pass
            self._json(403, {"ok": False, "error": "当前为仅查看模式：仅可观看画面"})
            return
        if path == "/config":
            try:
                body = self._read_json(65536)
            except Exception as e:
                self._json(400, {"ok": False, "error": str(e)})
                return
            try:
                if "max_width" in body:
                    cfg_update(max_width=max(0, min(3840, int(body.get("max_width") or 0))))
                if "fps" in body:
                    cfg_update(fps=max(1.0, min(30.0, float(body.get("fps") or 8))))
                if "bitrate" in body:
                    cfg_update(bitrate=max(200, min(12000, int(body.get("bitrate") or 1200))))
                if "quality" in body:
                    cfg_update(quality=max(0, min(100, int(body.get("quality") or 0))))
            except Exception as e:
                self._json(400, {"ok": False, "error": str(e)})
                return
            CAPTURE.reconfigure()
            self._json(200, {"ok": True, "config": {"max_width": cfg_get("max_width", 0), "fps": cfg_get("fps", 8), "bitrate": cfg_get("bitrate", 1200)}})
            return
        if path == "/rtc/offer":
            try:
                body = self._read_json()
            except Exception as e:
                self._json(400, {"ok": False, "error": str(e)})
                return
            sid = body.get("sid") or ("v-" + secrets.token_hex(6))
            mw = body.get("max_width")
            fps = body.get("fps")
            # 优先：Rust 原生 WebRTC（ICE/DTLS-SRTP/RTP/DataChannel 全在 Rust 内完成）
            if NATIVE_URL:
                try:
                    if mw is not None or fps is not None:
                        native_video_config(fps=fps, max_width=mw)
                    payload = {"sid": sid, "sdp": body.get("sdp", ""), "type": body.get("type", "offer"),
                               "ice_servers": ice_servers_json()}
                    st, j = _native_request("/rtc/offer", "POST", payload, timeout=25.0)
                    if st == 200 and j.get("ok") and j.get("sdp"):
                        NATIVE_RTC_SIDS.add(sid)
                        sys.stderr.write("[assist rtc] engine=rust-webrtc sid=%s\n" % sid)
                        self._json(200, {"ok": True, "sid": sid, "type": j.get("type", "answer"), "sdp": j["sdp"], "engine": "rust-webrtc"})
                        return
                    sys.stderr.write("[assist rtc] native webrtc unavailable, fallback aiortc: %r\n" % (j.get("error"),))
                except Exception as e:
                    sys.stderr.write("[assist rtc] native webrtc error, fallback aiortc: %r\n" % (e,))
            if _rtc is None:
                self._json(503, {"ok": False, "error": "WebRTC 媒体未启用：请安装 aiortc（pip install aiortc）", "detail": _RTC_IMPORT_ERR})
                return
            try:
                sid, answer_sdp = _rtc.offer(sid, body.get("sdp", ""), body.get("type", "offer"), body.get("codec"), mw, fps)
                self._json(200, {"ok": True, "sid": sid, "type": "answer", "sdp": answer_sdp, "engine": "aiortc"})
            except Exception as e:
                self._json(500, {"ok": False, "error": str(e)})
            return
        if path in ("/rtc/candidates", "/rtc/close"):
            try:
                body = self._read_json()
            except Exception as e:
                self._json(400, {"ok": False, "error": str(e)})
                return
            if path == "/rtc/close":
                sid = body.get("sid", "")
                if NATIVE_URL:
                    _native_request("/rtc/close", "POST", {"sid": sid}, timeout=3.0)
                NATIVE_RTC_SIDS.discard(sid)
                if _rtc:
                    _rtc.close(sid)
                self._json(200, {"ok": True})
                return
            sid = body.get("sid", "")
            cands = body.get("candidates") or []
            if NATIVE_URL:
                st, j = _native_request("/rtc/candidates", "POST", {"sid": sid, "candidates": cands}, timeout=5.0)
                if sid in NATIVE_RTC_SIDS and st == 200:
                    self._json(200, {"ok": True, "added": j.get("added", 0), "engine": "rust-webrtc"})
                    return
            if _rtc is None:
                self._json(503, {"ok": False, "error": "WebRTC 媒体未启用"})
                return
            try:
                added = _rtc.add_candidates(sid, cands)
                self._json(200, {"ok": True, "added": added})
            except Exception as e:
                self._json(500, {"ok": False, "error": str(e)})
            return
        # ----- 分片上传 -----
        if path == "/file/init":
            try:
                body = self._read_json(65536)
                res, err = file_init(body.get("name", ""), body.get("size"), body.get("sha256", ""))
            except Exception as e:
                res, err = None, str(e)
            if err:
                self._json(400, {"ok": False, "error": err})
            else:
                self._json(200, {"ok": True, **res})
            return
        if path == "/file/chunk":
            uid = qs.get("upload", "")
            try:
                off = int(qs.get("offset", "0"))
                n = int(self.headers.get("Content-Length", "0") or 0)
                if n < 0 or n > 8 * 1024 * 1024:
                    raise ValueError("chunk too large (max 8 MiB)")
                data = self.rfile.read(n) if n else b""
                code, res = file_chunk(uid, off, data)
            except Exception as e:
                code, res = 400, {"ok": False, "error": str(e)}
            self._json(code, res)
            return
        if path == "/file/complete":
            try:
                body = self._read_json(65536)
                code, res = file_complete(body.get("upload_id", ""))
            except Exception as e:
                code, res = 400, {"ok": False, "error": str(e)}
            self._json(code, res)
            return
        if path == "/file/cancel":
            try:
                body = self._read_json(65536)
                code, res = file_cancel(body.get("upload_id", ""))
            except Exception as e:
                code, res = 400, {"ok": False, "error": str(e)}
            self._json(code, res)
            return
        if path == "/file":
            safe = safe_xfer_name(qs.get("name", ""))
            if not safe:
                self._json(400, {"ok": False, "error": "invalid file name"})
                return
            try:
                n = int(self.headers.get("Content-Length", "0") or 0)
                if n < 0 or n > max_xfer_bytes():
                    raise ValueError("file too large (limit %d bytes, set STARDUST_ASSIST_MAX_BYTES to change)" % max_xfer_bytes())
                tmp = os.path.join(xfer_dir(), ".upload-" + secrets.token_hex(8) + ".part")
                got = 0
                with open(tmp, "wb") as out:
                    while got < n:
                        chunk = self.rfile.read(min(65536, n - got))
                        if not chunk:
                            break
                        out.write(chunk)
                        got += len(chunk)
                if got != n:
                    raise ValueError("incomplete upload")
                dest, final = _unique_dest(safe)
                if not dest:
                    raise ValueError("cannot allocate destination name")
                os.replace(tmp, dest)
                self._json(200, {"ok": True, "name": final, "size": got})
            except Exception as e:
                try:
                    if 'tmp' in locals() and os.path.exists(tmp):
                        os.remove(tmp)
                except Exception:
                    pass
                self._json(500, {"ok": False, "error": str(e)})
            return
        if path == "/clipboard":
            try:
                n = int(self.headers.get("Content-Length", "0") or 0)
                if n <= 0 or n > 262144:
                    raise ValueError("bad length")
                ev = json.loads(self.rfile.read(n).decode("utf-8", errors="replace"))
                ok, err = set_clipboard(str(ev.get("text", "")))
            except Exception as e:
                ok, err = False, str(e)
            self._json(200 if ok else 500, {"ok": ok, "error": err})
            return
        if path != "/input":
            self._json(404, {"ok": False, "error": "not found"})
            return
        try:
            n = int(self.headers.get("Content-Length", "0") or 0)
            if n <= 0 or n > 65536:
                raise ValueError("bad length")
            ev = json.loads(self.rfile.read(n).decode("utf-8", errors="replace"))
        except Exception:
            self._json(400, {"ok": False, "error": "bad json"})
            return
        t = ev.get("type")
        ok, err = True, ""
        try:
            if t == "click":
                ok, err = inject_mouse(float(ev.get("x", 0)), float(ev.get("y", 0)), int(ev.get("button", 0)), int(ev.get("count", 1)))
            elif t == "move":
                inject_move(float(ev.get("x", 0)), float(ev.get("y", 0)))
            elif t == "type":
                ok, err = inject_text(ev.get("text", ""))
            elif t == "key":
                ok, err = inject_key(ev.get("key", ""))
            else:
                ok, err = False, "unknown input type"
        except Exception as e:
            ok, err = False, str(e)
        self._json(200, {"ok": ok, "error": err})



# ---------------------------------------------------------------------------
# 内置 TURN 中继（RFC 5766 最小实现，仅 TCP 传输，长期凭证 = 会话 sid/token）
# 用途：浏览器与发起方处于对称 NAT / 无法直连时，浏览器经本地桥接到本 TURN 做中继，
#       媒体仍为端到端 DTLS-SRTP 加密，本服务只转发加密后的 UDP 载荷。
# ---------------------------------------------------------------------------
_STUN_COOKIE = b"\x21\x12\xa4\x42"


def _stun_attr(t, v):
    pad = (-len(v)) % 4
    return struct.pack("!HH", t, len(v)) + v + b"\x00" * pad


def _stun_parse_attrs(body):
    out = []
    i = 0
    while i + 4 <= len(body):
        t, l = struct.unpack("!HH", body[i:i + 4])
        i += 4
        v = body[i:i + l]
        i += l + ((-l) % 4)
        out.append((t, v))
    return out


def _attr_get(attrs, t, default=None):
    for k, v in attrs:
        if k == t:
            return v
    return default


def _stun_xor_addr(ip, port):
    packed = socket.inet_aton(ip)
    x = bytes(a ^ b for a, b in zip(packed, _STUN_COOKIE))
    return struct.pack("!BBH", 0, 1, port ^ 0x2112) + x


def _stun_unxor_addr(v):
    if not v or len(v) < 8 or v[1] != 1:
        return None
    port = struct.unpack("!H", v[2:4])[0] ^ 0x2112
    ip = socket.inet_ntoa(bytes(a ^ b for a, b in zip(v[4:8], _STUN_COOKIE)))
    return ip, port


def _stun_mtype(method, cls):
    return (method & 0x000F) | ((method & 0x0070) << 1) | ((method & 0x0F80) << 2) | ((cls & 1) << 4) | ((cls & 2) << 7)


def _stun_decode_type(t):
    method = (t & 0x000F) | ((t >> 1) & 0x0070) | ((t >> 2) & 0x0F80)
    cls = ((t >> 4) & 1) | ((t >> 7) & 2)
    return method, cls


def _stun_pack(method, cls, tid, attrs, key=None):
    body = b"".join(_stun_attr(t, v) for t, v in attrs)
    typ = _stun_mtype(method, cls)
    if key is not None:
        hdr = struct.pack("!HHI12s", typ, len(body) + 24, 0x2112A442, tid)
        mac = hmac.new(key, hdr + body, hashlib.sha1).digest()
        body = body + _stun_attr(0x0008, mac)
    return struct.pack("!HHI12s", typ, len(body), 0x2112A442, tid) + body


def _turn_key(user, realm, password):
    return hashlib.md5(("%s:%s:%s" % (user, realm, password)).encode()).digest()


def _verify_mi(raw, key):
    if len(raw) < 24:
        return False
    length = struct.unpack("!H", raw[2:4])[0]
    end = 20 + length
    i = 20
    mi_off = None
    while i + 4 <= end:
        t, l = struct.unpack("!HH", raw[i:i + 4])
        if t == 0x0008:
            mi_off = i
            break
        i += 4 + l + ((-l) % 4)
    if mi_off is None or mi_off + 24 > len(raw):
        return False
    hdr = raw[:2] + struct.pack("!H", mi_off - 20 + 24) + raw[4:mi_off]
    mac = hmac.new(key, hdr, hashlib.sha1).digest()
    return hmac.compare_digest(mac, raw[mi_off + 4:mi_off + 24])


def _local_ip():
    try:
        p = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        p.connect(("192.0.2.1", 9))
        ip = p.getsockname()[0]
        p.close()
        if ip and not ip.startswith("127."):
            return ip
    except Exception:
        pass
    return "127.0.0.1"


class _TurnAlloc:
    def __init__(self, conn):
        self.conn = conn
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("0.0.0.0", 0))
        self.sock.settimeout(0.25)
        self.relay = (_local_ip(), self.sock.getsockname()[1])
        self.perms = set()
        self.channels = {}
        self.peer_to_ch = {}
        self.expires = time.time() + 600
        self.closed = False
        threading.Thread(target=self._udp_loop, name="assist-turn-alloc", daemon=True).start()

    def _udp_loop(self):
        while not self.closed:
            try:
                data, addr = self.sock.recvfrom(65535)
            except socket.timeout:
                if time.time() > self.expires:
                    self.close()
                continue
            except OSError:
                break
            ip, port = addr[0], addr[1]
            if ip not in self.perms:
                continue
            ch = self.peer_to_ch.get((ip, port))
            if ch is not None:
                pad = (-len(data)) % 4
                self.conn._send(struct.pack("!HH", ch, len(data)) + data + b"\x00" * pad)
            else:
                self.conn._send(_stun_pack(0x007, 1, os.urandom(12), [(0x0012, _stun_xor_addr(ip, port)), (0x0013, data)]))

    def close(self):
        self.closed = True
        try:
            self.sock.close()
        except OSError:
            pass


class TurnServer:
    """TURN over TCP 中继服务器：只接受长期凭证 username/password（每次协助会话的 sid/token）。"""

    def __init__(self, bind, port, username, password):
        self.username = username
        self.password = password
        self.realm = "stardust"
        self.nonces = set()
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind((bind, port))
        self.sock.listen(16)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self._accept_loop, name="assist-turn", daemon=True).start()

    def new_nonce(self):
        n = secrets.token_hex(12)
        self.nonces.add(n)
        if len(self.nonces) > 256:
            self.nonces = set(list(self.nonces)[-128:])
        return n

    def _accept_loop(self):
        while True:
            try:
                c, a = self.sock.accept()
            except OSError:
                break
            try:
                c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            TurnConn(self, c, a)


class TurnConn:
    def __init__(self, srv, sock, peer):
        self.srv = srv
        self.sock = sock
        self.peer = peer
        self.wlock = threading.Lock()
        self.alloc = None
        self.closed = False
        threading.Thread(target=self._loop, name="assist-turn-conn", daemon=True).start()

    def _send(self, data):
        with self.wlock:
            try:
                self.sock.sendall(data)
            except OSError:
                self.closed = True

    def _recv_exact(self, n):
        buf = b""
        while len(buf) < n:
            try:
                d = self.sock.recv(n - len(buf))
            except OSError:
                return None
            if not d:
                return None
            buf += d
        return buf

    def _key(self):
        return _turn_key(self.srv.username, self.srv.realm, self.srv.password)

    def _loop(self):
        try:
            while not self.closed:
                head = self._recv_exact(4)
                if not head:
                    break
                if 0x40 <= head[0] <= 0x7F:
                    ch, ln = struct.unpack("!HH", head)
                    data = self._recv_exact(ln) if ln else b""
                    if data is None:
                        break
                    pad = (-ln) % 4
                    if pad and self._recv_exact(pad) is None:
                        break
                    a = self.alloc
                    if a is not None and not a.closed:
                        peer = a.channels.get(ch)
                        if peer is not None and peer[0] in a.perms:
                            try:
                                a.sock.sendto(data, peer)
                            except OSError:
                                pass
                else:
                    rest = self._recv_exact(16)
                    if not rest:
                        break
                    typ, length = struct.unpack("!HH", head)
                    body = self._recv_exact(length) if length else b""
                    if body is None:
                        break
                    raw = head + rest + body
                    tid = rest[4:16]
                    try:
                        self._handle(raw, typ, tid)
                    except Exception as e:
                        try:
                            sys.stderr.write("[assist turn] %r\n" % (e,))
                        except Exception:
                            pass
        finally:
            self._close()

    def _close(self):
        self.closed = True
        if self.alloc is not None:
            self.alloc.close()
            self.alloc = None
        try:
            self.sock.close()
        except OSError:
            pass

    def _auth_ok(self, raw, attrs):
        user = _attr_get(attrs, 0x0006)
        mi = _attr_get(attrs, 0x0008)
        if user is None or mi is None:
            return False
        if user.decode("utf-8", "ignore") != self.srv.username:
            return False
        return _verify_mi(raw, self._key())

    def _challenge(self, method, tid):
        attrs = [
            (0x0009, b"\x00\x00" + struct.pack("!H", 0x0401) + b"Unauthorized"),
            (0x0014, self.srv.realm.encode()),
            (0x0015, self.srv.new_nonce().encode()),
        ]
        self._send(_stun_pack(method, 3, tid, attrs))

    def _err(self, method, tid, code, reason):
        ec = b"\x00\x00" + struct.pack("!H", ((code // 100) << 8) | (code % 100)) + reason.encode()
        self._send(_stun_pack(method, 3, tid, [(0x0009, ec)]))

    def _ok(self, method, tid, attrs):
        self._send(_stun_pack(method, 2, tid, attrs, self._key()))

    def _handle(self, raw, typ, tid):
        method, cls = _stun_decode_type(typ)
        attrs = _stun_parse_attrs(raw[20:])
        if cls == 1:
            if method == 0x006:  # Send indication
                a = self.alloc
                peer = _stun_unxor_addr(_attr_get(attrs, 0x0012) or b"")
                data = _attr_get(attrs, 0x0013) or b""
                if a is not None and not a.closed and peer and peer[0] in a.perms:
                    try:
                        a.sock.sendto(data, peer)
                    except OSError:
                        pass
            return
        if cls != 0:
            return
        if method == 0x001:  # Binding
            self._send(_stun_pack(0x001, 2, tid, [(0x0020, _stun_xor_addr(self.peer[0], self.peer[1]))]))
            return
        if method not in (0x003, 0x004, 0x008, 0x009):
            self._err(method, tid, 400, "Bad Request")
            return
        if not self._auth_ok(raw, attrs):
            self._challenge(method, tid)
            return
        if method == 0x003:  # Allocate
            rt = _attr_get(attrs, 0x0019)
            if rt is None or len(rt) != 4 or rt[0] != 17:
                self._err(0x003, tid, 442, "Unsupported Transport Protocol")
                return
            if self.alloc is None or self.alloc.closed:
                self.alloc = _TurnAlloc(self)
            a = self.alloc
            self._ok(0x003, tid, [
                (0x0016, _stun_xor_addr(*a.relay)),
                (0x0020, _stun_xor_addr(self.peer[0], self.peer[1])),
                (0x000D, struct.pack("!I", 600)),
            ])
            return
        if method == 0x004:  # Refresh
            a = self.alloc
            life = _attr_get(attrs, 0x000D)
            lifetime = struct.unpack("!I", life[:4])[0] if life and len(life) >= 4 else 600
            if a is None or a.closed:
                self._err(0x004, tid, 437, "Allocation Mismatch")
                return
            if lifetime == 0:
                a.close()
                self.alloc = None
                self._ok(0x004, tid, [(0x000D, struct.pack("!I", 0))])
            else:
                a.expires = time.time() + lifetime
                self._ok(0x004, tid, [(0x000D, struct.pack("!I", lifetime))])
            return
        if method == 0x008:  # CreatePermission
            a = self.alloc
            if a is None or a.closed:
                self._err(0x008, tid, 437, "Allocation Mismatch")
                return
            for v in attrs:
                if v[0] == 0x0012:
                    p = _stun_unxor_addr(v[1])
                    if p:
                        a.perms.add(p[0])
            self._ok(0x008, tid, [])
            return
        if method == 0x009:  # ChannelBind
            a = self.alloc
            if a is None or a.closed:
                self._err(0x009, tid, 437, "Allocation Mismatch")
                return
            chv = _attr_get(attrs, 0x000C)
            p = _stun_unxor_addr(_attr_get(attrs, 0x0012) or b"")
            if not chv or len(chv) < 2 or not p:
                self._err(0x009, tid, 400, "Bad Request")
                return
            ch = struct.unpack("!H", chv[:2])[0]
            if not (0x4000 <= ch <= 0x4FFF):
                self._err(0x009, tid, 400, "Bad Request")
                return
            a.channels[ch] = p
            a.peer_to_ch[p] = ch
            a.perms.add(p[0])
            self._ok(0x009, tid, [])
            return



# ---------------------------------------------------------------------------
# 公网配对中继客户端（demo 只转发小型信令/输入信封，桌面视频由 WebRTC P2P 承载）
# ---------------------------------------------------------------------------
RELAY_ALLOWED_PATHS = ("/rtc/status", "/rtc/offer", "/rtc/candidates", "/rtc/close", "/input", "/clipboard", "/config", "/health", "/frame")
RELAY_MAX_REPLY_BYTES = 512 * 1024


def _http_json(url, payload=None, timeout=15.0, headers=None):
    # 显式 UA：部分 CDN/WAF 会直接 403 默认的 Python-urllib User-Agent（Cloudflare 1010）
    hdrs = {"Accept": "application/json", "User-Agent": "StardustNet/1.0"}
    if headers:
        hdrs.update(headers)
    data = None
    if payload is not None:
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs, method="POST" if data is not None else "GET")
    try:
        with LOCAL_NO_PROXY.open(req, timeout=timeout) as r:
            raw = r.read()
            try:
                return r.status, json.loads(raw.decode("utf-8"))
            except Exception:
                return r.status, {"raw": raw.decode("utf-8", "replace")[:512]}
    except urllib.error.HTTPError as e:
        raw = e.read() if hasattr(e, "read") else b""
        try:
            j = json.loads(raw.decode("utf-8"))
        except Exception:
            j = {"ok": False, "error": "HTTP %s" % e.code}
        return e.code, j


def _write_relay_status(path, obj):
    if not path:
        return
    try:
        d = os.path.dirname(path)
        if d:
            os.makedirs(d, exist_ok=True)
        tmp = path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(obj, f, ensure_ascii=False)
        try:
            os.chmod(tmp, 0o600)
        except Exception:
            pass
        os.replace(tmp, path)
    except Exception:
        pass


def _relay_proxy_one(base, code, host_token, local_base, item):
    peer = str(item.get("from") or "")
    msg = item.get("msg") if isinstance(item.get("msg"), dict) else {}
    rid = str(msg.get("rid") or "")
    method = str(msg.get("method") or "GET").upper()
    path = str(msg.get("path") or "")
    body = msg.get("body")
    if not peer or not rid or method not in ("GET", "POST"):
        return
    clean = path.split("?", 1)[0]
    if clean not in RELAY_ALLOWED_PATHS:
        status, out = 403, {"ok": False, "error": "不允许的中继接口"}
    elif not path.startswith("/"):
        status, out = 400, {"ok": False, "error": "非法路径"}
    else:
        try:
            raw_body = None
            if method == "POST":
                raw_body = json.dumps(body if body is not None else {}, ensure_ascii=False).encode("utf-8")
            req = urllib.request.Request(
                local_base + path,
                data=raw_body,
                headers={"X-Stardust-Internal": RELAY_INTERNAL_TOKEN, "Content-Type": "application/json", "Accept": "application/json"},
                method=method,
            )
            try:
                with LOCAL_NO_PROXY.open(req, timeout=20) as r:
                    raw = r.read(RELAY_MAX_REPLY_BYTES + 1)
                    status = r.status
                    if len(raw) > RELAY_MAX_REPLY_BYTES:
                        out = {"ok": False, "error": "响应过大"}
                    else:
                        try:
                            out = json.loads(raw.decode("utf-8"))
                        except Exception:
                            out = {"ok": True, "raw": raw.decode("utf-8", "replace")[:256]}
            except urllib.error.HTTPError as e:
                status = e.code
                raw = e.read(8192) if hasattr(e, "read") else b""
                try:
                    out = json.loads(raw.decode("utf-8"))
                except Exception:
                    out = {"ok": False, "error": "HTTP %s" % status}
            except Exception as e:
                status, out = 502, {"ok": False, "error": "本地桌面服务错误: %s" % str(e)[:160]}
        except Exception as e:
            status, out = 400, {"ok": False, "error": str(e)[:160]}
    reply = {"rid": rid, "status": status, "body": out}
    try:
        _http_json(base + "/api/remote/rpc", {
            "op": "send", "code": code, "peer": "host", "token": host_token,
            "to": peer, "msg": reply,
        }, timeout=10.0)
    except Exception:
        pass


def _ctl_atomic(path, obj):
    try:
        d = os.path.dirname(path)
        if d:
            os.makedirs(d, exist_ok=True)
        tmp = path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(obj, f, ensure_ascii=False)
        os.replace(tmp, path)
    except Exception:
        pass


def _relay_ctl_process(base, code, host_token, ctl_dir, pending):
    """处理桌面端写入的审批命令（cmd-<peer>.json），并同步待确认列表。"""
    if not ctl_dir:
        return
    try:
        names = [n for n in os.listdir(ctl_dir) if n.startswith("cmd-") and n.endswith(".json")]
    except Exception:
        names = []
    changed = False
    for n in names:
        fp = os.path.join(ctl_dir, n)
        try:
            with open(fp, "r", encoding="utf-8") as f:
                cmd = json.load(f)
        except Exception:
            cmd = {}
        peer = str(cmd.get("peer") or "")
        allow = bool(cmd.get("allow", False))
        try:
            os.remove(fp)
        except Exception:
            pass
        if not peer:
            continue
        try:
            st, j = _http_json(base + "/api/remote/rpc", {
                "op": "approve", "code": code, "peer": peer, "token": host_token, "allow": allow,
            }, timeout=10.0)
            if st == 200 and j.get("ok"):
                pending.pop(peer, None)
                changed = True
        except Exception:
            pass
    if changed:
        _ctl_atomic(os.path.join(ctl_dir, "relay-pending.json"), {"pending": list(pending.values())})


def relay_loop(port, code, relay_url, status_file, ctl_dir=""):
    pending = {}

    def publish_pending():
        if not ctl_dir:
            return
        items = sorted(pending.values(), key=lambda x: x.get("ts", 0))
        _ctl_atomic(os.path.join(ctl_dir, "relay-pending.json"), {"pending": items})

    base = relay_url.rstrip("/")
    local_base = "http://127.0.0.1:%d" % port
    sys.stderr.write("[assist relay] starting code=%s url=%s\n" % (code, base))
    sys.stderr.flush()

    def register():
        last = "无法连接配对服务"
        for i in range(6):
            try:
                st, j = _http_json(base + "/api/remote/rpc", {
                    "op": "register", "code": code, "name": platform.node() or "home-pc",
                }, timeout=10.0)
                if st == 200 and j.get("ok") and j.get("host_token"):
                    return j["host_token"], ""
                last = str(j.get("error") or ("HTTP %s" % st))
                if st in (400, 409):
                    return "", last
            except Exception as e:
                last = str(e)[:160]
            time.sleep(min(4.0, 1.0 + i * 0.6))
        return "", last

    host_token, err = register()
    if not host_token:
        sys.stderr.write("[assist relay] register failed: %s\n" % err)
        sys.stderr.flush()
        _write_relay_status(status_file, {"ok": False, "error": err})
        return
    _write_relay_status(status_file, {"ok": True, "code": code, "public_url": base + "/m"})
    consecutive_errors = 0
    if ctl_dir:
        _ctl_atomic(os.path.join(ctl_dir, "relay-pending.json"), {"pending": []})
    while True:
        try:
            _relay_ctl_process(base, code, host_token, ctl_dir, pending)
            st, j = _http_json(base + "/api/remote/rpc", {
                "op": "poll", "code": code, "peer": "host", "token": host_token, "wait": 3,
            }, timeout=15.0)
            if st in (403, 404):
                # 中继重启或房间过期：重新注册同一编号
                nt, ne = register()
                if not nt:
                    _write_relay_status(status_file, {"ok": False, "error": ne or "配对已失效"})
                    time.sleep(3.0)
                    continue
                host_token = nt
                _write_relay_status(status_file, {"ok": True, "code": code, "public_url": base + "/m"})
                continue
            if st != 200 or not j.get("ok"):
                consecutive_errors += 1
                time.sleep(min(3.0, 0.5 * consecutive_errors))
                continue
            consecutive_errors = 0
            for item in j.get("messages") or []:
                if item.get("from") == "system":
                    m = item.get("msg") if isinstance(item.get("msg"), dict) else {}
                    if m.get("kind") == "join_request" and m.get("peer"):
                        peer = str(m.get("peer"))
                        pending[peer] = {"peer": peer, "name": str(m.get("name") or "手机/远程查看器")[:48],
                                         "ts": time.time(), "host_name": platform.node() or "home-pc"}
                        publish_pending()
                    continue
                _relay_proxy_one(base, code, host_token, local_base, item)
            if ctl_dir:
                _relay_ctl_process(base, code, host_token, ctl_dir, pending)
        except Exception:
            time.sleep(1.5)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--bind", default="127.0.0.1")
    ap.add_argument("--turn-port", type=int, default=0, help="内置 TURN 中继 TCP 端口（0=不启用）")
    ap.add_argument("--turn-user", default="", help="TURN 用户名（会话 sid）")
    ap.add_argument("--turn-pass", default="", help="TURN 密码（会话 token）")
    ap.add_argument("--mobile-code", default="", help="手机远程配对码（设置后所有接口需登录）")
    ap.add_argument("--relay-url", default="", help="公网配对中继地址，例如 https://sdn.51pwn.com")
    ap.add_argument("--relay-code", default="", help="在中继上登记的随机编号")
    ap.add_argument("--relay-status-file", default="", help="中继注册结果状态文件（供子模块读取）")
    ap.add_argument("--relay-ctl-dir", default="", help="公网配对审批控制目录（待确认列表/批准/拒绝）")
    ap.add_argument("--view-only", action="store_true", help="仅查看模式：手机只能看画面，不能控制鼠标键盘或传文件")
    ap.add_argument("--native-url", default="", help="Rust 原生媒体引擎地址（127.0.0.1:port）")
    ap.add_argument("--native-token", default="", help="Rust 原生媒体引擎一次性访问令牌")
    args = ap.parse_args()
    global NATIVE_URL, NATIVE_TOKEN
    NATIVE_URL = str(args.native_url or "").strip()
    NATIVE_TOKEN = str(args.native_token or "").strip()
    if args.mobile_code:
        set_mobile_code(args.mobile_code)
    global MOBILE_VIEW_ONLY
    MOBILE_VIEW_ONLY = bool(args.view_only)
    if args.turn_port > 0 and args.turn_user and args.turn_pass:
        try:
            ts = TurnServer(args.bind, args.turn_port, args.turn_user, args.turn_pass)
            sys.stderr.write("[assist turn] listening on %s:%d\n" % (args.bind, ts.port))
        except Exception as e:
            sys.stderr.write("[assist turn] start failed: %r\n" % (e,))
    CAPTURE.start()
    srv = ThreadingHTTPServer((args.bind, args.port), Handler)
    srv.daemon_threads = True
    if args.relay_url and args.relay_code:
        threading.Thread(target=relay_loop, args=(args.port, args.relay_code, args.relay_url, args.relay_status_file, args.relay_ctl_dir), daemon=True).start()
    try:
        srv.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        srv.server_close()


if __name__ == "__main__":
    main()