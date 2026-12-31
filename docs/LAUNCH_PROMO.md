# Stardust Net 发布与传播素材（Launch Kit）

本文件是可直接复制的传播文案与发布清单。所有链接均指向真实可访问入口；发布前请确认线上 Demo 与 GitHub Release 均为最新版本。

## 一句话定位

- 中文：**星尘之网（Stardust Net）**——用 Rust 写的去中心化、端到端加密 P2P 工作台：匿名聊天、文件同步与版本历史、内网服务转发，还能用手机或命令行远程控制家里电脑。
- English: **Stardust Net** — a decentralized, end-to-end encrypted P2P workspace in Rust: anonymous chat, versioned folder sync, LAN tunneling, and remote desktop from a phone or CLI.

## 关键链接

- 落地页：https://sdn.51pwn.com
- 在线 Demo：https://sdn.51pwn.com/console?token=sd-demo-7f3a9c1e5b2d4a60
- 手机远程控制演示：https://sdn.51pwn.com/m
- 最新发布版：https://github.com/hktalent/stardust-net/releases/latest
- 源码：https://github.com/hktalent/stardust-net
- 讨论区：https://github.com/hktalent/stardust-net/discussions/1

## Hacker News / Reddit（英文）

**Title:** Show HN: Stardust Net – encrypted P2P workspace with phone-to-home remote desktop

**Body:**

I built Stardust Net, a decentralized, end-to-end encrypted P2P workspace in Rust on top of iroh (QUIC + relay hole-punching / direct connections).

What makes it different from a plain chat app:

- One small core binary, seven on-demand submodules: social & file transfer, LAN service tunnel, folder sync with per-file version history/rollback, duplicate cleanup, remote connection manager, media library, and remote desktop.
- Remote desktop without a domain: run `stardust assist mobile --public` on the computer, get an 8-digit pairing code, then open the page on a phone and control it. A native CLI viewer preserves full keyboard shortcuts.
- Enterprise channels: join approval, member roster/roles, read-only announcements, kick/ban, recall, export and audit logs.
- Self-hosted: Windows/macOS/Linux binaries, a LAN multi-user Docker image, and an intranet web edition. No account, no vendor cloud, nothing loaded until you need it.

Try it without installing: https://sdn.51pwn.com
Phone remote demo: https://sdn.51pwn.com/m
Source and releases: https://github.com/hktalent/stardust-net

I would especially love feedback from people running distributed teams or self-hosting behind NAT. What would you need before using it as a daily workspace?

## V2EX / 掘金 / 知乎（中文）

**标题：** 开源了一个 Rust 写的去中心化加密 P2P 工作台，能用手机远程控制家里电脑

**正文：**

最近把「星尘之网（Stardust Net）」做成了一个可以日常使用的版本：Rust + iroh（QUIC / 打洞直连 / 中继）实现的去中心化、端到端加密 P2P 工作台，无账号、无中心服务器。

目前有 1 个主程序 + 7 个按需加载的子程序：

- 高匿名社交与企业频道：加入审批、成员角色、只读公告、踢人拉黑、撤回、导出、审计日志
- 文件传输与工作目录同步：块级增量、逐文件版本历史与一键回滚、冲突副本、忽略规则
- 本地服务转发：把内网 Web / SSH / 远程桌面映射成 P2P 地址
- 重复文件清理
- 远程连接管理、媒体库
- 远程协助：电脑执行 `stardust assist mobile --public`，手机打开页面输入 8 位对码就能看到并操作桌面；需要完整快捷键时用命令行原生查看器

在线 Demo（无需安装）：https://sdn.51pwn.com  
手机远程控制演示：https://sdn.51pwn.com/m  
GitHub（欢迎 star / issue）：https://github.com/hktalent/stardust-net

我自己最想解决的是「跨城市小团队不想把资料放到第三方云上」这件事。想听听大家的意见：如果要在团队里日常用起来，最缺的功能是什么？

## 微博 / X / LinkedIn（短文案）

中文：

> 开源了一个 Rust 写的去中心化、端到端加密 P2P 工作台：星尘之网。
> 不用注册、没有中心服务器；匿名聊天、文件同步与版本回滚、内网转发，还能用手机远程控制家里电脑（无需域名）。
> 在线体验：https://sdn.51pwn.com
> 源码：https://github.com/hktalent/stardust-net

English:

> Stardust Net is an open-source, decentralized, end-to-end encrypted P2P workspace in Rust.
> Anonymous chat, versioned folder sync, LAN tunneling, and phone/CLI remote desktop — no account, no vendor cloud.
> Live demo: https://sdn.51pwn.com
> Source: https://github.com/hktalent/stardust-net

## 发布清单

1. GitHub Release 已成功发布，`releases/latest` 可打开，`checksums.json` 与安装脚本可用。
2. 落地页 `https://sdn.51pwn.com` 显示最新文案与社交卡片图 `og.jpg`。
3. 在线 Demo 与 `/m` 手机远程页可访问。
4. 发布到 Hacker News / Reddit / V2EX 时使用真实账号并遵守各社区规则；同一天不要重复刷屏。
5. 收集 issue 与讨论区反馈，优先修复安装、连接和远程协助链路的真实问题。

## 发布前需确认

- 仓库目前**没有 LICENSE 文件**。在对外大规模宣传前，请由项目所有者选定并添加开源许可证，否则他人下载后并不获得明确的使用、修改和分发授权。
