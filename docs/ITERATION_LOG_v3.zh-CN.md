# v3 连续 10 轮自查迭代记录

> 日期：2026-12-28。对应提交：本轮 v3 改动。

1. **竞品差距盘点**：对齐 Tailscale/frp（传输）、Signal/Matrix（社交）、RustDesk（协助）、Syncthing（同步），产出 `COMPETITOR_GAP_PLAN.zh-CN.md`，明确哪些能力只做规划、不冒充可用。
2. **传输抽象落地**：新增 `crates/core/src/transport.rs`，协议描述 + 路径竞速 + RTT 统计；`net doctor`/`status` 可观测。
3. **直连/relay 并发竞速**：`connect_best` 对仅 IP 地址与含 relay 地址并发拨号，先成功者胜出，失败回退完整地址长超时。
4. **业务接入**：`effects::bridge_one` 改用 `connect_best`，日志记录 `P2P 链路选中 <kind>`。
5. **配置与校验**：`config.json.transport`（`race_direct_relay/race_timeout_ms/slow_threshold_ms`），`config_set` 范围校验。
6. **隐私界面**：仪表盘节点 ID/节点票据默认隐藏，侧栏不显示节点 ID。
7. **字段扩展注册表**：`SD.core.fields.register(field, def)` 支持同字段多子模块注册、悬停说明、点击复制/自定义动作、卸载自动清理。
8. **assist 接入**：为 `node_id`/`node_ticket` 注册复制与使用说明，验证多个扩展不冲突。
9. **回归测试**：transport 单元测试 3 项、tunnel 兼容性测试 1 项；`cargo test --workspace` 全绿。
10. **文档迭代**：更新架构评审文档并新增竞品差距计划与迭代日志；未完成项明确留待 v4（TCP/KCP/ICMP/WSS 后端、加密信箱、sync 块级增量、assist WebRTC）。

## 未完成风险

- 当前真实可用的传输路径只有 `quic_direct` 与 `quic_relay`；`tcp/kcp/icmp` 仅为协议矩阵预留位，必须实现后端后才可标记 available。
- 直连/relay 竞速在只有单一路径地址时退化为普通连接。
- `slow_threshold_ms` 目前仅用于诊断口径，自动降权调度留待 v4。
