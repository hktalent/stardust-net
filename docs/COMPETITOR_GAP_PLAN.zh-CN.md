# 星尘之网 v8：竞品差异自查、超越计划与未实现原因

> 日期：2026-12-28。范围：主程序 `crates/core` 与全部按需子模块。原则：**只写已实测或源码可验证的能力**；未实现的明确标注为「预留/未完成」。

## 1. 自查结论（按能力域）

| 能力域 | 领先竞品 | 对手已做到而我们不足 | 我们的差异化 | v3 超越策略 |
| --- | --- | --- | --- | --- |
| P2P 传输 | Tailscale / ZeroTier / frp / clash 系 | 多协议（TCP/UDP/QUIC/WebSocket/WSS/HTTP/ICMP/KCP）自动回退与成熟打洞 | 无账号、去中心、插件按需分发、业务与传输一体 | 建 `transport` 抽象层；`quic_direct` / `quic_relay` 并发竞速 + RTT 统计 + 慢路径自动降权；新增 `stardust net probe` 对 `tcp/tls/ws/wss/icmp` 做真实端口与握手探测（`tcp/kcp/icmp/wss` 数据承载后端仍为预留，不冒充可用） |
| 社交 IM | Signal / Matrix / SimpleX / 微信 | 可靠投递（离线队列、存储转发、端到端应用层加密、多设备、音视频） | 匿名频道、TTL 自动删除、零服务器、聊天内右键协助/同步 | 已落地消息 ID + ACK + outbox 重试 + 历史补发；下一步做优质节点加密信箱与频道日志游标 |
| 内网穿透 tunnel | frp / Cloudflare Tunnel / ngrok | 公网域名/TLS/ACL/审计/限速/断线重连 | 纯 P2P、服务名即入口、与聊天/协助一体 | 已补按服务访问密钥 + `--allow` 节点白名单；每条本地连接独立重连并由 QUIC 双流并发承载（多路复用）；新增应用流上下行字节/连接数流量统计（`status.bridge_traffic`） |
| 远程协助 assist | RustDesk / ToDesk / 向日葵 | WebRTC/H.264 硬编码、低延迟、文件/剪贴板/多屏 | 聊天头像右键即发起、无需公网服务器 | 已做分辨率/帧率/JPEG 质量与静态帧去重、剪贴板双向读取/写入（`/clipboard`，经加密 P2P 会话）；WebRTC/H.264 与文件传输未做 |
| 同步 sync | Syncthing / Resilio | 块级增量、事件 watcher、版本历史、选择性同步、限速 | 与聊天/协助共享一个身份与连接 | 已具备 4 秒轮询；下一步块级 rsync 增量 + FSEvents/inotify + 冲突可视化 |
| 隐私与界面 | 商业产品 | 字段默认隐藏、按需展示、扩展不冲突 | 节点 ID/票据默认隐藏，字段动作由子模块注册 | 已落地 `SD.core.fields.register` / `render` 多提供者注册表，并已推广到 `node_id/node_ticket/peer/channel/session/service` 字段 |

## 2. 可扩展传输层设计（已落地部分）

三层解耦：
1. **协议描述层**：`transport::builtin_protocols()` 统一列出 `quic_direct / quic_relay / tcp / kcp / icmp`（及后续 `ws/wss`），包含 `implemented/available/transport/description`，状态与诊断直接返回，不伪造可用性。
2. **选路执行层**：`transport::connect_best(shared, peer, timeout)`：
   - 从 `EndpointAddr` 拆出「仅 IP 直连地址」与「含 relay 的完整地址」；
   - 若两者都存在且 `transport.race_direct_relay=true`，**并发发起两条连接，取最先成功者**；
   - 记录各路径尝试/成功/失败/RTT EWMA；路径失败或变慢会在下一轮竞速中被自然淘汰；
   - 竞速窗口（默认 2500ms）内都失败则退回完整地址长超时尝试，保证弱网可用性。
3. **业务接入层**：`effects::bridge_one` 不再直接 `endpoint.connect`，统一走 `connect_best`，日志记录选中的 `path_kind`；tunnel / assist 以及未来插件自动获得选路能力。

配置（`config.json.transport`）：
- `race_direct_relay`：默认 `true`
- `race_timeout_ms`：默认 `2500`（300~30000）
- `slow_threshold_ms`：默认 `800`（50~10000）；超过阈值或连续失败 >=3 次自动 `deprioritized`，直连慢时 relay 先行 600ms 再并发直连（已落地）
- `probe_targets`：周期探测目标列表（tcp:// tls:// ws:// wss:// icmp://），每 60 秒执行并写入诊断

诊断：`stardust net doctor` 与 `stardust status --json` 的 `transport.protocols[]` 输出每种协议是否 `implemented/available` 与 RTT 统计。

### 2.1 扩展新协议（如 TCP/WSS/KCP/ICMP）的约定

1. 在 `builtin_protocols()` 中把对应项 `implemented` 改为 `true` 并补齐描述；
2. 实现后端连接函数，返回与 `connect_best` 相同的连接/流接口；
3. 在 `connect_best` 中把新后端加入竞速 `select!`，成功即记录对应 `kind` 的 RTT；
4. 业务层零改动，只需重新编译主程序；插件无需感知协议细节。

### 2.2 自动化选型策略

- **首包竞速**：直连 vs relay 同时拨号，先到先用；
- **阻塞/延时检测**：统计 EWMA RTT 与失败率，超过 `slow_threshold_ms` 的路径标记为 `deprioritized`；
- **失败降权**：连续失败 3 次降低优先级，成功即恢复；统计自动持久化到 `transport.json`，重启后仍生效；
- **协议回退（路线图）**：QUIC/UDP 全部超时 → TCP 直连 → KCP/弱网 → ICMP 受限网络 → WSS/WebSocket 伪装端口。

## 3. 界面易用性与隐私（已落地部分）

- 仪表盘默认**不展示节点 ID 与节点票据明文**，侧边栏只显示「节点已就绪」。
- 新增字段扩展注册表：`SD.core.fields.register(field, {icon, hint, action, copied})`：
  - 只有至少一个已加载子模块注册了某字段，该字段位置才渲染按钮；
  - 鼠标悬停 `title` 显示使用说明，点击默认复制该字段值，也可自定义 `action`；
  - **同一字段允许多个子模块注册多个按钮，互不冲突**；子模块卸载时其注册项自动移除；
  - 已由 `assist` 为 `node_id`、`node_ticket` 注册复制与使用说明，作为示例与首个使用方。

## 4. 10 轮连续迭代记录

| 轮次 | 自查重点 | 落地/验证 |
| --- | --- | --- |
| 1 | 与 Tailscale/frp 的多协议传输差距 | 设计并实现 `transport` 抽象与协议矩阵，明确未实现项不冒充可用 |
| 2 | QUIC 直连被阻塞时无兜底 | `connect_best` 并发 `quic_direct` 与 `quic_relay`，先成功先用并记录 RTT |
| 3 | 业务层直接绑定 endpoint.connect | `bridge_one` 统一接入选路层，日志输出选中路径 |
| 4 | 诊断不可观测 | `net doctor` / `status` 输出协议可用矩阵与路径 RTT 统计；`config_set` 支持 transport 参数 |
| 5 | 节点 ID/票据明文暴露 | 仪表盘与侧栏默认隐藏，仅子模块注册扩展后才显示图标与说明 |
| 6 | 多模块对同一字段扩展会冲突 | `FIELD_ACTION_PROVIDERS` 支持同字段多提供者、按 owner 自动卸载 |
| 7 | assist 可用性 | assist 注册 node_id/node_ticket 复制与悬停说明；维持已有会话/右键入口 |
| 8 | tunnel 访问控制与兼容 | 按服务访问密钥；新增旧数据反序列化兼容测试 |
| 9 | 回归质量 | 新增 transport 单元测试（协议矩阵/直连过滤/统计）与 tunnel 兼容测试；workspace 全量测试 |
| 10 | 文档与后续路线 | 更新 `INTRANET_ARCHITECTURE_REVIEW.zh-CN.md` 与本文；剩余项列入下一轮：TCP/KCP/ICMP/WSS 后端、加密信箱、sync 块级增量、assist WebRTC |

## 5. 下一轮（v4）验收标准

1. `tcp` 后端至少在同局域网/可达端口完成直连竞速，实测日志出现 `P2P 链路选中 tcp`；
2. `quic_direct` 连续失败 3 次后自动把 `quic_relay`/`tcp` 提到优先并记录降权；
3. `stardust net doctor` 可看到每种协议的 attempts/success/fail/ewma_ms；
4. 插件卸载后字段按钮、右键菜单、UI 包、缓存全部消失；
5. 任意两节点消息具备 ACK 与失败可见（`social outbox`），历史补发可重试。


## 6. v4 落地复核（2026-12-28）

本轮把文档中可独立落地的“后续加”全部收口：

| 项目 | 状态 | 说明 |
| --- | --- | --- |
| WSS / WebSocket / TCP / TLS / ICMP 端口与握手探测 | ✅ 已实现 | `stardust net probe <target...>`，支持 `tcp:// tls:// ws:// wss:// icmp://`；`config.transport.probe_targets` 每 60 秒自动探测并写入 `net doctor`/`status` |
| 慢路径自动降权与持久化 | ✅ 已实现 | `slow_threshold_ms` 生效；连续失败 >=3 或 EWMA 超阈值标记 `deprioritized`；直连降权时 relay 先行 600ms；统计持久化 `transport.json` |
| 字段扩展推广到 peer/channel/session/service | ✅ 已实现 | `SD.core.fields.render(field, value)` 可在任意动态列表渲染图标；peers 表、assist 会话、social 频道、tunnel 服务均已接入 |
| tunnel 访问控制 | ✅ 基础闭环 | `--require-key/--key` + `--allow <node_id,...>`（基于 QUIC 认证身份，不信任可伪造 IP）；每条连接重连 + 多路复用 |
| TCP/KCP/ICMP/WSS **数据承载** | ❌ 未实现 | 只有探测能力，不是传输通道；不得在状态中标记为 available |
| 加密信箱、sync 块级增量、assist WebRTC、流量统计 | ❌ 未实现 | 仍属后续版本 |


## 7. v5 落地复核（2026-12-28）

| 项目 | 状态 | 说明 |
| --- | --- | --- |
| peer/channel/session/service 标识字段推广 | ✅ 已完成 | `SD.core.fields.render` 已接入 peers 表、social 频道、assist 会话/对端、tunnel 服务/对端 |
| tunnel 流量统计 | ✅ 已实现 | `Shared.bridge_bytes_up/down`、`bridge_conns`；`stardust status --json` 输出 `bridge_traffic` |
| tunnel ACL / 断线重连 / 多路复用 | ✅ 基础闭环 | `--allow` 节点白名单 + 访问密钥；每条本地连接独立重连；每连接独立 QUIC 双向流并发；IP 层白名单与公网审计未做 |
| assist 剪贴板 | ✅ 已实现 | helper 新增 `GET/POST /clipboard`（macOS pbpaste/pbcopy、Linux wl/xclip/xsel、Windows powershell）；查看器新增“读取对方/发送到对方” |
| assist WebRTC/H.264、文件传输 | ❌ 未实现 | 仍为 MJPEG 查看器 + 键鼠/剪贴板 |
| TCP/KCP/ICMP/WSS 数据承载 | ❌ 未实现 | 仍只有探测；传输数据面继续走 iroh QUIC |
| 频道日志游标 | ✅ 已实现基础版 | `Channel.cursor_ts/cursor_id` 持久化；`hist_req` 携带游标，仅回发游标之后的新消息，`hist` 回包含游标；优质节点加密信箱仍 ❌ 未实现 |
| sync 块级增量 + FSEvents/inotify + 冲突可视化 | ❌ 未实现 | 当前为 4 秒轮询 + 全文件 blob 同步 + 冲突副本 |


## 8. v6 增量（2026-12-28）

- **频道日志游标**：`Channel` 新增持久化 `cursor_ts` / `cursor_id`；`hist_req` 携带 `since_ts/since_id`，服务端 `history_items` 只返回游标之后的新消息（按 ts_ms + id 字典序）；收到 `hist` 后推进本地游标并落盘。空历史也回包，便于请求方推进。
- **assist 剪贴板**、**tunnel 流量统计** 与字段扩展已在 v5 落地。
- 仍需后续：优质节点加密信箱（离线存储转发）、TCP/KCP/ICMP/WSS 数据承载、assist WebRTC/H.264 与文件传输、sync 块级增量/FSEvents/inotify/冲突可视化。


## 9. v7 增量（2026-12-28）

- **sync 块级 rsync 增量**：新增清单（`man_req/man`）、块请求（`blk_req/blk`）、`.stardust/blocks` 块缓存、缺失块计算、块级校验与原子组装；≥512KB 的文件先协商清单，只拉缺失块，4 秒未收到清单自动回退整文件 blob 下载。单元测试覆盖“只传变化块 + 篡改块拒绝”。
- **sync 冲突可视化**：`status` 返回每个目录的 `conflicts[]`（相对路径、大小、mtime），新增 `sync conflicts [id]` 命令；UI 展示冲突副本数量与路径。
- **assist 文件传输**：helper 新增 `GET /file`（列出/下载）与 `POST /file?name=`（流式上传到 `STARDUST_ASSIST_DIR` 或 `~/Downloads/StardustAssist`，1GiB 上限、路径强制 basename、临时文件原子改名）；查看器新增文件选择、发送、刷新、下载按钮。
- 仍 ❌ 未实现：优质节点加密信箱、TCP/KCP/ICMP/WSS 数据承载、assist WebRTC/H.264、FSEvents/inotify 原生事件 watcher（当前仍是 4 秒轮询扫描）。


## 10. v8 增量（2026-12-28）

- **文件大小默认上限**：`policy.limits` 新增 `auto_file_limit`（默认 true）与 `file_limit_percent`（默认 66），有效上限实时取数据目录磁盘空闲空间 × 66%（`max_blob_bytes / max_attachment_bytes / max_sync_file_bytes`）；可改为 false + 手工值。assist helper 同步采用“空闲空间 2/3”，支持 `STARDUST_ASSIST_MAX_BYTES`、`STARDUST_ASSIST_DISK_PERCENT` 覆盖。
- **真实数据承载原语（`crates/core/src/carrier.rs`）**：TCP 认证帧（双向挑战握手 + keyed-BLAKE3 MAC + 流混淆）、WebSocket/WSS 二进制帧（Rustls TLS + RFC6455）、KCP 风格可靠 UDP（seq/ACK/重传）、ICMP Echo 载荷（`ping -p`，1~16 字节小报文）。TCP 与 KCP 通道有回环/错误密钥测试。
- **优质节点加密信箱（`crates/core/src/mailbox.rs`）**：Ed25519 节点 ID → X25519 临时密钥 → AES-256-GCM 信封；含本地 JSON 信箱、去重与每收件人配额；测试覆盖加解密、非收件人失败、密文篡改拒绝、配额淘汰。
- **sync 原生 watcher**：引入 `notify`，macOS FSEvents / Linux inotify / Windows ReadDirectoryChangesW 事件驱动扫描。
- **assist H.264**：helper 新增 `/h264`（ffmpeg image2pipe → libx264 ultrafast+zerolatency → fragmented MP4），查看器支持 MJPEG/H.264 切换。
- 仍待完成：把 carrier 原语接入 tunnel 主桥接自动回退与地址交换；信箱 gossip 推送/拉取到优质节点；assist WebRTC 信令与浏览器播放器；H.264 流在浏览器端用 MSE 播放。


---

## 11. v8 竞品横向对比（2026-12-28）

> 口径：只列“竞品已成熟、我们当前仍不足”的地方。**不足不等于必须照搬**；下面同时写明不立即实现的技术/产品原因，以及要补齐需要的前置条件。历史章节中的“未实现”反映当时版本，以本节为当前状态。

### 11.1 与主要竞品的能力对照

| 能力域 | 主要竞品 | 竞品成熟能力 | 星尘当前状态 | 当前差距（如实） |
| --- | --- | --- | --- | --- |
| 组网/传输 | Tailscale、ZeroTier | WireGuard 数据面、成熟 NAT 打洞、DERP/中继、ACL、MagicDNS、移动端 | `iroh` QUIC 直连/relay 竞速、RTT 统计、慢路径降权；`carrier.rs` 新增 TCP 认证帧 / WS/WSS / KCP / ICMP 小载荷原语 | carrier 原语尚未接入 tunnel 主桥接自动回退；无成熟打洞与中继网络；无移动端；无域名/DNS；ICMP 仅 16 字节控制报文 |
| 内网穿透 | frp、Cloudflare Tunnel、ngrok | TCP/HTTP/HTTPS 隧道、TLS 终止、子域名、鉴权、限速、审计日志、连接池、稳定重连 | 服务名即入口、访问密钥、节点白名单、每条连接独立重连与 QUIC 双流、上下行字节统计 | 无公网域名/证书自动签发、无 IP 白名单、无限速、无公网审计、无 frp 式多客户端管理；carrier 回退未接入 |
| 远程协助 | RustDesk、ToDesk、向日葵 | WebRTC/自研低延迟、H.264/H.265/VP9 硬编码、音频、多屏、文件传输、剪贴板、权限确认、会话录制 | MJPEG 查看器、分辨率/FPS/质量/静态帧去重、剪贴板双向、文件上传下载、H.264 `/h264`（ffmpeg libx264 fragmented MP4）、右键发起 | **不是 WebRTC**：无 SDP/ICE/STUN/TURN、无拥塞控制、无音频、无硬编码优先、无 MSE 播放器；H.264 只是 HTTP 长连接，浏览器兼容性未全面验证 |
| 文件同步 | Syncthing、Resilio | 块级 rsync（滚动校验）、多版本、选择性同步、冲突可视化、事件 watcher、限速、发现/中继 | 256KB 块级清单 + 缺失块拉取 + 块缓存/原子组装、冲突副本展示、`notify` 原生 watcher、密码派生 topic、端到端传输 | 不是完整 rsync：无滚动校验，只按固定 256KB 块哈希；块经 gossip base64 分片，极高延迟/大文件吞吐不如专用协议；无版本历史、选择性同步、限速、移动端 |
| 加密 IM | Signal、Matrix、SimpleX | Signal 双棘轮、多设备、离线存储转发、群组密钥、媒体端到端加密、已读/输入状态 | 匿名/公开频道、消息 ID + ACK + outbox 重试、历史补发、频道日志游标、TTL、图片/语音/视频内联 | 无 Signal 级双棘轮与群组密钥；加密信箱只有 X25519+AES-GCM 信封和本地存储，**未接入 gossip 复制到优质节点**；无多设备同步 |
| 匿名通信 | Tor、SimpleX | 多层中继、流量混淆、元数据最小化、抗流量分析 | 去中心 topic、匿名频道令牌、无账号、节点 ID 默认隐藏 | 无洋葱路由/流量填充/抗流量分析；relay 仍是 iroh 自有 relay；不承诺抗国家级审查 |
| 公网可用性 | Cloudflare Tunnel、ngrok | 全球边缘、DDoS、WAF、可观测性、SLA | 单实例 Docker、站点 `sdn.51pwn.com`、一键安装脚本 | 无边缘节点/SLA/集中监控；依赖自建站点与 GitHub 下载 |

### 11.2 为什么不立即实现这些差距

#### A. TCP/WSS/KCP/ICMP 尚未接入 tunnel 主桥接

**原因不是“不会写协议”，而是接入点需要一整套分布式前提：**

1. **缺少对端地址交换**：QUIC 直连靠 `EndpointAddr`，而 TCP/WSS 需要“IP:端口 + 路径 + TLS SNI/证书”或预共享中继地址；当前 gossip 没有承载独立的 carrier 监听地址通告，贸然接入会形成“能握手但没有对端地址”的伪功能。
2. **NAT 与打洞缺失**：TCP 主动监听在 NAT 后不可达，需端口预测/打洞/中继；KCP 是 UDP 上层协议，仍需 UDP 打洞；ICMP 在云主机和多数企业网被禁。没有打洞时“多协议”只能在局域网或已有可达端口上生效，不能冒充公网可用。
3. **认证与身份绑定**：现有业务流鉴权绑定 iroh QUIC 的节点身份；carrier 必须复用 Ed25519 节点身份做会话绑定，防止中继/重放。TCP carrier 目前有共享密钥握手，但还没有接到节点身份与策略引擎（ACL、限流、审计）。
4. **验证成本高**：需要跨平台（macOS/Linux/Windows）、弱网丢包、NAT 拓扑、MTU、半开连接、并发竞速回归。当前仅有本机回环/错误密钥测试，未达到生产切换条件。
5. **不做的收益/风险判断**：主链路已有 QUIC 直连+relay 竞速；在没有地址交换和打洞前强行接入，会把“QUIC 失败后可回退”变成“所有路径都不通时更难诊断”。因此暂以 **carrier 原语 + 探测** 形态存在，下一步先补地址通告与策略绑定。

#### B. 优质节点加密信箱尚未接入 gossip 复制

1. **只有密码学与本地存储，不等于可靠信箱**：还需要优质节点筛选（在线时长/存储/带宽）、信封复制/去重/防刷、收件人离线队列、ACK 与过期回收、容量配额与磁盘水位控制。
2. **抗滥用问题**：任何人都能向任意节点 ID 塞密文；若没有 PoW/信誉/限速，优质节点会被垃圾信封打满。需要和信誉分、存储配额、TTL 一起设计，不能只加一个 gossip 事件。
3. **隐私与可观测性冲突**：信箱要暴露“收件人存在/有未读”还是完全盲存？当前没有定论；错误设计会泄露社交图谱。
4. **现状用途**：`mailbox.rs` 已能正确加解密与本地入箱/取件（篡改/非收件人失败已测），为接入 gossip 做好了密码学底座；在复制协议与防滥用未完成前不宣称“离线消息可靠”。

#### C. assist 没有实现 WebRTC

1. **WebRTC 是完整栈**：SDP、ICE、STUN/TURN、DTLS-SRTP、拥塞控制、抖动缓冲、关键帧请求、浏览器 MSE/MediaSource 都需要实现或引入成熟库；不是“把 MJPEG 换个编码”那么简单。
2. **P2P 路径权限**：当前 assist 是本地 helper + 经 QUIC 的 HTTP 访问；浏览器端 WebRTC 需要信令通道、候选地址交换、NAT 穿透、证书指纹校验，还要处理 Chrome/Safari 自动播放与安全上下文（HTTPS/localhost）。
3. **H.264 已做但属于降级方案**：`/h264` 用 ffmpeg libx264 输出 fragmented MP4，属于 HTTP 长连接，不是 WebRTC；没有 MSE 播放器时浏览器兼容性有限，且只编码画面、不传音频。先保留 MJPEG 兼容 + H.264 低带宽可选，不冒充 WebRTC。
4. **硬编码/多屏/音频**：需要 macOS VideoToolbox、Windows Media Foundation、Linux VAAPI 分支与设备权限管理；当前未覆盖，故不宣称达到 RustDesk 低延迟水平。

#### D. ICMP 只能做小载荷，不是完整数据通道

- 系统 `ping -p` 模式最多 16 字节；原生 raw socket 需 root/管理员权限，macOS/Linux/Windows 行为不同；多数云网络和 IDC 过滤 ICMP。把它作为“受限网络发现/唤醒/小控制面”合理，作为批量数据通道既不安全也不可靠；因此没有把它包装成通用隧道。

#### E. sync 不是完整 rsync

- 当前按 256KB 固定块哈希缺失块，不是 rsync 滚动校验（rolling checksum）→ 文件插入一个字节会导致后续块全部变化；实现滚动校验+变长块需额外算法与协议设计。
- 大文件块经 gossip base64 传输，单块约 350KB JSON，吞吐受 gossip 消息上限与串行请求限制；没有专用流控、压缩、并发窗口。为不破坏现有小文件路径，只对 ≥512KB 走块增量，超时回退整文件。
- 没有版本历史/选择性同步/限速：需要额外本地版本库与配额策略，超出当前“工作目录双向同步”的最小闭环。

#### F. tunnel 没有公网网关级能力

- 公网域名、TLS 自动签发、WAF/DDoS、IP 白名单、限速、审计需要独立网关/反向代理与证书生命周期管理；当前定位是“零服务器 P2P 访问”，不想把主程序做成一个半成品 frp/Cloudflare。
- 节点白名单基于 QUIC 认证身份比 IP 更可信；做 IP 白名单需要记录真实对端 IP、处理代理/NAT 后的伪造头与 IPv6，安全语义复杂，暂未实现。

#### G. IM 未达到 Signal 级

- 双棘轮/群组密钥/多设备/密封发送需要长期密码学工程与审计；当前优先保证“频道消息可靠、可增量历史、可匿名”，加密信箱与离线队列仍在补。
- 音视频通话未做：assist 是远程桌面，不是 IM 通话；需要另建信令与媒体栈。

### 11.3 结论：哪些“不如”是设计取舍，哪些是必须补的短板

- **设计取舍（不承诺）**：不做全球边缘网络/SLA、不做抗国家级流量分析、不做运营商级 DDoS 防护、不做商业远程桌面全套硬编码/多屏/音频、不做 frp 全功能网关。
- **必须补的短板（按优先级）**：
  1. carrier 地址通告 + 节点身份绑定 + tunnel 自动回退；
  2. 信箱 gossip 复制、ACK/过期/防刷配额；
  3. assist WebRTC 信令 + MSE 播放 + H.264 实测； 
  4. sync 滚动校验与并发块传输/限速；
  5. tunnel IP 白名单/限速/审计。
- 在上述完成前，文档与状态面板继续如实标注，不把“原语已存在”写成“端到端已可用”。

## 12. v9 增量（2026-12-28）：三源集成落地与诚实边界

### 12.1 TCP carrier 接入 tunnel 自动回退 + 地址交换（✅ 已落地并测试）
- `carrier.rs` 新增 SDC2 节点身份握手：客户端/服务端用 Ed25519 身份经 X25519（`mailbox::pair_key`）派生会话密钥，双向挑战应答（不预分发共享秘密），随后每帧 keyed-BLAKE3 MAC + 流混淆；`TcpFrameIo::connect_node / accept_node / into_split`。
- 核心启动时监听 `transport.carrier_tcp_listen`（默认 `0.0.0.0:46500`，失败回退 `127.0.0.1:0`）并把对外地址写入 `Shared::carrier_addr`。
- 发现主题 `hello` 携带 `carrier` 地址；对端收到后校验 `host:port` 写入 `carrier_addrs`，实现地址交换。
- `effects::bridge_one`：QUIC 直连/relay 均失败且已知对端 carrier 地址时，自动回退 `carrier_bridge::open_carrier_tunnel`；入站 `carrier_bridge::handle_inbound` 经 `tunnel resolve`（白名单 + 访问密钥 + 节点 ID 来自握手身份）校验后桥接到本地目标，`bridge_bytes_up/down/conns` 同步计数。
- 测试：`carrier::tests::node_identity_tcp_carrier_roundtrip_and_tamper_reject`（正常往返 + 身份不匹配拒绝）；全量 `cargo test --workspace` 通过（core 50 项）。
- **边界**：WS/WSS、KCP、ICMP 仍是 `carrier.rs` 原语与协议矩阵/探测可用项，**尚未**各自建立 tunnel 入站服务与回退桥接；当前生产回退路径是 TCP carrier。ICMP 仅 16 字节控制载荷，不适合作为数据面。

### 12.2 加密信箱经 Gossip 自动推送到优质节点（✅ 已落地并测试）
- `mailbox::MAILBOX_TOPIC = stardust.mailbox.v1`，核心启动加入该主题；10 秒周期 `mailbox::tick` 推送发件箱并把 `mbox_pull` 发给主题。
- 协议：`mbox_put`（仅优质节点缓存，校验 `from == gossip 来源节点`、收件人合法、密文大小上限；每收件人 200 封配额；落盘 `mailbox_relay.json`；回 `mbox_ack` 清空发件箱）、`mbox_pull / mbox_items`（仅目标收件人接受并写入 `mailbox_inbox.json`，触发 `mailbox/received` 事件）、`decrypt_inbox` 用本机私钥解密。
- **边界**：`mbox_items` 走主题广播，其他节点只见密文无法解密；尚未做“已读回执/过期回收/按存储水位淘汰”；本机发信入口目前为 `mailbox::queue_send` 库函数（未接控制台/CLI）。

### 12.3 assist 的 WebRTC 信令、ICE 与浏览器 MSE 播放器（✅ 已落地并实测）
- 依赖 `aiortc`（已安装 1.18.0）。helper 内置 `ScreenTrack`（抓屏 JPEG → `av.VideoFrame` → WebRTC 视频轨道）与 `RtcSessions` 异步 PeerConnection 管理。
- 信令/ICE 端点：`POST /rtc/offer`（创建 PC、加视频轨、setRemoteDescription、createAnswer、等 ICE 收集返回 Answer SDP）、`POST /rtc/candidates`（Trickle ICE）、`POST /rtc/close`、`GET /rtc/status`；ICE 服务器由 `STARDUST_ASSIST_ICE_SERVERS`（默认 `stun:stun.l.google.com:19302`）与 `STARDUST_ASSIST_TURN_USER/PASS` 配置。
- 查看器新增 `WebRTC` 与 `H.264·MSE`：WebRTC 走 Offer/Answer + Trickle ICE，`ontrack` 播放远端视频；MSE 用 `MediaSource('video/mp4; codecs="avc1.42E01E"')` 分片追加 `/h264` 流并自动重连。
- 实测：Python aiortc 客户端对 `/rtc/offer` 发起 recvonly 请求，Answer 含 `m=video` 与 5 个 ICE candidate，`connectionState=connected`、`iceConnectionState=completed`，并成功收到一帧 `2880x1800 yuv420p`；`/h264` 在干净单连接下 15 秒收到约 304KB fMP4（`ftyp` 头有效）。首片延迟约数秒（抓屏约 0.55s/帧 + ffmpeg 探测），已加 `-frag_duration 200000` 缩短首片。
- **边界**：无音频；无 H.265/硬编码器协商；无拥塞控制调优；未在真实浏览器 UI 中做点击回归（只验证了协议/媒体层）；`/h264` 首片延迟仍高于 WebRTC。

### 12.4 v9 竞品对比修正
- **Tailscale/ZeroTier**：差距从“carrier 未接入业务”缩小为“仅 TCP carrier 接入 tunnel 回退，WSS/KCP 未接入；无成熟 NAT 打洞”；仍无移动端/DNS。
- **frp/Cloudflare Tunnel**：tunnel 现在具备 QUIC→TCP carrier 的身份认证自动回退，但仅对 tunnel 生效；仍无公网域名/证书/限速/审计。
- **RustDesk/ToDesk**：assist 现在具备真实 WebRTC 视频（SDP/ICE/STUN/TURN 可配）与 MSE 回退，不再是“仅 MJPEG/HTTP”；仍缺音频、硬编码、多屏、权限确认与真实浏览器端回归。
- **Signal/Matrix/SimpleX**：加密信箱已接入 Gossip 中继闭环（发送→优质节点缓存/ACK→收件人拉取→私钥解密），但缺双棘轮/多设备/群组密钥/过期回收，且发信入口未接 UI/CLI。

## 13. v10 增量（2026-12-28）：WSS / KCP + P2P（NAT）打洞接入 tunnel 回退链

### 13.1 回退链（tunnel）
QUIC 直连/relay 均失败时按顺序尝试，全部失败返回聚合错误：
1. **TCP carrier**：SDC2 身份握手（Ed25519→X25519 双向挑战），gossip `hello.carrier` 交换地址。
2. **WSS carrier**：自签 TLS（rcgen）+ WebSocket `/carrier` + SDC2 握手 + 每帧 MAC/XOR；客户端用 gossip `hello.wss_fp` 固定证书 SHA-256 指纹（不依赖 CA），`hello.wss` 交换 URL。监听 `transport.carrier_wss_listen`（默认 `0.0.0.0:46501`，冲突回退临时端口）。
3. **UDP 打洞 + KCP**：监听 `transport.carrier_udp_listen`（默认 `0.0.0.0:0`）；启动时用 STUN Binding Request（`transport.stun_server`，默认 `stun.l.google.com:19302`）获取公网 `ip:port` 映射，失败则通告本地地址；`hello.udp` 交换地址。访问方用 `SDPU` 打洞包双向确认后，在**同一 UDP 套接字**上用 KCP 风格可靠帧发送带 Ed25519 签名的 tunnel 请求（时间戳 120 秒防重放），服务端验签 + `tunnel resolve` 授权（白名单/访问密钥/节点 ID）后桥接。`KcpConn` 支持共享套接字、ACK、DATA 缓存与重传。

### 13.2 测试
- `carrier::tests::udp_punch_then_kcp_conn_roundtrip`：双向 UDP 打洞成功，并在同一套接字上完成 KCP 可靠往返。
- `carrier::tests::wss_carrier_pinned_cert_roundtrip`：自签 TLS + 证书指纹固定 + WebSocket Upgrade + SDC2 握手 + 数据帧往返；错误指纹 TLS 必须失败。
- 全量 `cargo test --workspace` 通过（core 52 项）。

### 13.3 诚实边界
- **NAT 打洞适用范围**：当前为锥形 NAT（full-cone / restricted-cone）设计；双方均为对称 NAT 时会失败（需端口预测或 TURN/relay，尚未实现）。STUN 只用于发现自身映射，未内置公网 STUN/TURN 服务。
- **KCP 并发**：UDP carrier 入站当前一次只接受一个活动 KCP 会话（`active` 互斥），其他节点同时回退会等待/失败；未做多会话 demux。
- **WSS 无公网 CA 依赖**：自签证书靠 gossip 指纹固定；若 gossip `hello` 未到达则无法回退 WSS。`hello` 本身经 iroh QUIC 认证，指纹不通过明文网络裸传。
- **ICMP 仍未接入 tunnel 业务面**（仅 16 字节控制载荷）。
- 单机双节点测试时 WSS 默认端口冲突会回退临时端口，实际跨机部署每节点独立主机不受影响。

## 14. v11 增量（2026-12-28）：assist 的 WebRTC / H.264 与文件传输升级

### 14.1 共享抓屏管线（ScreenCapture）
- 新增单个共享抓屏管线：macOS 优先 `ffmpeg -f avfoundation` 连续抓屏（按设备名解析 `Capture screen` 索引，采集固定 30fps 后用 `fps` 滤镜限速，输出 JPEG 流按 SOI/EOI 切帧）；Linux `x11grab`、Windows `gdigrab`；4 秒内未出帧（如系统屏幕录制权限未授予）或 ffmpeg 不可用自动回退到逐帧抓屏（macOS `screencapture`）。
- MJPEG `/stream`、H.264 `/h264`、WebRTC `ScreenTrack` 三条出口共用同一份最新帧（按 seq 同步，静态画面 MJPEG 仍做字节级去重），不再多个消费者各自重复抓屏。
- `/config` 支持热调 `max_width / fps / bitrate / quality` 并重启抓屏管线；`/rtc/status` 暴露抓屏模式与当前配置。macOS 默认画质分辨率变为浏览器端可选（原始/1080p/720p/540p）与帧率（4/8/15）。

### 14.2 WebRTC / H.264
- `RtcSessions._offer` 在 `setRemoteDescription/createAnswer` 前对视频 transceiver 调用 `setCodecPreferences`：默认 **H264 优先（constrained baseline 42001f / 42e01f，packetization-mode=1）**，其次 VP8；`/rtc/offer` 可用 `codec:"vp8"` 切回 VP8，并支持透传 `max_width/fps` 给该会话的 `ScreenTrack`。
- `ScreenTrack` 改用共享抓屏管线（循环取帧 + `av` 解码为 yuv420p），不再每帧调用 `screencapture`。
- `/rtc/status` 以浏览器可用格式返回 `ice_servers`（`STARDUST_ASSIST_ICE_SERVERS` / TURN 凭据）；浏览器端 `useRTC` 读取该配置、对 recvonly transceiver 设置 H264 `setCodecPreferences`、Trickle ICE；**8 秒内 ICE 未连通或连接失败自动回退到经加密 P2P 隧道传输的 H.264·MSE**，页面即时提示。
- 实测（本机 loopback，aiortc 客户端）：请求 `codec=h264` 时 Answer 视频 m-line 首选负载为 H264（`rtpmap:99 H264/90000`、`100 rtx`），请求 `codec=vp8` 时首选为 VP8；连接状态 `connected` 并持续收到视频帧（2880x1800）。

### 14.3 文件传输（经加密 P2P 桥接的 HTTP）
- 分片上传 API：`POST /file/init`（校验文件名/大小上限 → `upload_id` + 1 MiB `chunk_size`）→ `POST /file/chunk?upload=<id>&offset=<n>`（偏移不符返回 409 + `expected`，客户端据此续传；单块上限 8 MiB）→ `POST /file/complete`（校验总大小与可选 SHA-256，原子 `os.replace`；重名自动改名 `name (1).ext`）→ `POST /file/cancel`；临时文件 `.upload-<id>.part`，2 小时过期清理，最多 16 个并发上传。
- 下载 `GET /file?name=` 支持单段 `Range`（`bytes=a-b` / `bytes=a-` / `bytes=-suffix`，返回 206 + `Content-Range` + `Accept-Ranges: bytes`，非法/越界 416）；`GET /file` 列表跳过上传临时文件并附带 `free_bytes`、`max_bytes`、`chunk_size`。
- 大小上限保持默认“磁盘空闲空间 2/3”（`STARDUST_ASSIST_MAX_BYTES` / `STARDUST_ASSIST_DISK_PERCENT` 可改）；超限在 init 阶段即拒绝。
- 浏览器端：文件选择支持多选，也可把文件拖放到窗口任意位置；1 MiB 分片 XHR 上传，显示进度条/百分比/速率/耗时；支持取消（中止当前块并调用 `/file/cancel` 清理）；≤64 MiB 的文件在上传前计算 SHA-256 交由对端校验；对方文件列表（大小 + 上限提示）与下载按钮。
- 实测：2.1 MB 随机数据 3 片上传，插入错误 offset 的续传请求返回 409 且续传成功；落盘字节与 SHA-256 一致；重名自动改为 `演示 文件 (1).bin`；SHA-256 不匹配返回 400 且清理临时文件；Range 0-99 / 100- / -50 均返回 206 且内容精确匹配；越界 Range 416；`../etc/passwd` 路径穿越 404；超过上限的 init 返回 400。

### 14.4 诚实边界
- WebRTC 媒体仍为浏览器与发起方本机辅助进程之间的 UDP/ICE 直连（或自行配置 TURN），不经过星尘 P2P 隧道；跨对称 NAT 时依赖 `STARDUST_ASSIST_ICE_SERVERS` 配置 TURN，否则会在 8 秒后回退到经 P2P 的 H.264·MSE（延迟更高）。
- H.264 fMP4（MSE）首片延迟受 ffmpeg 与勾屏启动影响，本机高负载实测约 5 秒，之后持续输出；无音频轨、无硬件编码。
- macOS `ffmpeg avfoundation` 屏幕抓取依赖系统“屏幕录制”权限且设备索引会随虚拟摄像头变化（运行时按名称解析）；权限缺失时 4 秒内自动回退到 `screencapture` 逐帧抓屏（约 1-2 fps）。
- 浏览器端 UI 逻辑只做了 JS 语法检查与接口级自动化验证，未在真实浏览器里做拖放/点击回归。

## 15. v12 增量（2026-12-28）：TURN 中继、持久化消息库、多端同步与易用性重设计

### 15.1 TURN 中继（assist 子模块，RFC 5766 最小实现，仅 TCP 传输）
- `plugins/assist/helper/assist_helper.py` 新增 TURN-over-TCP 服务：Allocate / Refresh / CreatePermission / ChannelBind / Send Indication / ChannelData 双向转发，STUN Binding；长期凭证 `MD5(user:realm:pass)` + HMAC-SHA1 MESSAGE-INTEGRITY，无鉴权或密码错误回 401（REALM + NONCE + ERROR-CODE）；权限按 IP 粒度校验（RFC 5766 语义：未授权 IP 的数据不转发），relay 使用独立 UDP 套接字，channel 号 0x4000–0x4FFF。
- 凭证与端口由子模块注入：`--turn-port <p> --turn-user <sid> --turn-pass <token>`，每次会话随机端口 + 一次性凭证，helper 退出即失效。
- assist 插件（Rust）改造：`spawn_helper` 同时分配 HTTP 端口与 TURN 端口并等待两个端口就绪；`Session` 新增 `turn_service / turn_bridge_req / local_turn`；查看方 `accept` 时额外建立第二条 P2P 流映射（`meta.kind = "turn"`）把发起方内置 TURN 暴露到查看方本机；`local_url` 追加 `?turn=<addr>&tu=<user>&tp=<pass>`；`handle_stream_in` 按 `kind` 分流到 TURN 或 HTTP 后端；`end`/对端结束同时关闭两条桥。
- viewer 页面：`turnIce()` 从 URL 参数生成 `{urls:['turn:<addr>?transport=tcp'], username, credential}` 并并入 `iceServers`，WebRTC 在此前 NAT/STUN 打洞失败时可直接走 TURN 中继，仍失败才回退经 P2P 隧道的 H.264·MSE。
- 实测：Python 客户端完成 401 质询 → 错密码拒绝 → Allocate（relay/mapped 地址 + MESSAGE-INTEGRITY 校验通过）→ CreatePermission → ChannelBind → ChannelData 往返（echo 服务收到并回包）→ Send Indication 转发；未授权 IP 不转发。

### 15.2 持久化消息库 `crates/core/src/msgstore.rs`
- 纯 Rust 追加写 JSONL（不引入 SQLite/外部依赖），`<data_dir>/msgstore/<blake3(channel)[..32]>.jsonl`，每行 `{"ch","msg"}`；内存索引按频道保存消息与去重键（消息 `id`，缺失退回 `from|ts_ms|text`）；单频道上限 5000 条，超出截断并原子重写（`.tmp` + rename）。
- 能力：`append`（幂等去重 + fsync/flush）、`query(channel, limit, before_ts, q)` 分页/文本过滤、`search(q, limit)` 跨频道、`delete`、`clear`、`since(since_ts, limit)` 增量导出、`channels()` 频道统计、`stats()`、`channels.json` 频道名索引；启动时 `load_all` 扫描恢复。
- 接入：宿主能力 `host_call` 新增 `msg_append / msg_query / msg_search / msg_clear / msg_delete / msg_stats / msg_channels / msg_since`；IPC/控制台新增 `msg_stats / msg_channels / msg_query / msg_search / msg_since / msg_append / msg_clear`（写操作纳入管理员权限）。
- 社交插件（social）：`push_message` 同步写入消息库（并触发多端同步入队）；启动时把消息库与旧 kv 数据合并去重；`clear` 同步清空消息库对应频道。

### 15.3 多端同步 `crates/core/src/devsync.rs`
- 模型：每台设备保留独立身份（不共享私钥），通过 8 位配对码（字符集去除 0/O/1/I，10 分钟有效、一次性）建立同步组；配对主题 `derive_topic("stardust.device.pair.v1", [code])`，同步主题 `derive_topic("stardust.device.sync.v1", [group_key])`，均走已签名 gossip 信封。
- 协议：`join` → `welcome`（发 group_key + 设备列表）→ 加入方在同步主题发 `req{since_ts}` → 已配对设备用 `data{items,seq,total,done}` 分片（每片 ≤12KB）补发历史 → `dmsg{ch,msg,n}` 实时同步。设备鉴权：仅设备列表内节点可发 `dmsg/req/data`；nonce 窗口去重防重放；写消息库后直接落盘不再回环广播。
- 健壮性：gossip 邻居建立前首包可能丢失，加入方在收到 `welcome` 前每秒重发 `join`（最长 5 分钟），收到 `welcome` 后 60 秒内每秒重发 `req` 直到收到 `done`；已配对设备重发 `join` 时重发 `welcome`。
- 状态持久化 `<data_dir>/devices.json`（设备列表、group_key、配对码）；宿主能力 `device_pair / device_join / device_list / device_remove / device_sync_now`；IPC 命令 `devices / device_pair_start / device_join / device_remove / device_unlink / device_sync_now`（写操作需管理员令牌）；心跳每秒 flush 待发队列、每 15 秒重新确保主题订阅。
- 两节点实测（本机回环，各自独立数据目录）：配对成功 → 配对前历史消息补发到新设备 → 双向实时同步 → 两端消息 id 完全一致 → 跨频道搜索 → 移除设备，全部通过。

### 15.4 易用性重设计（控制台 + 各应用界面）
- 术语去技术化（中英双语同步）：节点 ID → 设备号 / Device ID；节点票据 → 邀请链接 / Invite link；对等节点 → 联系人 / Contacts；子模块、子程序 → 应用 / App；加载 → 启用、卸载 → 停用；策略库 → 安全与权限 / Security；白名单 → 允许列表；封禁 → 拉黑；信任分 → 信誉分；高匿名社交 → 加密聊天 / Encrypted Chat；优质节点 → 加速节点 / Accelerator node；节点参数 → 设备设置；守护进程 → 后台服务；独立窗口 → 新窗口。
- 仪表盘新增「多端同步」卡片：显示已连接设备数、生成/输入配对码、设备列表（名称/设备号前缀/加入时间/移除）、立即同步、解除全部配对；事件流与 4 秒轮询自动刷新；文案全部中英双语。
- 保留公共浮动 footer 与默认跟随系统语言。

### 15.5 顺带修复
- 运行中调用 `Handle::block_on` 触发 "Cannot start a runtime from within a runtime" 崩溃（fresh 数据目录启动守护进程时 carrier/WSS 监听、assist 桥接、设备配对均可能触发）：新增 `util::block_on_rt`，当前线程处于 Tokio 运行时内时用 `block_in_place` 让出执行权，否则直接 `block_on`；`carrier_bridge.rs / effects.rs / state.rs` 全部切换。

### 15.6 诚实边界
- TURN 为最小可用实现：仅 TCP 传输、无 TLS/DTLS、无 Refresh 过期回收与配额、无 IPv6、无 STUN 服务端；凭证随会话一次性下发。
- 消息库为单进程 JSONL 追加 + 内存索引，非 SQLite：无全文索引（子串扫描）、单频道 5000 条上限、不做跨进程并发写保护。
- 多端同步依赖 gossip 最终可达（跨 NAT 场景仍依赖 relay/打洞/加速节点）；同一设备被重复加入会按 node_id 去重；解除配对不会撤销已同步到对方的历史消息。
- 控制台新卡片与术语替换做了 JS 语法检查、i18n 键完整性检查与接口级自动化（devices/配对/消息库）验证，未在真实浏览器做逐页视觉回归。

## 16. v13（2026-12-28）企业级功能：审批入群、成员名册、公告只读、撤回、导出、审计日志

> 对标：钉钉/飞书/企业微信/Slack/Teams/Discord 的群成员管控与审计合规能力。定位：不依赖中心服务器，把“谁能进群、谁能发言、谁被移出、谁做了什么”全部放在 P2P 频道协议 + 本地审计里。

### 16.1 频道模型扩展（`plugins/social/src/lib.rs`）
- `Channel` 新增（全部 `#[serde(default)]`，旧数据/开放频道完全兼容）：`owner_id`（群主设备号）、`approval`（加入需审批）、`readonly`（公告只读：仅群主/管理员发言）、`roster: Vec<RosterEntry>`（成员名册）、`banned: Vec<String>`（黑名单）、`pending_join`（本机为加入方、等待审批）。
- `RosterEntry{node_id,nickname,role,status,added_ms,updated_ms}`：`role ∈ owner|admin|member`，`status ∈ approved|pending|rejected`。同一 `node_id` 只保留一条（`roster_upsert` 幂等更新）。
- `DiscoveredChannel` 增 `approval / readonly`，发现公告（`chan`、批量 `cache`）与 `social discover` 输出均带上，加入前即可预判；审批频道只由群主/管理员广播发现公告（成员不再代发，减少伪造面）。
- 命令：`social channel create <名> [--approval] [--readonly] [--desc ..] [--receive ..] [--anon]`；`channels` 输出新增 `approval/readonly/pending_join/owner_id/my_role/roster/pending_requests/banned`。

### 16.2 加入审批流（应用层，走已签名 gossip）
1. 加入方 `channel join <公开频道>`：发现记录带 `approval` → 本地建立 `pending_join=true` 的频道、订阅频道主题、发 `join_req{ch,nick,gender,avatar}`，**不** 发 `hi`、**不** 拉历史、**不** 显示他人消息，`send` 被本地拒绝。
2. 群主/管理员收到 `join_req`：黑名单直接回 `join_decision{allow:false}`；已批准回 `allow:true`；否则写入名册 `pending`、广播 `roster`、通知 `social/join_request`、记审计 `channel_join_request`。
3. 审批：`social channel requests <ch>` 查看待审批；`social channel approve <ch> <node_id>` / `deny <ch> <node_id>` 更新名册并广播 `roster` + `join_decision`，记审计 `channel_approve / channel_deny`。
4. 加入方收到 `join_decision`（`to==me` 且来自群主/已批准管理员）：`allow` → `pending_join=false`、写入本机名册、发 `hi` 并请求历史；`deny` → 删除本地频道、退订主题、通知 `social/join_denied`。
5. 值守：`on_start`/心跳对 `pending_join` 频道自动重发 `join_req`（弱网/重启不丢申请）。

### 16.3 权限与路由校验
- `can_participate(ch, from)`：黑名单拒绝；未开启审批的频道（含只读公告）任何未被拉黑节点可参与；需审批频道必须是群主或名册 `approved`。用于 `hi / hist_req / hist` 的接收处理。
- `sender_allowed(ch, from)`：在 `can_participate` 之上叠加 `readonly` 判断（仅群主/已批准管理员可发言）。用于 `msg` 与本地 `send`。
- 管理者判定 `sender_is_manager`：群主或名册中 `approved` 且 `role=admin`。`roster` 广播只在发送者为群主/管理员时接受；`kick` 只在发送者为管理者时接受。
- 名册成员管理：`social channel members <ch>`（名册+在线+黑名单）、`role <ch> <node_id> admin|member`（仅群主）、`kick <ch> <node_id>`（群主/管理员；管理员不能踢群主或其他管理员；移出即入黑名单）、`unban <ch> <node_id>`、`members` 广播。
- 兼容：旧数据频道 `owner_id` 为空、无名册、非审批非只读 → 行为与之前完全一致；已获准通信但不在名册的旧成员，在管理者收到其 `hi` 时自动补登名册并广播。

### 16.4 消息撤回与频道导出
- `social recall <ch> <msg_id>`（或 `unsend`）：本人消息或群主/管理员可撤回 → 本地删除 + 核心消息库 `msg_delete` + 移除 outbox 重试 + 广播 `del{ch,id}`；对端仅当发送者为该消息作者或频道管理者时才删除（防伪造撤回），并同步 `msg_delete`。
- `social export <ch> [--format md|json] [--out 路径]`：默认写到 `<storage_dir>/exports/<频道>-<ts>.md`；Markdown 含频道元信息、成员名册、消息记录（id/时间/昵称/设备号/正文/附件名/类型/大小/sha256）；JSON 为结构化全量。导出动作记审计 `channel_export`。

### 16.5 核心审计日志（`crates/core/src/audit.rs`）
- 追加写 JSONL `<data_dir>/audit/audit.jsonl`，每条 `{ts_ms,actor,action,target,ok,detail}`；单文件 ≥8 MiB 轮转为 `audit.jsonl.1`；`list(root,limit,action_prefix)` 返回最近 ≤1000 条（时间升序），`stats(root)` 返回条数/字节/路径。
- 宿主能力 `audit_log`（需 `action`，actor 取调用插件名）/`audit_list`；IPC `audit_list`（`limit`、`action` 前缀过滤）/`audit_stats`。
- 核心已埋点：`plugin_load / plugin_unload / plugin_check_update / policy_set / policy_block / policy_unblock / device_unlink / stop`；设备配对 `device_pair_start / device_join_request / device_paired / device_remove / device_unlink_all`。
- 社交插件已埋点：`channel_create / channel_join_request / channel_join_approved / channel_join_denied / channel_approve / channel_deny / channel_role / channel_kick / channel_kicked / channel_unban / channel_recall / channel_export`（越权审批失败也记 `ok=false`）。

### 16.6 界面
- 社交应用（`plugins/social/ui/`）：创建公开频道行新增「加入需审批」「公告只读（仅管理者发言）」两个开关；频道列表与聊天头部显示 需审批/公告只读/待审批/待审批 N 徽标；聊天工具栏新增 👥 按钮（有带审批时显示数量），点开浮动图层「成员与审批」：在线状态、角色、状态徽标，以及 批准/拒绝/移出/设为管理员/取消管理员/解除拉黑 操作；不支持管理的用户只读查看名册与黑名单。中英双语文案 138 键对齐。
- 控制台（`crates/core/src/web_ui.html`）：安全与权限页新增「审计日志」卡片——按动作前缀筛选（全部/频道/加入审批/移出/撤回/应用/安全/多端设备）、刷新、导出 JSONL（浏览器下载）、累计条数，表格展示时间/操作方/操作/对象/结果；中英双语各 259 键对齐。

### 16.7 验证
- `cargo test --workspace` 全过：core 59、social 9（新增 `enterprise_sender_allowed_matrix`）、sync 7、dedup 5、tunnel 5、assist 3、mplay 3、rcm 3、sdk 1。
- 两节点回环 e2e（`/tmp/sd_ent_e2e.py`，独立数据目录 + 本地 social 插件）：创建需审批频道 → 发现带审批标记 → 加入进入待审批 → 待审批期间发言被拒且看不到审批前消息 → 群主收到申请并批准 → 成员角色生效、历史补齐、可发言、对端收到 → 公告只读频道成员发言被拒、群主公告送达 → 设置管理员同步 → 撤回本地与对端同步删除 → 移出并拉黑、被移出者重新申请被拒 → 解除拉黑 → Markdown/JSON 导出非空 → 审计包含全部动作 → 拒绝申请后加入方移除本地频道。共 50+ 项断言全部 PASS。

### 16.8 诚实边界
- gossip 无传输层 ACL：审批频道中未通过者在网络层仍可能收到频道主题的密文广播，只能做到应用层忽略且不向其回复/不推送历史；若要“网络层不可见”，需为审批频道引入群密钥轮换（下一阶段：每次审批/移出轮换频道密钥并重新分发）。
- 名册与黑名单以群主/管理者的广播为准：多管理者并发修改靠最后写入，无冲突合并；被移出者已在本机落盘的历史消息无法远程抹除（撤回只能删除在线可达对端上的该条消息）。
- 审批、撤回、角色广播依赖 gossip 最终可达：离线期间的决定在对方上线后不会自动补发（`roster` 仅在变更时广播一次，下一次心跳握手时管理者收到 `hi` 不会重发名册；可后续加定时 `roster` 刷新）。
- 审计日志为单机本地文件：仅追加不防篡改（无签名/哈希链），无集中收集与远程导出；`actor` 仅区分 `core` 与插件名，不区分同一插件内不同操作者。
- 界面仅做 JS 语法检查、i18n 键对齐与接口级自动化验证，未在真实浏览器做逐页视觉回归。


## 17. v14（2026-12-28）工作成果同步演进：版本管理、信任名单、单向模式、.stardustignore、统计与审计 + 去第三方宣传

> 详细对比与演进路线见 `docs/SYNC_VS_SYNCTHING.zh-CN.md`（内部工程文档）。产品介绍（README、官网首页、插件描述、控制台文案、Cargo 描述）已全部去掉第三方产品名称，改为自有的能力描述。

### 17.1 新增能力（`plugins/sync/src/lib.rs`、`plugins/sync/ui/*`）
- **版本历史与一键回滚**：`sync versions <目录> [路径]`、`sync restore <目录> <路径> [--version <id>]`；每份被索引的内容（本地新内容 `local`、远端落盘 `remote`、远端覆盖前 `remote-overwrite`、冲突另存前 `conflict-local`、同步删除前 `deleted-local`）自动归档到 `<storage>/versions/<目录>/<BLAKE3(rel)[:16]>/<ts>-<hash8>.bin`，同路径同哈希去重，每路径保留 `max_versions`（`--max-versions`，默认 10、上限 200）；回滚写 mtime 为当前时间并以新版本同步给对端；界面目录行 📜 按钮打开「版本历史」浮动图层按文件分组逐版本回滚（二次确认）。
- **设备信任名单**：`sync trust <目录> <设备号>` / `untrust` / `trusted`；名单非空时 `handle_gossip` 直接忽略名单外设备的 `hi/idx/man_req/man/blk_req/blk`。
- **单向/双向模式**：`--mode both|send-only|receive-only`、`sync mode <目录> <模式>`、界面下拉切换；`send-only` 不应用任何远端变更（含删除）；`receive-only` 不广播本地索引，合并时远端优先（覆盖前归档旧版本）。
- **`.stardustignore`**：目录根部每行一条规则（`#` 注释），与 `--ignore` 合并生效，文件自身不同步。
- **块级增量流水线加深**：请求端每轮缺失块 8 个（原 4），服务端单请求最多回 16 块（原 8）。
- **统计与审计**：`sync stats [目录]`（files/blocks/bytes/conflicts/deletes/restores/versions、活跃块下载、等待下载、watcher 数，随 tick 持久化到 kv `stats`）；`sync_list`/`sync status` 增加 `mode/trusted/max_versions/versions`；审计写入 `sync_folder_add/remove`、`sync_restore`、`sync_trust/untrust`、`sync_mode`。
- **去第三方宣传**：删除 `crates/core/src/runtime.rs`、`crates/core/src/web_ui.html`、`plugins/sync/Cargo.toml`、`deploy/demo/site/index.html`、`README.md`、`README.zh-CN.md` 中「类 Syncthing / Syncthing-style / Syncthing-like / Syncthing-class」字样，替换为自有功能描述（块级增量、版本历史与回滚、信任名单、单向/双向模式、统计）。

### 17.2 验证
- `cargo test --workspace` 全过（sync 新增 `ignore_file_trust_mode_and_prune` 单测：`.stardustignore` 解析、`trusted_ok`、`norm_mode`、`prune_plan`）。
- 两节点回环 e2e（`/tmp/sd_sync_e2e.py`，独立数据目录 + 本地 sync 插件，38 项断言全 PASS）：双向同步 v1→v2→v3、版本列表（≥3 版、来源 local/remote、当前标记、内容文件存在）、回滚到上一版本并同步对端、按版本 ID 回滚、删除墓碑同步 + 对端删除前内容可恢复且恢复后回传、`.stardustignore` 排除 `*.log` 与 `secret/` 且正常文件继续同步、send-only↔receive-only（只发→只收送达、只收端本地新增不外发、只收端本地篡改被远端覆盖且旧内容可回滚、只发端忽略对端删除）、设备信任名单（名单不含对端时双向全部忽略，互加信任后恢复，untrust 生效）、`sync stats` 统计、审计包含 sync_folder_add/restore/trust/untrust、restore 拒绝 `../etc/passwd`、mode 未知值回退 both。

### 17.3 v16 同步增强（P0–P2 落地状态，详见 `docs/SYNC_VS_SYNCTHING.zh-CN.md` §4–§6 与 `docs/BENCH_SYNC.md`）
- **全球发现 / 会合中继**：`sync discover <目录> on|off` 把目录 ID 匿名广播到全局发现主题（`sha256("stardust-sync-discover-v1")` 32 字节 hex，只含目录 ID/在线时间，不含文件内容）；`sync relay <目录> on|off` 让节点作为会合中继缓存并应答 `who` 查询的设备在线信息；`sync discovered` 查看；防伪造仍按「device 必须等于 gossip 信封验签 from」。
- **选择性同步**：`sync select <目录> [--set a,b | --add p | --remove p | --all]`，`Folder.selected` 白名单在扫描、索引广播、合并下载、删除全部生效；界面目录行 ⚙ 浮层设置。
- **自动压缩传输**：块 ≥512B 且 LZ4 压缩后 ≤ 原文 95% 时以 `enc=lz4` 发包并带原始长度，否则 `enc=raw`；接收端解压后仍逐块校验 BLAKE3；纯 Rust 实现无新依赖。
- **保留权限位与时间**：`Entry.mode`（Unix `0o7777`）+ `Entry.btime_ms`（创建时间 best-effort，仅记录）；下载落盘 `apply_file_meta` 回写 mtime + 权限位；索引/清单/块下载结构均 `serde(default)` 兼容旧端。
- **版本保留策略**：`sync retention <目录> [--days N] [--bytes N] [--reset]`，归档时按数量/时间/总大小裁剪并写审计。
- **校验链与差异预览**：`VersionEntry.prev/chain = BLAKE3(prev|hash)`，`sync verify <目录>` 逐条校验；`sync diff <目录> <路径> [--from|--to <版本ID|current>]` 文本行级 LCS、二进制仅比哈希；界面 ± 按钮。
- **带宽限速**：`sync limit <目录> --kbps N`，服务端出块 1 秒字节窗口 + 请求端每秒块数上限。
- **`.stardustignore` 升级**：支持 `**` 跨目录与 `!` 取反（后命中覆盖先命中；无斜杠字面规则保留旧版子串语义）。
- **顺带修复**：导出临时文件名并发冲突导致偶发「落盘失败」；大文件清单服务端缓存（按 size+mtime 失效，避免每个块请求重算整文件哈希）。
- **仍缺**：版本库静态加密、桌面托盘/开机自启、属主/xattr/ACL/符号链接语义、全局 QoS、万级文件与第三方同机对拍。

### 17.4 诚实边界（v14 原始记录，v16 更新见 17.3）
- 版本库不做压缩/加密（依赖本机磁盘），仅按数量裁剪（不按时间/空间）；权限位、属主、xattr 不随文件同步；从未被任何设备索引过的内容无法恢复。
- 信任名单是应用层过滤（知道目录 ID 与同步密码的设备仍可订阅同一 gossip 主题收到密文流量），索引与文件名在频道内可见；审计为本地未签名 JSONL。
- 未做与 Syncthing 的同机实测对拍；无移动端/原生桌面 GUI；无带宽限速/选择性同步/全局发现与中继生态。
