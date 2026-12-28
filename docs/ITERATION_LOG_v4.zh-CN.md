# v4 落地记录（文档“后续加”收口）

> 日期：2026-12-28。

1. `stardust net probe`：并发探测 `tcp:// tls:// ws:// wss:// icmp://`，返回 kind/ok/ms/detail/error。
2. `config.transport.probe_targets`：每 60 秒后台并发探测并写入 `net doctor` / `status` 的 `transport.probes`。
3. 自动降权：`TransportState::is_slow`（连续失败 >=3 或 EWMA 超 `slow_threshold_ms`）；直连降权时 relay 先行 600ms 再并发直连。
4. 持久化：统计写入 `transport.json`，daemon 启动恢复；`priority` 在诊断中显示 `normal/deprioritized`。
5. 字段扩展动态化：`SD.core.fields.render(field, value)`，全局事件委托处理点击复制/自定义动作。
6. 覆盖字段：`node_id/node_ticket`、`peer`（peers 表/assist/tunnel）、`channel`（social）、`session`（assist）、`service`（tunnel）。
7. tunnel `--allow <node_id,...>`：基于 QUIC 对端身份的节点白名单，与访问密钥叠加校验。
8. 回归：`cargo test --workspace` 全绿（core 45 项、tunnel 5 项其余插件均通过）；`net probe` 本地 TCP/ICMP 实测成功、WS 误端口正确返回非 101。
9. 未实现且不冒充：TCP/KCP/ICMP/WSS 数据承载后端、加密信箱、sync 块级增量、assist WebRTC、流量统计。
