# 星尘之网 架构说明（ARCHITECTURE）

## 1. 总体结构

```
┌──────────────────────────────────────────────────────────────────────────┐
│ stardust（主程序，crates/core）                                          │
│                                                                          │
│  CLI / IPC ──► RuntimeHandle ──► PluginHost（串行插件线程）──► cdylib 子程序 │
│                     │                    ▲             │                  │
│                     │ effect 执行        │ 事件/tick    │ CLI 命令(JSON)   │
│                     ▼                    │             ▼                  │
│  iroh Endpoint(QUIC) ── Router: gossip ALPN │ blobs ALPN │ app ALPN       │
│  GossipHub(gossip topic 管理/重播)  FsStore(iroh-blobs)  应用流双向管道       │
│  PolicyEngine(策略/信任分)  Identity(Ed25519)  Covenant(公约)               │
└──────────────────────────────────────────────────────────────────────────┘
        ▲ 只依赖 stardust-sdk（HostApi C ABI，JSON over C string）+ serde_json
┌───────┴───────┬──────────────┬──────────────┬─────────────────────────────┐
│ social(社交)   │ tunnel(转发) │ sync(同步)    │ dedup(去重，本地离线可跑)       │
└───────────────┴──────────────┴──────────────┴─────────────────────────────┘
```

- 主程序拥有全部重型依赖：`iroh`（端点/QUIC）、`iroh-gossip`、`iroh-blobs`、`tokio`、`blake3`、`ed25519-dalek`（经 iroh 密钥）。
- 子程序是纯同步状态机：`command` / `on_event` / `on_start` / `on_stop` 返回 JSON，跨边界只有 C 字符串 JSON，避免 Rust ABI 不稳定问题。
- 「共用包与引用都在主程序」：子程序不链接 tokio/iroh/加密/存储，anything 需要网络、磁盘、随机数、哈希、策略许可，都通过 `Host::call` 回调主程序，或返回 **effect** 让主程序异步执行。

## 2. 子程序 ABI（`crates/sdk`）

每个 `cdylib` 导出（由 `export_plugin!(Type)` 宏生成）：

| 符号 | 签名 | 作用 |
| --- | --- | --- |
| `stardust_plugin_abi_version` | `() -> u32` | ABI 版本（当前 1），宿主不一致拒绝加载 |
| `stardust_plugin_new` | `(*const HostApi) -> *mut c_void` | 实例化，持有宿主能力表 |
| `stardust_plugin_dispatch` | `(inst, req_json) -> *mut c_char` | 执行命令/事件，返回 JSON |
| `stardust_plugin_free_string` | `(*mut c_char)` | 释放返回字符串 |
| `stardust_plugin_free` | `(*mut c_void)` | 销毁实例 |

`HostApi { abi_version, ctx, call, free }`；`call(ctx, req_json)` 是同步回调，主程序在「插件线程」里执行，所以子程序线程内 `Handle::block_on` 安全可用（所有插件调用集中在单一 `stardust-plugins` 线程串行执行，见 `plugins.rs`）。

### 2.1 宿主能力（`Host::call` → `host_call_ffi`）

`log`、`node_info`、`now`、`topic{domain,parts}`（域分离 BLAKE3）、`kv_get` / `kv_set`、`storage_dir`、`random_hex{n}`、`hash_file{path}`（BLAKE3）、`limits`、`policy_check{action,peer}`、`trust_report{peer,delta,reason}`、`peers`、`resolve_peer`、`bridge_listen{req_id,bind,peer,plugin,proto,meta}`、`bridge_close{req_id}`。

离线模式（`HostEnv::Local`，如 `stardust dedup`）只提供本地能力，不启动守护进程。

### 2.2 Effect 协议（子程序 → 宿主）

| effect | 说明 | 回传事件 |
| --- | --- | --- |
| `gossip_join{topic}` / `gossip_leave{topic}` | 加入/离开 gossip topic（自动带节点签名信封） | — |
| `gossip_send{topic,data}` | 广播消息（Ed25519 信封封装，超限丢弃） | — |
| `blob_add{req_id,path}` | 把本地文件加入 blob 存储（可做提供方） | `blob_added{req_id,ok,hash,size}` |
| `blob_download{req_id,hash,dest[,peers]}` | 从对等节点拉取文件并落盘（校验哈希、限额） | `blob_downloaded{req_id,ok,path,error?}` |
| `blob_export{req_id,hash,dest}` | 从本地 blob 存储导出 | `blob_exported{...}` |
| `stream_open{req_id,peer,plugin,proto,meta}` | 打开到对端的应用双向流 | `stream_opened{req_id,ok,handle}` |
| `stream_write{handle,data_b64}` / `stream_eof` / `stream_close` | 数据模式写流 | `stream_data` / `stream_closed` |
| `stream_connect_tcp{handle,target}` | 入站流接到本地 TCP 目标（转发方用） | `stream_done` |
| `notify{topic,payload}` | 向 IPC 订阅者推送事件 | — |
| `trust{peer,delta,reason}` | 调整对端信任分 | — |

宿主 → 子程序事件：`gossip{topic,from,data}`、`peer{peer,online}`、`tick`（每秒）、`stream_in{handle,peer,proto,meta}`、`stream_data`、`stream_closed`、`stream_done`、`blob_added`、`blob_downloaded`、`blob_exported`、`stream_opened`、`bridge_listening`、`bridge_error`。

### 2.3 发现与动态库查找

- 动态库文件名：macOS `libstardust_plugin_<name>.dylib`、Linux `libstardust_plugin_<name>.so`、Windows `stardust_plugin_<name>.dll`。
- 查找顺序：`STARDUST_PLUGIN_DIR` → `--plugin-dir` / 可执行文件同级目录 → `<data_dir>/plugins/`。
- `plugin install <file>` 把动态库复制到 `<data_dir>/plugins/`、计算 BLAKE3 校验和并写 `plugins/manifest.json`。
- `plugin fetch <peer> <hash> <name>` 从可信节点经 blob 存储拉取子程序，要求策略 `allow_plugin_distribution=true` 且对端信任分 ≥ `min_trust_for_plugin_distribution`；安装成功后奖励对端信任分。
- 加载前检查：策略白名单 `allowed_plugins`、策略不受信任的 `PluginLoad` 拒绝、manifest 校验和匹配、`abi_version` 一致。
- 按需更新（`plugin_update.rs`）：启动时不检查；`plugin_load` / `plugin_check_update` 时并发查询 sdn / GitHub 描述符（`https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json`、GitHub Releases `{name}-{platform}.json`）与 P2P 发布主题（`stardust.plugin.release.v1`，query → offer，二进制走 iroh-blobs）；按版本号 + 来源优先级选最优，下载后校验 `blake3`，以原子替换方式写入 `plugins/` 并把版本号写入 manifest，随后预加入 blob store 供其他节点分发；全部来源失败则回退本地加载。reqwest 使用 `rustls-no-provider` + 进程级 ring `CryptoProvider`（复用依赖树，不引入 aws-lc-rs）。
- 插件 panic 被 `catch_unwind` 拦截，转为错误 JSON，不会拖垮宿主（release profile 保留 `panic="unwind"`）。

## 3. 加密传输与信任模型

- **节点身份**：Ed25519（iroh `SecretKey`），节点 ID 是公钥 hex。`identity.key` 0600 权限保存。
- **传输加密**：iroh 基于 QUIC（TLS 1.3），握手即互相认证节点公钥；relay 只转发加密包，看不到明文。
- **应用层信封**（`state.rs::seal_envelope/open_envelope`）：

  ```
  {"v":1,"from":"<node_id>","ts":<ms>,"nonce":"<hex8>","body":{...},"sig":"<ed25519 hex>"}
  签名输入 = "stardust/envelope/v1\n{from}\n{ts}\n{nonce}\n{body紧凑JSON}"
  ```

  gossip 本身不校验作者，核心在把消息交给子程序前统一验签，`|now - ts| > 600s` 丢弃；`from` 必须是 Envelope 内嵌公钥且与签名一致。
- **topic 派生**（域分离，防跨用途撞车）：`blake3("stardust/topic/v1\0" + domain + "\0" + part...)`。
  - 发现：`stardust.discovery.v1`（hello 带 `EndpointAddr`，校验 `addr.id == from` 后加入内存地址表并加入各 topic 的 peer 集合）
  - 社交公开频道：`social.channel.v1` + 频道名；匿名频道：`social.channel.anon.v1` + 令牌；公开频道发现：`social.discover.v1`；匿名化名：`social.pseudonym.v1` + topic + node_id
  - tunnel 服务表：`stardust.tunnel.services.v1`
  - sync 目录：`stardust.sync.folder.v1` + 目录 id + 同步密码
- **文件完整性**：blob 以 BLAKE3 哈希寻址（`iroh-blobs`），按 Bao 树切成 16 KiB 块（`IROH_BLOCK_SIZE = BlockSize::from_chunk_log(4)`，256 KiB 块组），边传边校验，支持按块范围续传；附件名清洗、大小限额；同步文件路径做穿越校验。
- **异步 / 分块 / 并发传输**：`send-file` 只做 `blob_add`（`store.blobs().add_path(...).await`，流式读盘、异步哈希）→ 完成后才 gossip 广播 `{hash,name,mime,size,kind}`；接收端收到后对每个附件 `blob_download`（`Downloader::download(hash, providers)`，异步拉块 → 导出到 `received/<频道>/<from6>-<name>`）。`effects.rs` 中每个 effect 由 `tokio::spawn(handle_effect(...))` 独立执行（`runtime.rs`），运行时为 `tokio::runtime::Builder::new_multi_thread()`（默认 worker 数 = CPU 核数），因此多文件上传/下载彼此并行；单个文件内部由 iroh-blobs 按 16 KiB 块在 QUIC 流上连续分块传输并实时校验。

## 4. 模块清单（crates/core）

| 文件 | 职责 |
| --- | --- |
| `main.rs` | clap CLI：`init / covenant / daemon / stop / status / peer / policy / plugin / web / subscribe` + `external_subcommand` 透传子程序（自动 `ensure_daemon`；`dedup` 离线直跑） |
| `config.rs` | `Paths`（数据目录布局）、`NodeConfig`、JSON 读写 |
| `covenant.rs` | 公约文本、版本、BLAKE3 摘要、校验 |
| `identity.rs` | 身份加载/生成、签名验签、`init.json` 记录 |
| `state.rs` | `Shared` 共享态、信封、topic 派生、宿主回调 `host_call`（含离线模式）、`BridgeEntry` |
| `policy.rs` | `PolicyEngine`：策略快照、动作检查、信任账本（奖惩）、封禁、限额 |
| `gossip_hub.rs` | gossip topic 订阅表、发送（自动封装信封）、事件广播、重播/rejoin |
| `effects.rs` | effect 执行器、出站/入站应用流、`bridge_listen`/`bridge_one`（TCP↔QUIC 双向管道）、blob 上传/下载/导出 |
| `plugins.rs` | 插件宿主线程、动态库加载（libloading）、安装/清单、查找 |
| `ipc.rs` | 本地 IPC（unix socket；Windows 本地 TCP 端口）、`ensure_daemon` 自动拉起、订阅推送、`serve_conn` |
| `runtime.rs` | `run_daemon`：端点构建（N0 / Minimal+禁 relay）、Router（gossip/blobs/app ALPN）、发现主题、gossip 事件循环、每秒 tick、节点表落盘、信号与优雅退出、`dispatch_ipc` 全部命令 |
| `web.rs` | 本地 Web 控制台：仅回环 HTTP/1.1 服务（手写，无新 crate）、令牌校验、`POST /api/rpc` 转发守护进程 IPC、`GET /api/events` 把 `ipc::subscribe` 转 SSE、`GET /` 返回内嵌页面、`GET /footer.js` 返回公共页脚脚本、`POST /api/social/send-file` 流式接收浏览器上传的文件（暂存到 `<data>/data/social/tmp/uploads/<随机>/<原文件名>`，24 小时后在下次上传时清理；放在 `tmp/` 下以便子模块卸载时一并清除）并转调 `call social send-file`、`open` 调系统浏览器 |
| `web_ui.html` | 控制台**外壳**（暗色，纯 HTML/CSS/JS，零外部依赖，经 `include_str!` 编入二进制）：侧栏、顶栏、仪表盘 / 策略库 / 节点参数、公共页脚、SSE 实时事件；**双语 zh/en**，默认按 `navigator.languages` 选择系统语言，顶栏按钮切换并写入 `localStorage.sd_lang`。四个子模块的界面不在此文件内：外壳在运行时调 `ui_list` 拉取各子模块自带的界面包并注入（`#plugin-nav` / `#plugin-views` / `<style id="ui-css-<id>">`），子模块卸载时整块移除（DOM、样式、文案、`state.<id>`、`localStorage` 的 `sd.<id>.*` 键）并重建 SSE 订阅范围 |
| `plugins/<name>/ui/ui.{html,css,js,i18n.json}` | 各子模块自带的界面包（视图 HTML 片段 / 样式 / 脚本 / 文案），由子程序 `ui` 命令以 `{id,order,icon,title:{zh,en},html,css,js,i18n}` 返回；`ui.js` 通过 `SD.on({show,hide,lang,event,destroy})` 注册生命周期钩子，在主程序外壳的词法作用域内执行（可用外壳的 `t/esc/q/state/call/toast/$` 等），私有状态放在外壳加载时创建的 `state.<id>` 上 |
| `web_footer.js` | **生成物**（勿手改）：由 `site-links/sync.py` 从 `site-links/links.json` 的 `targets.stardust-net` 生成，`web.rs` 通过 `include_str!` 内嵌并经 `GET /footer.js` 提供；页面底部 `footer.app-footer` 由该脚本渲染，`position: fixed` 始终可见，`syncChrome()` 量测高度写回 `--footer-h`，`app` 高度与 toast 据此留位 |

### 4.1 控制台相关 IPC 命令（`runtime.rs::dispatch_ipc`）

| 命令 | 作用 |
| --- | --- |
| `plugin_list` | 列出每个子程序：`name / loaded / in_whitelist / installed / lib / manifest / local_only`，以及 `plugins_dir` |
| `plugin_load {name}` | 加载并启动子程序，同时把名称持久化进 `config.json.enabled_plugins` |
| `plugin_unload {name}` | 调用子程序 `on_stop` → 从宿主表移除（drop 实例与动态库引用）→ `hub.leave_all` 退订其全部主题 → 从 `enabled_plugins` 移除 → 清理该子模块的临时/缓存目录 `data/<name>/tmp`、`data/<name>/cache`（返回 `purged` 列表；用户数据保留） |
| `ui_list` | 遍历已加载子程序，逐个调用其 `ui` 命令，按 `order` 排序返回 `{plugins:[{id,order,icon,title,html,css,js,i18n}]}`；控制台外壳据此注入/移除子模块界面 |
| `config_show` | 返回 `config.json`、`data_dir`、`config_path`、实际 ALPN |
| `config_set {use_relay?, enabled_plugins?, bootstrap_peers?, alpn_prefix?}` | 校验后写回 `config.json`，返回 `restart_required`（`use_relay / alpn_prefix / ipc_port` 改动需重启守护进程） |
| `policy_set {…}` | 部分更新策略：`allowed_plugins`（不可为空）、`allow_plugin_distribution`、`min_trust_for_plugin_distribution`、`ban_below`、`initial_trust`、`accept_inbound_streams`、`limits{…}`；任何非法值整体拒绝且不落盘 |
| `blob_preview {hash, plugin?}` | 把本地 blob 存储中的某个 blob 导出到 `data/<plugin 默认 social>/cache/preview/<hash>`（命中缓存直接返回），返回 `{path,hash}`；供控制台 `/api/blob` 内联预览图片/音视频，子模块卸载时随 `cache/` 一并清理 |

控制台 HTTP 路由（`web.rs`，仅接受 `127.0.0.1 / ::1` 来源）：

| 方法与路径 | 说明 |
| --- | --- |
| `GET /`、`/index.html` | 返回 `web_ui.html`（`Cache-Control: no-store`） |
| `GET /api/health` | `{"app":"stardust-web","ok":true,"version":"0.1.0"}`，无需令牌 |
| `POST /api/rpc` | 需令牌（`X-Stardust-Token` 头或 `?token=`）；请求体即 IPC 请求 JSON，响应即守护进程响应 JSON |
| `GET /api/events?topics=a,b,c` | 需令牌；SSE 流：`data: {"topic":"social/message","payload":{…}}\n\n`，15 秒 `: ping` 心跳 |
| `GET /api/blob?hash=<64hex>&name=<文件名>&token=<令牌>` | 需令牌；把 blob 存储里的附件流式返回给浏览器：IPC `blob_preview` 将 blob 导出到 `data/social/cache/preview/<hash>` 后按文件流式发送，支持 `Range: bytes=…`（206 / `Content-Range` / `Accept-Ranges`，越界 416）；按 `name` 扩展名白名单决定 `Content-Type`：栅格图片 / 音视频（mp4, webm, mov, mkv, mp3, wav, m4a, ogg, opus, weba, flac…）`inline`，SVG/HTML/未知类型一律 `application/octet-stream` + `attachment`，防止同源脚本注入；缺令牌 401 |
| `POST /api/social/send-file?channel=…&name=…&text=…` | 需令牌；请求体为原始文件字节（流式写盘，不读入内存），先按 `policy.limits.max_attachment_bytes` 校验大小（超限 413），文件名经 `sanitize_upload_name` 只保留 basename、去掉控制/非法字符并限长 120 字符，`channel` 需通过 `valid_upload_channel`；落盘后转调 `call social send-file <channel> <路径> [--text <说明>]`，返回守护进程响应 JSON（失败时删除暂存目录） |

---

## 5. 数据目录

```
~/.stardust/
├── identity.key         # Ed25519 私钥（hex，0600）
├── init.json            # node_id / covenant_version / covenant_hash / agreed_at_ms
├── config.json          # use_relay / enabled_plugins / bootstrap_peers / alpn_prefix ...
├── web.url             # 控制台最近一次启动的访问地址（含令牌，0600；由 macOS 应用包装脚本写入）
├── web.log             # 控制台启动日志（macOS 应用包装脚本写入）
├── policy.json, trust.json, peers.json
├── kv/<plugin>.json     # 子程序持久化状态
├── data/<plugin>/       # 子程序专属目录（social/received、social/avatars、dedup/trash、sync 临时）
├── plugins/             # 已安装子程序动态库 + manifest.json
├── blobs/               # iroh-blobs FsStore
├── downloads/, trash/
├── daemon.log, daemon.pid, ipc.sock (Windows: ipc.port)
```

## 6. 协议细节

### 6.1 应用流（`/stardust/1/app` ALPN）

- 打开双向 QUIC 流后先写一行 JSON 头：`{"plugin":"tunnel","proto":"tunnel","meta":{...}}\n`，之后是原始字节。
- 入站连接先过策略 `Action::Stream`；子程序在 `stream_in` 事件中决定 `stream_connect_tcp`（转发到本机服务）或 `stream_close`。
- 出站流为数据模式：读到的数据以 `stream_data`（base64）推给子程序，子程序 `stream_write/stream_eof/stream_close` 回写。

### 6.2 tunnel

- 服务名：`自定义(1~20 位小写字母数字).数字(1~10 位)`；未指定数字时主机本地生成 6 位随机数（100000~999999）。`txxx://` 前缀在 CLI 解析时去掉。
- 广播体：`{"t":"svc","name","title","kind","node","ts"}`；下线 `svc_off`；每 10 tick 重播；接收方 45s TTL 过期并校验收到的通告 `node == gossip.from`。
- `kind` 由端口推断（8000~8999/80/443 等 → web，22 → ssh，3389 → rdp，1433/3306/5432/6379/27017 等 → db，其余 tcp），可用 `--kind` 覆盖；web 类型 `open` 时自动调用系统浏览器（macOS `open` / Windows `cmd /C start` / Linux `xdg-open`）。

### 6.3 social

- 频道成员表靠 `hi` 心跳（每 12 tick）与消息到达续期，45s 无活动判离线；其他成员全部离线超过 60s 宽限期 → 本地删除频道、`gossip_leave`、广播 `bye`、推 `social/channels auto_deleted` 通知；公开频道同时停止发现公告。
- 消息体：`{"t":"msg","ch":频道名(匿名为空),"text","nick","gender","ts","att":[{"hash","name","mime","size","kind"}]}`。
- 附件接收按频道 `receive` 过滤，落盘 `<download_dir 或 storage_dir/received>/<频道>/<发送者前6位>-<清洗后的文件名>`。
- 匿名频道：`ch=""`，`nick` 使用 `匿·<8hex>` 化名（由 topic + node_id 派生），`gender="n"`，不上传头像哈希。
- 附件 `kind`：由文件名扩展名判定为 `image`（jpg/jpeg/png/gif/webp/bmp/heic/heif/svg/avif）、`audio`（mp3/wav/m4a/aac/ogg/oga/opus/flac/weba/amr/aif/aiff/caf）、`video`（mp4/mov/mkv/webm/avi/m4v/flv/wmv/ts）、其余 `file`。`receive` 过滤支持 `image,video,audio,file`（旧 profile 无 `audio` 字段时默认允许）。
- 消息渲染（`plugins/social/ui/ui.js`）：`kind=image/video/audio` 且附件已落盘（`path` 非空；自己发的用本机 blob）时，经 `/api/blob?hash=…&name=…&token=…` 内联渲染 `<img>` / `<video controls>` / `<audio controls>`；文本先 `esc()` 再把 `http(s)://` 包成 `<a target="_blank" rel="noopener noreferrer">`；🎤 用 `MediaRecorder` 录音生成 `voice-<时间>.weba|ogg|m4a` 作为 `audio` 附件走同一上传管线。
- 媒体预览缓存：`data/social/cache/preview/<hash>`（仅只读导出，卸载 `social` 子模块时清除）。

### 6.4 sync

- 目录配置：`{id, path, topic, enabled, ignore[]}`；密码仅用于 `topic = KDF(id, secret)`，不落盘。
- 索引消息：`{"t":"idx","folder","device","seq","part","total","clock","files":[[rel,{size,mtime_ms,hash,deleted}],...]}`，按 24KB 分片，重组后合并。
- 合并：见 `plugins/sync/src/lib.rs::decide` 与单元测试；删除墓碑、冲突副本、新者胜。
- 文件传输：变更文件先 `blob_add`，对端 `blob_download` 到目标路径（失败最多重试 5 次，间隔 1.5s）；落盘后回填 mtime 与索引。

### 6.5 dedup

- 计划生成：`plan(entries, hashes, keep_policy)` 输出 `Trash`（空文件/临时文件）与 `Link`（硬链接到真身）；`apply_action` 执行：`fs::hard_link` 或移入回收站。
- 保留策略：`oldest`（默认）/`newest`/`path`（最短路径优先）。

### 6.6 quality（优质节点、目录与版本推送）

- 发现主题（`stardust.discovery.v1`）新增消息：`quality`（周期质量公告 `Quote`）、`ping`/`pong`（RTT 实测）、`dir_req`/`dir`（目录拉取/推送，仅优质节点应答）、`release`（最新主程序版本）。
- 状态文件 `quality.json`：`first_seen_ms`（资历基准）、`directory`（活跃节点目录，上限 `max_directory_entries`）、`latest_release`。
- 评分：`quality::score_quote` 由 RTT(240)+吞吐(60)+在线时长(250)+空闲存储(250)+信任分(200) 组成，`>= min_score` 或 `force_quality` 即优质节点；路由（gossip bootstrap / blob provider / 子程序分发）通过 `Shared::known_peer_ids()` 优先优质节点。
- 升级：`upgrade.rs` 从 GitHub Releases 拉取 `checksums.json`（可选 `checksums.json.sig` Ed25519），校验版本、sha256、blake3 后才允许替换；`plugin_update.rs` 同样先取 GitHub 校验清单，描述符仅作下载线索。更新后的主程序以 `daemon --takeover <pid>` 接管重启。

## 7. 未完成 / 已知限制（如实记录）

1. 移动端（Android / iOS / 鸿蒙）为第二阶段；当前 IPC 基于本地 socket，移动端需要进程内调用或平台 IPC 适配。
2. `txxx://` 的系统级 URL 协议注册只提供示例脚本，未自动写入浏览器/系统注册表。
3. 远程桌面仅完成 TCP 转发；Aspia 集成未开始。
4. 社交二期（有偿服务/分享）未实现。
5. 公网模式下依赖 iroh 公共 relay / DNS 发现；纯离线无 relay 时需手动交换节点票据（`peer add`）。
6. 同步的冲突判定基于 mtime 与哈希，不保存文件历史版本（类似 Syncthing 的最简版 + 冲突副本）。

---

## Public demo deployment (`deploy/demo`)

- `Dockerfile` (repo root): multi-stage build — Debian bookworm + Rust (rsproxy) compiles `stardust` and the four submodule `.so` files; runtime image runs the console on loopback only.
- `deploy/demo/docker-compose.yml`: `stardust` service (`stardust-demo-web`, data volume, `127.0.0.1:9788→8080`) + `site` service (`stardust-demo-site`, nginx sharing the `stardust` network namespace).
- `deploy/demo/nginx.conf`: `/` → static landing page; `/stardust/*` → submodule descriptors and binaries (`stardust/plugins/{name}/{platform}.json`, `libstardust_plugin_{name}-{platform}.{so,dylib}`); `/console` and `/api/*` → the console backend; `/healthz` → liveness.
- `scripts/build-demo.sh`: rebuilds the image, extracts linux submodule libraries, and stages descriptors + `index.json` for the host (macOS) and linux builds into `deploy/demo/site/stardust/plugins/` (git-ignored).
- Hosting: `startAllSs-admin` service `sdn` (docker-compose, health `/healthz`, public subdomain `sdn.51pwn.com`) → Cloudflare tunnel ingress → `http://host.docker.internal:9788`.
