# 星尘之网（Stardust Net）

[English](README.md) | **简体中文**

[![GitHub release](https://img.shields.io/github/v/release/hktalent/stardust-net?style=flat-square)](https://github.com/hktalent/stardust-net/releases/latest)
[![GitHub stars](https://img.shields.io/github/stars/hktalent/stardust-net?style=flat-square)](https://github.com/hktalent/stardust-net/stargazers)
[![Rust](https://img.shields.io/badge/Rust-1.85%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![Docker](https://img.shields.io/badge/Docker-multi--arch-blue?style=flat-square&logo=docker)](https://github.com/hktalent/stardust-net/pkgs/container/stardust-net)

去中心化、高匿名、端到端加密的 P2P 通信网络。**无注册、无服务器、无中心**：节点身份是本机生成的一对 Ed25519 密钥，节点之间用 [iroh](https://iroh.computer)（QUIC + 中继打洞 / 直连）建立加密连接，消息与文件全部点对点传输。

[![星尘之网概览](deploy/demo/site/og.jpg)](https://sdn.51pwn.com)

**30 秒上手：** [打开在线控制台](https://sdn.51pwn.com/console?token=sd-demo-7f3a9c1e5b2d4a60) · [手机远程控制家里电脑](https://sdn.51pwn.com/m) · [下载最新发布版](https://github.com/hktalent/stardust-net/releases/latest) · [English README](README.md)

## 为什么选择星尘之网？

- **一个轻主程序 + 七个按需子程序** —— 社交与文件传输、本地服务转发、带版本历史的目录同步、重复文件清理、远程连接管理、媒体库、远程协助；不用时不加载，不占资源。
- **无需域名的远程桌面** —— 电脑执行 `stardust assist mobile --public` 得到 8 位对码，手机浏览器打开页面即可控制；需要完整快捷键时使用命令行原生查看器。
- **为团队而生** —— 企业频道支持加入审批、成员角色、只读公告、踢人拉黑、撤回、导出与审计日志；目录同步支持逐文件版本历史与一键回滚。
- **数据自己掌握** —— Windows/macOS/Linux 单二进制、局域网多用户 Docker 镜像、内网 Web 版本；无需注册账号，也不依赖厂商云。

> 当前阶段：**第一阶段（桌面端：Windows / macOS / Linux）**，Rust 主程序 + 七个以动态库形式分发的子程序。

---

## 在线 Demo 与 Docker

- **演示站点：** <https://sdn.51pwn.com> —— 一个真实运行在 Docker 中的节点，同时作为本项目的公开子程序分发索引；通过 `startAllSs-admin` 的服务配置托管（服务 `sdn`，Cloudflare 隧道 ingress `sdn.51pwn.com` → `127.0.0.1:9788`）。
  - 落地页：`https://sdn.51pwn.com/`（中英双语、公共 site-links 浮动页脚、按平台列出可用的子程序构建）。
  - 在线 Web 控制台：`https://sdn.51pwn.com/console?token=<STARDUST_DEMO_TOKEN>`（隔离的演示节点，令牌仅用于 Demo，见 `deploy/demo/docker-compose.yml`）。
  - 所有节点加载子程序时查询的分发接口：`https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json`（描述符 `{name, platform, version, blake3, size, url}`）及同目录动态库。
- **自己运行：**

```bash
docker compose -f deploy/demo/docker-compose.yml up -d --build
# 落地页 + 分发索引 : http://127.0.0.1:9788/
# Web 控制台         : http://127.0.0.1:9788/console?token=<STARDUST_DEMO_TOKEN>
./scripts/build-demo.sh   # 重建镜像、提取 linux 动态库、重新生成两个平台的描述符与 index.json
```

该栈由两个共享网络命名空间的容器组成：`stardust-demo-web`（Rust 主程序 + 内嵌控制台，仅监听 `127.0.0.1:9787`）与 `stardust-demo-site`（nginx：落地页、`/stardust/plugins/*` 分发文件、反代 `/console` 与 `/api/*`）。宿主端口只绑定 `127.0.0.1:9788`，由 Cloudflare 隧道对外发布。

### Docker：局域网多用户共用 1 个实例

`deploy/docker/docker-compose.yml` 用单个容器跑一个**局域网多用户节点**（镜像 `ghcr.io/hktalent/stardust-net:<version>` / `:latest`，linux/amd64 + linux/arm64）：

```bash
STARDUST_WEB_TOKEN='<管理员令牌>' \
STARDUST_WEB_USERS='alice:<alice令牌>:user,bob:<bob令牌>:admin' \
  docker compose -f deploy/docker/docker-compose.yml up -d
# 局域网内每个用户访问：http://<服务器局域网IP>:9787/?token=<自己的令牌>
# 后续加人（写入 /data/web_users.json，立即生效，无需重启）：
docker exec -it stardust-net stardust web-user add carol
```

容器内以 `stardust web --lan --listen 0.0.0.0:9787` 启动。启动令牌（`STARDUST_WEB_TOKEN`）恒为**管理员**；普通用户令牌通过 `stardust web-user add|list|remove` 写入数据目录，或由环境变量 `STARDUST_WEB_USERS="名字:令牌[:admin],..."` 提供。管理员拥有全部权限；普通用户共享同一节点（同一社交关系、转发路由与同步状态），可以聊天、传文件、使用服务转发与同步，但**不能**改策略/限额、装卸/升级模块、停守护进程或改节点参数（这些 RPC 返回 `403`，并在错误信息中带上用户名）。未携带有效令牌的请求返回 `401`（先延迟约 150ms 以抬高在线猜令牌成本）；令牌使用常量时间比较。不加 `--lan` 时，即使监听 `0.0.0.0`，非回环来源的连接也会被直接断开。

---

## 一、设计要点

| 要求 | 落地方式 |
| --- | --- |
| 主语言 Rust | 全仓库 Rust（workspace：`crates/core`、`crates/sdk`、`plugins/*`） |
| 最底层加密 P2P | 主程序直接基于 `iroh` 1.x：`Endpoint`（QUIC/TLS 1.3）、`iroh-gossip`（群组广播）、`iroh-blobs`（BLAKE3 内容寻址文件传输） |
| 基础文件传输 | 主程序统一管理 blob 存储与下载（`iroh-blobs`，带身份校验与大小上限策略） |
| 策略库（奖惩/限制/分发） | 主程序 `policy.rs`：插件白名单、流量与大小限制、信任分（奖惩账本）、封禁、子程序 P2P 分发开关 |
| 子程序分发 | 子程序是 `cdylib`（`.dylib`/`.so`/`.dll`），由主程序 `plugin install / fetch / load / check-update` 管理；**不能独立运行**。点击「加载」时并发检查 sdn.51pwn.com、GitHub Releases 与 P2P 节点的最新版本，校验 BLAKE3 后安装，任一步失败回退本地版本 |
| 共用依赖放主程序 | 子程序只依赖 `stardust-sdk`（~300 行，纯 JSON FFI）与 `serde_json`；tokio / iroh / 加密 / 存储全在主程序二进制里 |
| 模块最小化 | 子程序不链接任何网络/加密库，单个子程序 release 动态库约 0.4~0.5 MB、主程序约 8.4 MB；用不到的子程序不会被加载 |
| 命令行运行 | `stardust <子程序> <命令> ...`，例如 `stardust social send 频道 你好`；守护进程按需自动在后台拉起 |
| 0、公约功能 | `stardust covenant` 查看《星尘之网社区公约》v1.0；`stardust init --agree-covenant` 同意后写 `init.json`（含公约 BLAKE3 摘要 + 节点 ID）；守护进程启动校验不同意/被篡改即拒绝启动 |

---

## 二、构建

依赖：Rust 1.85+（稳定版）、C 编译器（部分 iroh 依赖需要）。

```bash
# 仓库已包含 .cargo/config.toml（rsproxy 稀疏索引镜像，国内网络加速；不需要可删除）
cargo build --release --workspace
# 产物：
#   target/release/stardust                        主程序
#   target/release/libstardust_plugin_social.dylib (Linux: .so / Windows: stardust_plugin_social.dll)
#   target/release/libstardust_plugin_tunnel.*
#   target/release/libstardust_plugin_sync.*
#   target/release/libstardust_plugin_dedup.*
#   target/release/libstardust_plugin_rcm.*      （远程连接管理 RCM 子模块）
#   target/release/libstardust_plugin_mplay.*    （mplay 媒体库子模块）
#   target/release/libstardust_plugin_assist.*   （远程协助子模块）
```

**一键远程安装**（下载后先按 GitHub Release 的 `checksums.json` 校验 SHA-256 / BLAKE3 再安装）：

```bash
# macOS / Linux（命令行版；桌面版加 `-s -- --desktop`）
curl -fsSL https://sdn.51pwn.com/install.sh | sh
# Windows（PowerShell）
irm https://sdn.51pwn.com/install.ps1 | iex
```

安装子程序到数据目录（二选一）：

```bash
# 方式 1：把子程序动态库放到主程序可执行文件同目录（或设置 STARDUST_PLUGIN_DIR）
# 方式 2：登记到数据目录（推荐，带 BLAKE3 校验和）
./scripts/build_plugins.sh
stardust plugin install target/release/libstardust_plugin_social.dylib
stardust plugin install target/release/libstardust_plugin_tunnel.dylib
stardust plugin install target/release/libstardust_plugin_sync.dylib
stardust plugin install target/release/libstardust_plugin_dedup.dylib
stardust plugin install target/release/libstardust_plugin_rcm.dylib
stardust plugin install target/release/libstardust_plugin_mplay.dylib
stardust plugin install target/release/libstardust_plugin_assist.dylib
```

> **所有子模块默认都不加载。** `enabled_plugins` 初始为空；在控制台点「加载」或执行 `stardust plugin load <名称>` 才会加载。首次加载时主程序会从 GitHub Release（以 `checksums.json` 校验）、sdn 或 P2P 节点取最快的来源下载，只有哈希与 GitHub 清单一致才执行；用户选过的模块会记住，下次启动自动加载。

数据目录默认 `~/.stardust`（`--data-dir <DIR>` 或环境变量 `STARDUST_HOME` 覆盖）。

---

## 三、快速开始（两台机器 / 两个数据目录即可体验）

```bash
# 节点 A -------------------------------------------------------------------
stardust init --agree-covenant            # 阅读并同意公约，生成随机身份
stardust social whoami                    # 自动拉起守护进程；打印节点 ID、随机昵称
stardust status                           # 打印节点票据（node ticket）
stardust social channel create 星尘闲聊 --desc "第一期测试频道"

# 节点 B（同一台机器用 --data-dir 区分） ----------------------------------
stardust --data-dir /tmp/node-b init --agree-covenant
stardust --data-dir /tmp/node-b peer add <A 的节点票据>   # 自动拉起 B 的守护进程并直连 A
stardust --data-dir /tmp/node-b social discover           # 检索公开频道
stardust --data-dir /tmp/node-b social channel join 星尘闲聊
stardust --data-dir /tmp/node-b social send 星尘闲聊 你好，星尘
# 节点 A 查看：
stardust social recv 星尘闲聊
```

> 公网使用不加 `peer add` 也可以：默认使用 iroh 公共 relay + 地址发现（N0），两端都上线后经由发现主题互相认识；私网/测试可用 `stardust daemon --no-relay` 关闭 relay，仅直连。
> 事件流：`stardust subscribe social/`、`stardust subscribe tunnel/`、`stardust subscribe sync/` 实时打印收到的消息/文件/转发事件。

---

## 四、桌面界面（本地 Web 控制台）

主程序内置一个本地控制台：`stardust web`。它是**桌面程序的界面**——启动后只监听本机回环地址（`127.0.0.1`），用系统浏览器打开，**不需要 Electron / 不引入 Node 依赖**，页面 HTML/CSS/JS 全部内嵌在主程序二进制里。

```bash
stardust init --agree-covenant     # 首次使用
stardust web                       # 启动控制台（默认 127.0.0.1:9787）并自动打开默认浏览器
# 可选参数：--listen 127.0.0.1:9787  --no-open  --token <自定义管理员令牌，≥8 字符>
#           --lan  允许非回环来源访问（局域网多用户，见下）
```

macOS 想要“双击图标即用”，生成一个自包含的应用包（主程序和全部子程序动态库都内嵌在 `Contents/MacOS`）：

```bash
bash scripts/make-macos-app.sh     # 生成 ~/Applications/星尘之网.app（双击 → 启动控制台 → 打开浏览器）
# 为任意 release 构建：APP_DIR=dist STARDUST_VERSION=0.1.0 bash scripts/make-macos-app.sh target/x86_64-apple-darwin/release/stardust
open ~/Applications/星尘之网.app
```

**局域网多用户模式。** `stardust web --lan --listen 0.0.0.0:9787 --token <管理员令牌>` 让同一局域网内的同事共用一个节点。用主程序命令管理额外令牌（保存在 `<数据目录>/web_users.json`，权限 0600，每次请求实时读取）：

```bash
stardust web-user add alice               # 打印随机令牌；默认角色 user，可加 --role admin
stardust web-user list                    # 只列名字与角色，不回显完整令牌
stardust web-user remove alice
# 或临时方式：STARDUST_WEB_USERS="alice:tok1:user,bob:tok2:admin" stardust web --lan ...
```

`stardust web` 会自动拉起守护进程；每次启动随机生成访问令牌，URL 形如 `http://127.0.0.1:9787/?token=sd<32位hex>`。**只有带令牌的请求才能调用 `/api/rpc`**，防其它本机程序/网页借用控制台。

界面布局：左侧「仪表盘 + 策略库 + 节点参数 + 已加载子模块各一项」，顶栏显示在线节点、网络模式、已加载模块。

**界面由各子模块自己提供（主程序页面只是外壳）。** 每个子模块的界面（`plugins/<name>/ui/ui.{html,css,js,i18n.json}`）内嵌在子程序里，由子程序的 `ui` 命令返回；主程序通过 `ui_list` IPC 汇总后在运行时注入外壳。子模块的侧栏入口、视图、样式、文案以及浏览器端状态（`state.<模块名>`、以 `sd.<模块名>.` 开头的 `localStorage` 键）**只在该子模块已加载时存在**。卸载子模块（仪表盘卡片或 `stardust plugin unload <name>`）后它的界面立即消失且不可访问（跳转该视图会自动回落到仪表盘），重新加载即恢复；卸载同时清理该子模块的临时/缓存数据（`<data>/data/<模块名>/tmp`、`<data>/data/<模块名>/cache`，含聊天上传暂存），用户数据（资料、频道、同步目录等）保留。

**默认只加载主程序。** 配置带结构版本 `config_version: 1`，升级后首次读取旧 `config.json` 会一次性清空旧版本自动写入的 `enabled_plugins`（social/tunnel/sync/dedup），因此老用户升级后启动也只有主程序；之后用户主动加载的子模块仍会记住并在下次启动加载。

**每个子模块都可以在独立窗口运行。** 点击已加载模块卡片上的 **⧉ 独立窗口**（或侧栏模块项右侧的 ⧉ 图标），会在新浏览器窗口打开 `/standalone?standalone=<模块>&token=…`；该窗口只挂载这一个模块的界面、只订阅它自己的事件主题，关闭或刷新它不影响主窗口和其他模块；模块被卸载时独立窗口显示提示，重新加载后自动恢复。所有已加载子模块在守护进程内同时运行；每秒 tick 采用并发派发 + 超时，单个模块卡顿不会拖慢主程序或其他模块。

界面为**双语（简体中文 / English）**：默认跟随系统（浏览器）语言，可随时用顶栏的语言按钮切换并记住选择。页面底部是来自 `site-links` 仓库的公共浮动页脚（统一维护的站点链接 + GitHub + 关于），始终固定可见；修改 `site-links/links.json` 后运行 `python3 site-links/sync.py` 即可同步 `crates/core/src/web_footer.js`。

| 页面 | 能做的事 |
| --- | --- |
| 仪表盘 | 节点 ID / 票据（一键复制）、运行指标、**六个子模块卡片开关**——启动时不加载任何模块，点「加载」时按需获取并验真，选择写入 `enabled_plugins`，加载/卸载同时增删该模块界面；已加载模块卡片提供 **⧉ 独立窗口** 单独运行该模块；添加对等节点（粘贴票据）、实时事件流 |
| 高匿名社交 | 左侧是一条**小图标栏**（👤 个人资料、🏷 发现规则、#️⃣ 频道、🔍 发现公开频道），默认全部收起；点击图标弹出**浮动图层**（× / Esc / 点遮罩关闭）进行修改与保存。**频道**（创建公开 / 创建匿名、令牌加入匿名、已加入列表与切换频道）都在 #️⃣ 浮动图层中。编辑昵称/性别/头像/下载目录、发现规则；创建公开/匿名频道、加入、离开、检索公开频道；聊天（文本、图片、视频、文件）。消息列表滚动时输入框与「发送」行始终锁定在聊天框底部（桌面宽度下聊天区铺满视口）；点 **＋** 选文件，或把文件**拖放 / 粘贴**到聊天框，文件先以待发标签列出（可移除、显示上传进度），输入框文字作为首个文件的附言，点「发送」统一发出；选频道看消息与附件路径。**创建 / 发起聊天**：各输入项（频道名、简介、本地标签、匿名令牌）都预填随机默认值（🎲 一键换一组）；**在任一输入框直接回车即可开启聊天**——频道名/简介里回车创建并进入公开频道，本地标签/匿名令牌里回车开启匿名频道（若先粘贴别人的令牌再回车则加入对方频道）；匿名频道令牌可在聊天顶部一键复制 |
| 本地服务转发 | 暴露本机/内网服务（`host:port` → `txxx://自定义字符.唯一数字`，公开广播或私有）；查看发现的公开服务并一键打开本地转发；管理活动中的本地转发（点开即用浏览器访问） |
| 工作成果同步 | 添加同步目录（目录 ID + 共享密码，密码不落盘）、查看每个目录的文件数/大小/在线设备/待下载数、立即同步、暂停/恢复、移除、实时同步事件 |
| 重复文件清理 | 多目录预演扫描或执行清理（硬链接去重 + 空文件/临时文件进回收站），查看逐项结果与释放空间 |
| 策略库 | 子程序白名单、是否允许子程序分发、是否接受入站转发行、信任分门槛/封禁阈值/初始分、六项资源限额；信任分奖惩账本；封禁/解封 |
| 节点参数 | `use_relay`、`alpn_prefix`、引导节点、启动加载的子模块；运行信息；停止守护进程 |

安全设计：`/api/rpc` 原样转发给守护进程 IPC（`ipc.sock`），令牌可放请求头 `X-Stardust-Token` 或查询参数；`/api/events` 以 SSE 把各子模块推送（`social/`、`tunnel/`、`sync/`、`dedup/`、`rcm/`、`mplay/`、`assist/`）实时送到页面；服务端拒绝任何非回环来源连接，响应全部 `Cache-Control: no-store`。

---

## 五、子程序功能与命令

### 1. `social` —— 高匿名社交（一期）

| 能力 | 说明 |
| --- | --- |
| 无需注册 | 节点身份即身份；随机昵称如 `星尘旅人4821`，可随时修改 |
| 头像 / 性别 | `profile set --avatar <图片>`（头像经 blob 按需同步给同频道成员）、`--gender m|f|o|n` |
| 公开频道 | 频道名派生 gossip topic；加入「公共发现主题」周期性公告，可被检索；所有成员下线后自动删除、不再广播 |
| 匿名频道 | 以 128 位邀请令牌派生 topic；频道名与成员真实昵称都不广播，频道内使用 `匿·xxxxxxxx` 化名 |
| 消息与文件 | 文本 / 图片 / 语音（音频）/ 视频 / 一般文件；附件走 iroh-blobs，自动下载到 `~/.stardust/data/social/received/<频道>/` |
| 媒体内联显示 | 图片直接在消息内显示（点击在新窗口打开原图）；视频、语音/音频附件带内联 `<video>` / `<audio>` 播放器，可拖动进度（控制台 `/api/blob` 支持 HTTP Range；仅栅格图片/音频/视频内联返回，SVG、HTML 与未知类型强制作为附件下载，防止同源脚本注入） |
| 消息中的链接 | 文本里的 `http(s)://` 链接自动变成可点击链接并在新窗口打开（`target="_blank" rel="noopener noreferrer"`）；先做 HTML 转义再匹配，杜绝脚本注入 |
| 语音消息 | 输入框 🎤 按钮调用浏览器 `MediaRecorder` 录音（Opus/WebM→`.weba`、Ogg→`.ogg`、MP4→`.m4a`），停止后自动上传并作为 `audio` 附件发送，双方消息内直接播放 |
| 加密 P2P 传输 | 消息与文件块只走 iroh QUIC（TLS 1.3，端点公钥即节点身份），并叠加 Ed25519 签名信封；relay 只转发密文 |
| 异步 / 自动分块 / 并发 | `send-file` 立刻返回（仅把文件流式写入本地 blob 存储并广播哈希）；接收端按需拉块 —— iroh-blobs 把文件切成 16 KiB 的 BLAKE3（Bao）块（256 KiB 块组），边传边校验；每个上传/下载 effect 都是独立的 `tokio::spawn` 任务，运行在多线程运行时（每核一个 worker），多个文件自然并行传输 |
| 发现规则 | `profile set --rule <关键词>` 可配置若干关键词，匹配人名 / 频道名 / 简介，命中时推 `social/discover` 通知 |
| 接收类型 | `send-file` 遵守频道 `--receive image,video,file` 过滤；发送端超过策略 `max_attachment_bytes` 直接拒绝 |
| 消息自动删除（倒计时） | **默认开启：每条消息从本机收到时开始倒计时 1 分钟（60 秒）自动删除。** 消息气泡上实时显示剩余时间（`⏳ 42s`）；子程序每秒 tick 清理到期消息并推送 `social/expired`。`social profile set --auto-delete <秒数>` 可改时长（1–86400 秒），`--auto-delete off` 关闭（控制台聊天工具栏的勾选框 + 秒数输入框等价）。倒计时归零时消息立即从界面移除并向守护进程对账（`social recv` 也会过滤到期消息），不会再停留在「删除中…」。倒计时按接收节点本地计时，不会撤回对方已收到的消息 |
| 一键清空消息 | 聊天工具栏「清空消息」按钮（`social clear <频道>`；`social clear --all` 清空全部频道）确认后清除该频道的本地聊天记录 |
| 二期 | 有偿服务 / 分享（接口位已留，一期未启用） |

```bash
stardust social whoami
stardust social profile set --nick 阿星 --gender m --avatar ~/avatar.png
stardust social profile set --rule 星尘 --rule alice
stardust social channel create 星尘闲聊 --desc "公开频道" --receive image,video,audio,file
stardust social channel create --anon                       # 打印匿名邀请令牌
stardust social channel join --token <令牌> --name 私密小群
stardust social channels
stardust social discover [--rule 关键词] [--all]
stardust social send 星尘闲聊 你好
stardust social send-file 星尘闲聊 ~/Pictures/a.png --text "图片说明"
stardust social send-file 星尘闲聊 ~/voice-1.weba   # 音频附件归类为 kind=audio，消息内直接播放
stardust social recv 星尘闲聊 [--limit 50]
stardust social channel leave 星尘闲聊
stardust social profile set --auto-delete 60      # 默认：消息收到 60 秒后自动删除；off 关闭
stardust social clear 星尘闲聊                    # 清空该频道本地聊天记录（--all 清空全部频道）
```

### 2. `tunnel` —— 本地服务映射与 P2P 转发（正向/反向代理）

把内网服务（Web / SSH / RDP / 数据库 / 任意 TCP）映射成 `自定义字符.唯一数字` 的公开服务名（如 `xnxbbhsf.482913`），任何对等节点可见、可通过主程序建立本地转发访问：

```bash
# A：把内网 172.26.90.66:8879 映射为公开服务（默认全网广播）
stardust tunnel expose 172.26.90.66:8879 --name xnxbbhsf --title "内网 Web" --kind web
# 不加 --name 时自定义字符默认 svc；--private 表示不广播（需对方知道完整服务名与节点 ID）
# 返回 public_url: txxx://xnxbbhsf.482913

# B：发现并打开
stardust tunnel services
stardust tunnel open txxx://xnxbbhsf.482913          # web 类型自动用系统浏览器打开 http://127.0.0.1:<端口>
stardust tunnel open xnxbbhsf.482913 --peer <节点ID> --listen 127.0.0.1:18080   # 私有服务/自定义本地端口
# 此时访问 127.0.0.1:18080 的流量经 iroh QUIC 加密隧道直达 A 侧的 172.26.90.66:8879
stardust tunnel close <req_id>
stardust tunnel unexpose xnxbbhsf.482913
```

- 原理：B 侧主程序监听本地端口，把每个 TCP 连接经加密 P2P 双向流转给 A；A 的 `tunnel` 子程序校验服务名属于自己后，由主程序把该流接到本地目标 `host:port`。
- 服务通告每 10 秒重播、45 秒 TTL，A 下线后自动从 B 的列表消失；通告带 gossip 信封验签且要求 `node == from`，无法冒名顶替。
- 远程桌面（二期小服务）：规划集成 [dchapyshev/aspia](https://github.com/dchapyshev/aspia) 的 RDP/VNC 能力，一期已支持 `--kind rdp` 的 3389 端口转发。
- `txxx://` 协议：命令行入口 `stardust tunnel open txxx://...` / `stardust tunnel browse txxx://...`；操作系统级协议注册（浏览器点击 `txxx://` 链接唤起）见 `scripts/register-txxx-macos.sh`（示例脚本，按需修改）。

#### 简易配置（v17）：`-L` / `-F` 与 INI 文件

```bash
# 一行命令：把本机 22 端口反向发布到转发服务 SERVER_IP:8080 的 2222 端口
stardust tunnel quick -L "tcp://127.0.0.1:22" -F "rtcp://SERVER_IP:8080" --remote-port 2222 --token '<令牌>'
stardust tunnel serve --listen 0.0.0.0:8080 --token '<令牌>' --allow-ports 2000-9000   # 内置转发服务端
stardust tunnel config -c ./tunnel.ini    # 校验 INI 配置（[common] server_addr/server_port/token + 每规则 type/local_ip/local_port/remote_port）
stardust tunnel run -c ./tunnel.ini       # 按 INI 启动全部规则，任一失败自动回滚
stardust tunnel quick-status              # 查看/停止活动转发：quick-stop [id]
```

详见 `docs/RELIABLE_SYNC_TUNNEL_v17.zh-CN.md`。

### 3. `sync` —— 工作成果同步（带版本历史与一键回滚）

```bash
# 公司电脑
stardust sync add ~/work/project --id work --secret '我的同步密码'
# 家里电脑（同一 id + 同一密码才能进入同一同步频道）
stardust sync add ~/work/project --id work --secret '我的同步密码'
stardust sync status            # 文件数/墓碑数/在线设备/等待下载
stardust sync now               # 立即扫描并广播
stardust sync pause work / stardust sync resume work
stardust sync list / stardust sync remove work

# 模式、设备信任、版本历史与回滚
stardust sync add ~/work/project --id work --secret '我的同步密码' --mode send-only   # both | send-only | receive-only
stardust sync mode work receive-only
stardust sync trust work <设备号> / stardust sync untrust work <设备号> / stardust sync trusted work
stardust sync versions work [文件路径]                 # 文件版本历史（默认每路径保留最近 10 版，--max-versions N 可调）
stardust sync restore work 路径/文件 [--version <版本ID>]   # 一键回滚；恢复后的内容作为新版本同步给对端
stardust sync stats [work]                         # 上传/下载文件数、字节、块数、冲突、回滚、版本数

# v16：选择性同步、版本保留、限速、校验链、差异预览、全球发现与会合中继
stardust sync select work --set docs,src/app       # 只同步这些子路径（--add/--remove/--all 可调；空 = 全部）
stardust sync retention work --days 30 --bytes 104857600   # 版本保留：天数与版本库总大小上限（0 = 不限）
stardust sync limit work --kbps 2000               # 目录带宽上限（0 = 不限）
stardust sync verify work                          # 校验版本库文件哈希与版本校验链
stardust sync diff work docs/a.md [--from <版本ID>] [--to <版本ID|current>]   # 版本差异预览（文本行级 diff）
stardust sync discover work on / stardust sync relay work on / stardust sync discovered   # 全球发现 / 会合中继 / 查看已发现
```

- 每份被索引过的内容都会归档到 `<storage>/versions/<目录>/`（含被对端覆盖或删除前的本地内容），`restore` 相当于同步的「撤销」；版本条目带 `prev/chain` 校验链，`verify` 可逐版本核验。目录根部 `.stardustignore`（每行一条，`#` 注释，支持 `*`/`?`/`**`/`!` 取反，自身不同步）只在本地生效。
- v16 同步增强：块 ≥512B 且可压缩时自动 LZ4 压缩传输；下载落盘回写修改时间与 Unix 权限位（创建时间只记录不回写）；选择性同步只扫描/下载白名单子路径；界面目录行 ⚙ 打开「高级设置」浮层（选择性同步 / 保留策略 / 限速 / 发现 / 中继 / 校验），版本行 ± 查看差异预览。基准脚本：`python3 bench/bench_sync.py --md docs/BENCH_SYNC.md`。
- 每目录设备信任名单（`trust`）：名单非空时忽略名单外设备的一切同步消息；目录增删、信任名单与模式变更、回滚都会写入核心审计日志。
- 同步密码不落盘：只保存用它派生出的 gossip topic（BLAKE3，`stardust.sync.folder.v1` 域）；也可用环境变量 `STARDUST_SYNC_SECRET` 提供。
- 索引（相对路径 / 大小 / mtime / BLAKE3 / 墓碑）gossip 分片广播，按「新者胜」合并；文件内容经 iroh-blobs 传输。
- 本地删除生成墓碑并同步到对端；两端同时改同一文件时，本地副本另存为 `<文件名>.conflict-<时间戳>`，冲突文件继续参与同步。
- 忽略规则：内置跳过 `.git`、`node_modules`、`__pycache__`、`.DS_Store`、`*.tmp`、`*.swp`、`~$*` 等；`--ignore '*.log,cache/'` 追加规则。
- 路径安全：拒绝绝对路径、`..`、盘符、反斜杠与控制字符，落盘路径必须位于同步目录内。

- **同网络直连同步（非 P2P，LAN Sync）**：`stardust lansync serve --dir <NAS目录> --listen 0.0.0.0:9791 --token <口令>` 在 NAS/另一台电脑上起一个轻量 HTTP 直连服务（无需守护进程/子模块/域名/relay），本机 `stardust lansync sync --dir <本地目录> --peer http://<NAS-IP>:9791 --token <口令> [--delete] [--watch 30] [--mode both|push|pull] [--dry-run]` 做双向同步与备份：BLAKE3 校验、原子落盘、覆盖前版本快照、删除进回收站（`--delete` 仅传播"上次同步后未再修改"的删除）。适合"本地目录 ⇄ 家里 NAS"：NAS 上一条 `docker run --entrypoint /opt/stardust/stardust ... lansync serve` 即可。详见 [docs/LANSYNC.zh-CN.md](docs/LANSYNC.zh-CN.md)。

- v17 同步增强：原生实时事件监听（macOS FSEvents / Linux inotify / Windows ReadDirectoryChangesW，200ms 防抖）；内容定义分块 CDC（64KB–512KB，平均 256KB），改写中段只重传受影响块；保留权限位 / 修改时间 / 属主 uid:gid / xattr（Linux 含 ACL）/ 符号链接；下载/冲突改名期间不误发墓碑。压测：`python3 bench/bench_sync_10k.py --files 10000 --md docs/BENCH_SYNC_STRESS.md`。
- v18 同步加速：局域网发现新增受限广播 + 各网卡子网定向广播 + 组播 TTL=4（同内网/跨网段零配置发现即直连）；CDC 块增量支持记录持有者并对最多 4 个提供方**并行分片拉块**、`blk_req` 定向提供方回包、在途块去重。详见 `docs/SYNC_TRANSPORT_OPTIMIZATION_v18.zh-CN.md`。
- v19 高匿与并发：核心新增洋葱电路（逐跳 X25519 + 端到端双向密钥，默认 3 跳随机中继，`anon_send` / `anon_inbox` / `anon_status` IPC 与 `anon_send` effect，中继与出口均不可读内容、接收方不可见发送者）；同步块调度升级为类 BitTorrent 多源分片并发（16 块/请求 × 8 组并行 × 8 提供方，定向回包 + 在途去重 + 失败轮换，新增 `piece_swarm` 传输协议条目）。详见 `docs/ANONYMITY_AND_SWARM_v19.zh-CN.md`。
- v20 高匿加固：洋葱逐跳/端到端信封统一固定分桶填充（512 B / 2 KB / 8 KB / 32 KB / 128 KB / 512 KB），报文长度不再泄露；E2E 信封每次发送只生成一次，重试幂等，接收端 10 分钟重放/幂等缓存命中时直接重发加密回复；中继并发上限 64 路、每跳随机抖动 0–120 ms；匿名频道消息改为经洋葱电路逐一投递在线成员（来源固定 `anonymous`，不发签名 gossip、不回签名 ACK、不进 outbox 重试，无在线成员时拒绝发送而非降级广播）。详见 `docs/ANONYMITY_HARDENING_v20.zh-CN.md`。
- v21 每电路临时传输身份：每次洋葱电路尝试绑定一个全新临时 iroh 端点（随机 Ed25519 密钥、不发布地址、电路结束即关闭），第一跳中继在传输层再也看不到发起者真实节点 ID；`anon_status.relay_peers` 可观测中继所见调用方。详见 `docs/ANONYMITY_EPHEMERAL_ID_v21.zh-CN.md`。
- v22 抗女巫选路：中继选择加入网络桶多样性硬约束（公网 IPv4 /16、公网 IPv6 /48、私网按主机:端口、回环按端口，NAT 后按公网出口聚合，同一桶最多占 1 跳）+ 本地中继信誉加权（Efraimidis–Spirakis 加权无放回抽样，新注册假身份权重最低），`anon_status` 新增 `sybil_guard` 风险报告。详见 `docs/SYBIL_RESISTANCE_v22.zh-CN.md`。
- Demo 自动更新：`scripts/demo-autoupdate.sh`（由 `scripts/demo-autoupdate-install.sh` 安装 launchd 守护）轮询 GitHub `main`，自动重建镜像、刷新静态插件分发、重建 compose 容器并健康检查，失败自动回滚。详见 `docs/DEMO_AUTOUPDATE.zh-CN.md`。

### 4. `dedup` —— 重复文件 / 空文件 / 临时文件清理

纯本地子程序，**无需守护进程**：

```bash
stardust dedup scan ~/Downloads ~/work            # 预演（不修改）
stardust dedup scan ~/Downloads ~/work --apply    # 执行
stardust dedup scan ~/work --keep newest          # 保留策略：oldest(默认)/newest/path
stardust dedup config --trash ~/.Trash/stardust   # 自定义回收站目录（默认 ~/.stardust/data/dedup/trash）
```

- 相同内容的文件（BLAKE3 相同）只保留一个真身，其余删除后用**硬链接**指向真身（实测共享同一个 inode，节省多份空间）。
- 0 字节文件、临时/备份文件（`*.tmp`、`*.bak`、`~$*`、`.DS_Store`、`Thumbs.db` 等）**移入回收站**（不是直接删除），回收站保留 `时间戳/随机目录/原文件名`。
- 跳过 `.git`、`node_modules`、`$RECYCLE.BIN`、`System Volume Information` 等目录。

### 5. `rcm` —— Remote Connect Manager（按需加载子模块）

把 <https://github.com/hktalent/remote-connect-manager>（SSH / VNC / RDP / Telnet 连接卡片、历史截图幻灯、Web Netcat）封装为按需加载的子模块：只保存一项配置 `endpoint`（默认 `http://127.0.0.1:8088`，仅允许 http/https，存宿主 KV），在星尘之网控制台内以 iframe 嵌入 RCM 控制台；RCM 服务端独立运行（本机进程、`hktalent/remote-connect-manager` Docker 容器，或经 `tunnel` 暴露的远端实例）。

```bash
stardust plugin load rcm                 # 默认不加载；点击加载时按需获取并验真
stardust rcm info                        # 名称/版本/endpoint/上游仓库
stardust rcm status
stardust rcm endpoint http://127.0.0.1:8088
stardust rcm reset
```

### 5.6 `mplay` —— mplay 媒体库（按需加载子模块）

把 <https://github.com/hktalent/mplay>（自托管音视频媒体库与播放器：歌词与字幕、DLNA / OpenSubsonic、多用户、P2P 曲库共享）封装为按需加载的子模块：只保存一项配置 `endpoint`（默认 `http://127.0.0.1:8737`，仅允许 http/https，最长 300 字符，存宿主 KV），在星尘之网控制台内以 iframe 嵌入 mplay 的 Web 界面，并提供「新窗口打开」。mplay 服务端独立运行（本机 `mplay -addr 127.0.0.1:8737 -media ~/Music`、`docker run -p 8737:8737 -v ~/Music:/media hktalent/mplay`，或经 `tunnel` 暴露的远端实例）。

```bash
stardust plugin load mplay               # 默认不加载；点击加载时按需获取并验真
stardust mplay meta                      # 描述属性：title / description（中英）/ icon / category / upstream / tags
stardust mplay info                      # 名称/版本/endpoint/上游仓库/描述
stardust mplay status
stardust mplay endpoint http://127.0.0.1:8737
stardust mplay reset
```

### 5.7 `assist` —— 远程协助（按需加载子模块）

在聊天头像/消息上右键（或控制台任意位置右键）→「发起远程协助」，或在模块表单里填写对方节点 ID。发起方启动只监听 127.0.0.1 的本机远程桌面网关（内嵌助手提供实时 MJPEG 画面 + 鼠标/键盘注入，需要 Python 3），并发出加密 gossip 邀请（会话 `sid` + 一次性 `token`）。对方通过 SSE 实时收到邀请浮层，点击「接受并打开画面」后，其本机回环端口经加密 P2P 应用流映射到发起方本地服务；发起方子模块校验 `sid + token + 对端节点 ID` 后才接通。无需额外密码，接受动作即授权。结束会话会杀掉本地助手并关闭映射。全部功能由本子模块实现，核心只提供通用 `SD.core.contextMenu.register()` 右键菜单注册表和流桥接。macOS 首次注入输入需给终端/星尘之网开「辅助功能」权限（或安装 `cliclick`）；Linux 需 `scrot`/`import` + `xdotool`；Windows 使用 PowerShell。

**许可证：AGPL-3.0。** 项目整体已采用 AGPL-3.0，见 [LICENSE](LICENSE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)；线上 Demo 对应源码即本仓库。

**Rust 原生媒体引擎（macOS 第三阶段：VideoToolbox H.264 + Rust 原生 WebRTC）。** 远程协助会话在插件进程内启动 Rust 原生媒体服务（`plugins/assist/src/native.rs`，仅回环监听 + 每会话随机令牌）：macOS 使用适配自 RustDesk `libs/scrap/quartz` 的 CGDisplayStream/IOSurface 推流抓屏、**VideoToolbox 硬件 H.264 编码**（`VTCompressionSession`，实时低延迟、无 B 帧、Baseline AutoLevel，状态 `videotoolbox-h264-hw`）、CGEvent 鼠标/键盘/文本注入，并支持多显示器选择（`GET /displays`、`POST /config {"display": n}`）。**Rust 原生 WebRTC**（`plugins/assist/src/native_rtc.rs`，基于 MIT/Apache 的 `webrtc` crate）在助手中直接完成 ICE、DTLS-SRTP、H.264 over RTP（RFC 6184）与 `input`/`clipboard` 两个 SCTP DataChannel，aiortc 仅作回退；AIMD 码率控制器根据 RTP 写入耗时与拥塞反馈动态调整 VideoToolbox 码率（`GET /rtc/status` 返回目标码率、丢帧/拥塞计数与会话统计），新观看方连上时立即强制 IDR 关键帧。JPEG/MJPEG 仅在有观看方时按需编码，不再与 H.264 争抢 CPU。压力测试（`bench/stress_assist_media.py`，60fps 合成桌面动画）：1080p30 解码约 28fps / 6.3Mbps，1080p60 解码约 26fps / 7.6Mbps（服务端发送 35.8fps），2880×1800@30 解码约 27fps / 6.9Mbps，连接耗时约 0.11s，帧间隔 P95 约 50–62ms；此前隔离环境的 fMP4/Annex-B/RTP 基准仍为约 56fps、18ms/帧。非 macOS 或原生启动失败自动回退原助手。实测数据与后续计划见 [docs/ASSIST_PERFORMANCE.zh-CN.md](docs/ASSIST_PERFORMANCE.zh-CN.md)。

**无需域名的手机远程控制。** 在控制台点击「开启公网手机远程（无需域名）」，或运行 `stardust assist mobile --public`；家里电脑本机助手会向 Demo 配对中继 `https://sdn.51pwn.com` 登记一个 8 位随机编号。手机浏览器打开 `https://sdn.51pwn.com/m` 输入该编号后会先进入「等待主人确认」：**只有家里电脑的主人在控制台「远程协助」卡片点击「批准」后，手机才能拿到画面并操作**（只知道编号无法连接，陌生请求可点「拒绝」）。开启时可勾选「仅查看」（或 `--view-only`），此时手机只能看画面，鼠标键盘注入、剪贴板与文件传输都会被本机助手拒绝。批准后优先走 WebRTC H.264 点对点画面与触摸操作，WebRTC 不可用或 NAT 打洞失败时自动回退为经中继轮询 `/frame` 的省流 JPEG 模式。中继只在内存保存房间与小型信令/输入信封，不写磁盘、不记录编号、不执行命令、不代理任意地址，只转发 `/rtc/*`、`/input`、`/clipboard`、`/config`、`/frame`、`/health` 白名单接口；手机键盘面板还提供 Esc/Tab/回车/退格/复制/粘贴/撤销/切窗快捷键按钮。详见 [docs/ASSIST_MOBILE.zh-CN.md](docs/ASSIST_MOBILE.zh-CN.md)。

**浏览器查看器的快捷键支持。** 查看器提供两种发送远端快捷键的方式：(1)「键盘捕获」— 开启后点击画面区，再按 `Ctrl+C`、`Ctrl+Shift+Tab`、`Alt+F4` 等，浏览器阻止默认行为，本机助手在操作系统层用组合键注入（macOS 需要「辅助功能」权限）；(2)「组合键发送」— 预设按钮 + 自定义输入（`ctrl+shift+tab`、`cmd+space`、`f5` 等），用于绕过浏览器/系统保留的快捷键（`Cmd+W`、`Cmd+Q`、`Cmd+Space`、`Ctrl+W`、`Ctrl+T` 等）。Windows 的 `Ctrl+Alt+Delete` 属于安全注意序列，普通用户态远程工具无法注入。

**命令行原生窗口查看器（快捷键捕获更完整）。** 运行 `stardust assist join <对码>`（或 `connect`）会启动一个独立的 Tk 原生窗口，直接按对码通过 Demo 配对中继连接家里电脑，不再依赖浏览器：窗口获得焦点后可直接按 `Ctrl+C/V/X/Z/A/S/W/T`、`Cmd+...`、方向键、F1~F12 等应用级快捷键，由本机助手在操作系统层注入；底部输入框用于发送中文或整段文字。需要查看端安装 Python `tkinter` 与 `ffmpeg`。操作系统全局保留键（macOS `Cmd+Tab`/`Cmd+Space`、Windows `Alt+Tab`/`Ctrl+Alt+Delete`）仍会被本机系统抢占，可用浏览器页的「组合键发送」作补充。详见 [docs/ASSIST_CLI_VIEWER.zh-CN.md](docs/ASSIST_CLI_VIEWER.zh-CN.md)。

```bash
stardust plugin load assist             # 默认不加载；点击加载时按需获取并验真
stardust assist meta                    # 描述属性（中英）
stardust assist invite <对方节点ID> [--note "帮我看下这个报错"] [--target 127.0.0.1:5900]
stardust assist sessions                # 收到的邀请 + 进行中/已结束会话
stardust assist accept <sid>            # 建立本地回环映射，返回 local_url 用浏览器打开
stardust assist decline <sid>
stardust assist end <sid>
stardust assist mobile [--code <对码>] [--public [https://sdn.51pwn.com]]
                                        # 开启局域网/公网手机远程，留空自动生成 8 位随机编号；可加 --view-only 仅查看
stardust assist mobile-approve <sid> <peer>   # 批准一个待确认的公网手机/CLI 连接请求
stardust assist mobile-deny <sid> <peer>      # 拒绝待确认请求
stardust assist join <对码> [--server https://sdn.51pwn.com]
stardust assist connect <对码> [--server https://sdn.51pwn.com]
                                        # 命令行原生窗口查看器：捕获应用级快捷键，无需浏览器
```

### 5.8 `social` 交互更新

- 收到后自动删除 TTL 改为聊天工具栏里一个 `⏱` 图标（徽标如 `60s`），鼠标悬停/键盘聚焦才弹出复选框与秒数输入，平时隐藏。
- 频道列表除 SSE（`social/channels`）外每 3 秒轮询对账，并在窗口重新聚焦/可见时刷新；另一浏览器/节点创建的频道自动出现（toast 提示，未选中频道时自动打开）。
- 自己/对方消息左右分列：自己靠右、对方靠左并带各自头像；在单实例多用户场景（Docker Demo / 局域网共用）每个浏览器有持久化的 `client_id`，同一节点其他浏览器发出的消息在左侧显示并触发消息提示音，自己的消息保持右侧。
- 右键菜单项完全由已加载子模块注册：工作成果同步注册「通过「工作成果同步」分享目录…」（填目录路径 + 随机 ID/密码 → 创建同步目录、复制邀请并填入聊天输入框）；远程协助注册「发起远程协助…」（任何位置都有，在聊天头像/消息上右键自动带入对方节点 ID）。

### 5.9 子模块描述属性（`meta`）——每个子模块定义至少包含介绍/描述

每个子模块的定义都带描述性元数据，三处等价可见：主程序目录（`stardust plugin list` 的 `plugins[].meta`，控制台卡片也用它显示）、子模块自身的 `stardust <name> meta` 命令、以及开发指南。最小字段：`name`、`title{zh,en}`、`description{zh,en}`（必需）、`icon`、`category`、`version`、`upstream`、`tags[]`、`default_loaded`；带外部服务的模块（rcm、mplay）另声明 `needs_external_service` 与 `default_endpoint`。运行 `stardust plugin list` 可查看全部七个子模块的描述。

### 5. 主程序命令

```bash
stardust covenant                                   # 公约全文 + 摘要 + 是否已同意
stardust init [--agree-covenant]                    # 初始化节点
stardust daemon [--no-relay] [--plugins social,tunnel] [--peer <ticket>]...   # 前台运行守护进程
stardust status [--json]                            # 状态（含节点票据）
stardust stop
stardust peer list | stardust peer add <node ticket|node id>
stardust policy show | trust <peer> <+/-分数> [原因] | block <peer> | unblock <peer> | allow-dist [--enable]
stardust plugin list | install <动态库> | load <名称> | fetch <节点> <hash> <名称> | check-update <名称>
stardust subscribe social/ tunnel/ sync/            # 订阅事件流
stardust web [--listen 127.0.0.1:9787] [--no-open] [--token <令牌>]   # 本地 Web 控制台（桌面界面）
stardust quality [--json] [--min-score N] [--force-quality true|false] [--enabled true|false]   # 优质节点：评分、路由表与配置
stardust upgrade check | apply | info               # 主程序独立升级（经 GitHub Release 校验）
stardust upgrade sign checksums.json --key <私钥文件> [--out checksums.json.sig]   # 发布者对清单做 Ed25519 签名
```

### 5.5 子程序加载时更新（三源并发，以 GitHub 发布校验清单为准）

> **信任锚：** 任何远程更新（子程序或主程序）都必须与 GitHub Release（`hktalent/stardust-net`）发布的 `checksums.json` 一致。`sdn` / P2P 描述符只提供「去哪下载」的线索；版本或 `blake3` 不在 GitHub 清单中的候选一律丢弃；拉不到清单则拒绝任何远程更新。详见 §5.8。


程序启动时**不**检查更新；只有点击子程序卡片上的「加载」（或执行 `stardust plugin load <名称>`）时，守护进程才**并发**查询所有来源，选出最新版本、校验、安装后再加载（全部来源不可用或失败时回退加载本地版本，检查报告里写明每个来源的结果）：

| 来源 | 描述符地址 | 二进制 |
| --- | --- | --- |
| `sdn` | `https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json` | 描述符 `url` 字段，或同目录的 `libstardust_plugin_{name}-{platform}.{dylib,so,dll}` |
| `github` | `https://github.com/hktalent/stardust-net/releases/latest/download/{name}-{platform}.json` | 描述符 `url` 字段，或同名规则的 release 资产 |
| `p2p` | gossip 主题 `stardust.plugin.release.v1`：`{"t":"query","name","platform","nonce"}` → `{"t":"offer","nonce","name","platform","version","blake3","size","node"}` | 经 iroh-blobs 按 BLAKE3 从报价节点拉取 |

- 描述符 JSON：`{ "name", "platform", "version", "blake3", "size", "url"?, "notes"? }`；`platform` 为 Rust target triple 风格字符串（`x86_64-apple-darwin`、`aarch64-apple-darwin`、`x86_64-unknown-linux-gnu`、`x86_64-pc-windows-msvc` 等）。只接受 `https://` 地址（本机回环 `http://` 仅用于测试）。
- 选择规则：语义版本号更高者胜；版本相同但 `blake3` 与本地不同视为新构建（来源优先级 `sdn` > `github` > `http` > `p2p`）；`blake3` 相同则不更新。下载内容必须与描述符 `blake3` 一致；P2P 安装还要求策略 `allow_plugin_distribution=true` 且对端信任分 ≥ `min_trust_for_plugin_distribution`。
- 时延：每个 HTTP 请求 4 秒超时，P2P 报价等待 1.8 秒，最坏约 2–4 秒。
- 配置（`config.json`）：`plugin_update_on_load`（默认 `true`，设 `false` 则只加载本地版本）、`plugin_update_sources`（带 `{name}` / `{platform}` 占位符的模板数组，留空 = 默认的 sdn + GitHub 两个地址）。环境变量覆盖：`STARDUST_PLUGIN_UPDATE=0` 关闭检查，`STARDUST_PLUGIN_SOURCES` 整体替换模板列表，`STARDUST_PLUGIN_SDN_BASE` / `STARDUST_PLUGIN_GITHUB_BASE` 替换两个基础地址，`STARDUST_PLUGIN_P2P_WAIT_MS` 调整 P2P 等待时间。
- 控制台在每张卡片显示 `manifest.json` 里的版本号，点击「加载」后按钮变为「检查更新中…」禁用态，完成后 toast 提示结果（`已更新 x → y（来源 …）` / `已是最新` / `更新失败，已加载本地版本`）。`stardust plugin check-update <名称>` 只输出同样的检查报告，不加载。

### 5.6 优质节点：评分、路由、目录与版本推送

**定义**：每个节点按 5 项可测指标计算 0–1000 的综合分；需**同时满足** `score >= min_score`（默认 600）、`trust >= min_trust`（默认 0，被惩罚到负信任分的节点不能成为优质节点）、`uptime >= min_uptime_s`（默认 3600 秒，新上线节点不能立刻充当优质节点）才是**优质节点**；`force_quality` 可整体覆盖以上门槛（仅内网/演示/测试）。本节点自身的 RTT 不按 0 ms 计满分（自测无意义，否则新节点白拿 240 分），与对等节点一样按「未知」保底。门槛都在 `config.json → quality`，可在控制台「优质节点与升级」页修改，或用 `stardust quality --min-score/--min-trust`。

| 指标 | 满分 | 测量方式 |
| --- | --- | --- |
| 时延 RTT | 240 | 发现主题上的 ping/pong 测速；≤5 ms 满分，≥800 ms 归零（未测过给 48 保底） |
| 吞吐 | 60 | 实测 blob 下载吞吐的 EWMA（`bw_kbps`，对数映射到 100 Mbps 满分） |
| 在线时长/资历 | 250 | 自节点首次启动起的 `1 + 小时数`（对数映射，168 小时满分） |
| 空闲存储 | 250 | 数据目录所在磁盘剩余空间（对数映射到 100 GB 满分；未知给 125 中性分） |
| 信任分 | 200 | 信任账本 `-100..100` 线性映射到 `0..200` |

**优质节点的特殊职责**
- **活跃节点目录**：缓存有上限并持久化的在线节点目录（节点 ID、端点票据、评分、是否优质、版本、平台），**新节点一上线立即推送**（对已认识的节点重复 `hello` 时每 60 秒最多推一次）。
- **最新主程序版本**：缓存最新的主程序发布信息（版本/tag/sha256/blake3/下载地址），随目录一起推送，并在发现主题上 gossip `release` 更新。
- **路由**：gossip bootstrap、blob 提供方与子程序分发查询通过 `Shared::known_peer_ids()` 优先选择优质节点（分数高者在前）；发现主题协议包括 `quality`（周期公告）、`ping`/`pong`（测 RTT）、`dir_req`/`dir`（拉取/推送目录）、`release`。
- **公开频道缓存（social 子模块）**：优质节点持久化公开频道条目（15 分钟 TTL、最多 200 条）并推送给新上线节点；任何节点收到 `cache_req` 都会回自己的缓存，并回送对端没有的 `cache_diff` 做信息交换，因此即使原频道创建者下线，频道信息仍然可发现。

**防滥用加固**
- **目录防投毒**：只接受（a）已知优质节点的 `dir` 推送，或（b）携带本机 60 秒内发出的 `dir_req` nonce 的回复；`ticket.id` 与 `node_id` 不一致、ID 非法或分数越界的条目直接丢弃。
- **持久化有界**：每次写入和保存前都裁剪目录 —— 超过 10 分钟的条目删除，其余按「优质优先 → 分数高 → 最近活跃」保留（硬上限 `max(max_directory_entries×4, 128)`），`quality.json` 不会无限增长。
- **自述指标**：`quote` 中的在线时长/磁盘/吞吐为节点自述，评分时与本地实测 RTT、本地信任账本及上述确定性门槛结合；路由只是优先选择优质节点，策略判断永不采信对端自报的优质标记。
- **控制台**：新增「优质节点与升级」页（`view-net`），展示综合分 / 信任分 / 资历 / 磁盘 / 缓存频道数，可修改门槛，列出活跃节点目录与对等节点质量表，显示缓存的发布版本，并提供「检查更新」「下载并升级主程序」按钮。

**命令**
```bash
stardust quality                         # 中文摘要：评分、门槛、优质路由表、对等节点质量、缓存频道数
stardust quality --force-quality true    # 在本数据目录成为优质节点
stardust quality --min-score 500         # 调整门槛
stardust quality --json                  # 原始快照（控制台使用）
```
配置项在 `config.json → quality`：`enabled`、`min_score`、`force_quality`、`announce_interval_s`、`max_directory_entries`、`release_check_interval_s`。

### 5.7 独立升级与防伪校验

- **各自独立升级**：主程序用 `stardust upgrade check|apply`（替换可执行文件后以 `daemon --takeover <pid>` 重启接管）；每个子程序通过 `stardust plugin check-update <名称>` 或控制台「加载」按钮独立升级，互不绑定。
- **唯一信任锚 = GitHub Release**：两条路径都先请求 `https://api.github.com/repos/hktalent/stardust-net/releases/latest`，取 `checksums.json` 资产，并要求 `manifest.version == tag_name`（去掉前缀 `v`）。
- **清单格式**（由 `scripts/release.sh` 生成）：
  ```json
  {"schema":1,"version":"0.1.0","tag":"v0.1.0","files":[
    {"kind":"core","name":"stardust","platform":"x86_64-apple-darwin","file":"stardust-x86_64-apple-darwin",
     "version":"0.1.0","size":9487448,"sha256":"…","blake3":"…"},
    {"kind":"plugin","name":"social","platform":"x86_64-apple-darwin",
     "file":"libstardust_plugin_social-x86_64-apple-darwin.dylib","version":"0.1.0","size":632840,"sha256":"…","blake3":"…"}
  ]}
  ```
- **双重校验**：下载产物必须匹配清单中的 `blake3`；清单条目受信任后再以 `sha256` + `blake3` + 大小复核一次才安装。sdn/P2P 描述符自带的校验和**不**单独采信。
- **可选 Ed25519 签名**：`scripts/release.sh --sign` 会生成 `checksums.json.sig`（对清单原始字节的十六进制签名）。一旦固定公钥（`crates/core/src/upgrade.rs` 的 `RELEASE_PUBKEY_HEX` 或环境变量 `STARDUST_UPDATE_PUBKEY`），签名无效即拒绝更新。
- **失败策略**：清单缺失、版本不符、产物不在清单中、哈希不匹配、签名无效 ⇒ 一律拒绝更新，本地程序不被替换。
- **子程序回滚**：更新子程序前先把当前动态库与 `manifest.json` 备份到一旁；若新版本加载失败，自动恢复旧动态库 + 旧 manifest 并重新加载（返回 `rolled_back: true`），坏版本不会把子程序「更新变砖」。
- **环境变量覆盖**（镜像/测试用，回环 `http://` 仅允许 `127.0.0.1`）：`STARDUST_UPDATE_CHECK=0` 关闭检查；`STARDUST_UPDATE_GITHUB_API`、`STARDUST_UPDATE_TRUST_URL`、`STARDUST_UPDATE_PUBKEY`。
- **发布流程（本机脚本）**：`scripts/release.sh [--version X.Y.Z] [--docker-linux] [--sign --key key.hex] [--add kind:name:platform=/path]` 构建当前平台的主程序与子程序、暂存到 `dist/vX.Y.Z/`、生成 `checksums.json`（及 `.sig`）并打印 `gh release create` 命令。
- **发布流程（自动化，全平台）**：推送版本 tag（`git tag v0.1.0 && git push origin v0.1.0`），GitHub Actions 自动构建 Windows / macOS / Linux 的命令行版与桌面版、多架构 Docker 镜像，并聚合生成全平台 `checksums.json`、创建 GitHub Release（见第十节）。

---

## 六、策略库（奖惩 / 限制 / 分发）

数据文件 `~/.stardust/policy.json`，可用 `stardust policy ...` 查看与修改：

- `allowed_plugins`：允许加载的子程序白名单（默认 `social,tunnel,sync,dedup,rcm,mplay,assist`）；
- `allow_plugin_distribution` / `min_trust_for_plugin_distribution` / `ban_below` / `initial_trust`：子程序 P2P 分发开关、信任分门槛、低于阈值封禁；
- `limits`：`max_blob_bytes`、`max_gossip_bytes`、`max_streams_per_peer`、`max_attachment_bytes`、`max_sync_file_bytes`、`max_streams_opens_per_min`；
- `blocked_peers`、`trust_overrides`、`peer_overrides` 与信任账本 `trust.json`（每次 `trust_report` 记录原因与时间）；
- 子程序通过宿主 `policy_check` 申请动作许可；恶意行为（未验签消息、超大报文等）被核心层直接丢弃并记录。

---

## 七、路线图

- **第一阶段（当前）**：Windows / macOS / Linux 桌面端；高匿社交（聊天、图片/视频/文件）、本地服务转发、工作成果同步、重复文件清理、子程序分发与策略库。
- **第二阶段**：移动端 —— Android、iOS、HarmonyOS（华为）。核心保持 Rust + iroh，子程序 ABI 不变；移动端改由系统 WebView/内嵌 UI 调用同一套守护进程逻辑（现为 `ipc.sock` / Windows 本地端口 IPC，移动端需要裁剪为进程内调用）。
- **小服务**：集成 Aspia（`dchapyshev/aspia`）提供远程桌面（RDP/VNC）与文件管理入口。
- **社交二期**：有偿服务与资源分享（信任分 + 策略库驱动的付费授权流程）。

---

## 八、安全与隐私须知

- 节点身份密钥在 `~/.stardust/identity.key`（0600），丢失即丢失身份，请备份；**不要在不可信机器上导出**。
- gossip 消息全部带应用层 Ed25519 信封（`from / ts / nonce / body / sig`），时间偏差超 600 秒或验签失败一律丢弃；blob 下载按 BLAKE3 哈希校验。
- 匿名频道只保护「频道名与昵称不广播」；你的公网 IP / 直连地址在对等节点层面仍可能可见（与所有 P2P 网络相同）。需要更强匿名可加 `--no-relay` 仅在可信局域网使用，或配合系统级 VPN/Tor。
- `--no-relay` 使用 iroh `Minimal` presets 并禁用 relay，端点只接受已知节点票据中的直连地址。
- 仓库内不包含任何真实凭据、域名或用户数据；测试使用合成值。

## 九、开发

```bash
cargo test --workspace          # 34 个单元测试：策略/公约/信封/子程序纯函数/计划生成
./scripts/e2e_smoke.sh          # 双节点端到端冒烟：社交文本+文件、tunnel 转发、sync 双向、dedup
bash scripts/build_plugins.sh   # release 构建并把七个子程序登记到数据目录
```

架构、子程序 ABI、协议与 Web 控制台 API 见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。深度设计审查（架构、安全、性能与缓存、按模块升级、易用性、桌面 × Docker × Web 联动与交付、路线图）见 [docs/DESIGN_REVIEW.zh-CN.md](docs/DESIGN_REVIEW.zh-CN.md)（[English](docs/DESIGN_REVIEW.md)）；双语子模块开发指南见 [docs/PLUGIN_DEV_GUIDE.zh-CN.md](docs/PLUGIN_DEV_GUIDE.zh-CN.md)（[English](docs/PLUGIN_DEV_GUIDE.md)）。主程序与各子程序的功能逐条验证矩阵（core / social / tunnel / sync / dedup / 控制台共 101 项，及验证中发现并修复的缺陷）见 [docs/VERIFICATION.zh-CN.md](docs/VERIFICATION.zh-CN.md)（[English](docs/VERIFICATION.md)）。远程协助专题文档：[手机远程控制](docs/ASSIST_MOBILE.zh-CN.md)、[命令行原生查看器](docs/ASSIST_CLI_VIEWER.zh-CN.md)。

---

## 十、发布自动化（GitHub Actions）

`.github/workflows/release.yml` 在推送 `v*` tag 时自动发布完整版本（也支持 `workflow_dispatch` 手动输入版本号触发）。

```bash
git tag v0.1.0 && git push origin v0.1.0     # 触发工作流
```

**任务结构**

| 任务 | Runner | 作用 |
| --- | --- | --- |
| `resolve` | ubuntu-22.04 | 从 tag 解析 `version`（`v0.1.0` → `0.1.0`）、`tag`、`major.minor` |
| `build`（矩阵） | ubuntu-22.04、ubuntu-24.04-arm、macos-15-intel、macos-15、windows-latest | `cargo build --release --workspace --target <triple>`，打包命令行版 + 桌面版 + 规范更新产物，冒烟测试二进制，上传 artifacts |
| `docker` | ubuntu-22.04 + QEMU/Buildx | 用 `Dockerfile` 构建 `linux/amd64` + `linux/arm64` 镜像并推送到 `ghcr.io/<owner>/<repo>`，tag 为 `<version>`、`<major.minor>`、`latest`（配置了 `DOCKERHUB_USERNAME` + `DOCKERHUB_TOKEN` 时同步推 Docker Hub） |
| `release` | ubuntu-22.04 | 下载全部平台产物，生成聚合的 `checksums.json`（schema 1，sha256 + blake3，5 平台 ×（主程序 + 4 子程序）= 25 条），可选签名，发布 GitHub Release 并上传全部资产 |

**平台与产物**

| 平台（资产名里的 `<platform>`） | 构建内容 | 命令行版归档 | 桌面版归档 |
| --- | --- | --- | --- |
| 版本 | 支持的系统 | 发行产物 |
| --- | --- | --- |
| 桌面版 | Windows / macOS（Intel + Apple 芯片）/ Linux（x86_64 + arm64） | `stardust-net-desktop-<platform>.app.zip / .tar.gz / .zip` |
| 内网 Web 版（单实例多用户共用） | 5 个平台原生启动包 + Docker（linux/amd64 + arm64） | `stardust-net-intranet-web-<platform>.tar.gz|.zip`（`start-intranet-web.sh` / `Start Intranet Web.bat`，监听 `0.0.0.0:9787 --lan`）；`stardust-net-intranet-web-docker-<version>.tar.gz`（离线 `docker load` + compose 包）；或 `ghcr.io/hktalent/stardust-net:<版本>` |
| 移动端（移动 Web / PWA） | iOS Safari、Android Chrome/Edge（添加到主屏幕）、任意手机浏览器 | 每个节点自带 `http://<节点>:9787/mobile`（含 `/manifest.webmanifest`、`/sw.js`、`/icons/*`）；另有独立静态包 `stardust-net-mobile-<version>.zip` |
| 命令行版 | 5 个平台 | `stardust-net-cli-<platform>.tar.gz|.zip` |

| Platform（`<platform>`） | 构建内容 | 命令行归档 | 桌面归档 | 内网 Web 归档 |
| --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu` | 命令行 + 桌面 + 内网 Web | `stardust-net-cli-<platform>.tar.gz`（`stardust`、`libstardust_plugin_*.so`、README） | `stardust-net-desktop-<platform>.tar.gz`（`stardust-net-desktop` 启动器、`stardust-net.desktop`、`install.sh`：装到应用菜单 + `~/.local/bin/stardust-net-desktop`） | `stardust-net-intranet-web-<platform>.tar.gz`（`start-intranet-web.sh`、`README-intranet-web.txt`、`mobile/` PWA 资源） |
| `x86_64-apple-darwin`、`aarch64-apple-darwin` | 命令行 + 桌面 + 内网 Web | `stardust-net-cli-<platform>.tar.gz` | `stardust-net-desktop-<platform>.app.zip`（`scripts/make-macos-app.sh` 生成的自包含 `星尘之网.app`） | `stardust-net-intranet-web-<platform>.tar.gz`（`start-intranet-web.sh`、`mobile/`） |
| `x86_64-pc-windows-msvc` | 命令行 + 桌面 + 内网 Web | `stardust-net-cli-<platform>.zip`（`stardust.exe`、`stardust_plugin_*.dll`、README） | `stardust-net-desktop-<platform>.zip`（`StardustNet/`，含 `stardust.exe`、DLL 与 `Stardust Net.bat` 启动器） | `stardust-net-intranet-web-<platform>.zip`（`Start Intranet Web.bat`、`mobile/`） |

**移动端 / PWA 说明**：每个节点都提供 `/mobile`（`/m`）手机访问引导页、`/manifest.webmanifest`、`/sw.js`（只缓存静态外壳，绝不缓存 `/api/*`）以及 `/icons/*`、`/apple-touch-icon.png`；控制台本身已做移动端响应式（侧边栏收起为抽屉 + ☰ 按钮、单列卡片、触控尺寸、安全区适配），并带 `apple-mobile-web-app-capable` / `theme-color`，iOS「添加到主屏幕」后全屏运行。纯内网 HTTP 下 iOS 可全屏、Android 为快捷方式；完整离线外壳（Service Worker）需 HTTPS 或 localhost。完整版本矩阵见 `docs/PACKAGING.zh-CN.md`。

每个平台任务同时输出自升级与 `checksums.json` 使用的规范产物：`stardust-<platform>`（Windows 带 `.exe`）以及 `libstardust_plugin_<name>-<platform>.<so|dylib|dll>`（`social`、`tunnel`、`sync`、`dedup`、`rcm`）。发布任务会校验 5 个平台的主程序和每平台 5 个子程序全部齐全（30 条清单），否则中止。

**签名（可选，推荐）。** 在仓库 Secrets 中添加 `STARDUST_RELEASE_KEY`（32 字节 Ed25519 种子的 hex）。`release` 任务会执行 `stardust upgrade sign release/checksums.json --key <文件> --out release/checksums.json.sig` 并上传 `checksums.json.sig`。把对应公钥固定到 `RELEASE_PUBKEY_HEX`（或 `STARDUST_UPDATE_PUBKEY`）后，节点会拒绝任何没有有效签名的清单。未配置该 Secret 时仍会产出发布（哈希校验，未签名）。

**一键轮换密钥并发布版本。** `scripts/rotate-release-key.sh` 会重新生成 `~/.stardust-release.key`、写入仓库 Secret `STARDUST_RELEASE_KEY`、推导并固定公钥到 `RELEASE_PUBKEY_HEX`、运行签名相关单测、提交推送、递增工作区版本、推送 `v<版本>` tag，并（默认）等待 Release 工作流完成，校验已发布 `checksums.json.sig` 且用刚构建的二进制验证真实 Release 验签通过：

```bash
scripts/rotate-release-key.sh --yes                 # 轮换密钥 + 发布下一个 patch 版本
scripts/rotate-release-key.sh --no-release --yes    # 只轮换密钥
scripts/rotate-release-key.sh --version 0.2.0 --yes # 指定版本
scripts/rotate-release-key.sh --dry-run             # 只打印计划，不做任何改动
```

工作区不干净、不在 `main` 分支、或仓库已有 GitHub Release 时会拒绝执行（轮换会使已发布节点内置的旧公钥失效）——确需继续加 `--force`。旧私钥会备份为 `~/.stardust-release.key.bak.<时间>`（0600）。

**桌面版说明**

- 工作流产出的 macOS 应用为 ad-hoc 签名（未公证）；若被 Gatekeeper 隔离：`xattr -dr com.apple.quarantine "/Applications/星尘之网.app"`（或右键 → 打开）。
- Linux 桌面版：解压后执行 `./install.sh`，再从应用菜单启动 "Stardust Net"（启动本地控制台 `127.0.0.1:9787` 并打开浏览器）。
- Windows 桌面版：解压 `StardustNet/` 后双击 `Stardust Net.bat`（首次运行自动初始化数据目录，然后启动控制台）。
- Docker 局域网共用实例：`deploy/docker/docker-compose.yml` 拉取 `ghcr.io/hktalent/stardust-net:${STARDUST_VERSION:-latest}`。

**使用的 Secrets：** `GITHUB_TOKEN`（内置，用于 GHCR 与 Release）、可选 `STARDUST_RELEASE_KEY`、可选 `DOCKERHUB_USERNAME` / `DOCKERHUB_TOKEN`。

**本地演练打包步骤**（不需要 CI）：

```bash
cargo build --release --workspace
bash scripts/ci-package.sh x86_64-apple-darwin x86_64-apple-darwin macos 0.1.0 dist-stage
```


## 许可证

星尘之网整体按 **GNU Affero General Public License v3.0（AGPL-3.0）** 发布，见 [LICENSE](LICENSE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。AGPL 对网络服务同样生效：线上 Demo https://sdn.51pwn.com/ 及任何修改后的网络部署都需要向用户提供对应源码，本仓库即权威源码。macOS 原生抓屏部分适配自 RustDesk `libs/scrap/quartz`（AGPL-3.0；上游 scrap 为 MIT）。
