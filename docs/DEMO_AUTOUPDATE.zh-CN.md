# 线上 Demo 自动更新（sdn.51pwn.com）

目标：向 GitHub `main` 推送后，线上 demo 自动拉取、重建镜像、刷新站点并重启，无需手工 `docker compose build/up`。

## 组成

- `scripts/demo-autoupdate.sh`
  - `once`：检查一次并按需更新；`watch`：每 30 秒轮询（launchd 使用）。
  - 流程：`git fetch origin main` → 对比 `deploy/demo/.autoupdate/deployed-sha` → 干净工作区直接快进合并；工作区脏或历史分叉时在固定 detached worktree（默认 `/tmp/stardust-demo-src`）构建，不动开发者当前检出。
  - 构建前把当前镜像打标 `stardust-net-demo:rollback`；`docker compose build stardust` →（工作区即主仓库时）尽力执行 `scripts/build-demo.sh` 刷新静态插件分发包 → `docker compose up -d --force-recreate --no-build`。
  - 健康检查：`http://127.0.0.1:9788/healthz` 与 `http://127.0.0.1:9788/`（最多 90 秒）；成功写入 deployed-sha / deployed-info，失败自动回滚旧镜像并记录失败版本，同一 SHA 15 分钟内不重复构建（冷却）。
  - 文件锁防止并发；日志 `deploy/demo/.autoupdate/autoupdate.log`（目录已 gitignore）。
- `scripts/demo-autoupdate-install.sh`
  - 生成 `~/Library/LaunchAgents/com.stardust-net.demo-autoupdate.plist`（RunAtLoad + KeepAlive，绝对路径在安装时写入，不入库），`launchctl bootout/bootstrap` 生效。
  - `--uninstall` 卸载。
- 环境变量可调：`DEMO_AUTOUPDATE_POLL`（默认 30 秒）、`DEMO_AUTOUPDATE_BRANCH`、`DEMO_AUTOUPDATE_HEALTH_URL`、`DEMO_AUTOUPDATE_WORKTREE`、`DEMO_AUTOUPDATE_FAIL_COOLDOWN`（默认 900 秒）。

## 使用

```bash
scripts/demo-autoupdate-install.sh          # 安装 launchd 守护（立即开始监视并触发首次更新）
scripts/demo-autoupdate.sh once             # 手工检查一次（launchd 已在跑时会因文件锁跳过，可先停掉）
scripts/demo-autoupdate-install.sh --uninstall
tail -f deploy/demo/.autoupdate/autoupdate.log
cat deploy/demo/.autoupdate/deployed-info   # 已部署 commit、时间、镜像 ID
```

## 说明与边界

- 自动更新只针对本机部署的 demo（docker compose 项目 `stardust-demo`）；若 demo 迁移到别的服务器，需在该机器上克隆仓库并执行一次 `scripts/demo-autoupdate-install.sh`（macOS launchd）或把 `scripts/demo-autoupdate.sh watch` 交给 systemd/supervisor。
- Docker 镜像内已完成主程序与全部子模块的 Linux 编译，因此自动更新不依赖宿主机 Rust 工具链；仅静态插件分发包（`deploy/demo/site/stardust`）刷新依赖宿主机构建，失败只记 WARN，不回滚镜像。
- 首次构建耗时取决于 Docker 缓存（完整编译约数分钟）；后续增量构建更快。
