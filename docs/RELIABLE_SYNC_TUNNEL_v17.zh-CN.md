# 可靠消息层 / 同步增强 / 简易内网穿透（v17）

本文档记录 v17 三块能力的实现细节、使用方式、SLA 与验证结果。全部验证使用本机回环、临时数据目录和合成数据。

## 1. 社交可靠消息层（ACK / 重试 / 离线队列 / outbox SLA）

### 1.1 状态机

每条发出的频道消息写入持久化 outbox（`data/social/outbox.json`，重启不丢），状态流转：

```
pending ──(2s 重试，最多 30s 或 8 次)──► mailbox ──(收到对方 ACK)──► 移出 outbox
   ▲                                        │
   └──────────(收到 Gossip ACK)─────────────┴──(7 天仍未 ACK)──► failed（保留最近 200 条供排查）
```

| 参数 | 值 | 说明 |
|---|---|---|
| Gossip 重试间隔 | 2 秒 | 未收到 ACK 即重发同一条消息（带消息 ID，对端按 ID 去重，不会重复入库） |
| 转信箱阈值 | 30 秒 或 8 次尝试 | 先到者生效，转入优质节点加密信箱离线投递 |
| 加密信箱 TTL | 7 天 | 到期未确认标记 `failed`，可查 `social reliable` |
| 信箱容量 | 每收件人 200 封 / 每节点收件箱 1000 封 | 优质节点只存密文信封，无私钥无法解密 |
| 离线确认 | 对方上线解密后回 `social_ack`（经信箱）或 Gossip ACK | 清空发件箱并累计 `acked_total`、延迟、`acked_gossip` / `acked_mailbox` |

### 1.2 关键实现

- **核心信箱**（`crates/core/src/mailbox.rs`）：`seal_envelope` 用 X25519（由 Ed25519 身份密钥派生）+ AES-256-GCM 加密；发件箱持久化 `mailbox_outgoing.json`；Gossip 主题为领域分离哈希派生的 65 位 hex（`mailbox_topic()`），优质节点处理 `mbox_put` / `mbox_pull` / `mbox_ack` / `mbox_del`，任意节点只接受 `to == 本节点` 的 `mbox_items`。
- **宿主操作**：`mailbox_send` / `mailbox_recv` / `mailbox_stats` 供子程序调用；运行时常驻拉取（每 30 个 tick）与推送（每 10 个 tick），并发送用户级信箱消息（social 未加载时也能收）。
- **社交子程序**（`plugins/social/src/lib.rs`）：
  - `OutboxEntry` 增加 `state` / `acked_ms` / `via` / `last_error`；
  - `ReliableStats` 持久化到 kv `reliable_stats`（sent/acked/gossip/mailbox/failed/mailbox_queued/retries/latency）；
  - `queue_mailbox_fallback` 把原消息体加密后发给频道成员、已批准名册与群主（无成员时退回最多 16 个在线联系人）；
  - `poll_mailbox` 每 3 秒处理 `social_msg`（按消息 ID 去重入库；频道未加入时暂存 `mailbox_deferred`，加入后补投）与 `social_ack`；
  - 新命令：`stardust social reliable`（别名 `sla`）输出速率、延迟、outbox 分布与 SLA 参数。

### 1.3 查看 SLA

```bash
stardust social reliable
# 输出示例字段：ack_rate / avg_latency_ms / max_latency_ms / outbox_pending / outbox_mailbox / outbox_failed / mailbox_queued_total / retries_total / mailbox / outbox
```

## 2. 工作成果同步增强

### 2.1 实时 watcher

- macOS 使用 FSEvents、Linux 使用 inotify、Windows 使用 ReadDirectoryChangesW（`notify` crate），按同步目录注册；事件到达后 200ms 防抖触发扫描，无需手动 `now`。

### 2.2 块级 CDC 增量

- 内容定义分块（Gear 滚动哈希，splitmix64 生成 256 字节表）：`CDC_MIN=64KB`，平均 256KB（掩码 18 位），`CDC_MAX=512KB`（上限保证单块 base64 后仍在 1MB Gossip 消息限制内）。
- 清单包含每块 BLAKE3 与块长度 `sizes`，`cdc: true`；接收端先按本地块缓存 / 本地已有文件内容做跨位置块复用，只请求缺失块；写入前逐块和整文件双重校验。
- 发送端对块做 LZ4 压缩（≥512B 且节省 ≥5% 时启用）。

### 2.3 跨平台文件语义

- 索引条目新增 `kind`（file / symlink）、`link`、`uid`、`gid`、`xattrs`（hex 值，Linux 含 `system.posix_acl_*`）。
- 普通文件：下载完成后回写 mode、mtime、uid/gid、xattr（best-effort，权限不足时跳过不报错）。
- 符号链接：按链接目标重建，不传输内容 blob；哈希为 `blake3("symlink:<target>")`。
- 防止误删：正在应用远端版本的路径（整文件下载 / 块下载 / 等待清单）在冲突改名或原子替换期间短暂不存在时，扫描不会生成墓碑并广播，避免把对端源文件删掉。

### 2.4 一键压测

```bash
python3 bench/bench_sync_10k.py --files 10000 --md docs/BENCH_SYNC_STRESS.md
```

覆盖：万级小文件首轮同步、2MB 随机文件中段改写 256B 的 CDC 增量、软链 / 0750 / mtime / uid:gid / xattr 语义。

## 3. 内网穿透简易配置（不依赖第三方工具名）

### 3.1 单命令反向发布：`-L` / `-F`

```bash
# 把本机 127.0.0.1:22 发布到远端转发服务 SERVER_IP:8080 的 127.0.0.1:2222
stardust tunnel quick -L "tcp://127.0.0.1:22" -F "rtcp://SERVER_IP:8080" --remote-port 2222 --token '<令牌>' --name ssh

# 远端入口也可写在 -F 第三段：rtcp://SERVER_IP:8080/2222
stardust tunnel quick -L "tcp://127.0.0.1:22" -F "rtcp://SERVER_IP:8080/2222" --token '<令牌>'
# 省略 --remote-port 时远端端口默认等于本地端口
stardust tunnel quick-status            # 查看活动转发
stardust tunnel quick-stop [id]         # 停止全部或指定转发
```

- 内置帧协议 `stardust-mux/2-aead`：5 字节头（type + u32 密文长度）+ OPEN / DATA / CLOSE / JSON 心跳；每条 `-L` 规则对应远端一个监听端口，按需为每个连接建立 OPEN 流并双向转发。
- 传输安全：握手阶段不发送明文 token，只用共享密钥派生的认证摘要 + 双方随机盐完成双向认证；随后所有帧使用 AES-256-GCM 加密并携带头部附加认证数据，每个方向独立密钥与递增 nonce，篡改或重放会直接断开。旧版明文握手会被服务端拒绝。
- 服务端可限制发布端口范围（`--allow-ports 2000-3000`）。

### 3.2 转发服务器（内置）

```bash
stardust tunnel serve --listen 0.0.0.0:8080 --token '<令牌>' --allow-ports 2000-9000
```

### 3.3 INI 配置文件（多规则）

```ini
[common]
server_addr = SERVER_IP
server_port = 8080
token = <令牌>

# 也兼容 bind_addr / bind_port / auth.token / local_addr 别名及行内注释
[ssh]
type = tcp
local_ip = 127.0.0.1
local_port = 22
remote_port = 2222

[web]
type = tcp
local_ip = 127.0.0.1
local_port = 8080
remote_port = 18080
```

```bash
stardust tunnel config -c ./tunnel.ini      # 校验并打印解析结果
stardust tunnel run -c ./tunnel.ini         # 启动全部规则（任一规则失败则回滚已启动规则）
```

命令行、输出、日志与界面均不出现任何第三方工具名称。

## 4. 验证结果

| 验证项 | 脚本 | 结果文档 |
|---|---|---|
| 群聊 200 条压测 + 离线信箱 SLA（含优质节点中继密文缓存与离线投递） | `bench/stress_social.py` | `docs/BENCH_SOCIAL_STRESS.md` |
| 万级文件同步 + CDC 增量 + 文件语义 | `bench/bench_sync_10k.py` | `docs/BENCH_SYNC_STRESS.md` |
| 单元测试（含 tunnel mux 回环、CDC 块复用、INI/-L 解析） | `cargo test --workspace` | 全部通过 |