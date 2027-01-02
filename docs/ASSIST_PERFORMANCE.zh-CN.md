# 远程协助性能专项 · Rust 原生媒体引擎（VideoToolbox H.264 + 原生 RTP / WebRTC 预编码轨）

目标：把远程协助的抓屏、图像编码、RTP 打包与输入注入从 Python 子进程 / `screencapture` / `osascript` 热路径迁到 Rust，性能向 RustDesk 的硬件编码 60fps 档位看齐。

> 许可证：星尘之网整体已改为 **AGPL-3.0**；macOS 推流抓屏适配自 RustDesk `libs/scrap/quartz`（参考提交 `0e8cfbf58014652b21589ca1d21eb95dd99fd469`）。VideoToolbox 编码器直接调用 Apple 系统框架实现，未复制 `rustdesk-org/hwcodec` 源码。版权与 MIT/AGPL 说明见仓库根目录 `LICENSE`、`THIRD_PARTY_NOTICES.md`。

## 当前已落地（第二阶段）

**Rust 原生媒体服务**（`plugins/assist/src/native.rs`，随 `assist` 子模块编译进插件进程）：

- 仅回环监听 `127.0.0.1` 随机端口，每个会话一个一次性随机访问令牌 `X-Stardust-Native`；`/health` 可无令牌探活，其它接口无令牌 403。
- macOS 抓屏：**CGDisplayStream / IOSurface 推流抓屏**（适配自 RustDesk `libs/scrap/quartz`）；系统在屏幕变化时推 IOSurface，回调内复制 BGRA；不可用时回退 `CGDisplayCreateImage` 拉取式抓屏。
- **VideoToolbox 硬件 H.264 编码**：
  - `VTCompressionSessionCreate` 指定 H.264 (`avc1`) 并优先硬件编码（`kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder`）；读取 `kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder` 上报 `videotoolbox-h264-hw` / `videotoolbox-h264-sw`。
  - 低延迟参数：`kVTCompressionPropertyKey_RealTime=true`、`kVTCompressionPropertyKey_AllowFrameReordering=false`（无 B 帧）、`kVTProfileLevel_H264_Baseline_AutoLevel`、`kVTCompressionPropertyKey_ExpectedFrameRate`、`kVTCompressionPropertyKey_MaxKeyFrameInterval(2×fps)` / `MaxKeyFrameIntervalDuration(2s)`、`kVTCompressionPropertyKey_AverageBitRate`。
  - 编码输入为 `CVPixelBuffer`（32BGRA）；`max_width` 小于源宽时用 Accelerate `vImageScale_ARGB8888` 缩放。
  - 输出回调解析 `CMFormatDescription` 中的 SPS/PPS 与 AVCC 长度前缀 NAL，转成带 4 字节起始码的 Annex-B（关键帧前附 SPS/PPS），同时保留 AVCC 供 fMP4 封装。
- **JPEG 编码与抓屏/H.264 解耦**：ImageIO JPEG 移到独立工作线程，只保留最新待编码帧；硬件 H.264 主循环不再被约 100ms 的软件 JPEG 编码阻塞；MJPEG / `/frame` 仍作为低带宽回退。
- **三条 H.264 出口**（同一份 VideoToolbox 码流）：
  - `GET /h264`：**fMP4（ftyp+moov 初始化段 + 逐帧 moof/mdat）**，浏览器 MSE `video/mp4` 直接播放；响应头 `X-Stardust-Codec`（由 SPS 生成，如 `avc1.42001F`）、`X-Stardust-Encoder`。
  - `GET /h264/annexb`：Annex-B 预编码帧流（13 字节帧头 `flags u8 | len u32 | pts_ms i64` + 数据），供 Python WebRTC 轨道直接以 `av.Packet` 交给 aiortc H.264 打包器，**跳过 JPEG 解码 + libx264 重编码**。
  - `GET /rtp`：**原生 RTP（H.264 over RTP，RFC 6184）**，单 NAL 与 FU-A 分片，Marker 位标记帧尾，Payload Type 96，90kHz 时钟；每个 RTP 包前加 4 字节大端长度用于流式传输。
  - `GET /h264/info`：返回是否就绪、codec、宽高、编码器模式、是否硬件编码与支持的传输列表。
- 输入注入：CoreGraphics `CGEvent` 原生注入鼠标移动/左右中键点击（支持双击/三击）/滚轮、应用级组合键、Unicode 文本；不再经过 `cliclick` / `osascript` / `xdotool`。
- 其它接口：
  - `GET /health`：引擎、抓屏模式、H.264 模式/错误/客户端数、尺寸、帧序号、仅查看、辅助功能是否授权。
  - `GET /frame?wait=ms`：最新 JPEG（`image/jpeg`，带 `X-Stardust-Width/Height/Seq`）。
  - `GET /stream?fps=`：`multipart/x-mixed-replace` 原生 MJPEG 流。
  - `POST /input`：`{"type":"move|click|scroll|key|type", ...}`；仅查看模式 403。
  - `POST /config`：`{"fps":1..60,"max_width":0..7680,"quality":10..100,"bitrate_kbps":200..60000}`。
- 权限提示：抓屏未授权时 `/health` 返回具体错误并降频等待授权；输入未授权「辅助功能」时返回明确错误。

**接入方式**：

1. 插件启动会话时优先启动 Rust 原生媒体服务，把 `--native-url` 与 `--native-token` 传给 Python 控制面助手；启动失败或非 macOS 平台自动回退原助手。
2. Python 控制面保留 WebRTC/文件/剪贴板/中继/权限层：
   - `GET /h264` 优先把 Rust 原生 fMP4 流转发给浏览器（MSE），原生未就绪时才回退 `ffmpeg/libx264`；
   - `GET /h264/info` 透传原生编码器信息，桌面查看器按实际 `codec` 创建 `SourceBuffer`；
   - `/rtc/offer` 创建 WebRTC 会话时优先使用 `NativeScreenTrack`：读取 `GET /h264/annexb`，把每帧封装成带 90kHz PTS 的 `av.Packet` 返回给 aiortc，由 aiortc 完成 H.264 over RTP 打包、ICE、DTLS-SRTP；原生不可用时回退原 `ScreenTrack`（JPEG 解码 + libx264）。
3. `/input` 的鼠标、键盘、文字事件经 `native_input()` 委托给 Rust 原生服务，失败返回原生层错误（权限、仅查看等）。

## 当前实测基线（本机 macOS x86_64，2880×1800 主屏，release 构建，抖动鼠标触发画面变化）

| 项目 | 结果 |
|---|---|
| 拉取式 2880×1800 抓屏 + JPEG(q78)（回退路径，debug 单测） | 稳定约 111–129ms/帧，约 8fps |
| CGDisplayStream 推流 + ImageIO JPEG(q78)（上一阶段） | 约 9.9fps，101ms/帧，3.9MB/s |
| **VideoToolbox H.264 硬件编码 + fMP4（`native_bench 4 h264`，全屏 2880×1800，60fps 上限，8Mbps）** | **55.9fps**，18ms/帧，约 952KB/s（实测码率约 7.6Mbps），`videotoolbox-h264-hw` |
| **Annex-B 预编码帧流（`native_bench 4 annexb`）** | **56.8fps**，18ms/帧，约 953KB/s |
| **原生 RTP 打包流（`native_bench 4 rtp`）** | **56.0fps**，18ms/帧，约 961KB/s |
| 本机 MJPEG 流（解耦 JPEG 线程后，`native_bench 4 mjpeg`） | 40.7fps（每帧仍为 ImageIO 软件编码，仅作回退） |
| WebRTC 环回（aiortc 客户端，960×600，VideoToolbox 预编码轨直通） | 成功连通并解码 `yuv420p` 帧，服务端日志 `video track: rust-videotoolbox-h264 (avc1.42001F, hw=True)` |
| 单测 / 集成测试 | `cargo test -p stardust-plugin-assist --lib`（12 项）、`bench/test_assist_videotoolbox.py` 全部通过 |

结论：全屏 2880×1800 硬件 H.264 已从上一阶段约 9.9fps 提升到 **约 56fps**（受测试脚本 60fps 上限与鼠标抖动频率影响），码率约 7.6Mbps；抓屏 + 编码主路径已不再是瓶颈，接近 60fps 档位。当前 WebRTC 传输层仍复用 aiortc（ICE/DTLS-SRTP/TURN），但视频编码与 RTP 负载已由原生硬件码流直通，不再做 JPEG 解码与 libx264 软件重编码。

## 下一阶段

1. **原生 WebRTC 传输层（可选）**：把 `/rtp` 接入 Rust ICE/DTLS-SRTP（或 webrtc-rs）替代 aiortc，进一步降低 Python 进程转发与拥塞控制开销；当前 `/rtp` 已可直接对接原生播放器/MSE。
2. **码率自适应与拥塞控制**：根据 RTT/丢包/队列动态调整 VideoToolbox 目标码率与 MaxKeyFrameInterval；弱网优先降低码率而非降帧率。
3. **音频与输入 DataChannel**：补齐远程声音、剪贴板同步、组合键直接注入（已有 CGEvent 组合键）。
4. **ScreenCaptureKit 多显示器 / 脏区域**：支持显示器选择与 Retina 缩放策略。
5. **Windows/Linux 原生实现**：DXGI Desktop Duplication + NVENC/QSV/AMF，PipeWire/X11 + VAAPI；当前这两平台仍回退原助手。
6. **压测**：1080p30/60 与 4K 分辨率档位、网络抖动与丢包；验收目标：1080p60 观测 ≥55fps、局域网 P95 ≤80ms、跨城直连 P95 ≤150ms（当前本机环回已达成 60fps 档位与约 18ms/帧编码节拍）。

## 验证命令

```bash
cargo test -p stardust-plugin-assist --lib
python3 bench/test_assist_videotoolbox.py
python3 bench/test_assist_native_engine.py
python3 bench/test_assist_mobile.py
python3 bench/test_assist_permissions.py
python3 bench/test_demo_remote_relay.py
cargo run --release -p stardust-plugin-assist --example native_bench -- 5 h264
cargo run --release -p stardust-plugin-assist --example native_bench -- 5 annexb
cargo run --release -p stardust-plugin-assist --example native_bench -- 5 rtp
cargo run --release -p stardust-plugin-assist --example native_bench -- 5
```

真实屏幕抓屏与 VideoToolbox 编码单测在已授予“屏幕录制”权限的 macOS 上运行；无权限环境会自动跳过或返回明确错误。`bench/test_assist_videotoolbox.py` 需要 macOS 屏幕录制权限与 `aiortc`/`av`（已随项目测试环境提供），在其它平台自动 SKIP。
