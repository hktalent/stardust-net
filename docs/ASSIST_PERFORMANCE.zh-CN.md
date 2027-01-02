# 远程协助性能专项 · Rust 原生媒体引擎

目标：把远程协助的抓屏、图像编码与输入注入从 Python 子进程 / `screencapture` / `osascript` 热路径迁到 Rust，先建立可用的原生基线，再向硬件编码与 60fps 演进。

> 许可证：星尘之网整体已改为 **AGPL-3.0**；macOS 推流抓屏适配自 RustDesk `libs/scrap/quartz`（参考提交 `0e8cfbf58014652b21589ca1d21eb95dd99fd469`）。版权与 MIT/AGPL 说明见仓库根目录 `LICENSE`、`THIRD_PARTY_NOTICES.md`。

## 当前已落地（第一阶段）

**Rust 原生媒体服务**（`plugins/assist/src/native.rs`，随 `assist` 子模块编译进插件进程）：

- 仅回环监听 `127.0.0.1` 随机端口，每个会话一个一次性随机访问令牌 `X-Stardust-Native`；`/health` 可在无令牌下探活，其它接口无令牌返回 403。
- macOS 抓屏：优先使用 **CGDisplayStream 推流抓屏**（适配自 RustDesk `libs/scrap/quartz`）：系统在屏幕变化时推送 IOSurface，回调里复制一次 BGRA，再交给编码线程；不可用时回退 `CGDisplayCreateImage` 拉取式抓屏。
- JPEG 编码：ImageIO `CGImageDestination`（`public.jpeg`），支持按 `max_width` 用位图上下文缩放后编码，质量 10–100 可调。
- 输入注入：CoreGraphics `CGEvent` 原生注入鼠标移动/左右中键点击（支持双击/三击）/滚轮、应用级组合键、Unicode 文本；不再经过 `cliclick` / `osascript` / `xdotool`。
- 接口：
  - `GET /health`：引擎、模式、尺寸、帧序号、是否仅查看、辅助功能是否已授权。
  - `GET /frame?wait=ms`：返回最新 JPEG（`image/jpeg`，带 `X-Stardust-Width/Height/Seq`）。
  - `GET /stream?fps=`：`multipart/x-mixed-replace` 原生 MJPEG 流。
  - `POST /input`：`{"type":"move|click|scroll|key|type", ...}`；仅查看模式固定返回 403。
  - `POST /config`：`{"fps":1..60,"max_width":0..7680,"quality":10..100}`，帧率上限已从 15 提升到 30（服务本身支持 60）。
- 权限提示：抓屏未授权时 `/health` 返回具体错误，抓屏线程自动降频等待授权；输入未授权「辅助功能」时返回明确错误。

**接入方式**：

1. 插件启动会话时优先启动 Rust 原生媒体服务，把 `--native-url` 与 `--native-token` 传给 Python 控制面助手；启动失败或非 macOS 平台自动回退原助手。
2. Python 控制面继续保留 WebRTC/文件/剪贴板/中继/权限层，但抓屏管线 `ScreenCapture` 优先从 `/stream` 读取原生 MJPEG 帧，再喂给现有 `/stream`、`/h264`、`/frame` 与 WebRTC 出口。
3. `/input` 的鼠标、键盘、文字事件经 `native_input()` 委托给 Rust 原生服务，失败会返回原生层错误（权限、仅查看等）。

## 当前实测基线（本机 macOS，release 构建，合成/真实屏幕测试）

| 项目 | 结果 |
|---|---|
| 拉取式 2880×1800 抓屏 + JPEG(q78)（回退路径） | 首次约 314ms（含预热），稳定约 111–129ms/帧，约 8fps |
| 缩放到 1280×800 + JPEG(q78)（回退路径） | 约 142–149ms/帧（先全屏抓取再缩放编码） |
| **CGDisplayStream 推流 + BGRA→JPEG(q78)（`native_bench`，抖动鼠标触发画面变化）** | 50 帧/5.04s ≈ **9.9fps**，约 **101ms/帧**，约 3.9MB/s |
| JPEG 编码器（64×48 合成位图 → 32 宽） | 单元测试通过 |
| 端到端本机 MJPEG 流（`native_bench 4`） | 2880×1800 全屏约 8.9fps（36 帧/4.07s，约 3.5MB/s，113ms/帧） |
| 权限/令牌/仅查看拦截 | Rust 单元测试 + Python 集成测试通过 |

结论：**推流抓屏已把抓屏开销降下来（屏幕静止时零抓屏帧），但整体帧率仍被 ImageIO 软件 JPEG 编码限制在约 10fps，尚未达到 RustDesk 的 60fps/低延迟档位**。下一步必须接入 VideoToolbox 硬件 H.264（可参考 RustDesk `libs/scrap/common/hwcodec.rs` 与 `rustdesk-org/hwcodec`）与原生 WebRTC/RTP，不再用 JPEG 作为主路径。

## 下一阶段（达到/超过 RustDesk 性能档位）

1. **抓屏继续演进**：已接入 RustDesk 的 CGDisplayStream/IOSurface 推流；后续按需升级 ScreenCaptureKit（`SCStream`），处理多显示器与脏区域。
2. **硬件编码**：引入/移植 RustDesk `hwcodec` 的 VideoToolbox H.264（`VTCompressionSession`，优先硬编）替代 ImageIO JPEG；保留 JPEG 仅作低带宽回退。
3. **原生 WebRTC**：Rust 侧 RTP/H.264 打包与拥塞控制，中继只做无法直连时的降级；输入走低延迟 DataChannel。
4. **Windows/Linux 原生实现**：DXGI Desktop Duplication + NVENC/QSV/AMF，PipeWire/X11 + VAAPI；当前这两平台仍回退原助手。
5. **压测**：已提供原生端到端基准 `cargo run --release -p stardust-plugin-assist --example native_bench -- 5`；下一阶段接入 1080p30/60 分辨率档位、网络抖动与丢包，验收目标：1080p60 观测 ≥55fps、局域网 P95 ≤80ms、跨城直连 P95 ≤150ms。

## 验证命令

```bash
cargo test -p stardust-plugin-assist --lib
python3 bench/test_assist_native_engine.py
python3 bench/test_assist_mobile.py
python3 bench/test_assist_permissions.py
python3 bench/test_demo_remote_relay.py
cargo run --release -p stardust-plugin-assist --example native_bench -- 5
```

真实屏幕抓屏单测 `native::platform::tests::captures_real_screen_when_permitted` 在已授予“屏幕录制”权限的 macOS 上运行并打印每帧耗时；无权限环境会自动跳过。
