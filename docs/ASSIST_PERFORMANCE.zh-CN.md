# 远程协助性能专项 · Rust 原生媒体引擎（VideoToolbox H.264 + Rust 原生 WebRTC）

目标：把远程协助的抓屏、图像编码、RTP 打包、WebRTC 传输与输入注入从 Python 子进程 / `screencapture` / `osascript` / aiortc 热路径迁到 Rust，性能向 RustDesk 的硬件编码 60fps 档位看齐。

> 许可证：星尘之网整体为 **AGPL-3.0**；macOS 推流抓屏适配自 RustDesk `libs/scrap/quartz`（参考提交 `0e8cfbf58014652b21589ca1d21eb95dd99fd469`）。VideoToolbox 编码器直接调用 Apple 系统框架实现，未复制 `rustdesk-org/hwcodec` 源码。原生 WebRTC 使用 MIT/Apache-2.0 的 `webrtc-rs`（`webrtc = 0.22.0-alpha.2`）。版权说明见 `LICENSE`、`THIRD_PARTY_NOTICES.md`。

## 一、已落地能力（截至第三阶段）

### 1. Rust 原生媒体服务（`plugins/assist/src/native.rs`）

- 仅回环监听 `127.0.0.1` 随机端口，每个会话一个一次性随机访问令牌 `X-Stardust-Native`；`/health` 可无令牌探活，其它接口无令牌 403。
- macOS 抓屏：**CGDisplayStream / IOSurface 推流抓屏**（适配自 RustDesk `libs/scrap/quartz`）；不可用时回退 `CGDisplayCreateImage` 拉取式抓屏。
- **VideoToolbox 硬件 H.264 编码**：实时低延迟、无 B 帧、Baseline AutoLevel，读取 `kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder` 上报 `videotoolbox-h264-hw` / `videotoolbox-h264-sw`。
- **单次拷贝缩放编码**：`VtEncoder::encode_into` 在目标 `CVPixelBuffer` 上用 Accelerate `vImageScale_ARGB8888` 直接缩放（同尺寸走整块 `memcpy`），不再分配中间缩放帧、不再二次拷贝。
- **多显示器**：`CGGetActiveDisplayList` 枚举；`GET /displays` 返回 `{count, active:[{index,id,main,width,height,x,y}], mode}`；`POST /config {"display": n}` 运行时切换，抓屏循环重建 `CGDisplayStream`（`capture_mode` 变为 `rust-cgdisplaystream#n`）。
- **JPEG 按需编码**：仅当最近 4 秒内存在 `/frame` 或 `/stream` 请求时才编码 JPEG/MJPEG，没有 JPEG 观看方时完全跳过，避免与 H.264 争抢 CPU（弱网/旧浏览器回退仍可用）。
- **AIMD 码率控制**（`AimdRateController`）：依据 RTP 写入耗时（>60ms 记为拥塞）与丢帧反馈，每 ≥1 秒调整一次：拥塞 ×0.8，健康 +10%（至少 +100kbps），范围 `[min,max]`；`POST /config` 设置 `bitrate_kbps` 时同步 `set_bounds(bitrate, max(300, bitrate/6), bitrate×2)`；`GET /rtc/status` 返回 `target_kbps / samples / drops / congested`。
- **强制关键帧**：收到 `/rtc/offer` 与会话进入 `connected` 时都置 `force_key`，VideoToolbox 立即输出 IDR；`VtEncoder::set_bitrate` 每帧应用当前 AIMD 目标码率。
- 三条 H.264 出口仍保留：`GET /h264`（fMP4，MSE 播放）、`GET /h264/annexb`（Annex-B 帧流）、`GET /rtp`（原生 H.264 over RTP，RFC 6184）。
- 输入注入：CoreGraphics `CGEvent` 原生注入鼠标/滚轮/组合键/Unicode 文本。

### 2. Rust 原生 WebRTC（`plugins/assist/src/native_rtc.rs`）

- 基于 `webrtc-rs` 的 `PeerConnection`，Rust 内完成 **ICE / DTLS-SRTP / SRTP / SCTP**，不依赖 Python aiortc；aiortc 仅作回退。
- 信令接口（与 aiortc 路径兼容）：
  - `POST /rtc/offer`：`{sid, sdp, type, ice_servers?, codec?, max_width?, fps?}`，生成携带 host ICE 候选的 Answer；返回 `engine: "rust-webrtc"`。
  - `POST /rtc/candidates`：补充远端 ICE 候选。
  - `POST /rtc/close`：关闭会话并释放 H.264 客户端计数。
  - `GET /rtc/status`：`{engine:"rust-webrtc", sessions, detail:{sid:{state,frames,bytes,last_write_ms,connected,age_s}}}`。
- 视频发送：`RtcSession` 只保留最新帧（丢旧帧），Tokio 持久运行时上串行 `TrackLocalStaticSample::sample_writer(ssrc, negotiated_pt).write_sample(...)`；payload type 取 Answer 协商值（避免 PT 不匹配）。写入耗时反馈给 AIMD。
- **DataChannel**（由观看端在 Offer 中创建，服务端只接收，避免仅视频 Offer 无 application m-line 时 Answer 无法凭空加通道）：
  - `input`（`ordered:false, maxRetransmits:2`）：JSON 输入事件，转为 `platform::inject_event`；仅查看模式丢弃并记录。
  - `clipboard`：`{"type":"get"}` → 回复 `{"type":"clipboard","text":...}`；`{"type":"set","text":...}` 写入本机剪贴板（macOS 使用 `pbpaste`/`pbcopy`，不拼接 shell，文本走 stdin）。
- **ICE 配置**：请求 `ice_servers` 或环境变量 `STARDUST_ASSIST_ICE_SERVERS`、`STARDUST_ASSIST_TURN_USER/PASS`；本机地址可用 `STARDUST_ASSIST_RTC_IP` 覆盖（默认 UDP connect 8.8.8.8 获取本机出网 IP）。
- 关键实现经验：webrtc-rs 的 `TokioRuntime::spawn` 依赖持久 Tokio 运行时上下文，所有 `block_on` 前需 `tokio_rt.enter()`，发送任务用 `Handle::spawn`；`RTCPeerConnectionState::Display` 输出小写 `connected`。

### 3. 接入方式

1. 插件启动会话时优先启动 Rust 原生媒体服务，把 `--native-url` 与 `--native-token` 传给 Python 控制面助手；启动失败或非 macOS 平台自动回退原助手。
2. `/rtc/offer` 先尝试 `POST native /rtc/offer`（同步 `max_width`/`fps`/码率），成功返回 `engine:"rust-webrtc"`；失败才回退 aiortc。
3. 桌面查看器（`assist_helper.py` 内嵌页）与手机端 `deploy/demo/site/m.html` 在 `createOffer` 前创建 `input` / `clipboard` DataChannel；通道打开后输入事件走 DataChannel，否则回退 `fetch('/input')`。
4. `/h264`、`/h264/info`、`/frame`、`/stream` 等保持原有兼容；JPEG 回退路径不变。

## 二、实测基线

### A. 隔离媒体流水线（`native_bench`，release，2880×1800 全屏，鼠标抖动触发画面变化，60fps 上限，8Mbps）

| 项目 | 结果 |
|---|---|
| 拉取式 2880×1800 抓屏 + JPEG(q78)（回退路径，debug 单测） | 约 111–129ms/帧，约 8fps |
| CGDisplayStream 推流 + ImageIO JPEG(q78)（第一阶段） | 约 9.9fps，101ms/帧，3.9MB/s |
| **VideoToolbox H.264 + fMP4（`native_bench 4 h264`）** | **55.9fps**，18ms/帧，约 7.6Mbps，`videotoolbox-h264-hw` |
| **Annex-B 预编码帧流（`native_bench 4 annexb`）** | **56.8fps**，18ms/帧 |
| **原生 RTP 打包流（`native_bench 4 rtp`）** | **56.0fps**，18ms/帧 |

### B. 端到端压力测试（`bench/stress_assist_media.py`）

测试条件：`native_serve` + Rust WebRTC，客户端为 aiortc（接收 RTP→解码校验 `yuv420p` 帧）；屏幕由 60fps 浮动动画窗口持续触发更新（Swift `bench/anim_window.swift`）；每档 5 秒窗口，统计服务端 `/rtc/status` 发送帧率与客户端解码帧率。

| 档位（输入编码尺寸） | 目标 fps / 码率 | 服务端发送 fps | 客户端解码 fps | 实测码率 | 帧间隔 P95 | 连接耗时 |
|---|---|---|---|---|---|---|
| 1080p30（1920×1200） | 30 / 6000kbps | 25.4 | 28.0 | 6.33Mbps | 49.2ms | 0.11s |
| 1080p60（1920×1200） | 60 / 10000kbps | 35.8 | 26.3 | 7.61Mbps | 62.0ms | 0.12s |
| 3K30（2880×1800） | 30 / 16000kbps | 25.3 | 26.6 | 6.85Mbps | 60.2ms | 0.11s |

说明：
- 端到端帧率主要受 macOS 合成桌面更新频率与 CGDisplayStream 回调/拷贝路径限制（空闲桌面只在画面变化时出帧；纯鼠标抖动约 3fps，合成动画窗口约 25–38fps），并非编码器瓶颈（隔离流水线可达 56fps）。
- 客户端收到的帧均完整解码，无花屏；高码率突发下 AIMD 拥塞反馈会把 AIMD 目标降到约 4.5–6Mbps 后回升。
- 与 RustDesk（硬件编码 30/60fps 档）相比：1080p 档可达 30fps 观感，但 60fps 档与 4K 档仍有差距；下一步见下节。

### C. 测试覆盖

| 测试 | 结果 |
|---|---|
| `cargo test -p stardust-plugin-assist --lib` | 14 项通过（含 AIMD 退避/恢复、边界约束单测） |
| `python3 bench/test_assist_videotoolbox.py` | 通过：fMP4/Annex-B/RTP、helper 代理、Rust WebRTC 解码 3 帧 `yuv420p`、`engine=rust-webrtc`、`input`/`clipboard` DataChannel 打开且剪贴板回复 |
| `python3 bench/stress_assist_media.py` | 通过：3 个分辨率/帧率档位达标（见上表） |
| `python3 bench/test_assist_native_engine.py` | 通过 |
| `python3 bench/test_assist_mobile.py` | 通过 |
| `python3 bench/test_assist_cli_viewer.py` | 通过 |
| `python3 bench/test_assist_permissions.py` | 通过（仅查看/完全控制） |
| `python3 bench/test_demo_remote_relay.py` | 通过 |

## 三、下一阶段（仍待补齐）

1. **ScreenCaptureKit 抓屏**：替换 CGDisplayStream，利用 SCStream 的脏区域/最小帧间隔/音频输出，进一步降低回调拷贝与合成开销，目标端到端 1080p60 ≥50fps。
2. **音频**：系统声音采集（ScreenCaptureKit audio / CoreAudio tap）→ Opus 编码 → RTP 独立音频轨，并在查看器提供静音/音量控制。
3. **Windows / Linux 原生实现**：DXGI Desktop Duplication + NVENC/QSV/AMF，PipeWire/X11 + VAAPI；当前这两平台仍回退 Python 助手（Docker Demo 内也只提供中继与回退画面）。
4. **网络弱网压测**：用 `tc netem`/代理注入 1–5% 丢包与 50–150ms RTT，验证 NACK/重传与 AIMD 在跨城链路上的恢复曲线。
5. **真机验证**：手机 Safari / 桌面 Chrome 的 DataChannel 输入、剪贴板权限与多显示器切换需在真实浏览器中回归（当前自动化覆盖为 aiortc 客户端）。

## 四、验证命令

```bash
cargo test -p stardust-plugin-assist --lib
python3 bench/test_assist_videotoolbox.py
python3 bench/stress_assist_media.py
python3 bench/test_assist_native_engine.py
python3 bench/test_assist_mobile.py
python3 bench/test_assist_cli_viewer.py
python3 bench/test_assist_permissions.py
python3 bench/test_demo_remote_relay.py
cargo run --release -p stardust-plugin-assist --example native_serve
cargo run --release -p stardust-plugin-assist --example native_bench -- 5 h264
```

真实屏幕抓屏与 VideoToolbox 编码单测在已授予“屏幕录制”权限的 macOS 上运行；无权限环境会自动跳过或返回明确错误。压力测试需要 macOS（VideoToolbox/CGDisplayStream）与 `aiortc`/`av`，其它平台自动 SKIP。
