# 远程协助 · 命令行原生查看器

浏览器页受浏览器快捷键限制，`assist join/connect` 提供一个独立的原生窗口查看器，直接按「对码」连接家里电脑。

## 使用

1. 家里电脑控制台「远程协助」→「开启公网手机远程（无需域名）」，得到 8 位随机对码。
2. 查看端终端执行：

```bash
stardust assist join 48261575
# 或
stardust assist connect 48261575
# 使用自建配对服务时
stardust assist join 48261575 --server https://sdn.51pwn.com
```

3. 终端会启动一个原生 Tk 窗口（标题显示对码与对端名称）：
   - 画面通过 Demo 配对中继轮询 `/frame` 获取（约 6~7fps），点击/拖动/右键发送鼠标事件
   - 窗口获得焦点后，直接按快捷键：`Ctrl+C/V/X/Z/A/S/W/T`、`Cmd+...`、方向键、F1~F12、Tab/Enter/Esc 等，按键在操作系统层注入到家里电脑
   - 需要在远端输入中文/整段文字时，用窗口底部输入框回车发送
   - 关闭窗口即离开房间、结束查看

## 依赖

- Python 3 + `tkinter`（macOS 系统 Python 自带；Linux 需 `python3-tk`；Windows 官方 Python 自带）
- `ffmpeg` 在 `PATH` 中（用于把对端 JPEG 帧解码为 Tk 可显示的图像；缺失时窗口会停在等待画面状态）

## 与浏览器页的定位差异

| 能力 | 浏览器页 | 命令行原生窗口 |
|---|---|---|
| 依赖 | 任意浏览器 | Python + tkinter + ffmpeg |
| 应用级快捷键 | 需开「键盘捕获」，部分被浏览器抢走 | 窗口焦点内直接捕获，`Ctrl+C/V/W/T` 等可用 |
| 系统全局快捷键 | 用「组合键发送」按钮绕过 | 同样无法拦截本机系统级保留键（macOS `Cmd+Tab`/`Cmd+Space`、Windows `Alt+Tab`/`Ctrl+Alt+Delete`） |
| 画面形态 | WebRTC H.264 / MSE / MJPEG 多档 | 中继 `/frame` JPEG，低延迟但约 6~7fps |

## 局限与说明

- 对码是短期房间号，任何知道对码的人都能加入；请勿公开对码，用完关闭家里电脑的公网手机远程。
- 家里电脑仍需授予屏幕录制与辅助功能权限，否则只有等待画面或按键注入失败。
- 系统级保留键（例如 macOS `Cmd+Tab`、Windows `Ctrl+Alt+Delete`）由本机操作系统安全边界拦截，任何普通用户态远程工具都无法绕过；浏览器页的「组合键发送」会显式发送对应组合键，但操作系统仍可能优先处理本机切换器。
- 本窗口走 Demo 中继轮询 `/frame`，不建立 WebRTC；需要高帧率/原画质时用浏览器页的 WebRTC 或 H.264·MSE。
