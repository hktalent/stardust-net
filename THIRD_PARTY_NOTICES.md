# Third-Party Notices / 第三方声明

星尘之网（Stardust Net）整体按 **AGPL-3.0** 发布，完整许可证见仓库根目录 [`LICENSE`](LICENSE)。

本项目在远程协助原生媒体引擎中参考并适配了 RustDesk 项目的部分实现。以下说明保留原项目版权与许可证信息；修改部分仍按 AGPL-3.0 发布。

## RustDesk

- 项目：RustDesk — https://github.com/rustdesk/rustdesk
- 参考提交：`0e8cfbf58014652b21589ca1d21eb95dd99fd469`（2027-01-01 拉取）
- 许可证：GNU Affero General Public License v3.0（仓库根目录 `LICENCE`；GitHub 识别为 `AGPL-3.0`）
- 本次适配的文件与范围：
  - `libs/scrap/src/quartz/capturer.rs`、`config.rs`、`frame.rs`、`ffi.rs`
  - 适配位置：`plugins/assist/src/native.rs`
  - 内容：CGDisplayStream 推流抓屏（含 IOSurface 读取、显示流属性字典、dispatch queue 回调、BGRA 像素布局）的 FFI 与线程模型。
  - 修改说明：合并进星尘之网的本地回环媒体服务；改为 Rust `block` 回调 + `std::sync` 状态同步；编码输出改为 ImageIO JPEG；未复制 RustDesk 的 protobuf、连接协议、Flutter UI 或品牌资源。
- 适配日期：2027-01-02。

### scrap（RustDesk `libs/scrap` 上游）

- 项目：scrap — https://github.com/quadrupleslap/scrap
- 许可证：MIT License
- 版权：Copyright (c) 2017 Ram <quadrupleslap@gmail.com>
- 说明：RustDesk `libs/scrap` 的 macOS CGDisplayStream 实现基于 scrap，本项目仅参考其公开的 CGDisplayStream/IOSurface 调用方式并重新实现 FFI 绑定。

### enigo（输入注入参考）

- 项目：enigo — https://github.com/enigo-rs/enigo
- 许可证：MIT License
- 版权：Copyright (c) 2017 pythoneer
- 说明：本项目原生输入注入参考了 RustDesk vendored `libs/enigo` 的 macOS 键码与 CGEvent 用法；当前 `plugins/assist/src/native.rs` 为独立 FFI 实现，未直接拷贝 enigo 源文件。

### MIT License 文本（适用于上述 scrap / enigo 部分）

```text
MIT License

Copyright (c) 2017 pythoneer
Copyright (c) 2017 Ram <quadrupleslap@gmail.com>

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## 其他 Rust 依赖

`Cargo.lock` 中列出的第三方 crate 各自保留其原始许可证；`block`、`serde`、`serde_json` 等与 AGPL-3.0 兼容（MIT / Apache-2.0 / BSD 类）。新增依赖时应在发布前复核其许可证并在本文件登记。


## VideoToolbox 说明

`plugins/assist/src/native.rs` 中的 VideoToolbox H.264 编码器直接调用 macOS 系统框架（VideoToolbox / CoreVideo / CoreMedia / Accelerate）实现，未复制 `rustdesk-org/hwcodec` 源码；编码接口按 Apple 公开头文件声明。


## Rust WebRTC 依赖（webrtc-rs）

- 项目：webrtc-rs — https://github.com/webrtc-rs/webrtc
- 使用 crate：`webrtc` 0.22.0-alpha.2 及其子 crate（`rtc`、`rtc-ice`、`rtc-dtls`、`rtc-srtp`、`rtc-sctp`、`rtc-rtp` 等）
- 许可证：MIT / Apache-2.0 双许可（与本项目 AGPL-3.0 兼容）
- 用途：`plugins/assist/src/native_rtc.rs` 中以库形式使用，实现原生 ICE / DTLS-SRTP / H.264 RTP / SCTP DataChannel，未修改其源码。
