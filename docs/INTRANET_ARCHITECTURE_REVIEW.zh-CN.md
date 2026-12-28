# 星尘之网（Stardust Net）中文版架构、竞品对比与内网多网段优化研究报告

> 适用版本：`main` 分支（2026-12-28，v2 迭代稿：已落地局域网签名发现、可靠消息 MVP、tunnel 访问密钥与 assist 静态帧优化）。
> 范围：主程序 `crates/core`、SDK `crates/sdk` 与全部内置子模块 `plugins/{social,tunnel,sync,dedup,rcm,mplay,assist}`；同时单独分析“内网多网段节点发现与消息发送”的现状、根因与演进方案。
> 说明：本文是一份“现状分析 + 设计建议”文档，不包含未经真实验证的网络能力声明；文中的“已实现”“未实现”“部分实现”均以当前源码为准。

---

## 0. 结论摘要

1. **架构方向成立**：主程序独占 iroh（QUIC / gossip / blobs）、tokio、加密与策略等重依赖，子模块以 `cdylib` 动态库按需加载，通过 C ABI + JSON 与宿主通信；这套“内核 + 插件”的形态在“零服务器、加密 P2P、多办公能力一体化、按需分发”上具备差异化，工程上已经跑通真实双节点 P2P、文件分块传输、远程协助和 7 个子模块的按需分发。
2. **内网发现已补上“同网段零配置 + 跨网段种子”两块基石（v2）**：新增 `discovery.rs`，默认通过 UDP 组播 `239.255.42.99:47420` 发送 Ed25519 签名信标（`node_id/ticket/ts`），收到即写入 `MemoryLookup` 并触发 gossip 重连；新增 `stardust beacon` 站点种子模式（常在线、可带 `--no-relay` 与引导 peer）和 `stardust net doctor` 诊断；`config.json` 增加 `lan_discovery / lan_multicast / lan_interval_s / site_seed / relay_url`，支持自定义 relay 列表。仍然没有 mDNS/DNS-SD、自托管 relay 服务端与完整的本地存储转发。
3. **消息层已从“纯尽力而为”升级为“可确认 + 可重试”（v2）**：social 新增消息 `id`、ACK、outbox 持久化、2 秒重试（30 秒/8 次上限）、未送达事件、`hist_req/hist` 频道历史补发（新成员上线即请求，20 秒内重试）与 `stardust social outbox` 命令。仍缺优质节点加密信箱、真正离线存储转发、跨频道日志游标与端到端应用层加密；默认 60 秒自动删除会限制可补发的历史范围。
4. **与竞品相比**：单项能力上，social 不及 Signal/Matrix，sync 不及 Syncthing，assist 不及 RustDesk/ToDesk，tunnel 不及 frp/Cloudflare Tunnel；但“一个内核 + 按需插件 + 自带聊天触发远程协助/目录同步/服务映射 + 策略与信任账本”的整合度、零服务器部署和可自托管性，是竞品组合难以同时提供的。
5. **优先级建议**：P0 做“站点信标/种子节点 + 多引导地址 + 自定义地址发现”，P1 做“可靠消息层（ACK/重试/outbox + 优质节点加密信箱/本地中继）”，P2 做“插件沙箱、sync 增量与 watcher、assist 性能、移动端”。详细路线与验收标准见第 5 节。

---

## 1. 架构

### 1.1 设计目标与原则

| 目标 | 落地方式 |
| --- | --- |
| 去中心、无服务器 | 节点身份自持（Ed25519），通信基于 iroh 点对点 QUIC；公共 relay 只做不可信的加密包转发（`use_relay=true` 时使用 `presets::N0`） |
| 加密传输 | QUIC/TLS 1.3 通道加密 + 应用层 Ed25519 信封签名验签；blob 以 BLAKE3 哈希寻址并逐块校验 |
| 内核精简、功能插件化 | 网络/存储/策略/插件宿主在 core；业务模块是动态库，默认全部不加载（`enabled_plugins` 默认空） |
| 共用依赖收敛 | 子模块不链接 tokio/iroh/加密库，需要网络、存储、哈希、随机数、策略许可时调用宿主能力或返回 effect |
| 可独立升级且防伪 | 主程序与子模块独立版本；更新校验信息来自 GitHub Release 清单（SHA-256 + 可选 Ed25519 签名） |
| 多端一致体验 | 桌面版内嵌本地 Web 控制台（仅回环监听），Docker 版单实例多用户，公网 Demo 复用同一套 Web |

### 1.2 总体分层

```
┌────────────────────────────────────────────────────────────────────────────┐
│ 表现层：本地 Web 控制台（手写 HTTP/1.1 + SSE，内嵌 web_ui.html）              │
│         Docker 多用户控制台 / 桌面启动器 / CLI（stardust <plugin> ...）       │
├────────────────────────────────────────────────────────────────────────────┤
│ 接入层：IPC（Unix Socket；Windows 本地 TCP） + ensure_daemon 自动拉起         │
├────────────────────────────────────────────────────────────────────────────┤
│ 内核层：RuntimeHandle / GossipHub / PolicyEngine / Identity / Covenant      │
│         iroh Endpoint(QUIC) → Router{ gossip ALPN, blobs ALPN, app ALPN }   │
│         effects 执行器（stream/blob/notify/trust 的异步执行）                 │
├────────────────────────────────────────────────────────────────────────────┤
│ 插件宿主：PluginHost（独立插件线程，libloading 加载 cdylib，catch_unwind）     │
│           插件管理（安装/清单/按需三源更新/卸载清理）                          │
├────────────────────────────────────────────────────────────────────────────┤
│ 子模块（按需加载）：social  tunnel  sync  dedup  rcm  mplay  assist          │
└────────────────────────────────────────────────────────────────────────────┘
```

**运行时主线**（`crates/core/src/runtime.rs::run_daemon`）：

1. 校验《社区公约》摘要（`covenant::is_current_covenant`）与 `init` 身份一致；
2. 创建 iroh Endpoint：`use_relay=true` → `presets::N0`；`false` → `presets::Minimal` + `RelayMode::Disabled`；统一挂载 `MemoryLookup`；
3. 打开 `FsStore`（iroh-blobs），创建 `Gossip`、`Shared` 共享态；
4. 启动插件宿主线程与 effect 执行器；
5. 构建 Router，注册 gossip / blobs / app 三个 ALPN；app ALPN 承载插件双向流；
6. 加入发现主题 `stardust.discovery.v1` 与子模块发布主题 `stardust.plugin.release.v1`；
7. 载入历史节点票据 + `bootstrap_peers`，写入 `MemoryLookup` 并 `touch_peer`；
8. gossip 事件循环分发 `Gossip / NeighborUp / NeighborDown`；每秒 tick（插件事件带 3 秒超时且独立并发，单个模块卡顿不拖慢内核），每 5 秒广播发现 `hello`，每 15 秒 `rejoin_all`；按质量公告间隔 `quality::tick`；每 30 秒持久化目录与节点表。

### 1.3 内核模块职责

| 模块 | 职责与关键实现 |
| --- | --- |
| `config.rs` | `Paths` 数据目录布局、`NodeConfig`（`enabled_plugins` 默认空、`use_relay` 默认 true、`bootstrap_peers`、`alpn_prefix`、`plugin_update_on_load`、`plugin_update_sources`、`quality`） |
| `identity.rs` | Ed25519 节点密钥加载/生成，`identity.key` 0600 权限；节点 ID 即公钥 hex |
| `covenant.rs` | 社区公约版本与 BLAKE3 摘要校验，未同意当前公约拒绝启动守护进程 |
| `policy.rs` | `PolicyEngine`：插件白名单（默认 `social,tunnel,sync,dedup,rcm,mplay,assist`）、信任账本（初始 0、封禁阈值 -100、分发最低信任 50）、入站流开关、配额限额（blob 8 GiB、gossip 1 MiB、同步文件 8 GiB、附件 2 GiB、每对端 64 流、每分钟 240 次开流等） |
| `state.rs` | `Shared` 共享态、`touch_peer/peers_snapshot/peer_addr/known_peer_ids`、信封封装/验签、topic 域分离派生、`BridgeEntry`、宿主回调 `host_call` |
| `gossip_hub.rs` | topic 订阅表、封装信封发送、事件广播、`join_peer_everywhere`、`rejoin_all`；无订阅者的 topic 自动移除 |
| `effects.rs` | 执行 `gossip_send/join/leave`、`blob_add/download/export`、`stream_open/write/eof/close`、`stream_connect_tcp`、`bridge_listen`、`notify`、`trust` 等 effect |
| `plugins.rs` | 插件宿主线程、动态库查找与加载（ABI 版本、白名单、manifest 校验）、`plugin install`、按需更新与回滚、卸载时清理临时与缓存目录 |
| `plugin_update.rs` | 加载时才并发检查 `sdn.51pwn.com` 描述符、GitHub Release 清单、P2P 发布主题；下载校验 BLAKE3 后原子替换并预加入 blob store 供其他节点分发 |
| `quality.rs` | 优质节点评分（RTT/带宽、在线资历、存储、信任分，0–1000）、`quality/ping/dir_req/dir` 协议、节点目录缓存与推送、最新版本缓存；`nonce` 与优质节点限制用于防目录投毒 |
| `upgrade.rs` | 主程序自升级：GitHub Release 校验清单 + SHA-256 + 可选 Ed25519 签名 |
| `ipc.rs` | 本地 IPC 服务、客户端、订阅推送、`ensure_daemon` 自动拉起守护进程 |
| `runtime.rs` | 守护进程主流程、发现 `hello` 处理、心跳、IPC 命令分发（`status/add_peer/config_*/policy_set/plugin_*/blob_preview` 等） |
| `web.rs` / `web_ui.html` | 回环 Web 控制台：令牌鉴权、`/api/rpc` 透传 IPC、`/api/events` SSE、`/api/blob` 流式预览（支持 Range 与类型白名单）、`/api/social/send-file` 流式上传；前端外壳 + 运行时注入子模块 UI 包（`ui_list`） |

### 1.4 节点发现与路由（基线实现 + v2 增量）

**v2 已落地增量（以当前源码为准）**

- `crates/core/src/discovery.rs`：UDP 组播信标收发；信标签名输入 `stardust/lan/v1\nnode_id\nticket\nts`；校验来源节点 ID、票据节点 ID、时间窗（300 秒）与 Ed25519 签名；统计 `lan_peers / lan_sent / lan_recv / lan_error`。
- `runtime.rs`：daemon 启动即 `spawn_lan_discovery`；收到新节点信标后写入 `MemoryLookup`、`touch_peer` 并调用 `join_peer_everywhere`；无 relay 模式下启动不再信任 `peers.json` 里可能已过期的直连端口，避免陈旧票据卡死 gossip mesh。
- `config.rs`：`lan_discovery`（默认 true）、`lan_multicast`（默认 `239.255.42.99:47420`）、`lan_interval_s`（默认 5）、`site_seed`、`site_seed_note`、`relay_url`（逗号分隔自定义 relay；留空 = N0）。
- CLI：`stardust beacon [--no-relay] [--peer <ticket>]` 标记站点种子/信标；`stardust net doctor` 输出 LAN 发现计数、在线 peer 与 relay 模式。
- 已验证：同机双节点默认组播发现成功，`net doctor` 显示 `lan_discovery.peers/recv/sent` 与 `online_peers=1`；清除旧 `peers.json` 或忽略过期直连票据后，后加入节点可收到频道历史同步。

**基线实现（保留说明）**

这是本次优化的核心区域，按代码事实拆开描述：

1. **地址来源**
   - 手动添加：`stardust peer add <ticket>`（IPC `add_peer`），解析为 `EndpointAddr` 后写入 `MemoryLookup`、`touch_peer` 并 `join_peer_everywhere`。
   - 持久化节点表：`peers` 文件保存上次见过的节点票据，启动时载入。
   - 配置引导节点：`config.json.bootstrap_peers`，启动时与历史票据合并载入。
   - 公共发现：仅 `use_relay=true`（`presets::N0`）时由 iroh 的公共 DNS/relay 机制辅助发现；`use_relay=false` 时不做任何公网发现。
   - 在线交换：发现主题上的 `hello` 携带发送者 `EndpointAddr`，校验 `addr.id == from` 后写入 `MemoryLookup` 与节点表；`NeighborUp` 时把自己的 `addr` 广播出去。
2. **发现主题与消息**
   - `GossipHub` 对每个 topic 用 `known_peer_ids()` 做 bootstrap：取 **最近 120 秒内活跃**的节点，按“是否优质节点 → 质量分 → 最近活跃时间”排序。
   - 发现主题 `stardust.discovery.v1` 承载 `hello / quality / ping / pong / dir_req / dir` 等 JSON 消息；所有消息经 `seal_envelope` 签名，验签失败丢弃，时间戳偏差超过 600 秒丢弃。
   - 新节点上线（`on_peer_hello`）：优质节点向它推送活跃节点目录（`dir`，含票据，期限 10 分钟、容量 128 条）与最新版本信息；各节点互相 ping 测 RTT。
   - 新节点在 `NeighborUp` 时调用 `quality::request_directory` 向已知优质节点请求目录。
3. **优质节点**
   - 评分因子：实测 RTT/带宽、在线资历（按最长 168 小时对数缩放，最多 250 分）、存储空间、信任分。
   - 成为优质节点需达到最低分、最低信任分与在线时长（默认 1 小时）；`quality.enabled` 控制是否参与公告与目录服务。
   - 优质节点的特殊职能：缓存并推送公开频道列表（social）、推送活跃节点目录、缓存最新版本、参与子模块 P2P 分发。
4. **业务流量**
   - 聊天/频道/同步索引：经 gossip topic 广播（topic 由域分离 BLAKE3 派生，如公开频道 `social.channel.v1 + 频道名`、匿名频道 `social.channel.anon.v1 + 令牌`、同步目录 `stardust.sync.folder.v1 + 目录 ID + 同步密码`）。
   - 文件/图片/音视频：发送方先异步 `blob_add` 进本地存储，再 gossip 广播 `{hash,name,mime,size,kind}`；接收方通过 `iroh-blobs` 异步分块拉取（16 KiB 块，边传边校验，可续传），多附件由 tokio 多线程并发执行。
   - 端到端流（tunnel/assist）：`stream_open` 建立 app ALPN 双向流，转发方用 `stream_connect_tcp` 接到本机或内网目标服务。

### 1.5 内网多网段场景下的实际行为

| 场景 | 现状结果 | 原因 |
| --- | --- | --- |
| 同一广播域/同一子网 | 若任一节点已通过票据/公共发现进入同一 gossip mesh，则能互见并聊天 | iroh 直连 + gossip 成员交换；但**仍不是自动发现**，需要至少一个已知节点票据或公网 relay 辅助 |
| 同一内网、不同 VLAN（三层隔离，组播/广播默认不跨网段） | 没有种子节点或跨网段可达票据时，节点互不可见 | 没有 mDNS/组播信标；发现主题的 gossip mesh 只能由已知节点扩展 |
| 内网与互联网隔离，且所有节点 `use_relay=false` | 只有手工互加票据（或配置 `bootstrap_peers`）的节点能连通；之后通过目录交换可发现同一 mesh 内的更多节点 | `presets::Minimal` + `RelayMode::Disabled` 无任何公网发现；目录交换必须“先连上才能交换” |
| 多网段但有一个常在线种子节点 | 指向该种子即可互相发现、传消息；但种子掉线后新节点无法加入 | 已支持的 `bootstrap_peers` + 优质节点目录机制；缺站点级种子模式、健康探测与本地 relay 角色 |
| 消息送达 | 在线且已订阅同一 topic 的节点可实时收到；接收方离线、mesh 未收敛或中间链路中断时消息丢失，无重试 | gossip 是尽力而为的广播；无 ACK、outbox、离线队列、频道日志游标 |
| 大文件跨网段 | 理论可由 iroh-blobs 直连（或经 relay 加密转发）；是否能打洞成功依赖网络策略 | 依赖 QUIC/UDP；严格防火墙只放行 TCP 或禁用 UDP 时退化，无 TCP 443 中继兜底说明与自托管 relay 配置项 |
| 多用户共用 Docker 实例 | 控制台多用户共享同一节点身份 | 单实例即一个 P2P 节点；不同用户是控制台的 `admin/user` 角色，不改变 P2P 身份与网段归属 |

> 结论：v2 之后，同网段已支持**基于 UDP 组播签名信标的自动发现**，跨网段仍依赖站点种子（`beacon` / `bootstrap_peers`）或自定义 relay；尚未覆盖 mDNS/DNS-SD、自托管 relay 与离线存储转发。

### 1.6 加密、身份与策略

- **身份**：Ed25519 密钥对，节点 ID 为公钥 hex；`init` 记录与密钥绑定，`covenant` 记录用户同意当前版本公约。
- **通道**：iroh QUIC（TLS 1.3）握手认证双方节点公钥；relay 只转发加密包，无法读取业务明文。
- **应用层信封**：`{"v":1,"from","ts","nonce","body","sig"}`，签名输入 `"stardust/envelope/v1\n{from}\n{ts}\n{nonce}\n{body紧凑JSON}"`。`GossipHub` 在交给插件前统一验签，`from` 必须是信封内公钥且与签名一致；超时窗口 ±600 秒防重放。
- **策略引擎**：插件白名单、信任分奖惩、封禁、入站流开关、消息/流/blob/附件/同步文件大小与速率限额；`policy_set` 对非法值整体拒绝且不落盘。
- **文件完整性**：BLAKE3 内容寻址，Bao 树分块校验；上传文件名清洗（basename、去控制字符、限长 120）；同步路径做穿越校验。
- **隐私边界（现状）**：
  - 传输层由 QUIC 加密，应用层签名但不做端到端应用层加密（依赖 QUIC 通道加密；relay 看不到明文，但拿到节点私钥或控制端点才可能解密）。
  - 公开频道名可直接派生 topic，任何知道频道名并加入 gossip mesh 的节点都能尝试订阅；匿名频道用随机令牌派生 topic。
  - 插件为原生动态库，运行在宿主进程/插件线程内，拥有宿主能力（读文件、网络、策略回调），**没有沙箱隔离**，只能依赖白名单、信任分与 manifest 校验约束。

### 1.7 插件机制与按需分发

- **ABI**（`crates/sdk`）：导出 `stardust_plugin_abi_version / new / dispatch / free_string / free`；跨边界只有 C 字符串 JSON，规避 Rust ABI 不稳定问题。
- **宿主能力**：`log / node_info / now / topic / kv_get / kv_set / storage_dir / random_hex / hash_file / limits / policy_check / trust_report / peers / resolve_peer / bridge_listen / bridge_close`。
- **Effect 协议**：插件返回 effect 由内核异步执行（`gossip_join/send`、`blob_add/download/export`、`stream_open/write/eof/close`、`stream_connect_tcp`、`notify`、`trust`），执行结果以事件回传插件。
- **按需加载与更新**：
  - 启动时只加载 `enabled_plugins` 中的模块，默认空 → 仅主程序运行；
  - 点击“加载”时才并发查询 `sdn.51pwn.com` 分发索引、GitHub Release 清单、P2P 发布主题三路来源，挑选版本与来源优先级最优者，下载后校验 BLAKE3 并原子替换；全部失败回退本地；
  - 卸载时调用 `on_stop`、退订全部 gossip 主题、移除 UI 包与 `localStorage` 键，并清理 `data/<name>/tmp` 与 `cache`（用户数据保留）。
- **右键菜单注册表**：内核提供通用 `SD.core.contextMenu.register()`，子模块注册“在聊天头像上右键发起远程协助”“在任意位置右键分享目录到同步”等入口，业务逻辑完全在子模块内。

### 1.8 部署形态

| 形态 | 实现 |
| --- | --- |
| macOS/Windows/Linux 桌面版 | 安装包 + 本地启动器，启动守护进程与回环 Web 控制台（默认 `127.0.0.1:9787`），系统浏览器访问，令牌鉴权 |
| 命令行版 | `stardust init/covenant/daemon/stop/status/peer/policy/plugin/web/subscribe`，业务命令透传给子模块（`stardust social ...`） |
| Docker 版 | 单实例多用户共用，Dockerfile 内置 Python 3（assist 助手依赖）；控制台用户角色 `admin/user` |
| 公网 Demo | `https://sdn.51pwn.com/`（`startAllSs-admin` 配置反向代理到容器），分发索引 `/stardust/plugins/index.json` |
| 移动端 | 第二阶段规划（Android / iOS / HarmonyOS），当前未实现 |

---

## 2. 主程序与子模块：功能、技术细节与竞品对比

### 2.1 主程序各功能点

| 功能域 | 已实现能力 | 技术细节 |
| --- | --- | --- |
| 身份与准入 | 节点密钥生成/加载、公约同意、节点 ID | Ed25519、BLAKE3 摘要、0600 密钥文件 |
| 加密 P2P 传输 | 节点互联、直连/relay、多 ALPN 复用 | iroh 1.7 + QUIC/TLS 1.3；`presets::N0`（默认）或 `Minimal`+禁 relay；ticket/EndpointAddr |
| 发现与路由 | 手工票据、持久节点表、`bootstrap_peers`、发现主题 `hello`、节点目录推送、质量公告与 RTT 测量 | iroh-gossip 0.103、`MemoryLookup`、120 秒活跃窗口、128 条目录上限、10 分钟目录有效期 |
| 优质节点 | 评分 0–1000、在线资历/存储/信任因子、目录与最新版本推送、公开频道缓存交换 | `quality.rs`；`nonce` 防投毒；`quality.enabled` 可关 |
| 群组广播 | topic 派生、签名信封、验签、消息重播、topic 订阅管理 | `blake3("stardust/topic/v1\0"+domain+"\0"+parts...)`；±600 秒时间窗 |
| 文件传输 | 内容寻址存储、异步下载、分块校验、按块续传、预览导出 | iroh-blobs 0.105、16 KiB 块、Bao 校验、`FsStore` |
| 双向流与本地映射 | 入站/出站 app 流、TCP ↔ QUIC 桥接、`bridge_listen` 端口转发 | app ALPN、`stream_connect_tcp`、端口与流上限 |
| 策略与信任 | 插件白名单、信任账本、封禁、入站限制、多维限额 | `PolicyEngine`、`policy_set`、默认白名单与配额 |
| 插件宿主 | 安装/加载/卸载/清单/ABI 校验/panic 捕获/UI 注入 | libloading、独立插件线程、`catch_unwind`、`ui_list` |
| 独立升级与防伪 | 主程序与子模块独立更新；GitHub 校验清单 SHA-256 + 可选 Ed25519 | `upgrade.rs`、`plugin_update.rs`、三源并发检查、原子替换与预分发 |
| 控制台 | 仪表盘、策略库、节点参数、插件管理、升级面板、SSE 实时事件、双语（默认系统语言）、公共浮动 footer | 手写 HTTP/1.1、令牌、Range 流式预览、内嵌 HTML 零外部依赖 |
| 多端与部署 | CLI、回环 Web、桌面启动器、Docker 单实例多用户、公网 Demo | 发布工作流同时产出 Windows/macOS/Linux 桌面版、CLI、Docker 镜像 |

### 2.2 七个子模块功能与技术细节

| 子模块 | 默认加载 | 核心功能 | 技术要点与边界 |
| --- | --- | --- | --- |
| `social` 高匿社交 | 否 | 随机昵称/性别/头像；公开/匿名频道；发现规则检索公开频道；频道成员心跳与频道自动删除；文本/图片/语音/视频/一般文件 P2P 收发；TTL 自动删除（图标设置，默认 60 秒可关）；一键清空；微信式左右气泡；在线/新消息提示音；`client_id` 区分同节点多浏览器 | gossip topic 广播 + 信封签名 + blob 传输；UI 自带且可卸载；公开频道由优质节点缓存并推送；消息 ID + ACK + outbox 持久化重试 + 历史补发（`hist_req/hist`）；链接新窗口打开；频道成员 45 秒过期；仍无加密信箱/离线存储转发/应用层端到端加密 |
| `tunnel` 本地服务转发 | 否 | 把内网 Web/SSH/RDP/数据库等 TCP 服务映射为 `自定义字符.唯一数字`（如 `xnxbbhsf.123`、`txxx://`），可设公开/不广播；任何对等节点可浏览/连接；打开即建立本地端口转发 | 服务表 gossip topic `stardust.tunnel.services.v1`；`stream_open` + `stream_connect_tcp` 做流量转发；支持 web 自动开浏览器与非 web bridge；支持按服务访问密钥（`tunnel expose ... --require-key/--key`，通告只暴露 `auth` 标志）；仍无按 IP/角色的 ACL 与流量审计 |
| `sync` 工作成果同步 | 否 | 多设备目录双向同步；同步密码派生加密 topic；4 秒周期扫描；索引分片 gossip 广播；BLAKE3 哈希比对；新者胜合并 + 冲突副本 `name.conflict-<ts>`；墓碑删除；忽略规则；右键“通过工作成果同步分享目录…”弹窗 | 4 秒轮询扫描充当轻量 watcher；仅同步变化文件全量 blob（无块级 rsync 增量、无 FSEvents/inotify 事件驱动、无历史版本/回收站、无限速/选择性同步/单向模式）；索引 20 秒无广播强制重播弥补离线期间变化，但离线期间的文件需对端重新广播或本地修改触发上传 |
| `dedup` 重复文件清理 | 否 | 相同文件保留一个真身、其余硬链接；0 字节文件与临时文件移入回收站；支持扫描/配置/忽略规则；纯本地离线执行 | 本地模式不启动守护进程；硬链接要求同一文件系统；不覆盖跨设备/权限不足场景；无内容去重块存储 |
| `rcm` 远程连接管理 | 否 | 内嵌 Remote Connect Manager 控制台：SSH/VNC/RDP/Telnet 连接卡片、截图历史、Web Netcat、在线工具；可配置 RCM 地址 | 需要外部 RCM 服务（`needs_external_service=true`），默认 http/https 地址校验；属于“入口封装型”子模块 |
| `mplay` 媒体库 | 否 | 内嵌 mplay 自托管音视频媒体库：扫描、歌词/字幕、DLNA/OpenSubsonic、多用户、P2P 曲库共享入口；可配置地址 | 需要外部 mplay 服务；同为入口封装型子模块 |
| `assist` 远程协助 | 否 | 任意位置/聊天头像右键发起邀请；对方接受即授权；本机回环远程桌面网关；结束自动清理一次性 token；支持 `--target host:port` 接本地 Web 远程桌面网关 | gossip 发邀请 + 一次性 token 校验；`bridge_listen` 把本机桌面网关映射到 P2P；内置 Python 助手做 MJPEG 抓屏与键鼠注入；macOS 注入键鼠需“辅助功能”授权；helper 支持 `STARDUST_ASSIST_MAX_WIDTH / FPS(默认 8) / QUALITY` 与静态帧去重；仍为 MJPEG，非硬件编码/WebRTC |

### 2.3 与开源、商业竞品的对比

> 对比原则：只比较同一能力域；对商业产品客观列出其成熟度与基础设施优势，对星尘之网不回避功能缺口。

#### 2.3.1 总体平台 vs 基础网络/协作平台

| 对比对象 | 对方优势 | 星尘优势 | 星尘不足 |
| --- | --- | --- | --- |
| libp2p / IPFS（开源） | 协议栈成熟、生态与语言实现多、DHT/内容寻址与打洞生态完善、大规模网络验证 | 开箱即用的办公功能集合（社交/同步/转发/协助/去重）；插件按需分发与 UI 注入；策略/信任/优质节点一体化；Rust + iroh 代码量小、易审计 | 底层能力依赖 iroh 而非自研；节点发现/路由/消息可靠性远不如 libp2p 生态成熟；无 DHT；无移动端 |
| Tailscale / ZeroTier（商业/开源混合） | 全球 relay/DERP、成熟 NAT 穿透、企业 SSO/ACL、跨平台与移动端、稳定运维体验 | 完全去中心/零账号、无外部控制面、自带业务插件（聊天/同步/协助）而非只做组网；可完全离线内网 | 无自建 DERP 车队式运维、无成熟 ACL/SSO、发现与中继能力弱；无 iOS/Android |
| Matrix / Element（开源） | 联邦架构、消息持久化与离线同步、端到端加密、房间权限、桥接生态、客户端成熟 | 无服务器、零注册、插件按需加载、聊天+办公工具整合；内网离线可用 | 消息可靠性、历史同步、权限模型、客户端体验差距大；无联邦与桥接 |
| Nostr（开源协议） | 轻量公钥身份、relay 生态丰富、客户端众多 | 强隐私目标、自带加密文件传输/同步/远程协助/插件体系；不依赖公开 relay 也能直连 | 生态与客户端数量远逊；无标准 relay 网络；消息可靠性依赖 gossip |

#### 2.3.2 高匿社交（social）vs IM

| 对比对象 | 对方优势 | 星尘优势 | 星尘不足 |
| --- | --- | --- | --- |
| Signal（开源/商业） | 端到端加密与密封发送者、前向保密、离线消息与多设备、成熟音视频、海量用户验证、抗滥用 | 零注册/零手机号、随机昵称与匿名频道、无需服务器、聊天内直接 P2P 文件、按需插件、与远程协助/同步联动 | 消息仅 QUIC 通道加密，无应用层双棘轮/前向保密；无离线队列与送达回执；无音视频通话；无移动端；匿名抗女巫/防刷弱 |
| Telegram（商业） | 云端消息历史、大群与频道、跨端同步、丰富媒体、机器人与生态 | 去中心化、无云端存储、消息可自动删除、频道即建即用、无账号 | 无云端历史与离线投递；超大规模房间不现实（gossip mesh 广播）；无搜索/机器人生态；匿名性取决于 relay 与网络元数据 |
| SimpleX / Briar（开源） | SimpleX 无标识元数据、Briar 离线蓝牙/Wi-Fi mesh 与 Tor 抗审查 | 频道广播 + 文件传输 + 多工具整合；iroh QUIC 传输高效 | 无 Tor/蓝牙/局域网 mesh；无元数据混淆；发现机制比 Briar 弱 |
| 微信 / 飞书 / 钉钉（商业） | 极致易用、离线推送、组织架构、音视频会议、文件预览与协作、合规与运维 | 零服务器、隐私可控、无平台锁定、聊天内右键同步/协助 | 功能完整度与稳定性远不能比；企业权限、审计、消息必达、跨端同步均缺；不适合作为企业正式 IM 唯一入口 |
| 对比结论 | — | 定位应是“隐私优先的轻量 P2P 办公/协作工具”，而非替代微信/飞书 | 先补可靠消息层与移动端，再谈规模化社交 |

#### 2.3.3 本地服务转发（tunnel）vs 内网穿透

| 对比对象 | 对方优势 | 星尘优势 | 星尘不足 |
| --- | --- | --- | --- |
| Cloudflare Tunnel / ngrok（商业） | 公网域名/TLS 证书自动管理、全球边缘、稳定穿透、访问策略与审计、成熟 SDK | 纯 P2P 零公网入口、不暴露公网端口、服务名即身份、节点间直连、与聊天/插件一体 | 无公网域名与自动 HTTPS；无访问审计、按服务鉴权、限速；需要对方在线且网络可达；无成熟的中继兜底 |
| frp（开源） | 部署灵活、TCP/UDP/HTTP 全协议、插件与仪表盘、国内使用广、文档成熟 | 无需公网服务器；零配置 P2P 映射；短服务名 + 唯一数字；控制台内一键浏览 | 无 frp 的稳定中继与断线重连保障；无流量统计/限速/白名单；服务发现依赖 gossip；服务冲突/生命周期管理较弱 |
| Tailscale Funnel / ZeroTier | 组网成熟、身份与 ACL、移动端支持 | 不依赖账号与控制面；服务映射与聊天/协助整合 | 缺 SSO/ACL/移动端与成熟运维 |

#### 2.3.4 工作成果同步（sync）vs Syncthing 等

| 维度 | 星尘 sync | Syncthing | Resilio / 云盘 / Nextcloud |
| --- | --- | --- | --- |
| 发现 | 仅 gossip + 已知节点，无 mDNS/中继/全局发现内置 | 局域网广播发现 + 全局发现 + 中继 + 可配置 introducer | 云盘靠中心服务器；Nextcloud 自建服务器 |
| 变更检测 | 4 秒周期全目录扫描（有哈希缓存） | inotify/FSEvents watcher + 扫描兜底 | watcher + 客户端 |
| 增量 | 仅按文件全量 blob 传输 | 块级增量（Block Exchange） | 块级/差异同步 |
| 历史与恢复 | 仅冲突副本，无版本库 | 简单/交错/外部版本控制 | 版本历史/回收站（云盘成熟） |
| 权限与模式 | 双向；口令派生 topic | 主从/仅发送/仅接收、忽略、限速、 selective sync、untrusted device | 共享权限、只读、团队协作 |
| 易用性 | 控制台内配置，右键分享目录；与聊天场景联动；无需额外安装 | 功能全面但概念多，需理解设备 ID/文件夹/共享 | 云盘最简单但需第三方服务器/订阅 |
| 安全性 | QUIC + 信封签名；topic 由口令派生 | TLS + 设备证书 + 可选加密 | 依赖服务商/自建 TLS |
| 结论 | 胜在“与星尘办公流整合、轻量、按需插件”；**核心同步能力仍明显弱于 Syncthing**，当前适合小规模工作目录，不适合大目录/频繁变更/弱网 | 同步领域标杆 | 商业易用性标杆 |

#### 2.3.5 重复文件清理（dedup）

| 对比对象 | 对方优势 | 星尘 dedup 优势/不足 |
| --- | --- | --- |
| rmlint / fdupes / jdupes（开源） | 算法成熟（部分内容/模糊匹配、跨设备、脚本化）、大目录性能好 | 星尘只做“完全相同文件硬链 + 0 字节/临时文件进回收站”，面窄；优势是内嵌控制台、可配忽略规则、操作安全（进回收站/硬链不删真身）。适合作为日常清理小工具，不能替代专业去重工具 |
| dupeGuru（开源/桌面） | GUI 完善、相似图片/音乐去重 | 星尘无相似度匹配、无音乐标签去重；跨平台 UI 简洁但功能少 |

#### 2.3.6 远程协助（assist）

| 对比对象 | 对方优势 | 星尘 assist 优势 | 星尘不足 |
| --- | --- | --- | --- |
| RustDesk（开源） | 自建中继、硬件编码、流畅度好、全平台与移动端、成熟 | 聊天头像右键即发起，无需填 ID/密码；一次性 token + P2P 映射；与社交/插件一体 | 内置助手为 Python 逐帧 MJPEG，帧率/延迟有限，无硬件编码与音频；macOS 需辅助功能授权；不支持文件传输/多屏/剪贴板同步的完整能力 |
| TeamViewer / ToDesk / AnyDesk（商业） | 全球中继、超低延迟、合规审计、文件传输、移动端 | 零账号、纯内网、无需公网服务 | 性能、稳定性、企业功能差距大；仅适合临时办公协助 |
| Parsec / Chrome Remote Desktop / VNC | 低延迟游戏级/浏览器级体验、成熟生态 | 集成在聊天与插件体系，授权模型简单 | 无 WebRTC/硬件编码；VNC 类需额外网关 |

#### 2.3.7 RCM / mplay 与相关竞品

- **rcm** vs mRemoteNG / Tabby / Remmina / Remote Desktop Manager：RCM 是 Web 化连接管理台（SSH/VNC/RDP/Telnet 卡片、截图历史、Web Netcat），星尘把它作为按需入口封装，省去单独部署入口；不足是依赖外部服务，本身不提供新的远程协议栈。
- **mplay** vs Jellyfin / Navidrome / Plex / Emby：mplay 是自托管媒体库 + 播放器（DLNA/OpenSubsonic、多用户、P2P 曲库共享）；星尘封装提供统一入口；不足是同样依赖外部服务，且媒体转码/客户端生态不及 Jellyfin/Plex。

#### 2.3.8 插件体系

| 对比对象 | 对方优势 | 星尘优势 | 星尘不足 |
| --- | --- | --- | --- |
| VS Code / Home Assistant 插件生态 | 海量插件、沙箱/权限声明、热更新、市场与评分 | 原生动态库性能、共享宿主网络/存储/策略、按需 P2P + 三源分发、可独立升级、子模块 UI 运行时注入 | 无沙箱与权限声明、无插件市场、生态刚起步；插件与内核 ABI 强耦合，升级需保证 ABI 兼容 |

### 2.4 综合优劣势总结

| 维度 | 优势 | 劣势/不足 |
| --- | --- | --- |
| 架构 | 内核/插件边界清晰，依赖收敛；同套代码覆盖 CLI/Web/桌面/Docker；Rust 内存安全、体积小 | 插件为原生库无沙箱；内核与插件同进程风险；发现/消息协议较简单；缺移动端 |
| 安全隐私 | 零注册、零手机号；QUIC + 签名信封；策略/信任/限额/公约；更新校验防伪 | 无应用层前向保密/双棘轮；无插件权限隔离；元数据防护有限；匿名抗滥用弱 |
| 功能广度 | 聊天+文件+同步+服务映射+去重+远程协助+连接/媒体入口，一个控制台全包 | 每个单项都不及领域最佳；sync 缺 watcher/块增量/版本；assist 性能有限；tunnel 缺细粒度 ACL |
| 易用性 | 桌面一键启动，浏览器访问；插件按需加载；右键直达同步/协助；中英双语 | 内网多网段需要手工理解票据/引导节点；缺少向导式“站点种子”配置；错误提示与可观测性不足 |
| 运维与生态 | Docker 单实例多用户、公网 Demo 分发、GitHub Release 自动打包、发布签名 | 无自托管 relay/信标的一键部署模板；无多网段测试矩阵与压测；文档与社区仍在早期 |

---

## 3. 存在的问题及为什么没有修复

### 3.1 P0：内网多网段节点发现

**问题清单**

1. **无局域网自动发现**：没有 mDNS/DNS-SD、UDP 组播/广播信标；两个从未交换过票据、又没有公共 relay 的同网段节点，即使在同一交换机下也互不可见。
2. **没有“站点种子/信标”角色**：`bootstrap_peers` 只是启动时载入的地址列表，没有常驻信标、健康探测、自动重连退避，也没有“每个网段部署一个轻量种子”的产品化入口。
3. **发现主题依赖先连通**：`hello` 只在已加入发现主题 mesh 后广播；`dir_req/dir` 只能问已经连上的优质节点——形成“先有鸡还是先有蛋”：无已知票据就进不了 mesh，进不了 mesh 就得不到目录。
4. **优质节点目录的时效与门槛**：目录条目 10 分钟过期、最多 128 条、目录中节点需近 120 秒活跃；一个节点刚上线若优质节点尚未看到它，可能推送不到；离线较久的票据在目录中被过滤。
5. **跨网段依赖三层可达与 UDP**：即使有票据，VLAN 间 ACL 只放行特定端口或禁 UDP 时，QUIC 直连失败；当前没有“内网 TCP 中继/本地 relay”兜底，也没有自托管 relay 的配置项（`use_relay=false` 是彻底关闭 relay）。
6. **多网段 DNS/组播配置差异**：企业网常见的 IGMP snooping、组播抑制、AP 隔离会让广播型方案失效，而当前代码没有针对这些环境的探测、回退与诊断。
7. **`known_peer_ids()` 的 120 秒窗口与在线状态**：只按内存节点表判断在线，节点被 NAT/防火墙静默丢弃时不会立刻从 mesh 剔除；gossip `NeighborDown` 后节点仍可能在 120 秒内被用于 bootstrap，造成连接重试抖动。

**根因定位（代码级）**

- `runtime.rs::run_daemon` 只挂载 `MemoryLookup` 作为 `address_lookup`，没有注册任何局域网发现服务；
- 端点预设只有 `presets::N0`（公共 relay + 公共地址发现）或 `presets::Minimal` + `RelayMode::Disabled`（纯直连），没有“自建 relay + 局域网发现 + 静态种子”的组合；
- 发现消息都在 `discovery_topic` 上广播，而加入该 topic 的 bootstrap 集合来自 `known_peer_ids()`，后者只包含已 `touch_peer` 的节点（手工票据、配置文件、历史节点表、已收到的 hello）。

**为什么此前没有修复**

- 第一阶段目标是“把核心 P2P、插件体系、7 个子模块、按需分发、独立升级和桌面/Docker 打通”，验证环境以同机双节点 `--no-relay` 与单节点 Demo 为主，未搭建真实多 VLAN 环境；
- “无服务器”被理解为“不依赖中心服务器”，而跨网段发现/中继在物理上必然需要至少一个可达的种子或中继节点；这是一次需要产品决策的架构补充（站点种子算不算“服务器”？如何保持去中心与隐私），此前未拍板；
- 直接上 mDNS/组播只能解决同一广播域，跨网段仍需种子与路由，团队倾向于先想清楚整体方案而不是打补丁；
- 近期迭代优先级集中在用户可见的社交 UI 修复、SSE、右键菜单、远程协助与安全分发，多网段内网问题虽被记录但没有进入迭代。

### 3.2 P0：消息发送可靠性与跨网段送达

**问题清单**

1. **无送达确认与重试**：插件 `gossip_send` 是广播后即忘，发送方不知道对端是否收到；网络抖动或对端刚掉线时消息静默丢失。
2. **无离线队列/存储转发**：接收方离线期间，频道消息不会缓存；重新上线后也拿不到历史（除非其他成员在线且插件内存/本地状态还在，但 gossip 不会补发历史）。
3. **无 per-channel 序列/游标**：无法判断漏了哪条消息，无法做增量拉取；多节点并发发言时没有全序，仅靠消息 ID 去重与时间戳排序。
4. **mesh 收敛依赖 gossip**：新频道创建后，其他节点需要先收到公开频道公告（优质节点缓存推送有 120 秒节流）并加入 topic；若对方不在线或公告丢失，频道不会自动出现在其列表。
5. **消息大小与频率限额**：gossip 默认上限 1 MiB，大文本/长列表会被截断或拒绝；无分片重装（sync 自己做了 24 KB 分片，social 没有）。
6. **中继与发送路径**：文件 blob 可经 relay 传输，但聊天消息仅走 gossip；在只能通过 TCP 443 出口的企业网络中，无 TCP 中继回退说明。

**为什么此前没有修复**

- 初版社交定位是“匿名频道聊天室”，采用 `iroh-gossip` 的广播语义换取实现简单、去中心与低延迟，可靠消息层（ACK/outbox/离线信箱）会显著增加协议状态、存储配额、垃圾消息防护与隐私设计（离线信箱意味着优质节点需要暂存加密消息），需要单独立项；
- 端到端测试集中在“双节点同时在线”的主路径，缺少丢包/断网/离线重连/乱序的混沌测试，问题未在验收中暴露；
- 优质节点缓存目前只覆盖公开频道目录，没有频道消息日志；把聊天历史和“高匿名、自动删除”的产品承诺放在一起需要明确 TTL 与存储责任，否则会冲突；
- 移动端尚未开始，离线推送这一刚需尚未倒逼可靠层设计。

### 3.3 P1：拓扑、中继与可运维性

- **无站点级常驻节点**：家庭/公司各放一台常在线机器作为“站点信标 + 本地中继”是最现实的方案，但当前没有 `stardust beacon` / `site-hub` 模式，也没有 Docker 一键模板。
- **质量节点是自发的**：谁在线久、分数高谁当优质节点；小网络里可能长期没有优质节点，目录与公开频道缓存退化。
- **公共 relay 依赖**：默认 `use_relay=true` 依赖 `presets::N0` 的公共 relay 与地址发现；企业内网无法访问公网 relay 时，需手动 `use_relay=false` 并配置所有引导票据，体验割裂。
- **缺少可观测性**：没有连接失败原因统计、发现阶段耗时、gossip mesh 邻居数、消息丢失计数、每对端 RTT 历史；日志以文本为主，排障靠人。
- **多用户与身份**：Docker 单实例多用户共享一个节点身份，适合团队共用入口，但无法做到“每个用户独立节点身份/独立信任分”，个人隐私边界与权限模型需在文档中明确。

### 3.4 P1：安全与隐私

- **插件无沙箱**：动态库运行在宿主进程内，通过宿主回调可读写数据目录、发起网络请求；恶意或被供应链投毒的插件可完全控制节点。当前依赖白名单、信任分、manifest 校验与 GitHub 发布校验，缺少权限声明和运行时隔离。
- **签名发布是可选路径**：`RELEASE_PUBKEY_HEX` 固定后才是强制 Ed25519 校验；未配置部署只做 SHA-256 清单校验，信任锚在分发站点/GitHub 传输层。
- **匿名与元数据**：relay 能看到节点 ID 与流量时间/大小；公开频道名可被枚举；没有流量填充、混淆或 onion 路由。
- **消息加密层级**：端到端加密实为 QUIC 通道加密 + 应用层签名；没有针对消息内容的应用层加密与会话密钥轮换，转发/多跳场景（如未来站点中继）需要重新设计加密层。
- **输入与配额**：虽然有信封验签、大小限额与速率限额，但缺少对畸形 JSON、超大索引分片、频道名/昵称滥用的系统化 fuzz 与负向测试。

### 3.5 P1：功能与体验缺口

| 模块 | 缺口 |
| --- | --- |
| social | 无离线消息/已读回执/消息搜索/撤回/群管理/音视频通话/联系人/私聊（当前以频道为主）；长消息无分片；多设备同身份仅靠 `client_id` 区分展示，不解决多端历史同步；无人机/昵称过滤与举报 |
| tunnel | 无按服务访问口令/ACL、限速、流量统计、服务健康检查、断线自动重连；短服务名与数字唯一性的全局冲突检测较弱；依赖对端在线 |
| sync | 无文件 watcher、块级增量、版本历史/回收站、单/双向模式、限速、选择性同步、暂停恢复细化；大目录全扫耗 CPU/IO；冲突副本会持续累积 |
| dedup | 仅完全相同文件 + 硬链接；跨文件系统、权限不足、符号链接、稀疏文件、相似文件/图片去重未覆盖 |
| assist | MJPEG 抓屏帧率低、CPU 占用高；无硬件编码/WebRTC、无音频、无多显示器选择、无剪贴板/文件；Windows/Linux 的输入注入助手能力与 macOS 权限引导不统一；断线重连与多会话管理待完善 |
| rcm / mplay | 依赖外部服务地址，离线/内网地址配置与鉴权需用户自行维护；无统一单点登录 |
| 平台 | 无 Android/iOS/HarmonyOS；macOS 公证/Windows 签名发布流程尚需完善；自动更新 UI 只覆盖内核/插件，未覆盖桌面壳 |

### 3.6 P2：测试、性能与文档

- 验证记录以功能 E2E 为主（同机双节点、双浏览器、真实双节点 P2P），缺少多网段、丢包/延迟、跨防火墙、弱网、大文件并发、10+ 节点 mesh、长时间稳定性（soak）与性能基线（吞吐、CPU、内存、发现耗时）。
- 缺少用户向的“内网部署拓扑指南”（哪个网段放种子、需要放行哪些端口/协议、如何验证连通）与故障排查手册。
- 缺少竞品能力矩阵的持续更新机制，README 与文档中部分数字/能力描述容易随版本漂移。

### 3.7 “为什么没有修复”总表

| 问题 | 直接原因 | 深层原因 | 影响 |
| --- | --- | --- | --- |
| 多网段节点不互见 | 无 mDNS/组播信标、无站点种子模式；发现依赖已知票据/公共 relay | 第一阶段聚焦插件化与功能广度；“无服务器”原则与跨网段必须有可达种子存在张力，未做产品决策；缺真实多网段测试环境 | 企业内网多 VLAN 场景不可用，是当前最大阻断 |
| 消息丢失/无离线投递 | gossip 尽力而为；无 ACK/outbox/游标/信箱 | 可靠层涉及持久化、配额、反滥用与匿名 TTL 冲突，工作量大；之前只验证在线主路径 | 弱网/移动/离线不可用，影响办公消息可信度 |
| 无本地/自托管 relay | 端点预设只有 N0 与 Minimal | 自托管 relay 需部署与运维模板，公共 relay 在公网场景够用；企业离线场景才暴露 | 严格防火墙/UDP 受限网络连通性差 |
| sync 不如 Syncthing | 仅周期全扫 + 全文件传输 + 冲突副本 | 按“轻量、够用”实现，用最少代码覆盖核心工作目录同步；watcher/块增量/版本库是独立工程量 | 大目录/频繁改/弱网体验差 |
| assist 卡顿 | Python MJPEG 抓屏 + 逐帧传输 | 先打通“右键发起-接受-授权-清理”闭环；原生编码与 WebRTC 需平台相关开发与测试资源 | 复杂桌面操作体验一般，但临时协助可用 |
| 插件无沙箱 | 插件为原生动态库，直接走宿主能力 | 性能与复用内核网络/存储优先；WASM 沙箱会改变 ABI、限制能力并增加迁移成本 | 供应链风险由白名单/签名/人工审核兜底 |
| 无移动端 | 第一阶段范围限定桌面三平台 | 移动端需重做 UI/后台/权限/推送与电量优化，依赖可靠消息层 | 无法覆盖移动办公 |
| 缺性能/混沌测试 | 迭代节奏快，验证以 E2E 功能为主 | 无 CI 网络实验室与硬件资源；用户反馈优先于基准建设 | 问题后知后觉，回归风险高 |

---

## 4. 深入思考后的建议

### 4.1 网络与节点发现：从“已知节点 gossip”升级为“站点化 P2P”

**推荐目标拓扑**

```
  站点 A（家庭/办公 VLAN 10）                 站点 B（办公 VLAN 20）
 ┌──────────────────────────────┐          ┌──────────────────────────────┐
 │ 终端节点 ──┐                  │          │ 终端节点 ──┐                  │
 │ 终端节点 ──┼─ 站点种子/信标 ◄──┼── QUIC ──┼─ 站点种子/信标 ◄──┼─ 终端节点   │
 │ 终端节点 ──┘   (常在线/Docker) │  直连或  │   (常在线/Docker) │  (跨网段)   │
 └──────────────────────────────┘  公网relay└──────────────────────────────┘
        ▲ 同网段：UDP 组播/mDNS 发现（可选，自动）   ▲ 跨网段：经站点种子交换目录/中继
```

**建议 1：内置 `beacon` / 站点种子模式（P0）**

- 独立子命令或 `quality` 增强：`stardust beacon`（Docker 镜像同一入口加参数）常驻运行，只做四件事：接受终端直连、维护活跃节点目录、转发 gossip mesh（把站点间 topic 桥接）、可选做离线信箱与 blob 缓存。
- 站点种子通过 `bootstrap_peers` 或新的 `site_peers` 配置；支持多个种子、健康探测、指数退避重连；种子之间互联形成骨干。
- 在控制台“节点参数”中提供“站点种子地址（可多个）”“局域网自动发现开关”“允许作为站点种子”三个配置项，并给出网络要求（放行 UDP/QUIC 端口、组播地址与端口）。

**建议 2：局域网自动发现（P1，覆盖同网段与支持组播的跨网段）**

- 自研或集成一个 iroh `AddressLookup` 实现：同一进程内监听 UDP 组播（例如 `239.x.x.x:port`，TTL 可配；支持 VLAN 时把 TTL 调大）与 mDNS/DNS-SD（`_stardust._udp.local`），周期性广播带签名的 `{node_id, ticket, site, version}`，收到后验签并注入 `MemoryLookup` + `touch_peer`。
- 报文必须签名、限频、限大小，避免被伪造票据投毒；仅在用户开启“局域网发现”时监听。
- 明确边界：组播不能跨未开启 IGMP 代理的三层网段，所以自动发现是“锦上添花”，**站点种子 + 多引导地址才是多网段的确定性方案**。

**建议 3：发现与地址解析重构（P0）**

- 把“发现服务”抽象成可插拔 `DiscoverySource`：静态配置、节点表持久化、LAN 组播/mDNS、站点种子目录、可选公共 DNS；每个来源独立超时与优先级，失败时记录原因。
- 启动时并行触发所有来源，不要求先进入发现 topic 才能拿目录：允许通过“种子节点 ticket”直接请求 `dir`（现有 nonce 机制复用到单播请求）。
- 目录条目改为带签发时间与过期时间的签名票据，缓存可跨重启；将 `known_peer_ids()` 的活跃窗口从单一 120 秒改为按连接状态区分，并加入失败退避与黑洞节点剔除。

**建议 4：内网 relay / 自托管 relay（P0-P1）**

- 增加 `relay` 配置块：`relay_mode: public | custom | disabled`、`relay_url`、可选自托管 relay Docker 模板；保留 `--no-relay` 语义。
- 站点种子可选启用“内网中继”，在 UDP 受限或 NAT 无法打洞时转发加密包；由于 relay 看不到明文，安全模型不变。
- 增加 TCP 443 出口回退的部署说明（若 iroh 版本支持）与连通性自检命令 `stardust net doctor`：检测 UDP 绑定、组播收发、种子可达、relay 握手、mesh 邻居数。

### 4.2 消息可靠性：为办公场景补齐“必达”语义

**建议 5：可靠消息层 v2（P0-P1）**

- 消息结构升级：`msg_id`（随机/哈希）、`channel_id`、`sender`、`seq`（每发送者单调递增）、`ts`、`ttl`、`ack_required`；保留现有信封签名。
- **ACK + 重试**：在线接收方收到消息后回 ACK（可聚合批量 ACK）；发送方维护 `outbox` 重发直到超时，接收方按 `msg_id` 去重；重试曲线指数退避，限额防风暴。
- **频道日志与游标**：每个频道维护本地有界日志；优质节点/站点种子可缓存公开频道最近 N 条（受 TTL 与容量限制）；新上线或重连节点用 `since_seq` / 向量时钟拉取缺口。
- **离线信箱**：对 1:1 或私密频道消息，由发送方或站点种子暂存**端到端加密**的信封（只有目标节点能解密），TTL 到期自动删除，配额按发送者限流；这与“自动删除”语义一致，但需要明确隐私声明（种子只存密文）。
- **分片与重组**：大消息（>64 KiB）自动分片，带 `msg_id + part/total` 重组；或改为“gossip 只广播 hash 通知，接收方按需拉取”的信令模式，避免占满 gossip 通道。
- **收敛保障**：频道创建/公告采用“公告 + 周期重播 + 按需查询”；社交消息发送时若 mesh 邻居数为 0，明确提示“当前离线/未连接，无法保证送达”，而不是静默成功。

**建议 6：多网段发送路径优化**

- 同一站点内优先直连；跨网段按“站点种子直连 → 站点种子中继 → 公共 relay → 自托管 relay”顺序选路，并把选路结果暴露在控制台。
- 频道广播在站点内部可用 gossip；跨站点由站点种子做受控桥接（只桥接订阅的公开频道 topic，避免无关流量泛洪）；大文件保持 iroh-blobs 端到端拉取，不经过聊天通道。
- 增加“强制直连/仅内网/允许中继”三档策略，满足保密单位不出内网的诉求。

### 4.3 各子模块专项建议

| 子模块 | 建议（按优先级） |
| --- | --- |
| social | 先做好可靠层与频道历史游标；增加私聊（基于节点 ID 的单播）与联系人；长消息分片；消息搜索/导出（本地）；TUI/桌面通知；多端身份模型（每设备独立 key + 账号绑定）；反垃圾（频道名/昵称长度与频率限制、可选白名单）；应用层会话加密（Double Ratchet 或 Noise）作为后续步骤 |
| tunnel | 服务级访问口令/白名单、限速与流量统计；服务健康检查与自动下线；`txxx://` 注册与浏览器提示；服务名全局冲突以“节点短 ID.数字”消歧；连接空闲超时与断线重连；审计日志（谁在何时访问了哪个服务） |
| sync | 用 `notify` 类库做文件 watcher，周期扫描兜底；按 1–4 MiB 块级增量（BLAKE3 树或 CDC）；版本历史/回收站（本地保留 N 天）；单向/主从模式；限速；选择性同步；大目录并行哈希与 IO 节流；同步进度/冲突可视化 |
| dedup | 增加“预览后执行”、跨文件系统用硬链接失败时降级提示、符号链接与稀疏文件策略、按扩展名/大小筛选、撤销上次清理；可选相似图片/文档去重（后期） |
| assist | 将内置助手升级为原生/高性能采集：Windows DXGI/Media Foundation、macOS ScreenCaptureKit、Linux PipeWire，编码 VP8/H.264，传输用 WebRTC 或 iroh 数据报；支持多屏、音频、剪贴板、文件；权限向导（macOS 辅助功能/屏幕录制）；会话审计与超时自动断开；支持连接本地 Web 远程桌面网关（已支持 `--target`）作为过渡 |
| rcm / mplay | 统一外部服务鉴权与内网地址配置向导；健康检查与不可达提示；可选内置静态打包或 Docker Compose 联动部署 |
| 所有子模块 | 统一插件权限声明（网络/文件/进程/剪贴板），在加载时向用户展示；ABI 版本协商与向后兼容测试；每个模块补齐“离线/无网/无权限/大输入”负向测试 |

### 4.4 安全与隐私加固

1. **插件沙箱路线**：短期做“权限清单 + 运行时审计日志 + 可选禁用高风险能力（如执行进程）”；中期把插件核心逻辑迁移到 WASM/WASI 沙箱（宿主提供受限网络/存储能力），原生动态库仅保留性能敏感模块并签名。保留现有 C ABI 作为兼容层，给 1–2 个大版本迁移期。
2. **发布签名强制化**：把 `RELEASE_PUBKEY_HEX` 固定到源码默认值，发布流程强制使用 `STARDUST_RELEASE_KEY` 签名；没有有效签名的更新一律拒绝，除非用户显式开启“允许未签名开发构建”。
3. **消息层端到端加密**：为 1:1 私聊与离线信箱引入 Noise/Double Ratchet 类会话密钥，频道消息至少做“发送者签名 + 频道密钥对称加密”，避免 relay/站点种子窥探与频道名枚举。
4. **元数据保护**：对发现 `hello` 与质量公告限频；公开频道名支持可选的随机后缀/别名；文档明确不提供抗流量分析保证。
5. **反滥用**：对建频道、改昵称、发消息、请求目录做速率限制与信任分约束；新节点初始信任 0，禁止立即分发插件（默认已 `allow_plugin_distribution=false`）。
6. **威胁模型文档**：明确“保护什么/不保护什么”（节点密钥、局域网窃听、恶意 relay、恶意插件、恶意对等节点），并加入安全审查清单。

### 4.5 可观测性、测试与文档

- **`stardust net doctor`**：一键输出 UDP 绑定、发现来源状态、已知种子可达性、mesh 邻居、RTT、最近错误；控制台仪表盘加“网络拓扑”视图（本站点种子、跨站点链路、在线节点）。
- **CI 多网段网络实验室**：用 Docker 多网络 + `tc netem` 模拟跨网段丢包/延迟/断网，跑：同网段自动发现、跨网段经种子发现、离线重连、消息重试、10 节点 mesh、断网 60 秒恢复。
- **性能基线**：记录发现耗时（从启动到发现首节点）、gossip 收敛时间、blob 吞吐、CPU/内存、assist 端到端延迟与帧率；每次发布对比阈值。
- **文档体系**：保留本报告作为架构主文档；新增《内网部署与排障指南》（含端口/组播/种子拓扑/验收命令）、《可靠消息层协议规范》、《插件安全与权限指南》；README 只保留安装与快速开始。

### 4.6 建议优先级路线图

| 优先级 | 事项 | 预估工作量 | 验收标准 |
| --- | --- | --- | --- |
| P0 | `stardust beacon` 站点种子模式 + 多 `bootstrap_peers` 健康探测 + 控制台配置 | 1–2 周 | 两套隔离 Docker 网络（不同网段）各放一种子，终端仅配置各自种子，能互见、互发文本/文件；单种子掉线后终端能切换另一种子 |
| P0 | `stardust net doctor` + 发现来源诊断 + 日志结构化 | 3–5 天 | 无种子/端口不通/组播被禁时输出明确原因与修复建议 |
| P0 | 可靠消息 v2 第一阶段：`msg_id` + ACK + outbox 重试 + 去重 + “未送达”提示 | 1–2 周 | 断网 30 秒恢复后，离线期间消息自动补发并只出现一次；接收方离线时发送端明确标记未送达 |
| P1 | 局域网 mDNS/UDP 组播发现 + 自托管 relay 配置块 | 1–2 周 | 同网段零配置互见；`relay_mode=custom` 在 UDP 受限网络可连通；关闭局域网发现时无组播报文 |
| P1 | 公开频道游标/历史缓存与离线加密信箱（站点种子/优质节点） | 2–3 周 | 新节点上线 10 秒内同步公开频道列表与最近消息；离线 1 分钟的 1:1 消息上线后可收到；TTL 到期后种子无残留 |
| P1 | sync watcher + 块级增量；tunnel 服务 ACL/限速 | 2–3 周 | 修改 1 个 100 MiB 文件中的 1 MiB，对端只传增量（流量 < 5 MiB）；无 watcher 时延从 4 秒降到 1 秒内 |
| P2 | 插件权限声明与 WASM 沙箱试点；发布签名强制化 | 3–4 周 | 未授权插件调用网络/文件被拒绝；未签名更新被拒绝 |
| P2 | assist 原生采集/WebRTC 升级；移动端预研 | 4–6 周 | 1080p 远程协助 20+ FPS、端到端延迟 < 200 ms（局域网） |
| P2 | 多网段 CI 实验室 + 性能基线看板 | 1–2 周 | 每次 PR 自动跑跨网段/弱网用例并产出报告 |

---

## 5. 下一步计划

### 5.1 近期（0–2 周）：验证与止血

1. **搭多网段测试床**：在单机上用 Docker 创建 3 个隔离 network（模拟 VLAN 10/20/30，禁止容器间跨网段组播），起 2 个站点种子 + 4 个终端节点，复现当前“跨网段互不可见/消息丢失”。
2. **文档同步发布**：将本报告纳入 `docs/`；更新 README 的“内网部署”小节，给出 `bootstrap_peers` 配置示例与 `--no-relay` 注意事项，避免用户误以为同内网会自动发现。
3. **先做最小可用种子方案**：不新增协议，先提供 `stardust beacon` 脚本/参数（复用守护进程 + 随机空闲端口 + Docker 模板），让每个网段有一台常在线节点作为 `bootstrap_peers`，验证现有目录交换机制能否覆盖多网段——这是最低成本止血。
4. **补 `net doctor`**：把当前连通链路中隐含的条件（种子地址、公共 relay、UDP 端口、防火墙）变成可检查项。

### 5.2 短期（2–6 周）：站点发现与可靠消息 MVP

1. 实现 `DiscoverySource` 抽象与站点种子单播目录请求（不依赖先加入发现 topic）；增加失败退避与多地址自动切换。
2. 实现局域网组播/mDNS 发现（可配置开关），只接受签名票据；在支持 IGMP 代理的网络上验证跨网段自动发现，并记录其边界。
3. 实现可靠消息 v2 第一阶段：`msg_id / seq / ACK / outbox / 重试 / 去重 / 未送达状态`，覆盖 social 文本与文件描述消息。
4. 增加 `relay_mode` 配置与自托管 relay Docker 模板；补端口与网络要求文档。
5. 建立多网段 CI 用例（Docker network + netem 丢包 5%/延迟 100 ms/断网 30 秒）。

### 5.3 中期（6–12 周）：办公级完整体验

1. 公开频道消息历史缓存与游标拉取；离线加密信箱与 TTL 清理；私聊单播与联系人。
2. sync 升级为 watcher + 块级增量 + 版本历史/回收站；tunnel 增加服务 ACL/限速/审计；assist 做原生采集与高性能编码预研。
3. 插件权限声明 + 运行时审计；发布签名强制化；补齐安全测试与 fuzz。
4. 双语文档补齐《内网部署排障》《协议规范》《插件安全指南》，Demo 站点更新安装命令与演示数据。

### 5.4 长期（3–6 个月）：生态与多端

1. 移动端（Android 优先，iOS/HarmonyOS 跟进），复用可靠消息层与离线信箱，设计后台保活与推送。
2. 自托管 relay 车队式部署模板与“站点种子”一键安装（云主机/Docker/群晖/NAS）。
3. 插件市场上线（签名、权限声明、评分与审核）；探索 WASM 插件沙箱。
4. 建立性能与规模基准（100+ 节点、多站点、弱网），按基准持续优化。

### 5.5 验收标准（Definition of Done）

- [ ] 在 3 个隔离网段、无公共 relay 的内网中，每个网段仅配置本段站点种子，任意两节点可在 10 秒内互相发现并互发文本、图片与文件。
- [ ] 任一站点种子掉线后，终端在 30 秒内自动切换到备用种子；全部种子掉线时控制台明确显示“离线/不可达”及原因。
- [ ] 接收方离线 1 分钟期间发送的 1:1 消息，在接收方上线后 10 秒内送达且只显示一次；超过 TTL 的消息不残留。
- [ ] 同网段开启“局域网发现”后，零配置节点自动互见；关闭后无组播流量，符合最小暴露原则。
- [ ] 大消息分片与文件拉取互不阻塞频道；消息发送在无在线邻居时不会伪装成功。
- [ ] 现有全部回归测试（core + 7 个插件）、双浏览器 UI 验证、Demo 分发流程保持通过。

### 5.6 风险与回滚

| 风险 | 缓解 |
| --- | --- |
| 组播/广播在企业网被策略禁止或引发告警 | 默认可关闭；优先站点种子单播方案；文档给出端口与组播地址白名单 |
| 离线信箱被滥用存垃圾 | 每发送者配额 + TTL + 信任分门槛；默认只对 1:1/私密频道开启；内容端到端加密，种子不可读 |
| 协议升级破坏旧节点互通 | 信封版本 `v` 递增，接收端兼容旧版；频道消息双写一段过渡期；灰度开关 |
| 插件沙箱迁移影响性能/生态 | C ABI 保留兼容层，先权限声明与审计再逐步 WASM 化，设置迁移窗口 |
| 新增站点种子被误解为“回到服务器模式” | 定位为“可选的中继/种子角色”，不收集账号与明文、不强制部署；单网段直连与 `--no-relay` 纯直连模式继续保留 |

---

## 附录 A：现有部署与配置速查

- 默认数据目录：`~/.stardust`；配置 `config.json`，节点票据可通过 `stardust status` 查看。
- 纯内网/禁公网 relay：`config.json` 设 `"use_relay": false`（或启动参数/控制台“节点参数”切换后重启守护进程），并在 `"bootstrap_peers"` 中列出至少一个可达节点票据；其他节点再通过优质节点目录交换自动补齐。
- 控制台配置项：`use_relay`、`bootstrap_peers`、`alpn_prefix`、`enabled_plugins`（默认空）；策略项：`allowed_plugins`、`allow_plugin_distribution`、`min_trust_for_plugin_distribution`、`ban_below`、`initial_trust`、`accept_inbound_streams`、`limits{...}`。
- 子模块默认均不加载；点击“加载”时才从 sdn / GitHub / P2P 三源检查更新并校验完整性。

## 附录 B：多网段复现与验证思路（合成环境）

```bash
# 仅示意：三个隔离网段，仅各网段种子能跨网段互通
docker network create --subnet 10.10.1.0/24 vlan10
docker network create --subnet 10.10.2.0/24 vlan20
docker network create --subnet 10.10.3.0/24 vlan30
# 站点种子分别接入两个/三个网络；终端只接入本网段；
# 终端的 bootstrap_peers 只填本网段种子票据；
# 分别验证：不配种子时互不可见 -> 配种子后可发现/聊天/传文件
# 再用 tc netem 注入 5% 丢包、100ms 延迟、断网 30 秒，观察重连与（实现后）消息补发
```

> 注：本附录命令为方法示意，实际地址、镜像与端口以项目部署脚本为准；在当前版本中，未配置跨网段种子或公共 relay 时，“终端互不可见”属于预期行为。

## 附录 C：术语

| 术语 | 含义 |
| --- | --- |
| iroh | Rust 的 P2P 连接与传输库，基于 QUIC，提供端点、gossip、blobs、ticket 等能力 |
| ticket（节点票据） | 包含节点 ID 与可达地址信息的字符串，可手工交换用于添加对等节点 |
| gossip topic | iroh-gossip 的广播主题，星尘用域分离 BLAKE3 从业务域名与参数派生 |
| 优质节点 | 满足评分、信任分与在线时长门槛的节点，承担目录/版本/公开频道缓存与分发职能 |
| 站点种子 / beacon | 本文建议新增的常在线节点角色，负责站点内发现、目录、跨站点桥接与可选中继 |
| outbox | 发送方本地待确认消息队列，用于失败重试与离线补发 |
| 离线信箱 | 由种子/优质节点暂存的端到端加密消息，接收方上线后取回，按 TTL 删除 |

---

## 6. v2 迭代状态（2026-12-28 本轮落地复核）

| 计划项 | 状态 | 落地内容 / 仍缺 |
| --- | --- | --- |
| P0 局域网自动发现 | ✅ 已落地基础版 | UDP 组播签名信标、LAN peer 诊断、`beacon` / `net doctor`；缺 mDNS/DNS-SD、跨 VLAN IGMP/反射代理 |
| P0 多引导地址与站点种子 | ✅ 部分落地 | `bootstrap_peers` + 组播 + `site_seed` 模式；种子节点尚未承担本地 relay / 存储转发服务端 |
| P0 自定义 relay | ✅ 配置落地 | `relay_url` 逗号分隔，走 `RelayMode::Custom`；自托管 relay 服务端与一键部署脚本待做 |
| P1 可靠消息 | ✅ MVP | 消息 ID、ACK、outbox 持久化、2s 重试/30s/8 次、未送达事件、`social outbox`、频道历史 `hist_req/hist` 重试；缺离线信箱/中继、日志游标分页、端到端应用层加密 |
| P1 陈旧票据修复 | ✅ 已修复 | 无 relay 模式启动不再信任 `peers.json` 直连票据，改由配置引导 + LAN 信标获取实时票据 |
| P1 服务访问控制 | ✅ 基础版 | tunnel 按服务访问密钥（通告不含密钥）；缺 ACL/审计/限速 |
| P2 插件沙箱 | ❌ 未做 | 插件仍是宿主进程内 cdylib，仅白名单/信任分/ABI/manifest 校验；需要独立进程 + 能力白名单 + 资源限额 |
| P2 sync 增量与 watcher | ⚠️ 部分 | 4 秒轮询扫描可发现改动；块级增量、事件驱动 watcher、历史版本未做 |
| P2 assist 性能 | ⚠️ 部分 | 可选缩放/帧率/JPEG 质量、静态帧去重；WebRTC/H.264、硬件编码未做 |
| 协议可插拔（QUIC/UDP/TCP/ICMP/KCP） | ❌ 未做 | 当前仅 iroh QUIC；需要抽 Transport trait、端口探测回退与 KCP/ICMP 实现，工作量与风险最大 |
| 竞品超越（frp / RustDesk / Syncthing） | ⚠️ 进行中 | tunnel 已补齐服务密钥；sync/assist 仍是可用原型，距离全面超越尚有差距 |
| 移动端 | ❌ 未做 | 第二阶段 |

**下一轮优先顺序**：① 插件独立进程沙箱与崩溃隔离；② 自托管 relay 与站点种子存储转发（信箱）；③ sync 块级增量 + 事件 watcher；④ assist 切 WebRTC/H.264 编码；⑤ 传输协议抽象与 TCP/KCP 回退；⑥ mDNS/DNS-SD 与跨 VLAN 发现。


---

## 7. v3 增量（2026-12-28）

- 新增可扩展传输选路层 `crates/core/src/transport.rs`：`quic_direct` 与 `quic_relay` 并发竞速取最先成功，记录 RTT/失败统计；`tcp/kcp/icmp` 作为明确未实现的预留协议位，不伪造可用性。`bridge_one` 已接入。
- `config.json.transport`：`race_direct_relay`、`race_timeout_ms`、`slow_threshold_ms`；`net doctor` 与 `status` 输出协议矩阵与路径统计。
- 仪表盘默认隐藏节点 ID 与节点票据；新增 `SD.core.fields.register` 多提供者字段扩展注册表，assist 已为这两个字段注册复制与悬停使用说明，多个子模块可对同一字段扩展且卸载自动清理。
- 详细竞品差距与 10 轮迭代见 `docs/COMPETITOR_GAP_PLAN.zh-CN.md` 与 `docs/ITERATION_LOG_v3.zh-CN.md`。


---

## 8. v4 增量（2026-12-28）

- 传输诊断：`stardust net probe <target...>` 真实探测 `tcp:// tls:// ws:// wss:// icmp://`；`config.transport.probe_targets` 支持周期探测。
- 自动降权：`slow_threshold_ms` 实际生效，连续失败 >=3 或 EWMA 超阈值即 `deprioritized`，直连慢时 relay 先行 600ms 再并发；统计持久化 `transport.json`。
- 字段扩展：`SD.core.fields.render(field, value)` 支持动态列表，已覆盖 `node_id/node_ticket/peer/channel/session/service`。
- tunnel：`--allow <node_id,...>` 节点白名单（基于 QUIC 认证身份）。
- 仍未实现：TCP/KCP/ICMP/WSS 数据承载、加密信箱、sync 块级增量、assist WebRTC、流量统计。


---

## 9. v5 增量（2026-12-28）

- tunnel：`status.bridge_traffic` 输出上行/下行字节与连接数；`--allow` 节点白名单。
- assist helper：`GET/POST /clipboard` 双向剪贴板（系统工具适配 macOS/Linux/Windows），查看器新增读取/发送按钮。
- 字段扩展完成 peer/channel/session/service 覆盖。
- 未实现：TCP/KCP/ICMP/WSS 数据承载、优质节点加密信箱与频道日志游标、WebRTC/H.264 与协助文件传输、sync 块级增量/FSEvents/inotify/冲突可视化。


---

## 10. v6 增量（2026-12-28）

- 频道历史同步升级为日志游标模式：持久化 `cursor_ts/cursor_id`，增量请求/回包，避免重复传输旧消息。
- 未实现项保持标注：优质节点加密信箱、TCP/KCP/ICMP/WSS 数据承载、assist WebRTC/H.264 与文件传输、sync 块级增量/事件 watcher/冲突可视化。


---

## 11. v7 增量（2026-12-28）

- sync 落地块级增量传输（256KB 块、缺失块按需拉取、块缓存与原子组装）与冲突可视化。
- assist 落地文件传输（上传/列表/下载，限制大小并防止路径穿越）。
- 仍未完成：优质节点加密信箱、TCP/KCP/ICMP/WSS 数据承载、WebRTC/H.264、原生 FSEvents/inotify watcher。


---

## 12. v8 增量（2026-12-28）

- 文件大小默认上限改为磁盘空闲空间 2/3（可改百分比或固定值）。
- 新增 carrier 原语：TCP/WSS/KCP 真实字节承载与 ICMP 小载荷；新增加密信箱加解密与本地存储；sync 接入 FSEvents/inotify；assist 增加 H.264 流。
- 下一轮优先：carrier 接入 tunnel 自动回退、信箱 gossip 复制、WebRTC 信令/MSE 播放。

## v9（2026-12-28）集成落地
- TCP carrier（SDC2 身份握手）接入 tunnel 自动回退，并通过 discovery hello 交换 carrier 地址；WS/WSS/KCP/ICMP 仍未接入 tunnel 业务面。
- 加密信箱接入 `stardust.mailbox.v1` Gossip 复制（优质节点缓存/ACK、收件人拉取、本地解密）。
- assist 接入真实 WebRTC（aiortc 视频轨 + `/rtc/offer`、`/rtc/candidates`、ICE STUN/TURN 配置）与浏览器 MSE 播放器；实测 WebRTC 视频帧到达、`/h264` fMP4 可输出。

## v10（2026-12-28）WSS / KCP + NAT 打洞
- 回退链扩展为 QUIC → TCP carrier → WSS carrier（自签 TLS + gossip 指纹固定）→ UDP 打洞 + KCP。
- STUN 发现公网 UDP 映射，`SDPU` 双向打洞，同一套接字复用 KCP（`KcpConn`），请求带 Ed25519 签名与 120 秒时间窗。
- 边界：仅锥形 NAT；UDP 入站单活动 KCP 会话；ICMP 未接入隧道业务面。

## v11（2026-12-28）assist 的 WebRTC / H.264 / 文件传输
- 共享抓屏管线（ffmpeg avfoundation/x11grab/gdigrab + 4 秒看门狗回退逐帧抓屏），MJPEG / H.264 fMP4 / WebRTC 共用最新帧。
- WebRTC 默认 H264 优先（setCodecPreferences），可切 VP8；浏览器 8 秒 ICE 不通自动回退经 P2P 的 H.264·MSE；ICE 配置由 `/rtc/status` 下发。
- 文件传输升级为 1 MiB 分片上传、断点续传（409 expected）、SHA-256 校验、重名改名、Range 断点下载、拖放/多选/进度/取消；上限默认空闲磁盘 2/3。
- 边界：WebRTC 媒体不走 P2P 隧道（依赖 TURN 或回退 MSE）；MSE 首片延迟高；浏览器 UI 未做真实点击回归。

## v12（2026-12-28）TURN 中继、消息库、多端同步与易用性重设计
- TURN：assist helper 内置 RFC 5766 最小 TURN-over-TCP（401 质询、Allocate/CreatePermission/ChannelBind/ChannelData/Send Indication，IP 粒度权限）；assist 插件双 P2P 桥把 TURN 暴露给查看方本机，viewer 通过 URL 参数把 TURN 并入 iceServers；实测中继往返成功。
- 消息库：核心新增 `msgstore`（追加 JSONL + 内存索引，去重/分页/搜索/增量/清理/统计），host_call 与 IPC 全量暴露，social 写入/恢复/清空均与消息库同步。
- 多端同步：核心新增 `devsync`（8 位一次性配对码 + 设备列表鉴权 + nonce 去重 + 历史分片补发 + 实时 dmsg 广播 + 重试/补发重试），两节点 e2e 配对、历史补齐、双向实时同步、搜索、移除全部通过。
- 易用性：控制台与各应用界面中英双语术语重设计（设备号/邀请链接/联系人/应用/安全与权限/加密聊天/加速节点等），仪表盘新增多端同步卡片。
- 修复：`util::block_on_rt` 解决在 Tokio 运行时内 `block_on` 导致的启动崩溃（carrier/WSS 监听、桥接、配对）。
- 边界：TURN 仅最小实现（无 TLS/配额/回收）；消息库非 SQLite；多端同步依赖 gossip 可达；控制台未做浏览器逐页视觉回归。

## v13（2026-12-28）企业级功能：审批入群、成员名册、公告只读、撤回、导出、审计
- 核心新增 `audit.rs`：JSONL 追加写（8 MiB 轮转）、按动作前缀过滤读取、统计；宿主能力 `audit_log/audit_list`，IPC `audit_list/audit_stats`；核心管理命令与设备配对全链路埋点。
- social 插件：`Channel` 增加 `owner_id/approval/readonly/roster/banned/pending_join`，`RosterEntry` 角色（owner/admin/member）× 状态（approved/pending/rejected）；新增 gossip 消息 `join_req / join_decision / roster / kick / del`，`can_participate`（参与/读）与 `sender_allowed`（发言）双层校验；新命令 `channel approve|deny|requests|members|role|kick|unban`、`recall`、`export`，`create --approval --readonly`；发现公告与 `discover` 输出带审批/只读标记。
- 界面：社交应用新增「需审批 / 公告只读」开关与「成员与审批」浮动图层（批准/拒绝/移出/设管理员/解除拉黑）；控制台「安全与权限」新增审计日志卡片（筛选/刷新/导出 JSONL）。
- 验证：workspace 测试全过（core 59 / social 9 等），两节点 e2e 50+ 项断言全过（审批通过/拒绝、待审批隔离、只读公告、管理员、撤回、移出拉黑、解除拉黑、导出、审计）。
- 边界：gossip 无传输层 ACL，审批频道未通过者在网络层仍可见广播密文（应用层忽略）；名册并发以最后写入为准；`roster` 仅在变更时广播、离线对端不自动补发；审计未签名、无集中收集。


## v14（2026-12-28）工作成果同步演进与描述去第三方化
- `plugins/sync/src/lib.rs`：`Folder` 增 `mode/trusted/max_versions`；`VersionEntry` + 版本库（自动归档/去重/按路径裁剪）、`SyncStats` 统计；新命令 `versions/restore/trust/untrust/trusted/mode/stats`；`scan_and_broadcast` 接 `.stardustignore` 与归档、`receive-only` 不广播；`merge_remote` 支持 `send-only` 直接忽略、`receive-only` 远端优先、覆盖/删除/冲突前归档；块请求流水线 8/16；`handle_gossip` 信任名单闸门；目录增删/回滚/信任/模式写核心审计。
- `plugins/sync/ui/*`：目录行模式下拉、信任徽标、📜 版本历史浮动图层（逐版本回滚）；i18n zh/en 各 63 键。
- 描述去第三方化：runtime.rs 插件 meta、web_ui.html 两处 i18n、sync Cargo.toml、deploy/demo/site/index.html 中英各 3 处、README/README.zh-CN 标题。
- 文档：新增 `docs/SYNC_VS_SYNCTHING.zh-CN.md`（架构/功能/性能/安全/版本管理逐项对比 + 差距与原因 + P0–P2 路线）；`docs/COMPETITOR_GAP_PLAN.zh-CN.md` 第 17 节。
- 验证：workspace 单测全过（sync 8 项）；两节点 e2e 38 项全 PASS（同步/版本/回滚/删除恢复/忽略文件/单向模式/信任名单/统计/审计/路径校验）。
- 边界：版本库明文、仅按数量裁剪；不保留权限位与 xattr；信任名单为应用层过滤；未与 Syncthing 同机基准对拍。
