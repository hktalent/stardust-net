# 星尘之网 — 深度设计审查

> English version: [DESIGN_REVIEW.md](DESIGN_REVIEW.md) · 范围：主程序（`stardust`）、子模块（`social / tunnel / sync / dedup / rcm / mplay`）、命令行 / 桌面版（Windows / macOS / Linux）/ Docker 局域网版 / Web 入口 `https://sdn.51pwn.com/` 的联动、同步更新与交付。

状态标记：**[已实现]** 已落地并验证 · **[本轮]** 本轮实现 · **[待办]** 已设计未实现。

---

## 一、架构

**现状（合理）：** 单一静态 Rust 主程序负责身份、加密 P2P（iroh）、gossip 域、blob 存储、流、策略、优质节点路由、升级信任与插件宿主；所有功能都是不能独立运行的 `cdylib` 子模块，自带界面包，只能通过宿主效果指令触达网络；Web 控制台只是守护进程 IPC 上的薄 HTTP 外壳，CLI / 桌面 / Docker / 公网 demo 共用同一个守护进程。

| # | 发现的缺口 | 建议 | 状态 |
| --- | --- | --- | --- |
| A1 | `enabled_plugins` 默认加载全部四个子模块，与“按需加载”矛盾。 | 默认为空；`plugin_list` 暴露内置目录（`available: true`），全新节点可直接点「加载」；首次加载时获取并验真，之后作为用户选择持久化。 | **[本轮]** |
| A2 | `plugin list` 只显示本地 manifest；CLI 只允许 `social/tunnel/sync` 三个名字，`rcm` 无法调用。 | CLI 所有子模块统一经守护进程 `call` 路由（未加载的给出明确错误）；`plugin list` 输出目录 + 每个模块的 `loaded/installed/available/in_whitelist`。 | **[本轮]** |
| A3 | 没有机器可读的模块目录（标题、描述、能力）。 | `plugin_list` 增加 `catalog` 条目：`{name, title, desc, capabilities[], min_core_version, size}`，并在 sdn 提供 `catalog.json` 供控制台与文档使用。 | **[待办]** |
| A4 | ABI v1 没有每个插件的兼容性声明（宿主只校验 ABI 版本号，不校验 `min_core`）。 | 插件 manifest 增加 `min_core_version` + `abi_version`，不满足时拒绝加载并给出可操作提示；ABI v1 只做增量扩展。 | **[待办]** |
| A5 | 优质节点缓存频道目录与版本信息，但不缓存插件二进制/描述符。 | 优质节点缓存插件描述符与已校验构建（P2P offer 已有；增加“我托管哪些插件版本”的描述符 gossip，让冷启动更可靠）。 | **[待办]** |
| A6 | 单进程：有缺陷的第三方 cdylib 运行在守护进程地址空间（panic 可捕获，内存破坏不行）。 | 明确信任模型（只安装 GitHub 清单签发的模块）；可选：第三方模块放到子进程，用同一 ABI 走 IPC。 | **[待办]** |

## 二、主程序功能还缺什么

- **身份可迁移**：加密导出/导入节点身份与数据目录（“把节点从家里电脑搬到笔记本”）。**[待办]**
- **服务托管**：Linux `systemd --user`、macOS `launchd`、Windows 计划任务/服务 + `stardust autostart on|off`；目前只在用时拉起守护进程。**[待办]**
- **健康与诊断**：`stardust doctor`（端口、数据目录权限、relay 可达性、磁盘、时钟偏差、插件 ABI）+ 脱敏日志包。**[待办]**
- **备份恢复**：`stardust backup --out file` / `restore`（配置 + KV + 身份，可选 blob 索引）。**[待办]**
- **时序与重放**：gossip 消息没有单调序号/nonce；增加 per-topic 消息 id + 去重窗口，抵御重放洪泛。**[待办]**
- **可观测性**：管理令牌保护下的指标端点（计数/流量/节点 RTT/直方图）；控制台目前只有快照计数。**[待办]**

## 三、安全

| # | 发现 | 现状缓解 / 建议 | 状态 |
| --- | --- | --- | --- |
| S1 | 更新信任根是 GitHub 账号 + 可选 Ed25519 签名；默认 `RELEASE_PUBKEY_HEX` 为空，完整性依赖 TLS + GitHub 账号。 | 清单是唯一闸门（已强制：sdn/P2P 候选必须匹配 GitHub 清单的 `version`+`blake3`，下载后再校验哈希，失败回滚）。**运维建议：** 配置 `STARDUST_RELEASE_KEY` 并固定 `RELEASE_PUBKEY_HEX`，节点即拒绝未签名清单。 | **[待办：运维]** |
| S2 | 控制台令牌在 URL 查询串（`?token=`）中，可能进入浏览器历史/代理日志。 | 支持 `X-Stardust-Token` 头（已有）；增加一次性换取（`/auth?ticket=` → HttpOnly `SameSite=Strict` Cookie）；文档明确局域网反代 TLS。 | **[待办]** |
| S3 | 局域网模式是明文 HTTP，令牌在局域网链路上可见。 | 文档建议 nginx/Caddy TLS 或 WireGuard/Tailscale；`--lan` 保持显式开启，绑定非回环且无 TLS 时启动打印警告横幅。 | **[待办]** |
| S4 | 登录限速只有固定 150ms 延迟，没有按 IP 配额/锁定。 | 按 IP 令牌桶（如 5 分钟 10 次失败 → 指数延迟 + 临时 429），并支持 CLI 恢复管理员锁定。 | **[待办]** |
| S5 | RCM 以 `<iframe>` 嵌入用户提供的地址，恶意端点可能尝试点击劫持/社工。 | 地址只允许 http/https，控制台严格 CSP + `referrerpolicy="no-referrer"`；建议增加来源徽标与策略白名单。 | **[本轮：基础]** / **[待办：白名单]** |
| S6 | 插件命令是 JSON 字符串 API，没有按命令的能力域。 | 按插件在宿主层强制能力（`net.gossip`、`blob`、`stream`、`fs.plugin_dir`…）；策略已有 `allowed_plugins` 白名单与动作检查。 | **[待办]** |
| S7 | 审计：管理动作（配置/策略/模块加载/升级）只写 `stardust.log`，非结构化。 | 增加 JSONL 审计日志（操作者=管理令牌名 + 动作 + 结果），管理员可查看最近 200 条。 | **[待办]** |
| S8 | 哈希之外的供应链加固。 | 可复现构建、SBOM、固定工具链（`rust-toolchain.toml`）、CI 依赖审查、签名 tag。 | **[待办]** |

## 四、性能、速度与缓存

| # | 发现 | 建议 | 状态 |
| --- | --- | --- | --- |
| P1 | 每次 `plugin load`/升级检查都重新拉 GitHub `checksums.json` 与 sdn 描述符。 | 信任清单与 sdn 描述符加短 TTL（60s）内存缓存，按 URL 键控，`STARDUST_TRUST_CACHE_MS=0` 可关闭；并发加载多个模块只需一次 GitHub 请求。 | **[待办]** |
| P2 | 新模块加载时需要一次网络往返。 | 守护进程启动后后台预取清单（只拉小 JSON，不下载代码），点「加载」时只需下载模块本体。 | **[待办]** |
| P3 | blob 传输：异步、分块、并发多线程（已验证）。 | 控制台展示每次传输进度与并发；按局域网/广域网调优分块；sync/social 复用 blob 缓存。 | **[部分完成]** |
| P4 | 桌面冷启动：本轮起不再预加载任何子模块 → 启动更快、常驻内存更低。 | 在 `docs/VERIFICATION.md` 记录基线；增加 `stardust perf` 自测。 | **[本轮：效果]** / **[待办：量化]** |
| P5 | 控制台资源内联单 HTML（省 RTT，很好）；SSE 流没有背压/队列上限。 | 每连接 SSE 队列设上限（丢最旧并发 `lagged` 事件），防止慢客户端拖垮守护进程。 | **[待办]** |
| P6 | dedup/sync 每次现场遍历文件系统，没有增量扫描缓存。 | 持久化文件索引（路径、大小、mtime、inode、blake3）到 SQLite，增量重扫，限制 I/O 线程。 | **[待办]** |
| P7 | 局域网多用户共用守护进程时缓存天然共享；多容器场景都打 GitHub。 | P1 后单守护进程即单缓存；多容器可把 `STARDUST_PLUGIN_DIST_URLS` 指向内网镜像描述符（完整性仍锚定 GitHub 清单）。 | **[待办]** |

**缓存分层 — 现状与目标**

| 层 | 现在 | 目标 |
| --- | --- | --- |
| 节点目录 / 优质节点 | 优质节点推送，TTL 10 分钟裁剪（已完成） | 重启后持久化 |
| 信任清单（GitHub checksums.json） | 每次加载都拉 | TTL 缓存 + 启动预取（P1/P2） |
| sdn 插件描述符 | 每次加载都拉 | TTL 缓存 |
| 插件二进制 | 缓存于 `<data>/plugins` 并加入 blob store 供 P2P 再分发；升级期间保留回滚副本 | 保留 N-1 版本以支持离线回退 |
| 公开频道目录 | 优质节点缓存并推送给新节点（已完成） | 分页/版本增量更新 |
| 控制台资源 | 内联单 HTML，`Cache-Control: no-store` | 保持不变（体积小、永远最新） |

## 五、按模块独立升级

**已实现：** 清单 schema 1（`kind/name/platform/file/version/size/sha256/blake3`）、GitHub 信任锚、并发收集候选（GitHub Release / sdn / P2P gossip offer，优质节点优先）、必须精确匹配 `version+blake3`、下载后校验、新库加载失败自动回滚、插件二进制回填 blob store 供 P2P 分发、`upgrade check/apply/sign`、CI 5 平台 + 多架构 Docker 发布流水线。

**待补：** beta 预发布通道选择；降级锁定（`STARDUST_PIN_PLUGIN=social=0.1.0`）；可选定时检查并提示用户（绝不静默安装）；控制台展示每个模块的更新日志；配置发布密钥后默认强制签名校验（S1）；被攻破版本的黑名单（吊销列表）。

## 六、易用性

**本轮：** `sdn.51pwn.com` 提供 macOS/Linux（`install.sh`，支持 `--desktop`）与 Windows（`install.ps1`）一键远程安装命令，安装前按 GitHub 发布清单校验 SHA-256/BLAKE3；页面提供点击快捷复制（含非安全上下文回退）；模块卡片显示“未安装 · 加载时按需获取”，目录内模块的「加载」按钮直接可点——全新节点一键按需安装。

**待办：** 首次运行向导（昵称/头像/导入票据）、票据二维码分享、桌面版托盘/菜单栏（打开控制台/退出/自启）、控制台日志查看器、带处置建议的错误码、管理员一键复制“局域网地址+令牌”分发给同事、CLI 错误信息国际化。

## 七、桌面版（Windows / macOS / Linux）× Docker 局域网版 × Web 的联动、同步更新与交付

**一个产品，五条交付通道**

| 通道 | 入口 | 模块来源 | 更新路径 |
| --- | --- | --- | --- |
| 命令行（5 平台） | `install.sh` / `install.ps1` 或 Release 归档 | 按需：GitHub 清单 → GitHub 资产 / sdn / P2P | `stardust upgrade check|apply`，插件相同 |
| 桌面版（macOS `.app`、Linux `.desktop`+启动器、Windows `.bat`+exe） | 双击 → 本地守护进程 + 控制台 `127.0.0.1:9787` → 默认浏览器 | 同上（共用数据目录 `~/.stardust` / `%USERPROFILE%\.stardust`） | 桌面包随安装器/Release 更新；内部主程序与模块走同一自升级 |
| Docker 局域网版（单实例多用户） | `ghcr.io/hktalent/stardust-net:<version>` + `deploy/docker/docker-compose.yml`；用户访问 `http://<局域网IP>:9787/?token=<各自令牌>` | 管理员加载模块，共享节点缓存已校验构建供全员使用；描述符可指向内网镜像 | 更新镜像 tag（watchtower / compose pull）；管理员可在控制台升级模块/主程序 |
| 公网 Web `https://sdn.51pwn.com/` | 落地页 + 在线 demo 控制台（`/console?token=…`）+ 安装脚本 + 插件描述符/二进制分发 | demo 实例模块同样来自发布清单 | 由同一仓库重建，站点目录绑定挂载 |
| GitHub Release | 唯一事实源：5 平台资产、桌面归档、`checksums.json`（+ 可选 `.sig`）、多架构镜像 | 上述所有通道的信任锚 | 推送 `v*` tag → 工作流 |

**联动与同步建议**

1. **身份与数据跨通道可迁移**：所有通道共用同一 `<data>` 布局（`config.json`、`web_users.json`、`plugins/`、`plugin_data/`、blob store）。补 `stardust export/import`，并写明桌面与 Docker 之间迁移数据目录的方法。
2. **Web 是一等客户端而非独立产品**：`sdn.51pwn.com` 承载安装脚本、插件镜像与 demo 控制台，绝不能成为必需服务器——真实流量始终 P2P。
3. **Docker 局域网版共享一个节点**：角色（`admin`/`user`）已实现；建议明确信任边界（“一个局域网节点 = 一个团队，共享社交关系与同步状态”），或按团队拆容器；后续可加按用户的社交/工作区隔离。
4. **更新传播**：tag 只构建一次；GitHub Release 为准；Docker 镜像与安装脚本都由它派生。节点更新插件后回填 blob，其他节点可 P2P 获取（仍须匹配清单）。管理端增加“节点模块版本 + 验真来源”视图。
5. **离线/气隙局域网**：允许管理员预置 `<data>/plugins/*.so` 与本地签名清单（`STARDUST_TRUST_URL=file:///...` 模式已有），需做文档与测试。

## 八、各子模块还需要考虑什么、如何与主程序衔接更好

| 模块 | 下一步要补的 | 与主程序的衔接 |
| --- | --- | --- |
| **social** | 每条消息自动删除（已有）、长期频道的 MLS 类前向保密、由 `trust_report` 驱动的垃圾评分、本地消息搜索索引、桌面推送通知、频道二维码邀请。 | 用 `host.topic("social", …)` 与优质节点频道缓存；在现有 `social` topic 上发管理事件；绝不绕过 `policy_check`。 |
| **tunnel** | 每个服务的鉴权（口令/共享令牌）、可选 TLS 终止、RDP 配置提示、单隧道限速、滥用上报；新映射默认“私有”。 | 用流效果 `stream_open/write/close` + `proto` 标签；桌面版注册 `txxx://` 协议处理；控制台 Net 视图展示活动隧道。 |
| **sync** | 版本历史（保留最近 N 个版本为 blob）、`.stardustignore`、限速、冲突界面、按目录暂停、口令 KDF 升级（Argon2id）与按设备密钥。 | 复用 blob store（内容寻址天然去重）；用 `eff_notify("sync", …)` 推进度；遵守策略白名单与存储配额。 |
| **dedup** | 定时扫描、回收站保留策略（天数/大小）、先预览后硬链接、系统目录排除、跨平台重解析点/符号链接安全提示。 | 纯本地子模块（CLI 可离线直接执行，是“可选本地模块”的参考实现）；扫描报告经 `call dedup …` 暴露给控制台。 |
| **mplay**（新增） | 以按需加载子模块内嵌 mplay 自托管媒体库（默认 `http://127.0.0.1:8737`）；下一步：校验下载 mplay 二进制、经 `tunnel` 访问时可选认证头。 |
| **rcm**（新增） | 内置固定版本的 RCM 服务端二进制下载（校验和验证，或 docker run 助手）；经 `tunnel` 转发时可选认证头；深链 `stardust rcm open <conn-id>`；按用户的 endpoint 白名单策略。 | 按需模块：以可配置 `http(s)` 地址渲染 iframe，`endpoint` 存宿主 KV，严格校验 URL scheme；与所有模块共用 GitHub 清单加载；卸载后标签页彻底消失。 |

**子模块开发通用规范**见双语指南 [PLUGIN_DEV_GUIDE.zh-CN.md](PLUGIN_DEV_GUIDE.zh-CN.md) / [PLUGIN_DEV_GUIDE.md](PLUGIN_DEV_GUIDE.md)。铁律：只写状态机（不引运行时）、校验所有输入、遵守策略、使用宿主 topic/效果指令、中英文案齐全、界面包自包含且作用域隔离。

## 九、优先级路线图（未来两个迭代）

| 优先级 | 事项 | 原因 |
| --- | --- | --- |
| P0 | 配置 Ed25519 发布密钥并固定 `RELEASE_PUBKEY_HEX`；Web 登录按 IP 限流；Docker compose 提供 Caddy/nginx TLS 示例 | 关闭仅剩的两个中高危安全缺口。 |
| P1 | 信任清单 TTL 缓存 + 启动预取；SSE 背压；`stardust doctor` | 感知速度与可靠性。 |
| P1 | `rcm` 模块内置 RCM 服务端引导（校验下载）、endpoint 白名单 | 让 RCM 真正一键可用。 |
| P2 | 服务自启（`systemd --user` / `launchd` / Windows）、托盘应用、身份导出导入、备份恢复 | 桌面产品完整性。 |
| P2 | 插件目录元数据 + 能力域 + JSONL 审计；sync/dedup 增量扫描缓存 | 生态扩展性与企业就绪。 |
| P3 | beta 通道、版本锁定、吊销列表、管理端节点视图 | 大规模运维成熟度。 |
