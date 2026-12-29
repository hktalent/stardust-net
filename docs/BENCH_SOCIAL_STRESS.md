# 社交可靠消息层压力验证（自动生成）

环境：本机回环、临时数据目录、全部合成数据；`bench/stress_social.py` 实测。

| 项目 | 耗时/结果 | 细节 | 状态 |
|---|---|---|---|
| 群聊连发 200 条（A→B） | 发送 11.72s · 收齐 0.54s | 唯一消息 200 · 总消息 200 | OK |
| 可靠层 ACK（200 条） | ack_rate=1.0 avg=4403ms max=7217ms | retries=185 outbox_pending=0 | OK |
| 离线兜底转入信箱（B 离线） | 27.7s | outbox_mailbox=2 mailbox_queued_total=2 | OK |
| 优质节点 Q 信箱中继缓存密文信封 | — | relay_cached=2 | OK |
| 离线消息经信箱投递 + ACK 全流程 | B 上线后 2.2s 收齐 · 全流程 69.4s | Q 缓存密文 2 封 → acked_total=202 outbox=0 | OK |

说明：离线兜底 SLA 为「Gossip 每 2s 重试，30s 或 8 次未 ACK 自动转入优质节点加密信箱，有效期 7 天；对方上线解密后回 ACK 并清空发件箱」。
