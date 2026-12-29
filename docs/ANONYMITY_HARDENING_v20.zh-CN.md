# v20 · 高匿通信加固与匿名频道洋葱化

面向目标：在 v19 洋葱电路（逐跳 X25519 临时密钥 + 端到端双向密钥，默认 3 跳随机中继）基础上，补齐“报文长度、时序、重放、资源滥用、身份泄漏”五类匿名性短板，并把匿名频道从“签名 gossip 广播”切换为真正的洋葱电路点对点投递。

## 1. 恒定分桶填充（隐藏真实报文长度）

- 位置：`crates/core/src/anonymity.rs`，`pad_plain` / `unpad_plain` / `pad_bucket`。
- 规则：明文前加 4 字节大端长度，再零填充；**最终密文长度恰好等于桶大小**（已计入 AES-GCM 16 字节标签）。
- 桶：`512 B / 2 KB / 8 KB / 32 KB / 128 KB / 512 KB`；超过 512 KB 按 512 KB 向上取整；单条明文上限 `PAD_MAX_PLAIN = 1 MB`。
- 覆盖范围：逐跳加密（FORWARD / RETURN）、端到端请求信封、端到端回复信封全部走同一套填充。
- 效果：中继与外部观察者只能看到“桶”的大小；例如 5 字节、300 字节、480 字节的明文，密文长度完全一致（512 B 桶）。接收端校验长度前缀，篡改会被拒绝。
- 已知边界：桶边界本身仍泄露“量级”（属于固定分桶方案固有限制，不追求恒定速率/恒定尺寸流量伪装）。

## 2. 幂等投递 / 防重放缓存

- 位置：`handle_deliver_stream`，核心状态 `anon_deliver_cache`（`Mutex<HashMap<信封 BLAKE3, (回复 JSON, 时间 ms)>>`）与 `anon_replay_hits`。
- 发送侧：`send_anon` 只在开始时生成**一个** E2E 信封；4 次换路重试复用同一密文（避免重试导致接收方重复收到同一条消息）。
- 接收侧：同一信封哈希在 10 分钟内再次到达时，**不重复派发**，直接复用上次回复 JSON 并用 `e2e_reply_key` 重新封装加密回复（回包丢失时发送方重试也能拿到成功结果）。
- 清理：超过 10 分钟或条目超过 512 条时按时间淘汰最旧记录。
- `anon_status` 新增 `replay_hits`、`active_relays`、`padding`、`jitter_ms` 字段，可用于观测。

## 3. 中继限流与时序抖动

- 并发上限 `MAX_CONCURRENT_RELAYS = 64`：`handle_relay_stream` 入口原子占位，超限直接重置流并记录日志，防止被当成无限转发放大器；用 RAII guard 保证任何退出路径都会释放计数。
- 每跳转发前随机延迟 `0..120 ms`（`RELAY_JITTER_MS`），打乱逐跳时序，增加端到端时序关联分析的难度；正常请求仍远低于 RPC 超时。

## 4. 匿名频道改为洋葱电路投递（不再签名广播）

v19 及之前：匿名频道虽然隐藏频道名与昵称，但消息仍经**签名 gossip** 广播，网络层直接暴露真实节点 ID。v20 改为：

- 发送（`plugins/social/src/lib.rs` `cmd_send`）：
  - 匿名频道消息不再调用 `eff_gossip_send`，改为对 `ch.members` 中每个在线成员逐条发出 `eff_anon_send`（洋葱电路，3 跳），`req_id = anon-<消息 id>-<序号>`。
  - 不进入可靠消息 outbox（避免签名重试泄露身份；传输可靠性由电路层 4 次换路重试 + 接收端幂等缓存负责）。
  - 若当前没有已发现在线成员，**直接报错拒绝发送**，不降级为签名广播。
- 接收（`on_event` → `handle_channel_gossip(..., anon_delivered)`）：
  - 匿名投递消息只接受 `ch.anon` 且非只读、非审批频道；固定以 `from: "anonymous"` 入库（不泄露发送者节点 ID），不写入成员表。
  - **不回签名 ACK**（回 ACK 会以真实身份广播，间接暴露发送者/接收者关系）。
  - 匿名频道里经签名 gossip 到达的 `msg` 一律丢弃（防止降级/身份泄露攻击）。
- 兼容性：匿名频道的 `hi` 存在广播、历史请求仍走 gossip（用于建立成员表和补历史），因此“频道里有谁”仍是可见的；v20 保证的是“消息由谁发出”不可关联。审批制匿名频道（`--approval`）无法在不破坏匿名性的前提下校验成员身份，匿名消息会被拒绝（需改用签名频道或开放匿名频道）。

## 5. 验证

- 单元测试（6 项匿名模块测试，含 2 项新增）：
  - `padding_hides_exact_length_and_roundtrips`：同桶密文等长、跨桶对齐、解密还原、篡改长度前缀被拒。
  - `reply_key_is_deterministic_from_envelope_for_replay_cache`：由信封可确定性推导回复密钥并解开加密回复。
- `cargo test --workspace` 连续 3 轮全过。
- `python3 bench/test_anon_onion.py --bin target/release/stardust`：0 failed（5 节点 3 跳电路、中继不可读、双向加密回复、topic+body 匿名投递）。
- 新增 `python3 bench/test_anon_social.py --bin target/release/stardust`：0 failed。覆盖：孤立匿名频道拒绝发送且不降级；A 发送时 `onion=true, recipients=2`；B/C 收到消息且 `from == "anonymous"`、消息 JSON 不含 A 的节点 ID；B/C/A 均无匿名消息的签名 outbox/ACK 记录；普通频道 `reliable=true` 原路径不受影响。

## 6. 仍未落地（如实说明）

- 未做恒定速率/固定间隔的流量整形（对抗全局被动流量分析需要覆盖流量，代价高，未默认开启）。
- 匿名频道“成员列表”仍来自签名 `hi`，成员身份对频道内节点可见；如需连成员关系一起隐藏，需要另行设计基于令牌的成员匿名协议。
- 匿名投递当前为“发送方逐成员点对点电路”，大群（数百成员）会线性放大电路数量；尚未做批量/多目标电路聚合。
