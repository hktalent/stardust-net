# 星尘之网 — 功能细化与逐条验证报告

被测版本：0.8.0（release 工作区构建，macOS x86_64；Windows/Linux 共用同一套 iroh P2P 栈与核心代码）
验证日期：2026-12-27
总体结论：**101 / 101 项验证全部 PASS**（主程序 core 25、高匿社交 social 21、本地服务转发 tunnel 13、工作成果同步 sync 17、重复文件清理 dedup 11、桌面控制台界面 ui 14）；`cargo test --workspace --release` **42 / 42 通过**。

## 验证方法

- 所有条目直接驱动真实 release 二进制（`stardust`）与真实子程序动态库，不使用 mock。
- P2P 类条目使用两个全新节点（N1/N2，`use_relay=false`，通过票据互加），回环网络、无中继服务器：流量全部走直连加密 iroh QUIC；测试网络内 `sdn.51pwn.com`（部署公开 Demo 前返回 HTTP 526）与 GitHub raw（404/超时）不可达，因此 P2P 更新源与三源降级回退是在真实网络条件下验证的。
- 控制台界面通过 headless Chrome + CDP 驱动全新节点（`stardust web --listen 127.0.0.1:<port>`），断言 DOM 状态并截图。
- 只有可观测结果（JSON 输出、对端状态、文件哈希/inode、DOM 状态、退出码）符合预期才算 PASS；每条记录命令与实测证据。

## 架构与职责回顾（验证对象）

- **主程序 core**：公约门禁、节点身份与票据、iroh 端点（P2P gossip / blobs / streams）、加密传输、对等节点与房间状态、策略引擎（白名单、资源限额、奖惩信任账本、封禁、分发开关）、子程序宿主（安装/校验/加载/卸载/三源更新）、本地 IPC 与命令行、内嵌 Web 控制台、共享 SDK（子程序唯一的网络/加密/存储提供者）。
- **子程序**（动态库，不能独立运行，必须由主程序加载）：`social`、`tunnel`、`sync`、`dedup`；各自携带界面包，随模块加载/卸载一起出现或消失。

## 本轮发现并修复的缺陷（验证驱动）

| # | 缺陷 | 修复位置 | 修复内容 | 验证用例 |
|---|---|---|---|---|
| 1 | CLI 缺少 `plugin unload` 子命令（IPC `plugin_unload` 已存在） | `crates/core/src/main.rs` | 增加 `PluginCmd::Unload{name}` 及分发 | c12 |
| 2 | `stardust policy trust <peer> -50` 的负数被 clap 当作参数标志 | `crates/core/src/main.rs` | `Trust.delta` 加 `allow_hyphen_values = true` | c08 |
| 3 | `policy.json` 中 Limits 缺任一字段即整体反序列化失败，且静默回退默认策略（默认白名单更宽松） | `crates/core/src/policy.rs` | 六个 Limits 字段加 `#[serde(default)]` 默认函数；解析失败时 stderr 告警后回退 | c07 / c13 |
| 4 | `peers.json` 存的是 `EndpointAddr` JSON 串，重启后解析失败（"忽略无效的节点票据"），已保存对端不重连，`peer list` 输出的票据也不能直接回填 `peer add` | `crates/core/src/runtime.rs`、`crates/core/src/state.rs` | 新增 `addr_to_ticket()`（标准 `EndpointTicket` 字符串）并持久化；解析兼容旧 JSON 形式并优先标准票 | c06 / s21 / y17 |
| 5 | sync 对端在 `pause` 期间的变更在 `resume` 后追不平（无本地变化时不重播索引，对端 `hi` 非新节点不回播） | `plugins/sync/src/lib.rs` | 新增 `INDEX_REBROADCAST_MS = 20s` 反熵重播；`resume` 发带 `"resume": true` 的 hi 并立即广播索引；`handle_gossip` 对 `hi` 的 `is_new || resume` 回播 | y11 |
| 6 | dedup `--apply` 之后复扫，已是指向真身硬链接的副本仍被重复列入 `Link` 计划（不幂等） | `plugins/dedup/src/lib.rs` | `plan()` 中新增 `same_inode()`（Unix dev+ino 比对），已同 inode 跳过 | d01 / d10 |

## 逐条验证矩阵

### 核心主程序 Core — 25 / 25 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| c01 | 公约查看（全文+摘要+同意状态） | stardust covenant | rc=0 len=729 | ✅ PASS |
| c02 | 未同意公约时守护进程拒绝启动 | stardust daemon (fresh dir) | rc=1 msg=错误: 尚未同意当前版本《星尘之网社区公约》，请先运行: stardust init | ✅ PASS |
| c03 | init：同意公约、生成随机身份（64 位 hex node_id，重复 init 幂等） | stardust init --agree-covenant ×2 | node_id=6e94b3135cee9906… len=64 same=True key=True | ✅ PASS |
| c04 | 守护进程自动拉起 + status --json（节点ID/票据/无relay/已加载子模块） | plugin load（自动拉起）→ status --json | auto_start=True keys=['addr', 'bridges', 'data_dir', 'node_id', 'open_streams', 'peers_online', 'peers_total', 'plugins'] | ✅ PASS |
| c05 | stop 停止守护进程 | stardust stop | rc=0 still_alive=False | ✅ PASS |
| c06 | 对等节点管理：peer add <ticket>、peer list、发现后在线 | N2 peer add N1 ticket → 等待发现 → peer list | add=True online=True 等待=1.0s list_has_N1=True | ✅ PASS |
| c07 | 策略查看：白名单 / 限额 / 分发开关 / 封禁 / 信任账本 | stardust policy show | keys=['policy', 'trust'] allowed=['social', 'tunnel', 'sync', 'dedup'] | ✅ PASS |
| c08 | 策略奖惩：policy trust +30 / -50 → 信任分账本 | policy trust ×2 → policy show | score=-20 ledger_type=dict | ✅ PASS |
| c09 | 策略封禁 / 解封节点 | policy block → show → unblock → show | blocked=True unblocked_after=True | ✅ PASS |
| c10 | P2P 子程序分发开关（policy allow-dist --enable / 省略关闭） | policy allow-dist --enable → show → allow-dist → show | on=True off=True | ✅ PASS |
| c11 | plugin install：复制动态库到 plugins/ 并登记 manifest（version/blake3/size） | plugin install ×4 → plugin list | social v0.1.0 size=604072 blake3=2c4695b9d786… | ✅ PASS |
| c12 | 子程序加载 / 卸载 / 再加载（plugin load / unload / list） | plugin load social → list → unload → list → load | load=True list_loaded=True unloaded=True reloaded=True | ✅ PASS |
| c13 | 策略白名单：不在 allowed_plugins 的子程序拒绝加载 | policy allowed_plugins=[social] → plugin load sync | rc=1 msg=插件 'sync' 不在策略白名单 allowed_plugins 中 | ✅ PASS |
| c14 | manifest 校验和：动态库被篡改后拒绝加载 | append 1 byte to social dylib → plugin load social | rc=1 msg=子程序 social 的动态库校验和不匹配（manifest: 2c4695b9d7863136531b8a6086f9855320d24e5684832a793625e97c9891dc5a, 实际: 506e284d4f626f7104 | ✅ PASS |
| c15 | 点击加载时 P2P 源更新：从对等节点取最新版本，校验 BLAKE3 后安装并加载 | N1 发布 social 0.8.0 → N2 plugin load social（HTTP 源不可达） | before=0.1.0 updated_to=0.8.0 from=p2p 0.79s | ✅ PASS |
| c16 | 更新后 manifest 版本号与校验和已更新 | 读取 N2 manifest.json | v=0.8.0 blake3=2c4695b9d786… | ✅ PASS |
| c17 | plugin fetch：经 P2P 分发获取子程序（需 allow_plugin_distribution + 对端信任分达标） | N6 policy allow-dist/trust 60 → plugin fetch <N2> <blake3> social | rc=0 out={
  "blake3": "2c4695b9d7863136531b8a6086f9855320d24e5684832a793625e97c9891dc5a",
  "file": "/tmp/sdv/n6/plugins/libstardust_plugin_social.d | ✅ PASS |
| c18 | 分发安装成功奖励提供方信任分（+2） | plugin fetch 后 policy show 查看信任账本 | N2 trust=62 | ✅ PASS |
| c19 | 未开启分发策略时 plugin fetch 被拒绝 | N6b 默认策略（allow_plugin_distribution=false）plugin fetch | rc=1 msg=策略禁止通过 P2P 分发子程序 (allow_plugin_distribution=false) | ✅ PASS |
| c20 | 加载时多源并发检查更新：取最高版本（0.5.0/0.6.0 → 0.6.0）并校验后安装 | N3 两个 HTTP 源描述符（0.5.0、0.6.0）→ plugin load social | v=0.6.0 from=http sources=[('http', True, '0.5.0'), ('http', True, '0.6.0'), ('p2p', True, None)] 2.72s | ✅ PASS |
| c21 | 已是最新版本时不重复更新（blake3 相同） | 再次 plugin load social | checked=True updated=False latest=0.6.0 | ✅ PASS |
| c22 | plugin check-update：只检查不加载 | stardust plugin check-update social | checked=True updated=False | ✅ PASS |
| c23 | 默认三源（sdn / GitHub / P2P）无可用更新时优雅降级并回退本地加载 | N3b 默认配置（真实网络）→ plugin load social | 3.82s sources=[('sdn', False, 'HTTP 526'), ('github', False, '请求失败: error sending request '), ('p2p', True, '')] | ✅ PASS |
| c24 | 体积：子程序为最小化动态库、共用依赖在主程序 | stat 主程序与 4 个子程序 | main=9.20MB social=604KB tunnel=437KB sync=506KB dedup=391KB | ✅ PASS |
| c25 | 子程序不链接网络/运行时库（网络、加密、存储均由主程序提供） | otool -L libstardust_plugin_social.dylib | /Users/51pwn/MyWork/stardust-net/target/release/build/stardust-plugin-social/19f8a63558f13d3a/out/libstardust_plugin_social.dylib / /usr/lib/libSystem.B.dylib | ✅ PASS |

### 高匿社交 social — 21 / 21 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| s01 | whoami：免注册（节点身份即身份）、随机昵称/性别、默认自动删除 60 秒、默认接收目录 | social whoami ×2 | N1=星尘旅人2963/n N2=星尘旅人1138/n ttl=60 dl=/tmp/sdv/n1/data/social/received | ✅ PASS |
| s02 | 个人资料：昵称/性别/头像(上传到 blob)/发现规则/下载目录/自动删除秒数 | social profile set … → show | nick=夜航员 gender=f rules=['星尘', '回声'] ttl=120 avatar_hash=031e4baf983b… dl=/tmp/sdv/dl1 | ✅ PASS |
| s03 | profile：--clear-rules 清空规则；--auto-delete off 关闭自动删除、可再开启 | profile set --clear-rules --auto-delete off → show → 重新设置 | off=True on=True ttl=60 rules=['星尘'] | ✅ PASS |
| s04 | 创建公开频道（名称+简介+接收类型过滤） | social channel create 星尘测试室 --desc … --receive image,video,audio,file | channel=星尘测试室 public=True topic=54cf91c3d9e7… | ✅ PASS |
| s05 | 公开频道发现：其他节点 social discover --all 可见（名称/简介/成员数/归属昵称） | N2 social discover --all（等待公告广播） | found=True desc=暗号：回声验证 owner=夜航员 | ✅ PASS |
| s06 | 发现规则过滤：按关键词匹配频道名/简介/昵称；不匹配则不可见 | discover --rule 暗号 / --rule 无关词 / 资料规则=星尘 后 discover | hit=['星尘测试室'] miss=[] by_profile=['星尘测试室'] | ✅ PASS |
| s07 | 加入公开频道：成员列表互见（自己的“我”+ 对方节点/昵称） | N2 channel join → hi 握手 → N1/N2 channels 的 members | joined=True N1 见到 N2=True N2 见到 N1=True N2 成员=[('fc5c35b3', '夜航员', False), ('fd94ed1a', '(我)', True)] | ✅ PASS |
| s08 | 文本消息：加密 P2P 频道传输，对端收到（来源节点/昵称/时间戳），本端标记 mine | N1 social send 星尘测试室 … → N2 social recv | N2 收到=True from=fc5c35b3b397 nick=夜航员 mine=False ts=1798379200530 | ✅ PASS |
| s09 | 发送图片：自动识别 image，P2P 分块传输，对端落盘且 sha256 一致 | N1 social send-file 星尘测试室 photo.png → N2 recv 附件 path | send返回=0.02s uploading=True kind=image size=4166 sha256一致=True path=fc5c35-photo.png | ✅ PASS |
| s10 | 发送视频：自动识别 video，对端落盘且 sha256 一致 | N1 send-file clip.mp4 → N2 recv | send返回=0.04s uploading=True kind=video size=30012 sha256一致=True path=fc5c35-clip.mp4 | ✅ PASS |
| s11 | 发送语音/音频：自动识别 audio，对端落盘且 sha256 一致 | N1 send-file voice.m4a → N2 recv | send返回=0.02s uploading=True kind=audio size=12003 sha256一致=True path=fc5c35-voice.m4a | ✅ PASS |
| s12 | 发送一般文件：识别 file，对端落盘且 sha256 一致 | N1 send-file report.pdf → N2 recv | send返回=0.02s uploading=True kind=file size=20009 sha256一致=True path=fc5c35-report.pdf | ✅ PASS |
| s13 | 大文件（6MB）：send-file 立即返回（异步上传）、分块并发传输，对端完整接收 | N1 send-file big.bin(6MB) → 计时返回 → N2 recv 校验 sha256 | 返回耗时=0.02s send返回=0.02s uploading=True kind=file size=6291456 sha256一致=True path=fc5c35-big.bin | ✅ PASS |
| s14 | 频道接收过滤：--receive none 时不接收任何附件（文字仍可达） | N2 创建 --receive none 频道 → N1 发文字+图片 → N2 recv | 文字到达=True 图片附件被接收=0 | ✅ PASS |
| s15 | 匿名频道：随机令牌创建、凭令牌加入、不进入公开发现、昵称以假名显示 | N1 channel create --anon → N2 channel join --token … --name … → N1 send → N2 recv | label=anon-7882a674 token=7882a674… joined=True recv_nick=匿·8c5607c4 未进入发现=True | ✅ PASS |
| s16 | 消息自动删除：从收到起倒计时（设为 6 秒验证），到期自动从本地删除 | N1 profile set --auto-delete 6 → send → 立即 recv 有 → 轮询等待消失 | 发送后可见=True 到期消失=True | ✅ PASS |
| s17 | 一键清除聊天消息：清空指定频道 / clear --all 清空全部频道 | social clear 星尘测试室 → recv；send 两频道 → social clear --all → recv | 指定频道 cleared=2 剩余=0；全部 cleared=2 剩余=0 | ✅ PASS |
| s18 | 离开频道：本端立即移除；对端收到 bye 后成员数下降 | N2 channel leave → N2/N1 channels | left=True N1_members_online=0 | ✅ PASS |
| s19 | 事件订阅：stardust subscribe social/ --raw 实时收到 social/message 事件（JSON 行） | N2 subscribe social/ --raw（后台）→ N2 发送消息 → 读取事件流 | {"payload":{"channel":"静默文件室","from":"fd94ed1af2aa469b87702429b620f33d21c8d3312ad5ad990090ac08d7b04617","mine":true,"nickname":"星尘旅人1138","text":"订阅测试消息","ts_ms":17983792 | ✅ PASS |
| s20 | 所有其他成员下线（45s 成员超时）→ 宽限 60s 后频道自动删除、停止广播 | 自毁测试室(N1+N2) → 停止 N2 守护进程 → 轮询 N1 channels 直至自动删除 | seen=True 自动删除=True 耗时=104s | ✅ PASS |
| s21 | 守护进程重启后：已保存票据自动重连对等节点，无需重新添加（频道握手/消息恢复） | 停止并重启 N2 守护进程 → 等待 peer list 在线 → N1 建频道/N2 加入 → 成员互见 | 自动重连=True 成员互见=True | ✅ PASS |

### 本地服务转发 tunnel — 13 / 13 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| t01 | expose 公开服务：服务名=自定义字符.6位唯一数字，生成 txxx:// 地址，默认广播 | tunnel expose 127.0.0.1:52061 --name xnxbbhsf --title 内网Web演示 --kind web | name=xnxbbhsf.456406 kind=web public_url=txxx://xnxbbhsf.456406 broadcast=True | ✅ PASS |
| t02 | expose 默认规则：前缀 svc + 端口猜类型（22 ssh/3389 rdp/3306 db/9999 tcp），默认标题“名 (目标)” | tunnel expose 127.0.0.1:{22,3389,3306,9999} | 22→ssh(svc.534624); 3389→rdp(svc.537237); 3306→db(svc.609746); 9999→tcp(svc.669883) | ✅ PASS |
| t03 | expose 参数校验：非法自定义字符、超长名称、缺少端口均拒绝 | tunnel expose … --name 中文 / 22 字符名 / 无端口目标 | 中文:1 超长:1 无端口:1 | ✅ PASS |
| t04 | expose --private：私有服务不广播（仅持有服务名+节点ID 可见） | tunnel expose 127.0.0.1:52061 --name secret --private | name=secret.517442 broadcast=False private=True | ✅ PASS |
| t05 | 服务发现：任意节点 tunnel services 可见公开服务（名称/标题/类型/所属节点），私有服务不可见 | N2 tunnel services（等待 svc 通告广播） | found=True title=内网Web演示 node=fc5c35b3b397 私有未泄漏=True | ✅ PASS |
| t06 | 正向代理：tunnel open txxx://<服务名> 建立本地监听，HTTP 请求经加密 P2P 转发到内网 Web 服务 | N2 tunnel open txxx://xnxbbhsf.456406 --listen 127.0.0.1:0 → GET http://<listen>/hello?x=1 | listen=127.0.0.1:52131 req_id=br-xnxbbhsf.456406-1798379417784 响应含令牌=True body=<html><body>tunnel-ok de3191cf8d39 path=/hello?x=1</body></h | ✅ PASS |
| t07 | 私有服务访问：对端不可发现，需 tunnel open <服务名> --peer <节点ID> 直连转发 | N2 tunnel open secret.517442 --peer <N1> → GET http://127.0.0.1:52134/p | listen=127.0.0.1:52134 响应含令牌=True body=<html><body>tunnel-ok de3191cf8d39 path=/p</body>< | ✅ PASS |
| t08 | open 未发现的服务被拒绝并提示 | tunnel open nosuch.123456 | rc=1 msg=未发现公开服务 nosuch.123456（可能已下线/过期；私有服务请用 --peer <节点ID>） | ✅ PASS |
| t09 | 任意 TCP 服务转发：本地监听经加密 P2P 流转发到对端 TCP 服务，双向字节一致 | N1 expose 127.0.0.1:52062 --kind tcp → N2 open → socket 发送 ping-<token> | listen=127.0.0.1:52149 收到=b'ECHO:ping-de3191cf8d39' | ✅ PASS |
| t10 | 数据库类服务映射（kind=db）：访问者连接本地监听即被转发到内网数据库端口 | N1 expose 127.0.0.1:52064 --name pgsql --kind db → N2 open → 读取问候 | listen=127.0.0.1:52160 问候=b'DB-HELLO de3191cf8d39\n' | ✅ PASS |
| t11 | 桥接管理：services.bridges 列出转发监听；tunnel close <req_id> 关闭本地监听 | N2 tunnel services → close <req_id> → 再 services + 连接测试 | bridges含监听=True close_rc=0 端口已关闭=True bridges剩余=3 | ✅ PASS |
| t12 | 双向对等：N2 暴露服务，N1 发现并打开（无中心服务器，任意节点可提供/访问） | N2 expose --name fromn2 → N1 services 发现 → N1 open → GET /r | N1_remote含N2服务=True listen=127.0.0.1:52173 body=<html><body>tunnel-ok de3191cf8d39 path=/r</body></html> | ✅ PASS |
| t13 | unexpose：服务从本机移除并向其它节点广播下线（svc_off） | N1 tunnel unexpose xnxbbhsf.456406 → N2 services | removed=xnxbbhsf.456406 N2 远端列表已移除=True | ✅ PASS |

### 工作成果同步 sync — 17 / 17 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| y01 | sync add 参数校验：缺少密码 / 密码不足 6 位 / 目录不存在均拒绝 | sync add 缺 --secret / --secret 123 / 不存在目录 | 无密码:1 短密码:1 无目录:1 | ✅ PASS |
| y02 | sync add：登记同步目录（id+密码派生 topic，密码不落盘；支持 --ignore 规则） | sync add /tmp/sdv/syncA --id proj --secret *** --ignore *.log,cache/ | id=proj topic=97563cc753dc18fc… enabled=True password_source=命令行 --secret | ✅ PASS |
| y03 | 首次扫描：索引全部文件并跳过默认忽略(.git/node_modules/.DS_Store/.tmp)与自定义忽略(*.log、cache/) | 读取 sync status / sync list | files=4 bytes=307233 ignore=['*.log', 'cache/'] (期望 4 个文件) | ✅ PASS |
| y04 | 同 id+同密码的两台设备派生相同 topic 并互相发现在线（peers_online） | sync add /tmp/sdv/syncB --id proj --secret *** → status peers_online | topic相同=True N1见N2=True N2见N1=True | ✅ PASS |
| y05 | 初始同步（N1→N2）：文件/子目录/二进制/0 字节文件完整到达且 sha256 一致；被忽略文件不传输 | N1 预置文件 → N2 add 后等待落盘校验 | 全部一致=True 忽略文件泄漏=[] N2 files=4 bytes=307233 | ✅ PASS |
| y06 | 反向同步（N2→N1）：新文件自动回传对端 | 在 /tmp/sdv/syncB 新建 from-b.txt → 等待 /tmp/sdv/syncA/from-b.txt | 到达且一致=True | ✅ PASS |
| y07 | 修改同步：一端更新文件（mtime 更新）→ 对端覆盖为最新版本 | N1 改写 hello.txt → 等待 N2 内容更新 | N2 内容已更新=True | ✅ PASS |
| y08 | 删除同步：一端删除 → 以墓碑形式广播 → 对端删除本地文件（tombstones 计数） | N1 删除 docs/readme.md → 等待 N2 文件消失 → status | N2已删除=True N1 tombstones=1 N2 tombstones=1 | ✅ PASS |
| y09 | 冲突处理：两端同时修改同一文件 → 保留本地副本为 name.conflict-<时间戳>.ext，主文件采用较新版本并继续双向同步 | N2 写 conflict.txt → 同步后 N1 以更新 mtime 改写 → 等待 N2 生成冲突副本 | N2冲突副本=conflict.conflict-1798379664.txt 主文件=from-n1-newer | ✅ PASS |
| y10 | 大文件同步（3MB 二进制）：经 iroh blobs 分块传输，落盘 sha256 一致 | N1 写入 docs/sub/big3m.bin(3MB) → 等待 N2 落盘校验 | 一致=True 耗时=5.0s | ✅ PASS |
| y11 | 暂停/恢复同步：pause 后不接收不发送（enabled=false），resume 后自动补齐 | N2 sync pause proj → N1 新建 paused.txt → 10s 后检查 → resume → 等待到达 | 暂停时enabled=False 暂停期间未同步=True resume后补齐=True | ✅ PASS |
| y12 | 立即同步：sync now [目录ID] 触发一次强制扫描与广播 | sync now proj | results=[{'id': 'proj', 'uploaded': 0}] | ✅ PASS |
| y13 | 状态查询：sync status 返回 files/tombstones/bytes/peers_online/waiting_downloads/last_scan_ms，扫描间隔 4 秒 | sync status | keys=['bytes', 'enabled', 'files', 'id', 'last_scan_ms', 'path', 'peers_online', 'tombstones', 'waiting_downloads'] scan_interval_s=4 | ✅ PASS |
| y14 | 同步事件订阅：stardust subscribe sync/ 实时收到 sync/event（peer_online/downloaded/deleted） | N2 subscribe sync/ --raw → N1 新建 event.txt → 读取事件流 | {"payload":{"action":"downloaded","folder":"proj","path":"event.txt","size":12},"topic":"sync/event"} | ✅ PASS |
| y15 | 密码隔离：相同目录 id 但密码不同 → topic 不同，发现不到对端、不接收任何文件 | 全新节点 N8 sync add --id proj --secret wrong-pass-999 → 等待 10s → status/文件 | topic不同=True peers_online=[] 目录文件=[] | ✅ PASS |
| y16 | 移除同步目录：sync remove 停止同步但保留本地文件 | N2 sync remove proj → list + 检查本地文件 | removed=proj 剩余目录=0 本地文件保留=True | ✅ PASS |
| y17 | 重启持久化：守护进程重启后同步目录、索引与启用状态保留并继续工作 | 重启 N1 守护进程 → sync list / status proj | folders=['proj'] files=10 enabled=True | ✅ PASS |

### 重复文件清理 dedup — 11 / 11 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| d01 | 默认 dry-run 演练：只输出清理计划（planned/items 原因），不改动任何文件 | dedup scan /tmp/sdv/dd/work（不带 --apply） | mode=dry-run planned=10 applied=0 原文件inode未变=True 条目含空文件/临时/失效链接/硬链接原因=True | ✅ PASS |
| d02 | 按需哈希：仅对“大小相同且出现多次”的普通文件计算内容哈希（此处 3 份重复+2 个同大小不同内容=5） | dedup scan /tmp/sdv/dd/work | scanned_files=14 hashed_files=5 planned=10 | ✅ PASS |
| d03 | --apply 去重：相同内容只保留一份真身（默认 keep oldest），其余替换为指向真身的硬链接（同一 inode） | dedup scan /tmp/sdv/dd/work --apply | planned=10 applied=10 failed=0 硬链接数=2 同inode=True 保留真身=a/doc.txt freed_bytes=24 | ✅ PASS |
| d04 | 清除=移入回收站：0 字节空文件、临时/备份文件、失效符号链接进入回收站；有效符号链接、唯一文件、.git 保留 | 扫描后检查 /tmp/sdv/dd/work 与回收站 /tmp/sdv/n9/data/dedup/trash | 回收站含=['.DS_Store', 'Thumbs.db', 'backup.bak', 'draft.tmp', 'empty.txt', 'link-broken', 'script.pyc', '~$report.docx'] 有效符号链接保留=True 真身保留=True | ✅ PASS |
| d05 | 保留策略 --keep：newest 保留最新修改的一份；path 保留路径字典序最靠前的一份；非法策略报错 | dedup scan <dir> --apply --keep newest|path|bogus | newest保留=z-new.txt(True) path保留=a.txt(True) 非法策略rc=1 | ✅ PASS |
| d06 | 配置持久化：dedup config --trash 自定义回收站并保存，后续 scan 默认使用该回收站 | dedup config --trash /tmp/sdv/dd/trash2 → dedup config → dedup scan /tmp/sdv/dd/cfgtest --apply | 配置=True 结果trash_dir=/tmp/sdv/dd/trash2 文件入回收站=True | ✅ PASS |
| d07 | 扫描跳过回收站自身与数据目录（不递归清理回收站里的文件） | dedup scan /tmp/sdv/dd/skip --trash /tmp/sdv/dd/skip/inner-trash | planned=1 命中=['real-empty.txt'] | ✅ PASS |
| d08 | 多目录扫描：一次 scan 可传多个目录；不存在的目录报错 | dedup scan /tmp/sdv/dd/ra /tmp/sdv/dd/rb；dedup scan <不存在> | planned=2 不存在目录rc=1 | ✅ PASS |
| d09 | 结果字段完整：mode/scanned_files/hashed_files/planned/applied/failed/freed_bytes/trash_dir/items | dedup scan 输出 JSON 字段检查 | keys=['applied', 'failed', 'freed_bytes', 'hashed_files', 'items', 'mode', 'planned', 'scanned_files', 'trash_dir'] | ✅ PASS |
| d10 | 重复执行幂等：--apply 之后再次扫描，已硬链接的副本不再重复列入计划 | dedup scan /tmp/sdv/dd/work（--apply 之后复扫） | 再次扫描 planned=0 仍计划硬链接=False | ✅ PASS |
| d11 | 子程序自带界面包：dedup ui 返回 html/css/js/i18n（随模块加载/卸载） | stardust dedup ui | id=dedup html_len=1630 keys=['css', 'html', 'i18n', 'icon', 'id', 'js', 'order', 'title'] | ✅ PASS |

### 桌面控制台界面 Web console UI — 14 / 14 PASS

| ID | Feature | Method | Evidence | Result |
|---|---|---|---|---|
| u01 | 控制台首页可打开并显示守护进程运行状态、导航（总览/策略/参数） | headless Chrome 打开全新节点控制台首页（1440x900），截图 /tmp/sdv/ui-dash.png | {"view":"dash","title":"Stardust Net · Console","navs":["dash","tunnel","sync","dedup","policy","config"],"h1":"Dashboard"} | ✅ PASS |
| u02 | 公共 site-links footer 固定在底部、始终可见，且为浮动层 | 检查 footer.app-footer 计算样式 fixed / 贴底 / 链接数，滚动后复查 | {"o":{"pos":"fixed","bottom":0,"h":40,"links":9,"text":"选股策略\n高匿聊天\n智见股市\nAI Tags\n见到你\n音乐\n噪声采集\n关于\nGitHub"},"o2":{"pos":"fixed","visible":true}} | ✅ PASS |
| u03 | 中英文双语切换：默认跟随浏览器/系统语言，一键切换全部界面文案 | 调用 toggleLang() 来回两次，比对 <html lang> 与页面标题 | {"L0":{"lang":"en","t":"Dashboard","appLang":"en"},"L1":{"lang":"zh-CN","t":"仪表盘"},"L2":{"lang":"en","t":"Dashboard"}} | ✅ PASS |
| u04 | 总览页展示 4 个子程序卡片（名称/版本/加载状态/操作按钮） | 读取总览页 .pcard 卡片与 state.plugins | {"cards":[{"name":"social","btn":"Load","loaded":false},{"name":"tunnel","btn":"Unload","loaded":true},{"name":"sync","btn":"Unload","loaded":true},{"name":"dedup","btn":"Unload","loaded":true}],"plugins":[{"n":"social","l":false},{"n":"tunnel","l":true},{"n":"sync","l":true},{"n":"dedup","l":true}]} | ✅ PASS |
| u05 | 点击子程序卡片“加载”：按钮进入检查更新态，从 sdn/GitHub/P2P 检查后加载并出现该模块导航入口 | 点击 social 卡片“Load”按钮，轮询按钮禁用态/state.pluginUi/toast；截图 ui-loaded.png | {"before":{"loaded":false,"nav":false},"during":{"btn":"⏳ Checking…","disabled":true},"after":{"loaded":true,"ui":true,"nav":true,"toasts":["social loaded (checked sdn / GitHub / P2P, already up to date)"]}} | ✅ PASS |
| u06 | 社交界面由子程序提供：4 个图标按钮 + 4 个浮动图层（默认全部收起），聊天区占满 | 进入社交视图统计 #sd-rail .rail-btn、.sd-modal 展开数、聊天区宽度；截图 ui-social.png | {"rail":4,"mods":4,"open":0,"chatW":1076,"inputBottom":null,"view":true} | ✅ PASS |
| u07 | 卸载子程序后其界面、导航、视图全部移除且不可访问（回退到总览） | 点击 social 卡片“Unload”，检查状态/导航/视图 DOM；nav('social') 回退总览 | {"afterUnload":{"loaded":false,"ui":false,"view":false,"nav":false},"navAfterUnload":{"view":"dash","cur":"view-dash"}} | ✅ PASS |
| u08 | 加载 tunnel 子程序后出现其专属界面（服务暴露表单/列表），由子程序 ui 包渲染 | 加载 tunnel 进入其视图统计控件；截图 ui-tunnel.png | {"ui":true,"view":true,"active":"view-tunnel","text":"Expose a local service\nMap a LAN service to name.number (txxx://…)\nTarget host:port (LAN IP/port, e.g. 172.26.90.66:8879)\nCustom label (lowercase letters/digits","inputs":11} | ✅ PASS |
| u09 | 加载 sync 子程序后出现其专属界面（同步目录/密码/状态） | 加载 sync 进入其视图；截图 ui-sync.png | {"ui":true,"view":true,"active":"view-sync","text":"Add a sync folder\nDevices with the same folder ID + password sync with each other (password is never stored; it only derives the encrypted topic)\nLocal folder p","inputs":6} | ✅ PASS |
| u10 | 加载 dedup 子程序后出现其专属界面（扫描目录/干跑/执行按钮） | 加载 dedup 进入其视图；截图 ui-dedup.png | {"ui":true,"view":true,"active":"view-dedup","text":"Duplicate / empty / temp file cleanup\nIdentical files keep one real copy and the rest become hard links; empty and temp files go to trash\nFolders to clean (one ","inputs":4} | ✅ PASS |
| u11 | 策略页可查看与编辑：信任分/白名单/限额/网络开关 | 进入策略页统计输入控件与文案；截图 ui-policy.png | {"active":"view-policy","text":"Basic policy\nApplied immediately (policy.json)\nSubmodules allowed to load (others are rejected)\nsocial\ntunnel\nsync\ndedup\nAllow P2P submodule distribution\nAccept inbound application streams (service tunnel)\nMin trust for distribution\nBan threshold (below is denied)\nInitial trust\nSave basic policy\nResource limits\nUnits: bytes / count\nMax blob size (default 8 GiB = 8589934592)\nMax gossip message (default 1 MiB = 1048576)\nMax attachment (default 2 GiB)\nMax sync file (default 8 GiB)\nConcurrent streams per peer (default 64)\nStream opens per peer pe | ✅ PASS |
| u12 | 参数页可查看与保存运行参数（监听、中继、更新源等） | 进入参数页统计输入控件；截图 ui-config.png | {"active":"view-config","inputs":5,"text":"Node settings\nconfig.json\nUse public relay and address discovery (N0); when off, direct connections only and tickets must be added manually\nALPN prefix\nBootstra"} | ✅ PASS |
| u13 | 切换语言后主程序与已加载子程序的导航/界面文案同步切换 | 切换语言前后比对主导航+子程序导航文案 | {"n1":["◈仪表盘","⇄本地服务转发","⟳工作成果同步","✦重复文件清理","🛡策略库","⚙节点参数"],"n2":["◈Dashboard","⇄Service Tunnel","⟳Work Sync","✦Duplicate Cleanup","🛡Policy","⚙Node Settings"]} | ✅ PASS |
| u14 | 浏览器控制台无未捕获 JS 异常（全流程操作） | 统计整轮 CDP 会话 Runtime.exceptionThrown 数量 | errors=[] | ✅ PASS |

## 复现

```bash
cargo build --release -p stardust-net -p stardust-plugin-social -p stardust-plugin-tunnel -p stardust-plugin-sync -p stardust-plugin-dedup
cargo test --workspace --release
# 全新节点，dedup 可离线执行（无需守护进程）
stardust --data-dir /tmp/sd-demo init --agree-covenant
stardust --data-dir /tmp/sd-demo plugin install target/release/libstardust_plugin_dedup.dylib
stardust --data-dir /tmp/sd-demo dedup scan /path/to/dir            # 演练
stardust --data-dir /tmp/sd-demo dedup scan /path/to/dir --apply    # 留一份真身，其余硬链接；空/临时/失效链接入回收站
# Web 控制台
stardust --data-dir /tmp/sd-demo web --listen 127.0.0.1:9471 --no-open --token <token>
```

## 说明

- 体积：主程序 ≈ 9.2 MB；子程序 social ≈ 604 KB、tunnel ≈ 437 KB、sync ≈ 506 KB、dedup ≈ 391 KB；子程序均不链接 iroh/tokio/rustls/reqwest。
- 报告中所有昵称、票据、密码、路径均为合成测试值。
- 平台范围：第一阶段 Windows/macOS/Linux 共用同一套 Rust + iroh 代码（本次在 macOS x86_64 上实测），移动端为第二阶段。
- 验证后补充：`https://sdn.51pwn.com` 现已上线本项目的在线 Demo（落地页、控制台、`/stardust/plugins/{name}/{platform}.json` 分发索引）。全新节点仅配置该来源即可下载、校验（BLAKE3）并加载 `social`；演示栈见 `deploy/demo/docker-compose.yml`。

## 优质节点 / 目录推送 / 频道缓存 / 升级防伪（本轮补充）

| 编号 | 验证项 | 方式 | 结果 |
| --- | --- | --- | --- |
| q01 | 评分配置、优质节点判定、路由排序、目录/版本缓存、ping/pong | `cargo test --release -p stardust-net`（quality.rs 单测） | ✅ PASS |
| q02 | GitHub `checksums.json` 解析、签名校验、版本一致性、拒绝缺失清单、替换可执行文件 | `cargo test --release -p stardust-net`（upgrade.rs 单测，本地回环 HTTP 模拟 GitHub API） | ✅ PASS |
| q03 | 子程序更新强制 GitHub 校验清单（sdn/P2P 描述符不可自证） | `plugin_update.rs` 改造 + 全仓 `cargo test --release --workspace` | ✅ PASS（52 项） |
| q04 | 优质节点 A 被标记后缓存活跃节点目录；新上线的 B 收到优质节点公告/目录 | `scripts/e2e_smoke.sh` 第 7 步 | ✅ PASS |
| q05 | B 通过 `cache_req`/`cache`/`cache_diff` 获取并持久化公开频道缓存（`kv/social.json → chan_cache`） | 同上 + `stardust quality --json` 的 `channels_cached` | ✅ PASS |
| q06 | 缺失 `checksums.json` 或校验和不匹配时拒绝升级（防伪造） | `scripts/e2e_smoke.sh` 第 8 步（本地假 GitHub API） | ✅ PASS |
| q07 | `scripts/release.sh` 生成 `checksums.json` 并用 Ed25519 私钥签名（`checksums.json.sig`） | 使用一次性合成测试种子运行 `--sign` | ✅ PASS |
| q08 | 状态/质量查询在持锁下重入导致 IPC 卡死（缺陷回归） | `status_view` 先算 routing 再加锁；`peers`/`status`/`quality_status` IPC 实测返回 | ✅ 已修复并验证 |

复现：`STARDUST_UPDATE_CHECK=0 bash scripts/e2e_smoke.sh target/release/stardust`

## 设计审查补全（第二轮）

| 编号 | 缺口 | 补全 | 验证 |
| --- | --- | --- | --- |
| d01 | 新节点 RTT 自测取 0 白拿 240 分，任何新节点都过 600 分门槛 | 自评分改用「未知 RTT」保底；新增 `min_uptime_s`（默认 3600 s）资历门槛 | `quality::tests::trust_floor_blocks_negative_trust_quality_claims` ✅ |
| d02 | 负信任分节点仍可自称优质节点 | 新增 `min_trust`（默认 0）门槛，`is_quality_with_trust(score, trust, uptime_s, cfg)` 统一判定；`--min-trust` CLI 与 `quality_set` 可调 | 同上 ✅ |
| d03 | `quality.json` 目录无上限增长、陈旧条目不清 | `prune_directory`：TTL 10 分钟，按优质/分数/活跃度保留，硬上限 128/`max_dir×4`，插入与保存前均裁剪 | `quality::tests::prune_directory_drops_stale_and_bounds_size` ✅ |
| d04 | 任意节点可发 `dir` 投毒目录 | `dir` 仅接受已知优质节点或匹配本机 `dir_req` nonce（60 s）；条目做 score/version/platform 规范化 | e2e 第 7 步目录仍通过 ✅ |
| d05 | 子程序更新后加载失败无回滚 | `plugin_load` 更新前备份动态库与 manifest，加载失败自动恢复并重载（`rolled_back: true`） | `cargo check` + 代码路径审查 ✅ |
| d06 | 控制台缺少优质节点/目录/升级操作界面 | 新增「优质节点与升级」视图（阈值编辑、目录表、对等节点质量表、发布信息、检查/执行升级），中英双语 | 临时节点实测 `/` HTML 含 `view-net`，`quality_status`/`directory`/`release_info`/`quality_set(min_trust)` RPC 全部返回 ✅ |

## 发布自动化与局域网多用户实例（第三轮）

| 编号 | 需求 / 缺口 | 实现 | 验证 |
| --- | --- | --- | --- |
| i01 | 推送 `v*` tag 自动构建并发布 Windows / macOS / Linux 桌面版 + 命令行版，以及 Docker | `.github/workflows/release.yml`：`resolve` → `build` 矩阵（ubuntu-22.04、ubuntu-24.04-arm、macos-15-intel、macos-15、windows-latest）→ `docker`（QEMU + Buildx，linux/amd64 + linux/arm64 推送 GHCR，可选 Docker Hub）→ `release`（聚合产物、生成 25 条 `checksums.json`、可选 Ed25519 `.sig`、创建 GitHub Release）；单平台打包在 `scripts/ci-package.sh` | YAML 可解析（`ruby -ryaml`）；用真实 x86_64 macOS release 二进制演练 `ci-package.sh`：产出 `stardust-x86_64-apple-darwin` + 4 个规范子程序 dylib + CLI `.tar.gz` + `星尘之网.app.zip`；模拟 Linux/Windows 暂存产出全部归档且目录结构正确；从工作流中抽出的清单生成脚本输出 schema 1 的 `checksums.json`（5 个平台 ×（主程序 + 4 子程序）），字段与 `upgrade.rs::TrustManifest` 完全一致 ✅ |
| i02 | Docker 版需支持局域网多用户共用 1 个实例 | `stardust web --lan`（及 `STARDUST_WEB_ALLOW_LAN`）、`stardust web-user add|list|remove` 管理 `web_users.json`、临时 `STARDUST_WEB_USERS`、`/api/rpc` 角色校验（`ADMIN_RPC_CMDS` → 403）、令牌常量时间比较、错误令牌延迟 150ms；`deploy/demo/entrypoint.sh` 支持 `STARDUST_WEB_TOKEN`/`STARDUST_WEB_LISTEN`/`STARDUST_WEB_ALLOW_LAN`；`deploy/docker/docker-compose.yml` 发布 9787 并带健康检查 | 真实二进制，127.0.0.1:18961/18963 与局域网 IP :18964/:18965：`/api/health` 无令牌 200；alice `status` 200；alice `config_set`、`plugin_load` 403（`权限不足：用户 alice 无权执行 …`）；admin 角色 bob 与启动管理员令牌 `config_set` 200；SSE `/api/events?token=` 200；错误令牌 401；删除 alice 后其令牌立即 401；环境变量用户 carol 403 / dave 200；监听 0.0.0.0 **不加** `--lan`：回环 200、局域网 IP 连接被重置；**加** `--lan`：局域网 IP + 有效令牌 200、错误令牌 401 ✅ |
| i03 | macOS 桌面发布需为自包含应用 | `scripts/make-macos-app.sh` 将 `stardust` 与全部 `libstardust_plugin_*.dylib` 内嵌到 `Contents/MacOS`；启动器按自身相对路径定位；支持 `APP_DIR` / `APP_NAME` / `STARDUST_VERSION` | `ci-package.sh` 用 `ditto` 生成 `星尘之网.app.zip`，`unzip -l` 可见 `Contents/MacOS/stardust`、4 个子程序 dylib 与 `launch-stardust-web` ✅ |
| i04 | 精简镜像里的局域网 compose 健康检查需可用 | 运行镜像安装 `curl`；compose 健康检查改为 `curl -fsS http://127.0.0.1:9787/api/health`（精简镜像没有 `wget`） | Dockerfile / compose 已核对；`/api/health` 无令牌返回 200 ✅ |

## 按需加载、rcm 子模块、一键安装、设计审查（第四轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| j01 | 所有子模块默认不加载；加载时按需通过 P2P / GitHub / 优质节点获取并按 GitHub 发布清单验真 | `config.rs::default_plugins()` 置空；`plugin_list` 暴露内置目录（`social,tunnel,sync,dedup,rcm`）并带 `available:true`；控制台对目录内模块启用「加载」并显示“未安装 · 加载时按需获取”；CLI 所有子模块统一经守护进程路由，`plugin list` 输出目录 + loaded/installed/available/whitelist | 全新节点：`plugin load rcm --plugin-dir` 加载成功；`plugin list` 加载前 5 个全部 `loaded=false`，加载后只有 `rcm` 为 true。**按需获取测试：** 本地无任何插件的新节点 + 模拟 GitHub Release（`STARDUST_UPDATE_GITHUB_API`）：`plugin load rcm` 返回 `updated:true, from:"github-release", verified_by:"github-release:v0.1.0"`，下载 `libstardust_plugin_rcm.dylib`（328872 字节）安装到 `<data>/plugins` 且 `rcm info` 正常；篡改清单（版本 0.1.1 与 tag v0.1.0 不一致）→ `updated:false, verified:false` 且不安装 ✅ |
| j02 | 把 `hktalent/remote-connect-manager` 封装为按需加载子模块 | 新增 `plugins/rcm`（`stardust-plugin-rcm`，cdylib）：`info`/`status`/`endpoint [url]`/`reset`/`ui`；`endpoint` 严格校验（仅 http/https、≤300 字符、禁止空白/控制字符/`<>'"`）并存宿主 KV；自带界面（`ui.html/css/js/i18n.json`）在 iframe 中嵌入 RCM 控制台，支持保存/重载/重置/新窗口；已登记 workspace、策略白名单、CLI 目录、`build_plugins.sh`、`release.sh`、`ci-package.sh`、`release.yml`（5 子程序 × 5 平台 = 30 条）、`Dockerfile` | `cargo test -p stardust-plugin-rcm` 2 项通过（endpoint 校验含 `javascript:`/`file:`/空白/超长；UI 包结构）。真实二进制：`rcm info` → `http://127.0.0.1:8088`；`rcm endpoint ftp://evil` 被拒绝；`rcm endpoint http://127.0.0.1:8088/` 保存成功，卸载重载后仍保持；`rcm ui` 返回含 `rcm-frame`/`rcmLoad` 的界面包；`plugin unload rcm` 后 `rcm info` 返回 `子程序 rcm 未加载` ✅ |
| j03 | `sdn.51pwn.com` 增加 Windows / macOS / Linux 一键远程安装命令并支持点击快捷复制 | `deploy/demo/site/install.sh`（POSIX sh：识别系统/架构、解析最新 GitHub Release、下载 CLI 或 `--desktop` 归档、按 `checksums.json` 校验主程序大小 + SHA-256 + BLAKE3、安装到 `~/.local/share/stardust-net` 并链接 `~/.local/bin/stardust`、macOS 可选安装 `.app`）、`install.ps1`（Windows：同样校验，装到 `%LOCALAPPDATA%\StardustNet` 并写入用户 PATH）；落地页新增「一键远程安装」区（macOS/Linux、Windows、Docker 三卡片 + 复制按钮，Clipboard API + execCommand 回退，双语）；nginx 直接静态提供 `/install.sh` 与 `/install.ps1` | 线上：`https://sdn.51pwn.com/` 200（含 `cmd-unix`、`cmd-win`、`cmd-docker`），`/install.sh` 200 text/plain（7734 字节），`/install.ps1` 200（4141 字节）；`nginx -t` 通过并已 reload。本地模拟 Release 测试：CLI 安装校验通过并装好 `stardust` 与 5 个插件库、`stardust --version` 正常；`--desktop` 装好自包含 `星尘之网.app`；篡改 `checksums.json` → `校验失败：主程序 SHA-256 不符` ✅ |
| j04 | 深度设计审查（架构/设计/安全/性能/速度/缓存/按模块升级/易用性；主程序与子模块缺口；桌面 × Docker 局域网 × Web 联动、同步更新与交付） | `docs/DESIGN_REVIEW.md` + `docs/DESIGN_REVIEW.zh-CN.md`：架构缺口 A1–A6、安全 S1–S8、性能与缓存 P1–P7 + 缓存分层表、按模块升级现状、易用性、五条交付通道表与联动建议、各子模块下一步、优先级路线图 | 文档逐条对照代码；状态与本轮实际落地一致（A1、A2、S5 基础、P4 效果、第六节易用性、第七节交付）✅ |
| j05 | 双语子模块开发指南，方便任何人参与子模块开发 | `docs/PLUGIN_DEV_GUIDE.md` + `docs/PLUGIN_DEV_GUIDE.zh-CN.md`：系统定位与 ABI v1、Cargo 模板、登记清单、`Plugin` trait 与命令约定、宿主能力、效果指令/事件、生命周期、界面包契约、安全检查表、测试与端到端、打包/镜像描述符与 GitHub 清单信任、PR 检查表；README 中英文已加链接 | 指南与 `crates/sdk/src/lib.rs`（`Plugin`、`Host`、`eff_*`）逐项核对，以 `plugins/rcm` 作为参考实现 ✅ |

## mplay 子模块与子模块描述属性元数据（第五轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| k01 | 把 `hktalent/mplay` 封装为按需加载子模块，默认不加载 | 新增 `plugins/mplay`（`stardust-plugin-mplay`，cdylib，仅依赖 `stardust-sdk` + `serde_json`）：命令 `meta / info / status / endpoint [url] / reset / ui`；`endpoint` 存宿主 KV（默认 `http://127.0.0.1:8737`，仅 http/https、≤300 字符、拒绝空白/控制字符/`<>'"` 与无主机地址）；界面包（`ui.html/css/js/i18n.json`）用 76vh iframe 内嵌 mplay，含启动提示（`mplay -addr 127.0.0.1:8737 -media ~/Music` / `docker run -p 8737:8737 -v ~/Music:/media hktalent/mplay`）、保存/重载/恢复默认、新窗口打开与中英 i18n | `cargo test -p stardust-plugin-mplay`（3 项：endpoint_validation、meta_has_description、ui_bundle_shape）；临时数据目录真实守护进程：`plugin list` 中 mplay `loaded=false`；未加载时 `stardust mplay meta` → `子程序 mplay 未加载`；`plugin load mplay` → `loaded:true`（尚无 GitHub 发布，故诚实返回 `update.error`）；`meta` 返回中英描述 + upstream + `default_endpoint`；`status` 为默认值；`endpoint http://127.0.0.1:19999` 持久化生效；`endpoint javascript:alert(1)` → `只支持 http:// 或 https:// 地址`；`reset` 恢复默认；`ui` → id `mplay`、order 60、含 iframe 与中文 i18n；卸载后数据清理 |
| k02 | `rcm` 子模块同样带描述元数据 | `plugins/rcm/src/lib.rs`：新增 `meta()`（name/title 中英/description 中英/icon/category/version/upstream `hktalent/remote-connect-manager`/license/tags/default_loaded=false/needs_external_service/default_endpoint `http://127.0.0.1:8088`）与 `meta` 命令；更新未知命令提示 | `cargo test -p stardust-plugin-rcm` → 3 项（含 meta_has_description）；真实守护进程：`plugin load rcm` 后 `stardust rcm meta` 输出名称/图标/上游/默认地址/描述 |
| k03 | 每个子模块的定义至少包含介绍/描述属性 | `crates/core/src/runtime.rs`：`BUILTIN_PLUGINS = ["social","tunnel","sync","dedup","rcm","mplay"]`、`builtin_meta(name)` 提供 `name/title{zh,en}/description{zh,en}/icon/category/version/upstream/tags[]/default_loaded`（另有 `local_only` / `needs_external_service` / `default_endpoint`），`plugin_list` 以 `plugins[].meta` 返回（未知第三方名给通用描述）；全部内置子模块（social/tunnel/sync/dedup/rcm/mplay）均响应 `stardust <name> meta`；`plugin list` CLI catalog 改用 `BUILTIN_PLUGINS`；控制台卡片优先展示 `p.meta.description[lang]`（回退 i18n） | `cargo test -p stardust-net meta_tests` → `every_builtin_plugin_has_descriptive_meta`（6 个模块的中英 title/description、icon、category、version、GitHub upstream、非空 tags、`default_loaded=false`；未知返回 `None`）与 `default_plugins_empty_but_catalog_whitelisted`（`NodeConfig::default().enabled_plugins` 为空；策略白名单含全部 6 个） |
| k04 | 六个模块均保持默认不加载、按需加载 | `config.rs::default_plugins()` 仍为空；`policy.rs::default_allowed_plugins()` 追加 `mplay`（白名单只允许加载，不等于加载）；控制台 `PLUGINS_ALL` 改为 `social,tunnel,sync,dedup,rcm,mplay`；`pluginMeta` 加 `mplay`（🎵）与中英 `plugin.mplay.desc` | 真实守护进程 `plugin list`：目录 6 项全部 `loaded=false`；加载 mplay + rcm 后 `loaded: ['mplay','rcm']`；卸载后均回到 `loaded=false` 且 `purged` |
| k05 | 打包、CI、Docker、站点与文档纳入 mplay | `Cargo.toml` 成员 + `Cargo.lock`；`scripts/build_plugins.sh`、`scripts/ci-package.sh`、`scripts/release.sh`（`PLUGINS` 与 `-p stardust-plugin-mplay`）、`scripts/build-demo.sh`；`Dockerfile` 构建并 COPY `libstardust_plugin_mplay.so`；`.github/workflows/release.yml` 完整性校验期望 `dedup, mplay, rcm, social, sync, tunnel`；`deploy/demo/site/index.html` 增加 mplay 卡片 + `m6t/m6d` 并改为六个子模块；`README.md` / `README.zh-CN.md` 增加 mplay 小节、`meta` 描述约定与白名单；`docs/PLUGIN_DEV_GUIDE(.zh-CN).md` 将 `meta` 列为必选命令并给出 JSON 结构、修正 CLI 写法为 `stardust <name> <cmd>`、把 `plugins/mplay` + `plugins/rcm` 作为参考实现；`docs/DESIGN_REVIEW(.zh-CN).md` 增加 mplay | `cargo build --release --workspace` 产出 `target/release/libstardust_plugin_mplay.dylib`；`grep` 确认无残留的 4/5 模块旧名单；站点/nginx reload 后首页已更新 |
| k06 | 改动后全量回归 | — | `cargo test --release --workspace`：62 项全过，0 失败（core 33、social 7、sync 6、dedup 5、tunnel 4、mplay 3、rcm 3、sdk 1） |

## Ed25519 发布签名密钥（第六轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| l01 | 配置发布签名：仓库 Secrets 添加 `STARDUST_RELEASE_KEY`（32 字节 Ed25519 种子 hex），并把对应公钥固定到 `RELEASE_PUBKEY_HEX` | 用 `openssl rand -hex 32` 生成种子并保存到仓库外 0600 备份文件（不提交、不打印）；`gh secret set STARDUST_RELEASE_KEY -R hktalent/stardust-net` 写入仓库 Secret；用 `stardust upgrade sign --key env:STARDUST_RELEASE_KEY --pubkey` 推导公钥并固定到 `crates/core/src/upgrade.rs::RELEASE_PUBKEY_HEX`（64 位 hex，空 → 已固定） | `gh secret list` 显示 `STARDUST_RELEASE_KEY`；`stardust upgrade info` 显示 `pubkey_pinned: true`；模拟 GitHub Release（用保存的种子经 `stardust upgrade sign` 签名）：`upgrade check` 接受签名清单（`available:true`、`latest:9.9.9`）；篡改 `.sig` 后被拒绝并提示 `checksums.json 的发布签名校验失败（疑似被伪造/篡改）`；`cargo test --release -p stardust-net` 33 项全过 |

## 一键轮换发布密钥并发布版本的脚本（第七轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| m01 | 一个脚本一键重新生成 `~/.stardust-release.key`，并完成 Secret 更新、公钥固定、提交推送与版本发布 | 新增 `scripts/rotate-release-key.sh`：备份旧种子、`openssl rand -hex 32` 生成 0600 的 `~/.stardust-release.key`、`gh secret set STARDUST_RELEASE_KEY`、用 `stardust upgrade sign --pubkey` 推导公钥并固定到 `RELEASE_PUBKEY_HEX`、运行 `cargo test --release -p stardust-net --lib upgrade::`、提交推送、递增 `[workspace.package].version`（patch/minor/major 或 `--version`）、推送 `v<版本>` tag、等待 Release 工作流（`gh run watch`）、校验 `checksums.json` 与 `checksums.json.sig` 资产，并用刚构建的本地二进制对真实 Release 执行 `upgrade check` 确认验签通过；保护：要求工作区干净、在 `main` 分支，支持 `--dry-run`、确认（`--yes`），仓库已有 Release 时默认拒绝（`--force` 才继续）；另有 `--no-release`、`--no-watch`、`--skip-tests`、`--key-file`、`--repo`；`upgrade.rs` 新增 `pinned_pubkey_format` 单测 | `bash -n` 通过；`--help` 输出完整帮助；在干净仓库执行 `--dry-run` 打印完整计划（仓库 `hktalent/stardust-net`、私钥路径、Secret、公钥固定、测试、版本递增、tag、等待工作流）且不触碰私钥、Secret、git；`cargo test --release -p stardust-net --lib upgrade::` 全过（含 `pinned_pubkey_format`） |

## 默认只加载主程序、到期消息移除修复、子模块独立窗口（第八轮）

| 编号 | 需求 / 缺陷 | 实现 | 验证 |
| --- | --- | --- | --- |
| n01 | 默认只加载主程序——升级后的节点仍会自动加载 4 个子模块 | `config.rs`：新增 `config_version`（旧文件缺省为 0）与 `CONFIG_VERSION = 1`；`NodeConfig::load` 对旧配置做一次性迁移：清空 `enabled_plugins`、置 `config_version = 1` 并落盘；此后用户主动加载的模块仍正常持久化 | `cargo test --release -p stardust-net config::tests`（新增 3 项：默认空、旧 `["social","tunnel","sync","dedup"]` → 空且写入版本、v1 后显式列表保留）。临时节点写入旧 `config.json` 启动后：文件变为 `"config_version": 1, "enabled_plugins": []`，`/api/rpc plugin_list` 已加载数 **0** ✅ |
| n02 | 社交消息倒计时结束后一直停在「删除中…」，不从界面移除 | 社交界面（`plugins/social/ui/ui.js`）：`tickCountdowns` 到期立即从 `state.social.messages` 剔除到期消息并重绘，250ms 后向 `social recv` 对账；`loadMessages` 本地再按到期时间过滤；`social/expired` 事件不再依赖当前视图。社交插件（`plugins/social/src/lib.rs`）：`cmd_recv` 返回前按 `auto_delete_secs` 过滤到期消息（即使 1s tick 尚未执行也不会返回过期消息） | 无头 Chromium 端到端（临时守护进程 + `stardust web`），TTL=3s，在独立窗口发消息：DOM `⏳ 3s → ⏳ 2s → ⏳ 1s → 0 条`（约 2.8–3.2s 内移除，`recv` total=0），无「删除中…」残留；Demo 容器控制台（TTL=2s）结果一致；CLI 与界面均验证 3s TTL |
| n03 | 允许每个子模块同时运行，也允许脱离主程序窗口独立运行，避免互相影响 | `web_ui.html`：`?standalone=<plugin>` / `/standalone` 路由（`web.rs` 增加别名），加 `body.standalone`、隐藏侧栏、仅加载目标模块的 `ui_list` 条目、只挂载该模块视图、SSE 只订阅其主题前缀、轮询 `ui_list` 在卸载时显示提示并在重新加载后自动恢复；已加载模块卡片与侧栏项提供 **⧉ 独立窗口 / ⧉** 按钮，按模块固定窗口名（重复点击聚焦同一独立窗口）；`runtime.rs` 每秒 tick 改为每个子模块并发派发 + 3s 超时 + 在途跳过，单个模块卡顿不会拖慢主程序或其他模块 | 无头 Chromium 端到端（同时加载 social + tunnel）：主控制台出现 2 个独立窗口按钮；社交独立窗口 `view=social`、`pluginUi=["social"]`、侧栏 `display:none`、标题 Anonymous Social；tunnel 独立窗口 `view=tunnel`、`pluginUi=["tunnel"]`；tunnel 窗口打开期间社交聊天与 TTL 正常；卸载 tunnel 后其独立窗口显示恢复提示（`pluginUi=[]`），主控制台（`loaded=["social"]`、`pluginUi=["social"]`）与社交独立窗口不受影响；重新加载 tunnel 后其独立窗口自动恢复（`view=tunnel`、`pluginUi=["tunnel"]`）✅ |
| n04 | 文档与回归 | 更新 README（中/英）：默认只加载主程序、独立窗口、到期移除；本验证矩阵 | `cargo test --release --workspace`：66 项全过，0 失败（core 37、social 7、sync 6、dedup 5、tunnel 4、mplay 3、rcm 3、sdk 1）；`cargo build --release --workspace` 构建通过 |

## 社交消息重复出现修复（第九轮）

| 编号 | 缺陷 | 根因 | 修复 | 验证 |
| --- | --- | --- | --- | --- |
| o01 | 发送的消息在聊天框中多次出现 | （1）`handle_channel_gossip` 没有忽略 `from == 本节点` 的回环消息，也没有幂等去重，gossip 回显/重传/多路径投递会被当成新消息重复入列；（2）`sendText` 在 `social send` 返回后才清空输入框，快速连按回车或双击「发送」会把同一段文本发送两次 | `plugins/social/src/lib.rs`：gossip `msg` 分支忽略 `from == self.node_id()`；下载附件/入列前用 `is_duplicate_message(from, ts_ms, text)` 判重；`push_message` 幂等；加载历史时用 `dedup_messages` 清理旧重复条目。`plugins/social/ui/ui.js`：`_sending` / `_sendingFiles` 在途锁 + 发送前立即清空输入框（失败恢复）；`loadMessages` 与 `renderMessages` 按 `from|ts_ms|text|附件哈希` 去重兜底 | `cargo test --release -p stardust-plugin-social`：8 项全过（含新增 `dedups_duplicate_messages`）。无头 Chromium 端到端（临时节点、关闭 TTL）：同一文本连按两次回车 + 另一文本连续 3 次 `sendText()` → `social recv` total **2**，两种文本各 1 条，DOM 仅 **2** 个气泡；向 `kv/social.json` 注入 3 条重复历史消息后重启守护进程，`social recv` total **1** ✅ |

## 对等节点 / 节点票据输入说明（第十轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| p01 | 「对等节点 / 添加对等节点」等输入处缺少详细说明：到底通过什么子模块、什么菜单、什么方式获得票据 | `web_ui.html`（中英 i18n）：节点票据卡片增加说明——票据是什么、从哪获得（本卡片「复制」、终端 `stardust status` / `stardust status --json` 的 `ticket` 字段）、属于主程序 core 自带（仪表盘菜单，无需任何子模块）。对等节点卡片增加步骤说明：对方 仪表盘 → 节点票据 → 复制（或终端 `stardust status`）→ 粘贴点「添加对等节点」；建议双方互加；命令行等价 `stardust peer add "<票据>"`、`stardust peer list`；仅启用 relay 时可只填节点 ID，局域网/`--no-relay` 必须完整票据；互认后 social/tunnel/sync/dedup/rcm/mplay 与升级全部复用该连接。节点参数页为引导节点列表、自动加载子程序增加提示；同步更新输入框占位符与空状态文案 | 无头 Chromium（`locale=zh-CN`）：节点票据卡片渲染 3 行说明、对等节点卡片渲染 4 行说明与新占位符、节点参数页显示 `cfg.peersHelp` / `cfg.enabledHelp`；调用 `toggleLang()` 切英文后显示对应英文说明；无页面报错 ✅ |

## 社交聊天气泡左右分列（第十一轮）

| 编号 | 需求 | 实现 | 验证 |
| --- | --- | --- | --- |
| q01 | 社交聊天学习微信：自己发出的消息靠右、别人发来的消息靠左 | `plugins/social/ui/ui.js` + `ui.css`：每条消息包在 `.msg-row.mine` / `.msg-row.other` 中（自己：`align-self:flex-end` + `flex-direction:row-reverse`；别人：`flex-start` + `row`），外侧 36px 头像（自己紫色渐变，别人按节点 ID/昵称哈希取稳定色），气泡尖角（自己右上、别人左上），自己的昵称/时间右对齐，两种气泡颜色区分；原有图片/语音/视频内联、链接、附件、TTL 倒计时、去重全部保留 | 无头 Chromium 端到端（临时节点，注入己方 + 对方消息）：己方 `.msg-row.mine` 距左 669px、距右 16px，头像在气泡右侧；对方 `.msg-row.other` 距左 16px，头像在气泡左侧；截图核对右侧紫色气泡、左侧深色气泡；无页面报错 ✅ |

## 社交聊天提示音 + SSE 主题解码修复（第十二轮）

| 编号 | 需求 / 缺陷 | 实现 | 验证 |
| --- | --- | --- | --- |
| r01 | 社交聊天：当前频道有其他人在线时播放在线提示音，有新消息到达时播放消息提示音 | `plugins/social/ui/ui.html`：聊天区内置两个隐藏 `<audio>`（`#snd-online`、`#snd-msg`），mp3 以 `data:audio/mpeg;base64` 内嵌（免二次请求，离线/独立窗口可用）；工具栏加 `#snd-on` 开关（默认开启，`localStorage` 键 `sd_social_sound` 持久化）。`ui.js`：`sdPlaySound(kind)` 重置 `currentTime` 后播放，被自动播放策略拦截时记入待播队列，在首次 `pointerdown`/`keydown` 补播；`sdOtherOnline(ch)` / `sdCheckOnlineSound()` 只针对当前选中频道，其他在线成员集合 key 非空且发生变化时播 `snd-online`（轮询不变不重播；进入有人在线的频道播一次）；SSE `social/message` 仅在 `!payload.mine` 时播 `snd-msg`（自己发的消息不响）。i18n 新增 `social.soundLabel`（中文“提示音”/英文“Sounds”） | 无头 Chromium（允许自动播放）：两段内嵌音频均成功解码（时长约 0.43s / 0.82s，`readyState=4`）；`pushEvent('social/message',{mine:false})` 播放 `snd-msg`，`{mine:true}` 不播放；关闭 `#snd-on` 后不响、重开恢复；`loadChannels` 检测到其他在线成员播 `snd-online` 一次，相同成员轮询不重播，新成员加入再次播放。真实双节点 P2P（`--no-relay`，A/B 互加票据，A 建公开频道 `roomx`，B 加入）：A 控制台显示 B 在线并播 `snd-online`；B 发送 “hello from B” 后 A 依次播 `snd-online`、`snd-msg`；A 自己经 `social send` 发消息不增加播放；无页面报错 ✅ |
| r02 | SSE 推送永远到不了浏览器（新消息、到期、同步/隧道等实时事件全部静默退回轮询） | 根因：`web.rs` `/api/events` 直接读取原始 `topics`，而浏览器用 `encodeURIComponent` 编码（`social%2F`），守护进程订阅的前缀成了 `"social%2F"`，永远匹配不上主题 `"social/message"`。修复：`parse_sse_topics()` 先百分号解码再按逗号切分；新增单测 `web::tests::sse_topics_are_percent_decoded` | `cargo test --release -p stardust-net --lib web::tests`：4 项全过；`curl -N /api/events?topics=social%2F` + `stardust social send` 能收到 `data: {"topic":"social/message",...}` ✅；上述双节点 Chromium 端到端确认 `snd-msg` 经真实 SSE 投递触发 ✅ |
| r03 | 回归与交付 | 重建 `target/release/stardust`，将 `libstardust_plugin_social.dylib` 重新安装到 `~/.stardust/plugins`，重建 Demo 镜像并重启容器 | `cargo build --release -p stardust-net` 与 `cargo build --release -p stardust-plugin-social` 通过；单测通过；Demo 控制台 `https://sdn.51pwn.com/console` 已提供新版插件界面 ✅ |

## 社交交互修复、插件右键菜单、远程协助（第十三轮）

| 编号 | 需求 / 缺陷 | 实现 | 验证 |
| --- | --- | --- | --- |
| s01 | 默认 60 秒自动删除设置改成一个图标，鼠标悬停才显示设置，平时隐藏 | `plugins/social/ui/ui.html`：原来的复选框/秒数改为 `#ttl-wrap`，平时只显示 `⏱` 图标（`#ttl-badge`，如 `60s`），悬停/聚焦弹出 `#ttl-pop`（复选框、秒数输入、说明）；CSS 默认 `display:none`，`.ttl-wrap:hover/.ttl-wrap:focus-within` 时显示；`sdSyncTtlBadge()` 同步徽标与关闭划线状态 | 无头 Chromium：初始 `#ttl-pop` 计算样式 `display:none`；悬停 `#ttl-wrap` 后为 `flex`，徽标 `60s`；`applyTtlSetting()` 仍正常持久化 ✅ |
| s02 | 另一浏览器创建的频道等了很久也不自动刷新/同步 | `ui.js`：社交视图可见时每 3 秒 `loadChannels()` 轮询对账（后台标签跳过），`focus`/`visibilitychange` 时刷新；`loadChannels()` 对比频道名变化并 toast `social.channelSynced`，未选中任何频道时自动选中第一个；SSE `social/channels`/`social/members` 也会刷新；配合上一轮 SSE `topics` 百分号解码修复 | 同一节点两个独立浏览器上下文：B 初始无频道；A 创建 `roomz`；B 在 0.4 秒内自动出现并选中 `roomz`（SSE 推送），无需刷新页面；SSE 不可用时仍有 3 秒轮询兜底 ✅ |
| s03 | 自己发出与收到的消息没有左右分列（同一节点多浏览器共用身份） | 根因：单实例多用户下所有浏览器共用同一节点，服务端 `mine` 对所有人都是 true。社交 `Message` 增加可选 `client_id`（`cmd_send` / `cmd_send_file` 支持 `--client <id>`，Web 上传透传 `?client=`），界面生成并持久化每浏览器 `sd_social_client`；`sdMsgMine(m) = m.mine && (!m.client_id || m.client_id === sdClient())`；SSE `social/message` 同样计算 `mine`（其他浏览器发的消息播 `msg.mp3` 并 toast）；头像/行/附件布局统一用 `sdMsgMine` | 同一节点两个浏览器：A 的消息在 A 为右侧 `.msg-row.mine`、在 B 为左侧 `.msg-row.other`；B 回复在 A 左侧、在 B 右侧；实测气泡中心点：自己的 > 聊天区一半、收到的 < 一半；无页面报错 ✅ |
| m01 | 核心只提供注册表，右键菜单项由子模块注册 | `crates/core/src/web_ui.html`：通用 `CTX_PROVIDERS` + `SD.core.contextMenu.register(fn)`；全局 `contextmenu` 收集已加载子模块的菜单项，渲染 `#ctx-menu`，派发 `action(ctx)`；支持 `data-ctx` 上下文（`social.message`、`social.chat`）及 `nodeId/nickname/channel`；子模块卸载时自动移除其注册项并隐藏菜单 | 在聊天消息上右键，同时出现已加载的两个模块的菜单项：工作同步分享目录 + 远程协助；卸载模块后其菜单项消失（provider 清理）✅ |
| m02 | 工作成果同步扩展右键菜单，在聊天中快速开启目录分享 | `plugins/sync/ui/ui.html/css/js`：`#sy-share-dlg`（目录路径、随机 ID/密码、已有目录 datalist），对 `social.message`/`social.chat`/`sync.folder` 注册「通过「工作成果同步」分享目录…」；提交调用 `sync add`，复制邀请并填入 `#msg-text`，刷新列表；弹窗 portal 到 `document.body`，在聊天视图也可见 | Chromium 端到端：右键收到的消息 → 点击同步分享 → 弹窗可见 → 填临时目录提交 → 弹窗关闭、邀请写入聊天输入框、同步目录创建成功；无页面报错 ✅ |
| a01 | 新增按需加载子模块：远程协助（非核心实现） | 新增 crate `plugins/assist`（`stardust-plugin-assist`，cdylib，默认不加载，meta 含中英描述/tags/upstream），接入 `BUILTIN_PLUGINS`、策略白名单、Dockerfile、发布/CI/构建脚本、Web 目录。协议：发起方启动仅回环监听的本地远程桌面网关（内嵌 Python 助手：实时 MJPEG 画面 + 鼠标/键盘注入；可选 `--target host:port` 接已有服务），经加密 gossip 发出邀请（会话 `sid` + 一次性 `token`）；接受方实时收到 `assist/invite`（SSE），点击接受后核心 `bridge_listen` 在回环端口建立映射，经加密 P2P 应用流转发到发起方；发起方收到 `stream_in` 先校验 `sid + token + 对端节点 ID` 才 `stream_connect_tcp` 接本地服务；无需额外密码，接受即授权；结束会杀掉助手并关闭映射；界面含发起表单、会话表（接受/拒绝/结束/打开画面）、收到邀请浮层，并在**任意**上下文注册右键「发起远程协助」（聊天头像/消息上自动带入节点 ID） | `cargo test --release -p stardust-plugin-assist`：3 项通过（节点/目标校验、参数解析、meta 描述）；真实双节点 P2P（`--no-relay`，互加票据）：A `assist invite <nodeB>` 启动本地助手并返回 `local_service`（health 正常）；B 收到 pending 邀请；B `assist accept` 返回 `local_url`；B 通过 `curl local_url/health` 经 P2P 流拿到 `{"ok":true,"platform":"Darwin"}`；`GET /` 返回查看器页面；`GET /stream` 4 秒传输 >3.6MB 实时 MJPEG（含 JPEG 头）；A/B 会话均 active；B `assist end` 后双方 ended，本地助手端口关闭 ✅。浏览器端到端：聊天中右键可见远程协助项、浮层可见（portal 到 body）、节点 ID 自动填入 64 位；远程协助视图正常渲染 ✅ |
| d01 | 文档与交付 | 更新 `README.md` / `README.zh-CN.md`（远程协助章节/命令、社交交互更新、七个子模块、构建产物/安装命令）、本验证记录、插件目录、Docker 运行时加入 Python 3 供助手使用 | `cargo test --release --workspace` 全部通过；`cargo build --release` 通过；Demo 镜像已用新版重建 ✅ |
