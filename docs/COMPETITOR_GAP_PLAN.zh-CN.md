# 星尘之网 v3：竞品差异自查与超越计划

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
