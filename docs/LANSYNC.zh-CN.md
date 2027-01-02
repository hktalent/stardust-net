# 同网络直连同步（LAN Sync，非 P2P）

> 适用：把本机某个目录与 **家里 NAS / 局域网内另一台电脑** 的目录做双向同步与备份，不依赖 P2P、gossip、公共 relay、域名或公网。

## 1. 先回答：NAS 上要不要跑实例？

两种做法都可行，推荐第一种：

| 方案 | 做法 | 优点 | 局限 |
|---|---|---|---|
| **A. NAS 上跑一个轻量直连服务（推荐）** | NAS 上运行 `stardust lansync serve --dir /volume1/backup/xxx --token <口令>`（Docker 或二进制均可），本机运行 `stardust lansync sync --dir ~/work --peer http://NAS_IP:9791 --token <口令>` | 无需在 NAS 上装完整节点/守护进程/子模块；NAS 侧有 BLAKE3 校验、原子落盘、覆盖前版本快照、删除进回收站；重复同步只算变化文件；断线重试简单 | 明文 HTTP（仅限可信局域网；跨公网请走 VPN / 隧道 / HTTPS 反代） |
| **B. 用本项目 P2P `sync` 子模块** | 两台都运行完整 `stardust` 节点并加载 `sync` 子模块，用目录 ID + 同步密码配对 | 端到端加密、跨公网 NAT 打洞、块级增量 | NAS 上要常驻完整节点（资源占用更大），首次配对要走 gossip/发现，排查成本高 |
| **C. 把 NAS 共享挂载成本地目录** | SMB/NFS 挂载 `/Volumes/nas`，再用 `sync add` 把本地目录和挂载目录当两个普通目录同步 | 不需要在 NAS 跑任何东西 | 网络盘 mtime/权限/断线语义差、容易误判冲突、覆盖前无服务端版本快照 |

**结论**：想在 NAS 上"什么都不装"做不到真正的双向自动备份；最省事的是 **A**（一个静态二进制或一条 `docker run` 即可，不启动守护进程）。本仓库新增的 `lansync` 命令就是为这个场景实现的：非 P2P、同网络直连、双向备份/同步。

## 2. 快速上手

### 2.1 NAS 侧（Docker，一条命令）

```bash
docker run -d --name stardust-lansync --restart unless-stopped \
  -p 9791:9791 \
  -v /volume1/backup/stardust:/sync \
  --user "$(id -u):$(id -g)" \
  --entrypoint /opt/stardust/stardust \
  ghcr.io/hktalent/stardust-net:latest \
  lansync serve --dir /sync --listen 0.0.0.0:9791 --token '换成你的至少8位口令' --name home-nas
```

- 镜像内已带 `stardust` 二进制；用 `--entrypoint` 绕过默认 Web 控制台入口，不启动守护进程与子模块。
- 挂载目录的属主需允许容器用户写入（上面的 `--user` 让容器以宿主机当前用户身份运行；也可提前 `chown`）。
- 群晖/威联通 DSM 的路径通常是 `/volume1/...`，按实际修改；只读备份加 `--read-only`。

### 2.2 NAS 侧（不用 Docker，systemd 用户服务）

```ini
# ~/.config/systemd/user/stardust-lansync.service
[Unit]
Description=Stardust LAN Sync (non-P2P)
After=network-online.target

[Service]
ExecStart=%h/bin/stardust lansync serve --dir /home/user/nas-backup --listen 0.0.0.0:9791 --token 换成你的口令 --name home-nas
Restart=always

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload && systemctl --user enable --now stardust-lansync
```

（没有 systemd 的 NAS 可用 `nohup stardust lansync serve ... &` 或任务计划；路由器上也可以跑，挂载 USB 盘即可。）

### 2.3 本机（macOS / Linux / Windows）

```bash
# 查看对方服务信息
stardust lansync info --peer http://192.168.1.50:9791 --token '你的口令'

# 演练：只看计划，不落盘
stardust lansync sync --dir ~/work/project --peer http://192.168.1.50:9791 --token '你的口令' --dry-run

# 首次双向同步
stardust lansync sync --dir ~/work/project --peer http://192.168.1.50:9791 --token '你的口令'

# 持续同步（每 30 秒一轮，含删除传播）
stardust lansync sync --dir ~/work/project --peer http://192.168.1.50:9791 --token '你的口令' --watch 30 --delete
```

`sync` 也可以放进 `cron` / `launchd` / Windows 任务计划，每次运行就是一轮完整同步。

## 3. 同步语义

| 场景 | 默认（双向，不加 `--delete`） | 加 `--delete` |
|---|---|---|
| 仅本机有、NAS 没有 | 上传到 NAS | 若与上次同步内容一致（说明是 NAS 删了它）→ 本机移入 `.stardust-lan/trash/`；否则上传 |
| 仅 NAS 有、本机没有 | 下载到本机 | 若与上次同步内容一致（说明是本机删了它）→ 远端移到 `.stardust-lan/trash/<ts>/`；否则下载 |
| 两边都有、内容相同 | 不变（不重算/不传输） | 不变 |
| 两边都有、内容不同 | 修改时间（mtime）新者胜；旧内容先归档到败方 `.stardust-lan/versions/<ts>/` 再覆盖 | 同左 |
| 两边都没有 | 清掉状态记录 | 同左 |

- 单向模式：`--mode push`（本机为准，只上传/覆盖远端；配合 `--delete` 会把远端多出的文件删进回收站）、`--mode pull`（NAS 为准，只下载；不删本机多余文件，除非 `--delete` 且该文件自上次同步后未改）。
- **不会丢数据**：任何覆盖/删除前，旧内容先归档；服务端版本保留最近 30 批，本机同样保留归档与回收站。清理 `.stardust-lan/` 即可释放空间。
- **完整性**：上传带 `X-Stardust-Hash`（BLAKE3），服务端边写边算，落盘前校验；下载后本地校验哈希与长度；先写 `.stardust-lan/tmp/` 临时文件再原子 rename。
- **增量**：本机与 NAS 各自缓存 `path + size + mtime → hash`，未变化的文件不重复哈希；只传输内容不同的文件。
- **不参与同步**：`.stardust-lan/`、`.stardust-lan-tmp-*`、`.DS_Store`、`Thumbs.db`、`desktop.ini`、符号链接、设备/管道文件。子目录与空目录按文件路径自动创建。
- **元数据**：保留 mtime 与 Unix 权限位（Windows 侧忽略权限位）。

## 4. 安全说明

- `serve` 必须提供 ≥8 位的 `--token`（不传则随机生成并打印）；所有 `/v1/*` 接口（含清单与文件）都要校验 `X-Stardust-Token`，比较为常量时间实现；错误口令返回 401。
- 路径校验：拒绝绝对路径、`..`、反斜杠、控制字符、空段与 `.stardust-lan` 保留目录；上传只允许写入根目录内；不跟随符号链接。
- 服务端只支持 HTTP 明文（设计目标为可信局域网）。**不要把 9791 直接映射到公网**；跨城/公网使用请走 WireGuard/Tailscale/SSH 隧道，或在本机用 nginx/Caddy 做 HTTPS 反向代理后仅暴露 HTTPS。
- `--read-only`：NAS 侧只读（只能被下载，拒绝 PUT/DELETE），适合"只备份不删除"的归档盘。
- 服务端不执行任何外部命令、不解析客户端传入的路径外目标；上传大小上限 16 GiB（`DEFAULT_MAX_FILE_BYTES`）。

## 5. 数据布局

```
<同步目录>/
├── 你的文件...                      # 真实文件，直接可见
└── .stardust-lan/
    ├── state.json                  # 本机：上次同步状态（peer、path→size/mtime/hash）
    ├── index-cache.json            # 服务端：清单哈希缓存
    ├── tmp/                        # 传输中的临时文件
    ├── versions/<时间戳>/<路径>     # 覆盖前的旧版本快照
    └── trash/<时间戳>/<路径>        # --delete 传播删除的文件
```

## 6. Web 状态面板（实时进度 + 块状态图）

`lansync serve` 自带一个只读状态面板（单文件内嵌 HTML/JS，无外链资源）：

- 打开 `http://<NAS-IP>:9791/`，首次会提示输入同步口令（`--token` 或环境变量 `STARDUST_LANSYNC_TOKEN` 的值），口令只存在浏览器 localStorage；也可直接带 `?token=...` 打开。HTML 本身不含数据，所有 `/v1/*` 数据接口仍需口令。
- 面板内容：本地文件数/总大小、对方文件数/总大小、**总体同步率**、**本次传输进度**（文件数与字节数百分比）、实时速率与预计剩余时间、当前阶段、失败次数/删除数/耗时。
- **块状态图**：把"本地目录 + 本次待下载文件"按字节顺序映射为 2048 个块（每个文件占一段连续块），颜色区分：绿=已一致、灰=待传输、橙=传输中、蓝=本次已完成、红=失败；鼠标悬停显示块编号、状态与字节范围。
- 每次 `lansync sync` 运行期间每 0.7 秒向服务端 `POST /v1/report` 上报一次进度（失败不影响同步本身），页面每秒轮询 `GET /v1/status` 刷新。
- 命令行查看：`stardust lansync status --peer http://<NAS-IP>:9791 --token <口令>`（返回最近一次进度摘要与面板地址）。
- 多台电脑共用同一个 `serve` 时，面板显示"最近一次上报"的那台机器的同步进度。

## 7. HTTP 接口（v1）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/` | 状态面板 HTML（不含数据，免口令） |
| GET | `/v1/status` | 状态面板数据：服务信息、最近一次目录扫描统计、最近一次同步进度（需口令） |
| POST | `/v1/report` | 同步客户端上报实时进度 JSON（需口令，仅保存在内存） |
| GET | `/v1/info` | 服务名、版本、文件数/总字节、只读标记 |
| GET | `/v1/manifest` | 全部文件清单 `[{path,size,mtime_ms,hash,mode}]`（最大 512 MiB JSON） |
| GET | `/v1/file?path=<urlencoded>` | 下载文件（响应头 `X-Stardust-Hash / Mtime-Ms / Mode`） |
| PUT | `/v1/file?path=..&mtime_ms=..&mode=..` | 上传（`Content-Length` 必填，`X-Stardust-Hash` 校验）；覆盖前自动归档 |
| POST | `/v1/delete?path=..` | 删除（移入服务端回收站） |

## 8. 已知限制 / 后续可加

- 明文 HTTP（可信局域网假设）；未做多用户/多令牌与目录级权限。状态面板的进度上报不做持久化，`serve` 重启后清空（下次同步会重新上报）。
- 清单一次性返回 JSON（十万级文件时体积较大，客户端上限 512 MiB；25 万文件约 70 MB）。
- 单文件串行流式传输，无 Range 断点续传（中断后重传整个文件）；并发只作用于多文件之间。
- 不做三方合并：同一文件两边同时修改时按 mtime 新者胜，旧版本进归档。
- 不监听文件系统事件：通过 `--watch N` 轮询或由系统计划任务触发；后续可接 FSEvents/inotify。
