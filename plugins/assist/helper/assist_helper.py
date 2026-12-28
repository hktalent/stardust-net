#!/usr/bin/env python3
"""
星尘之网 · 远程协助本地网关（assist 子模块内置）

由 assist 子模块在本机随机端口启动，只监听 127.0.0.1：
- GET /              浏览器查看器（全屏画面 + 鼠标/键盘操作）
- GET /stream        MJPEG 实时画面流（兼容）
- GET /h264          H.264 低带宽画面流（ffmpeg ultrafast/zerolatency，fragmented MP4）
- POST /input        注入鼠标/键盘事件
- GET /clipboard     读取被协助机器剪贴板文本（仅经加密 P2P 会话访问）
- POST /clipboard    写入被协助机器剪贴板文本
- GET /health        就绪探测

画面与输入注入按平台尽力而为（不依赖第三方 Python 包）：
- macOS：screencapture 抓屏；cliclick（若已安装）或 osascript/System Events 注入
- Linux：scrot / ImageMagick import 抓屏；xdotool 注入
- Windows：PowerShell 抓屏与 user32 输入注入

安全：仅绑定回环地址；外部只能通过星尘之网 assist 子模块的加密 P2P 流（会话 sid + 一次性 token 校验）访问。
"""
import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SYS = platform.system()
LOCK = threading.Lock()
LAST_FRAME = {"jpeg": b"", "w": 0, "h": 0, "ts": 0.0}
XFER_DIR = os.environ.get("STARDUST_ASSIST_DIR") or os.path.join(os.path.expanduser("~"), "Downloads", "StardustAssist")
# 文件大小默认上限：当前磁盘空闲空间的 2/3；可用 STARDUST_ASSIST_MAX_BYTES 或 STARDUST_ASSIST_DISK_PERCENT 修改。
XFER_DISK_PERCENT = int(os.environ.get("STARDUST_ASSIST_DISK_PERCENT", "66") or "66")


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
# 精度/帧率可调：默认 8 FPS、原始分辨率；可通过环境变量或 URL 参数降低分辨率/帧率以节省带宽。
CFG = {
    "max_width": int(os.environ.get("STARDUST_ASSIST_MAX_WIDTH", "0") or "0"),
    "fps": float(os.environ.get("STARDUST_ASSIST_FPS", "8") or "8"),
    "quality": int(os.environ.get("STARDUST_ASSIST_QUALITY", "0") or "0"),
}
VIEWER_HTML = r"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>星尘之网 · 远程协助</title>
<style>
:root{color-scheme:dark}
body{margin:0;background:#0b0f1a;color:#e8ebf5;font:13px/1.4 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;height:100vh;display:flex;flex-direction:column}
header{display:flex;align-items:center;gap:10px;padding:8px 12px;background:#121829;border-bottom:1px solid #26304a;flex:none}
header b{font-size:14px}.dot{width:8px;height:8px;border-radius:50%;background:#f5b942}.dot.ok{background:#3ddc97}
#stage{flex:1;min-height:0;display:grid;place-items:center;background:#05070d;overflow:hidden;position:relative}
#screen{max-width:100%;max-height:100%;object-fit:contain;cursor:crosshair;user-select:none;-webkit-user-drag:none}
#msg{position:absolute;left:50%;top:50%;transform:translate(-50%,-50%);color:#8b96b0;font-size:14px}
#kb{padding:8px 12px;display:flex;gap:8px;align-items:center;background:#121829;border-top:1px solid #26304a;flex:none}
#kb input{flex:1;min-width:0;background:#0b0f1a;border:1px solid #26304a;border-radius:8px;color:#e8ebf5;padding:7px 9px;font-size:13px}
#kb button{background:#4a3fd6;border:none;color:#fff;border-radius:8px;padding:7px 14px;cursor:pointer}
#kb select{background:#0b0f1a;border:1px solid #26304a;border-radius:8px;color:#e8ebf5;padding:7px 9px;font-size:13px}
a{color:#8ea8ff}
.hint{color:#8b96b0;font-size:12px}
</style></head><body>
<header><b>星尘之网 · 远程协助</b><span class="dot" id="dot"></span><span class="hint" id="state">正在连接画面…</span><span style="margin-left:auto" class="hint">左键点击 / 双击 / 右键；下方输入框发送键盘文字</span></header>
<div id="stage"><img id="screen" alt="" draggable="false"><video id="screen-v" autoplay muted playsinline style="display:none;max-width:100%;max-height:100%;object-fit:contain;cursor:crosshair;user-select:none"></video><div id="msg">等待对方画面…</div></div>
<div id="kb"><span class="hint">画面：</span><button onclick="useMjpeg()">MJPEG（兼容）</button><button onclick="useH264()">H.264（低带宽）</button><button onclick="useMSE()">H.264·MSE</button><button onclick="useRTC()">WebRTC（低延迟）</button><span class="hint" id="codec">MJPEG</span></div>
<div id="kb"><span class="hint">键盘输入：</span><input id="text" placeholder="输入文字后回车发送到对方系统"><button onclick="sendText()">发送</button><button onclick="sendSpecial('enter')">回车</button><button onclick="sendSpecial('esc')">Esc</button></div>
<div id="kb" style="border-top:none"><span class="hint">剪贴板：</span><input id="clip" placeholder="读取/发送文本到对方剪贴板"><button onclick="getClip()">读取对方</button><button onclick="setClip()">发送到对方</button></div>
<div id="kb" style="border-top:none"><span class="hint">文件传输：</span><input id="file" type="file" style="flex:0 1 260px"><button onclick="sendFile()">发送到对方</button><select id="remoteFiles" style="flex:1;min-width:80px"><option value="">对方文件（点击刷新）</option></select><button onclick="listFiles()">刷新</button><button onclick="getFile()">下载所选</button></div>
<script>
const img=document.getElementById('screen');
const dot=document.getElementById('dot'), st=document.getElementById('state'), msg=document.getElementById('msg');
img.onload=()=>{ msg.style.display='none'; dot.classList.add('ok'); st.textContent='实时画面已连接（鼠标点击可操作对方桌面）'; };
img.onerror=()=>{ st.textContent='画面流重连中…'; };
const vid=document.getElementById('screen-v'), codecEl=document.getElementById('codec');
img.src='/stream?ts='+Date.now();
function useH264(){ stopMse(); stopRtc(); img.style.display='none'; vid.style.display=''; vid.dataset.on='1'; codecEl.textContent='H.264'; vid.src='/h264?ts='+Date.now(); vid.onloadeddata=()=>{ msg.style.display='none'; dot.classList.add('ok'); st.textContent='H.264 实时画面已连接'; }; }
function useMjpeg(){ stopMse(); stopRtc(); vid.dataset.on=''; vid.style.display='none'; img.style.display=''; codecEl.textContent='MJPEG'; img.src='/stream?ts='+Date.now(); }
let mseAbort=null, mseTimer=null, rtcPc=null, rtcSid=null;
function stopMse(){ if(mseAbort){ mseAbort.abort(); mseAbort=null; } if(mseTimer){ clearTimeout(mseTimer); mseTimer=null; } }
function stopRtc(){ if(rtcPc){ try{ rtcPc.close(); }catch(e){} rtcPc=null; } if(rtcSid){ fetch('/rtc/close',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:rtcSid})}).catch(()=>{}); rtcSid=null; } }
// MSE 播放器：把 /h264 的 fMP4 分片送入 MediaSource，浏览器硬件解码播放（无插件）。
function useMSE(){
  if(!window.MediaSource){ st.textContent='当前浏览器不支持 MSE'; return; }
  stopRtc(); stopMse(); img.style.display='none'; vid.dataset.on='1'; vid.style.display=''; codecEl.textContent='H.264·MSE';
  const ms=new MediaSource(), url=URL.createObjectURL(ms);
  vid.src=url; vid.muted=true; vid.play().catch(()=>{});
  ms.addEventListener('sourceopen',()=>{
    let sb; try{ sb=ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"'); }catch(e){ st.textContent='MSE 不支持 H.264: '+e; return; }
    const queue=[]; let busy=false;
    function pump(){ if(busy||!queue.length||sb.updating) return; busy=true; try{ sb.appendBuffer(queue.shift()); }catch(e){ busy=false; st.textContent='MSE 追加失败，重连中'; return; } }
    sb.addEventListener('updateend',()=>{ busy=false; if(!sb.buffered.length || vid.currentTime < sb.buffered.end(sb.buffered.length-1)-2){ vid.currentTime=Math.max(0,sb.buffered.end(sb.buffered.length-1)-1.2); } pump(); });
    (async function loop(){
      mseAbort=new AbortController();
      try{
        const r=await fetch('/h264?ts='+Date.now(),{signal:mseAbort.signal});
        if(!r.ok||!r.body) throw new Error('HTTP '+r.status);
        msg.style.display='none'; dot.classList.add('ok'); st.textContent='H.264·MSE 已连接（MediaSource 分片播放）';
        const rd=r.body.getReader();
        while(true){ const {done,value}=await rd.read(); if(done) break; queue.push(value); if(queue.length>16) queue.shift(); pump(); }
      }catch(e){ if(e.name!=='AbortError'){ st.textContent='MSE 流中断，3 秒后重连…'; } }
      if(mseAbort){ mseTimer=setTimeout(()=>{ try{ms.endOfStream();}catch(e){} useMSE(); },3000); }
    })();
  });
}
// WebRTC：通过 /rtc/offer 完成 SDP 信令交换 + Trickle ICE，远端屏幕作为真实视频轨道到达 <video>。
async function useRTC(){
  stopMse(); stopRtc(); img.style.display='none'; vid.dataset.on='1'; vid.style.display=''; codecEl.textContent='WebRTC';
  try{
    const pc=new RTCPeerConnection({iceServers:[{urls:'stun:stun.l.google.com:19302'}]}); rtcPc=pc;
    pc.addTransceiver('video',{direction:'recvonly'});
    pc.ontrack=e=>{ vid.srcObject=e.streams[0]||new MediaStream([e.track]); vid.play().catch(()=>{}); msg.style.display='none'; dot.classList.add('ok'); st.textContent='WebRTC 实时画面已连接（ICE 直连/中继）'; };
    pc.onconnectionstatechange=()=>{ st.textContent='WebRTC 状态: '+pc.connectionState; if(pc.connectionState==='failed'){ st.textContent='WebRTC 失败（ICE 未打通，尝试配置 TURN）'; } };
    const cands=[];
    pc.onicecandidate=e=>{ if(e.candidate){ cands.push({candidate:e.candidate.candidate,sdpMid:e.candidate.sdpMid,sdpMLineIndex:e.candidate.sdpMLineIndex}); if(rtcSid){ fetch('/rtc/candidates',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:rtcSid,candidates:[cands[cands.length-1]]})}).catch(()=>{}); } } };
    const offer=await pc.createOffer(); await pc.setLocalDescription(offer);
    // 等本地 ICE 收集（最多 3 秒），随后做 SDP Offer/Answer 信令交换
    await new Promise(res=>{ let n=0; const t=setInterval(()=>{ if(pc.iceGatheringState==='complete'||++n>30){ clearInterval(t); res(); } },100); });
    const r=await fetch('/rtc/offer',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sdp:pc.localDescription.sdp,type:pc.localDescription.type})}).then(x=>x.json());
    if(!r.ok) throw new Error(r.error||'信令失败');
    rtcSid=r.sid;
    await pc.setRemoteDescription({type:r.type,sdp:r.sdp});
    if(cands.length) await fetch('/rtc/candidates',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({sid:r.sid,candidates:cands})}).catch(()=>{});
    st.textContent='WebRTC 信令完成，等待 ICE 连通…';
  }catch(e){ st.textContent='WebRTC 失败: '+(e.message||e); }
}
function send(ev){ return fetch('/input',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(ev)}).catch(()=>{}); }
function norm(e){ const el=(vid.dataset.on==='1')?vid:img; const r=el.getBoundingClientRect(); return {x:Math.max(0,Math.min(1,(e.clientX-r.left)/r.width)),y:Math.max(0,Math.min(1,(e.clientY-r.top)/r.height))}; }
for(const el of [img,vid]){
el.addEventListener('click',e=>{ const p=norm(e); send({type:'click',x:p.x,y:p.y,button:e.button,count:1}); });
el.addEventListener('dblclick',e=>{ const p=norm(e); send({type:'click',x:p.x,y:p.y,button:0,count:2}); });
el.addEventListener('contextmenu',e=>{ e.preventDefault(); const p=norm(e); send({type:'click',x:p.x,y:p.y,button:2,count:1}); });
let mv=0; el.addEventListener('mousemove',e=>{ const now=Date.now(); if(now-mv<120) return; mv=now; const p=norm(e); send({type:'move',x:p.x,y:p.y}); });
}
function sendText(){ const el=document.getElementById('text'); const v=el.value; if(!v) return; send({type:'type',text:v}); el.value=''; }
function sendSpecial(k){ send({type:'key',key:k}); }
async function getClip(){ try{ const r=await fetch('/clipboard').then(x=>x.json()); if(r.ok){ document.getElementById('clip').value=r.text||''; try{ await navigator.clipboard.writeText(r.text||''); }catch(e){} st.textContent='已读取对方剪贴板（并尝试写入本地剪贴板）'; }else st.textContent='读取失败: '+(r.error||''); }catch(e){ st.textContent='读取失败'; } }
async function listFiles(){ try{ const r=await fetch('/file').then(x=>x.json()); const sel=document.getElementById('remoteFiles'); sel.innerHTML='<option value="">对方文件（点击刷新）</option>'; (r.files||[]).forEach(f=>{ const o=document.createElement('option'); o.value=f.name; o.textContent=f.name+' ('+Math.ceil(f.size/1024)+' KB)'; sel.appendChild(o); }); st.textContent='对方文件 '+(r.files||[]).length+' 个'; }catch(e){ st.textContent='刷新失败'; } }
function getFile(){ const v=document.getElementById('remoteFiles').value; if(!v){ st.textContent='请先刷新并选择文件'; return; } const a=document.createElement('a'); a.href='/file?name='+encodeURIComponent(v); a.download=v; document.body.appendChild(a); a.click(); a.remove(); st.textContent='已开始下载 '+v; }
async function sendFile(){ const f=document.getElementById('file').files[0]; if(!f){ st.textContent='请先选择本地文件'; return; } st.textContent='正在发送 '+f.name+' …'; try{ const r=await fetch('/file?name='+encodeURIComponent(f.name),{method:'POST',headers:{'Content-Type':'application/octet-stream'},body:f}).then(x=>x.json()); st.textContent=r.ok?('已发送 '+f.name+' 到对方'):('发送失败: '+(r.error||'')); if(r.ok) listFiles(); }catch(e){ st.textContent='发送失败'; } }
async function setClip(){ const v=document.getElementById('clip').value; try{ const r=await fetch('/clipboard',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({text:v})}).then(x=>x.json()); st.textContent=r.ok?'已发送到对方剪贴板':'发送失败: '+(r.error||''); }catch(e){ st.textContent='发送失败'; } }
document.getElementById('text').addEventListener('keydown',e=>{ if(e.key==='Enter'){ e.preventDefault(); sendText(); } });
</script></body></html>"""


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
    if CFG.get("quality", 0) > 0:
        args += ["-s", "formatOptions", str(max(10, min(100, int(CFG["quality"]))))]
    if len(args) > 1:
        args += [path]
        run(args, timeout=4)


def grab_frame(max_width=0):
    """抓取一帧屏幕 JPEG，返回 (bytes, w, h)。w/h 为 0 表示未知。"""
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
    px, py = int(x * dims()[0]), int(y * dims()[1])
    if SYS == "Darwin" and shutil.which("cliclick"):
        run(["cliclick", f"m:{px},{py}"], timeout=2)
    elif SYS == "Linux" and shutil.which("xdotool"):
        run(["xdotool", "mousemove", str(px), str(py)], timeout=2)
    elif SYS == "Windows":
        ps = "Add-Type -Namespace W -Name U -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int x,int y);';[W.U]::SetCursorPos(%d,%d)|Out-Null" % (px, py)
        run(["powershell", "-NoProfile", "-Command", ps], timeout=2)


def inject_key(key):
    key = (key or "").lower()
    if SYS == "Darwin":
        code = {"enter": 36, "esc": 53, "tab": 48, "delete": 51, "space": 49}.get(key)
        if code is not None:
            run(["osascript", "-e", f'tell application "System Events" to key code {code}'], timeout=3)
        else:
            run(["osascript", "-e", f'tell application "System Events" to keystroke "{key}"'], timeout=3)
    elif SYS == "Linux" and shutil.which("xdotool"):
        k = {"enter": "Return", "esc": "Escape", "tab": "Tab", "delete": "BackSpace", "space": "space"}.get(key, key)
        run(["xdotool", "key", k], timeout=2)
    elif SYS == "Windows":
        ps = "Add-Type -AssemblyName System.Windows.Forms;[System.Windows.Forms.SendKeys]::SendWait('%s')" % (
            "{ENTER}" if key == "enter" else ("{ESC}" if key == "esc" else key)
        )
        run(["powershell", "-NoProfile", "-Command", ps], timeout=3)


def inject_text(text):
    text = str(text or "")[:2000]
    if not text:
        return False, ""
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



def h264_stream(handler, max_w, fps):
    """用 ffmpeg 把抓屏 JPEG 管道的画面实时编码为 H.264 fragmented MP4 输出。无 ffmpeg 返回 False。"""
    ff = shutil.which("ffmpeg")
    if not ff:
        return False
    fps = max(1.0, min(15.0, float(fps)))
    handler.send_response(200)
    handler.send_header("Content-Type", "video/mp4")
    handler.send_header("Cache-Control", "no-store")
    handler.send_header("Connection", "close")
    handler.end_headers()
    cmd = [ff, "-hide_banner", "-loglevel", "error", "-f", "image2pipe", "-vcodec", "mjpeg", "-framerate", str(fps), "-fflags", "nobuffer", "-flags", "low_delay", "-i", "-",
           "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "baseline", "-level", "3.1", "-pix_fmt", "yuv420p",
           "-g", str(max(1, int(fps * 2))), "-b:v", "1200k", "-movflags", "frag_keyframe+empty_moov+default_base_moof", "-frag_duration", "200000", "-flush_packets", "1", "-f", "mp4", "pipe:1"]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    stop = threading.Event()

    def feeder():
        try:
            while not stop.is_set():
                data, _, _ = grab_frame(max_w)
                if data:
                    proc.stdin.write(data)
                    proc.stdin.flush()
                time.sleep(max(0.0, 1.0 / fps))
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

    def err_reader():
        try:
            for line in proc.stderr:
                sys.stderr.write("[assist h264 ffmpeg] " + line.decode("utf-8", "replace"))
        except Exception:
            pass

    threading.Thread(target=err_reader, daemon=True).start()
    t = threading.Thread(target=feeder, daemon=True)
    t.start()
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



# ---------------------------------------------------------------------------
# WebRTC：信令（Offer/Answer + Trickle ICE）与真实视频轨道（aiortc）
# ---------------------------------------------------------------------------
try:
    import asyncio as _asyncio
    from aiortc import RTCPeerConnection as _RTCPeerConnection, RTCSessionDescription as _RTCSessionDescription, RTCIceCandidate as _RTCIceCandidate, VideoStreamTrack as _VideoStreamTrack, RTCConfiguration as _RTCConfiguration, RTCIceServer as _RTCIceServer
    import av as _av
    HAS_WEBRTC = True
except Exception as _rtc_err:  # aiortc 是可选的：未安装时退化为仅信令/ICE 交换
    HAS_WEBRTC = False
    _RTC_IMPORT_ERR = repr(_rtc_err)


def ice_servers_cfg():
    """ICE 服务器来自环境变量 STARDUST_ASSIST_ICE_SERVERS（逗号分隔的 stun:/turn: URL）；
    TURN 凭据来自 STARDUST_ASSIST_TURN_USER / STARDUST_ASSIST_TURN_PASS。"""
    raw = os.environ.get("STARDUST_ASSIST_ICE_SERVERS", "stun:stun.l.google.com:19302")
    urls = [u.strip() for u in raw.split(",") if u.strip()]
    out = []
    if urls and HAS_WEBRTC:
        user = os.environ.get("STARDUST_ASSIST_TURN_USER", "")
        pwd = os.environ.get("STARDUST_ASSIST_TURN_PASS", "")
        try:
            out.append(_RTCIceServer(urls=urls, username=user or None, credential=pwd or None))
        except Exception:
            out.append(_RTCIceServer(urls=urls))
    return out


if HAS_WEBRTC:
    class ScreenTrack(_VideoStreamTrack):
        """把抓屏帧作为 WebRTC 视频轨道：每帧 JPEG -> av.VideoFrame -> 浏览器 <video>。"""
        kind = "video"

        def __init__(self):
            super().__init__()
            self._stopped = threading.Event()
            self._max_w = int(CFG.get("max_width", 0) or 0)
            self._fps = max(1.0, min(15.0, float(CFG.get("fps", 8) or 8)))

        async def recv(self):
            if self._stopped.is_set():
                raise Exception("track stopped")
            t0 = time.time()
            data, _, _ = await _asyncio.to_thread(grab_frame, self._max_w)
            if not data:
                await _asyncio.sleep(0.2)
                return await self.recv()
            try:
                with _av.open(__import__("io").BytesIO(data)) as container:
                    frame = next(container.decode(video=0))
                    frame = frame.reformat(format="yuv420p")
            except Exception:
                await _asyncio.sleep(0.1)
                return await self.recv()
            delay = 1.0 / self._fps - (time.time() - t0)
            if delay > 0:
                await _asyncio.sleep(delay)
            return frame

        def stop(self):
            self._stopped.set()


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

    def submit(self, coro, timeout=15):
        fut = _asyncio.run_coroutine_threadsafe(coro, self.loop)
        return fut.result(timeout=timeout)

    async def _offer(self, sid, sdp, typ):
        pc = self.sessions.get(sid)
        if pc is not None:
            await pc.close()
        pc = _RTCPeerConnection(configuration=_RTCConfiguration(iceServers=ice_servers_cfg()))
        self.sessions[sid] = pc
        candidates = []
        pc.on("icecandidate", lambda c: candidates.append(c))
        pc.on("connectionstatechange", lambda: sys.stderr.write("[assist rtc] %s state=%s\n" % (sid, pc.connectionState)) if pc.connectionState in ("failed", "closed") else None)
        if HAS_WEBRTC:
            pc.addTrack(ScreenTrack())
        await pc.setRemoteDescription(_RTCSessionDescription(sdp=sdp, type=typ or "offer"))
        ans = await pc.createAnswer()
        await pc.setLocalDescription(ans)
        # 等待 ICE 候选收集（最多 3 秒），把候选直接嵌进 Answer SDP；同时保留 Trickle 端点
        for _ in range(30):
            if pc.iceGatheringState == "complete":
                break
            await _asyncio.sleep(0.1)
        return sid, self.sessions[sid].localDescription.sdp

    def offer(self, sid, sdp, typ="offer"):
        return self.submit(self._offer(sid, sdp, typ))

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

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == "/rtc/status":
            self._send(200, "application/json", json.dumps({"ok": True, "webrtc": HAS_WEBRTC, "ice_servers": os.environ.get("STARDUST_ASSIST_ICE_SERVERS", "stun:stun.l.google.com:19302"), "sessions": len(_rtc.sessions) if _rtc else 0}).encode("utf-8"))
            return
        if path == "/clipboard":
            ok, text = get_clipboard()
            body = json.dumps({"ok": ok, "text": text if ok else "", "error": "" if ok else text}).encode("utf-8")
            self._send(200 if ok else 500, "application/json", body)
            return
        if path == "/file":
            qs = {}
            if "?" in self.path:
                for kv in self.path.split("?", 1)[1].split("&"):
                    if "=" in kv:
                        k, v = kv.split("=", 1)
                        from urllib.parse import unquote
                        qs[unquote(k)] = unquote(v)
            name = qs.get("name", "")
            if not name:
                files = []
                try:
                    for n in os.listdir(xfer_dir()):
                        fp = os.path.join(xfer_dir(), n)
                        if os.path.isfile(fp):
                            files.append({"name": n, "size": os.path.getsize(fp), "mtime": int(os.path.getmtime(fp) * 1000)})
                except Exception:
                    pass
                files.sort(key=lambda x: x["name"])
                self._send(200, "application/json", json.dumps({"ok": True, "dir": xfer_dir(), "files": files, "max_bytes": max_xfer_bytes()}).encode("utf-8"))
                return
            safe = safe_xfer_name(name)
            fp = os.path.join(xfer_dir(), safe) if safe else None
            if not fp or not os.path.isfile(fp):
                self._send(404, "application/json", b'{"ok":false,"error":"file not found"}')
                return
            try:
                size = os.path.getsize(fp)
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(size))
                self.send_header("Content-Disposition", "attachment; filename*=UTF-8''" + __import__("urllib.parse").parse.quote(safe))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                with open(fp, "rb") as fh:
                    while True:
                        chunk = fh.read(65536)
                        if not chunk:
                            break
                        self.wfile.write(chunk)
            except Exception:
                pass
            return
        if path == "/health":
            self._send(200, "application/json", json.dumps({"ok": True, "platform": SYS}).encode())
            return
        if path == "/":
            self._send(200, "text/html; charset=utf-8", VIEWER_HTML.encode("utf-8"))
            return
        if path == "/h264":
            qs = {}
            if "?" in self.path:
                for kv in self.path.split("?", 1)[1].split("&"):
                    if "=" in kv:
                        k, v = kv.split("=", 1)
                        qs[k] = v
            try:
                max_w = int(qs.get("max", CFG.get("max_width", 0)) or 0)
                fps = float(qs.get("fps", CFG.get("fps", 8)) or 8)
            except Exception:
                max_w, fps = 0, 8.0
            if not h264_stream(self, max_w, fps):
                self._send(503, "application/json", b'{"ok":false,"error":"ffmpeg/libx264 unavailable"}')
            return
        if path == "/stream":
            # 可选参数：?max=1280 限制画面宽度（降低精度/带宽）；?fps=8 限制帧率。
            qs = {}
            if "?" in self.path:
                for kv in self.path.split("?", 1)[1].split("&"):
                    if "=" in kv:
                        k, v = kv.split("=", 1)
                        qs[k] = v
            try:
                max_w = int(qs.get("max", CFG.get("max_width", 0)) or 0)
            except Exception:
                max_w = 0
            try:
                fps = float(qs.get("fps", CFG.get("fps", 8)) or 8)
            except Exception:
                fps = 8.0
            max_w = max(0, min(3840, max_w))
            fps = max(1.0, min(30.0, fps))
            self.send_response(200)
            self.send_header("Content-Type", "multipart/x-mixed-replace; boundary=stardustframe")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.end_headers()
            prev = b""
            try:
                while True:
                    t0 = time.time()
                    data, _, _ = grab_frame(max_w)
                    if data:
                        # 静态画面去重：与上一帧字节相同则不再写网络（浏览器保持上一帧），显著降低静默桌面带宽。
                        if data != prev:
                            prev = data
                            self.wfile.write(b"--stardustframe\r\nContent-Type: image/jpeg\r\nContent-Length: " + str(len(data)).encode() + b"\r\n\r\n")
                            self.wfile.write(data)
                            self.wfile.write(b"\r\n")
                            self.wfile.flush()
                        time.sleep(max(0.0, 1.0 / fps - (time.time() - t0)))
                    else:
                        time.sleep(0.4)
            except Exception:
                return
        self._send(404, "application/json", b'{"ok":false,"error":"not found"}')

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        if path in ("/rtc/offer", "/rtc/candidates", "/rtc/close"):
            try:
                n = int(self.headers.get("Content-Length", "0") or 0)
                if n < 0 or n > 2 * 1024 * 1024:
                    raise ValueError("body too large")
                body = json.loads(self.rfile.read(n).decode("utf-8") or "{}")
            except Exception as e:
                self._send(400, "application/json", json.dumps({"ok": False, "error": str(e)}).encode())
                return
            if path == "/rtc/close":
                if _rtc: _rtc.close(body.get("sid", ""))
                self._send(200, "application/json", b'{"ok":true}')
                return
            if _rtc is None:
                self._send(503, "application/json", json.dumps({"ok": False, "error": "WebRTC 媒体未启用：请安装 aiortc（pip install aiortc）", "detail": _RTC_IMPORT_ERR if 'RTC' in dir() else ''}).encode())
                return
            try:
                if path == "/rtc/offer":
                    sid, answer_sdp = _rtc.offer(body.get("sid") or ("v-" + __import__("secrets").token_hex(6)), body.get("sdp", ""), body.get("type", "offer"))
                    self._send(200, "application/json", json.dumps({"ok": True, "sid": sid, "type": "answer", "sdp": answer_sdp}).encode("utf-8"))
                else:
                    added = _rtc.add_candidates(body.get("sid", ""), body.get("candidates") or [])
                    self._send(200, "application/json", json.dumps({"ok": True, "added": added}).encode("utf-8"))
            except Exception as e:
                self._send(500, "application/json", json.dumps({"ok": False, "error": str(e)}).encode("utf-8"))
            return
        if path == "/file":
            qs = {}
            if "?" in self.path:
                for kv in self.path.split("?", 1)[1].split("&"):
                    if "=" in kv:
                        k, v = kv.split("=", 1)
                        from urllib.parse import unquote
                        qs[unquote(k)] = unquote(v)
            safe = safe_xfer_name(qs.get("name", ""))
            if not safe:
                self._send(400, "application/json", b'{"ok":false,"error":"invalid file name"}')
                return
            try:
                n = int(self.headers.get("Content-Length", "0") or 0)
                if n < 0 or n > max_xfer_bytes():
                    raise ValueError("file too large (limit %d bytes, set STARDUST_ASSIST_MAX_BYTES to change)" % max_xfer_bytes())
                tmp = os.path.join(xfer_dir(), ".upload-" + __import__("secrets").token_hex(8) + ".part")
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
                dest = os.path.join(xfer_dir(), safe)
                os.replace(tmp, dest)
                self._send(200, "application/json", json.dumps({"ok": True, "name": safe, "size": got}).encode("utf-8"))
            except Exception as e:
                try:
                    if 'tmp' in locals() and os.path.exists(tmp):
                        os.remove(tmp)
                except Exception:
                    pass
                self._send(500, "application/json", json.dumps({"ok": False, "error": str(e)}).encode("utf-8"))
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
            self._send(200 if ok else 500, "application/json", json.dumps({"ok": ok, "error": err}).encode("utf-8"))
            return
        if path != "/input":
            self._send(404, "application/json", b'{"ok":false,"error":"not found"}')
            return
        try:
            n = int(self.headers.get("Content-Length", "0") or 0)
            if n <= 0 or n > 65536:
                raise ValueError("bad length")
            ev = json.loads(self.rfile.read(n).decode("utf-8", errors="replace"))
        except Exception:
            self._send(400, "application/json", b'{"ok":false,"error":"bad json"}')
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
                inject_key(ev.get("key", ""))
            else:
                ok, err = False, "unknown input type"
        except Exception as e:
            ok, err = False, str(e)
        self._send(200, "application/json", json.dumps({"ok": ok, "error": err}).encode("utf-8"))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--bind", default="127.0.0.1")
    args = ap.parse_args()
    srv = ThreadingHTTPServer((args.bind, args.port), Handler)
    srv.daemon_threads = True
    try:
        srv.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        srv.server_close()


if __name__ == "__main__":
    main()