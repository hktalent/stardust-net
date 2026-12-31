# 公网 Demo 安全自评与加固

适用范围：`https://sdn.51pwn.com/`（`deploy/demo/`，对外入口仍是本机 `127.0.0.1:9788`）。

## 风险结论

1. **公开令牌 = 管理权限（高风险，已修复）**：Demo 控制台令牌写在公开页面里，原先持有它即可调用 `plugin_load` / `plugin_update` / `plugin_fetch` / `config_set` / `policy_*` / `stop` 以及任意子模块命令（如 assist 拉起 helper、tunnel 暴露端口）。令牌本身无法保密，因此不能把令牌当作边界。
2. **容器与宿主隔离（已加固）**：Demo 已完整运行在 Docker 中，不挂载宿主机目录或 Docker Socket；本次继续收紧为只读根文件系统、`cap_drop: ALL`、`no-new-privileges`、tmpfs、PID/内存/CPU 限额，对外的 `127.0.0.1:9788 → 容器 8080` 保持不变。
3. **边缘层滥用（已缓解）**：Nginx 对 `/api/` 增加限速与并发限制，并直接拒绝 `/api/social/send-file` 上传；核心层同样拒绝，不能通过直连容器端口绕过。

## 纵深防御

- **Web 层**：`STARDUST_DEMO_READONLY=1` 时只允许只读 RPC 白名单与各子模块只读命令；写操作、插件装卸/更新、策略修改、守护进程停止、文件上传均返回 403。
- **核心层**：`RuntimeHandle::dispatch_ipc` 再次执行同一只读护栏，避免绕过 HTTP 直接调用 IPC。
- **子模块命令**：默认拒绝，仅放行查询类命令（例如 social 的 `channels`/`messages`、sync 的 `status`/`list`、tunnel 的 `services`、assist 的 `sessions`）。
- **容器层**：非 root 用户运行（uid 10001）；只读根文件系统；`/tmp`、`/run` 使用受限 tmpfs；丢弃全部 capability；限制进程数/内存/CPU。
- **网络层**：仅绑定宿主机回环 `127.0.0.1:9788`，由既有隧道/反代对外；容器不发布 P2P 或 IPC 端口。
- **公网手机远程配对（`/m` 与 `/api/remote/`）**：Demo 只提供进程内、无磁盘的编号配对中继，转发 WebRTC 信令与白名单内的远程协助接口（`/rtc/*`、`/input`、`/clipboard`、`/config`、`/frame`、`/health`），不执行命令、不代理任意 URL；家里电脑的本地助手对 `/file` 等文件接口返回 403。Nginx 对 `/api/remote/` 单独限速（6 次/秒，突发 30，单请求体 2MB，轮询读超时 120 秒），中继限制房间数 800、单房间 16 个加入方、单信封 1MB、主人离线 45 秒即清理，且不记录编号或令牌。编号是可被猜测的短期房间号而非强认证，因此只用于“知道编号的人临时看到主人桌面”的场景；演示环境不应用于长期无人值守的公司电脑。

## 残余风险与建议

- Demo 令牌公开是演示体验的设计取舍；只读护栏生效后，令牌泄露不再能改变节点状态或执行宿主机操作。
- 自动更新链路会从 `origin/main` 构建并部署；仓库写权限仍是最高信任根，建议持续保护 GitHub 账号与发布密钥（最小权限、2FA、密钥轮换）。
- 若未来需要 Demo 开放写操作，应改为独立临时会话/沙箱实例，而不是放开现有只读护栏。
