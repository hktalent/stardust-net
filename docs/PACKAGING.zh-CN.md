# 发行版本与打包工作流（v15）

支持的版本：**桌面版**（Windows / macOS / Linux）、**内网 Web 版**（原生启动包 + Docker 单实例多用户）、**移动端**（移动 Web / PWA），外加**命令行版**。

## 1. 版本矩阵

| 版本 | 平台 | 产物 | 入口 |
| --- | --- | --- | --- |
| 桌面版 | Windows / macOS（x86_64 + arm64）/ Linux（x86_64 + arm64） | `stardust-net-desktop-<platform>.app.zip`（macOS）`/.tar.gz`（Linux）`/.zip`（Windows） | macOS 双击 `星尘之网.app`；Linux `./install.sh` 后应用菜单启动；Windows 双击 `Stardust Net.bat` |
| 内网 Web 版（原生包） | 5 个平台 | `stardust-net-intranet-web-<platform>.tar.gz|.zip` | `./start-intranet-web.sh` 或 `Start Intranet Web.bat`；监听 `0.0.0.0:9787 --lan`，首启生成 `data/intranet-web-admin.token` |
| 内网 Web 版（Docker） | linux/amd64、linux/arm64（在线镜像）；linux/amd64（离线包） | `ghcr.io/hktalent/stardust-net:<ver>`；`stardust-net-intranet-web-docker-<ver>.tar.gz`（`docker save` 镜像 + compose + `.env.example` + `load-and-run.sh` + README） | `docker compose up -d` 或 `STARDUST_WEB_TOKEN=... ./load-and-run.sh` |
| 移动端（移动 Web / PWA） | iOS Safari、Android Chrome/Edge、任意手机浏览器 | 节点内置：`/mobile`、`/m`、`/manifest.webmanifest`、`/sw.js`、`/icons/*`、`/apple-touch-icon.png`；独立静态包 `stardust-net-mobile-<ver>.zip` | 手机打开 `http://<节点>:9787/mobile` → 填服务器地址 + 令牌 → 添加到主屏幕 |
| 命令行版 | 5 个平台 | `stardust-net-cli-<platform>.tar.gz|.zip` | `stardust --help` |

每个平台同时产出被 `checksums.json` 与自升级消费的规范资产：`stardust-<platform>[.exe]`、`libstardust_plugin_<name>-<platform>.<so|dylib|dll>`（7 个子模块：`assist dedup mplay rcm social sync tunnel`）。

## 2. 移动端（移动 Web / PWA）实现要点

- 核心内嵌资源：`crates/core/src/assets/{mobile.html,manifest.webmanifest,sw.js,icon.svg,icon-192.png,icon-512.png,icon-maskable-512.png,apple-touch-icon.png}`。
- 路由（免令牌，静态外壳）：`/mobile`（`/m`、`/mobile.html`）、`/manifest.webmanifest`、`/sw.js`（`Cache-Control: no-cache` + `Service-Worker-Allowed: /`）、`/icons/*`、`/apple-touch-icon.png`。
- Service Worker 只缓存静态外壳（`/`、`/footer.js`、manifest、图标），**所有 `/api/*` 请求一律绕过缓存**；缓存名带版本号，升级后旧缓存自动清理。
- 控制台响应式（`@media (max-width:860px)`）：侧边栏变成抽屉（☰ 按钮 + 遮罩）、卡片单列、表格横向滚动、输入框 16px 防 iOS 缩放、`env(safe-area-inset-*)` 适配刘海屏、底部公共 footer 横向滚动。
- 限制如实说明：纯内网 HTTP 下 iOS「添加到主屏幕」可全屏运行，Android 为快捷方式；Service Worker 离线外壳只在 HTTPS 或 localhost 注册生效。

## 3. 打包脚本

| 脚本 | 作用 |
| --- | --- |
| `scripts/ci-package.sh <platform> <target> <linux|macos|windows> <version> <out-dir>` | 规范资产 + CLI + 桌面 + 内网 Web（内嵌 `mobile/` 静态资源，调用 `ci-package-mobile.sh - <dir>`） |
| `scripts/ci-package-mobile.sh <version> <out-dir|-> [unpacked-dir]` | 移动端静态 PWA 包 `stardust-net-mobile-<version>.zip`（`index.html`、`manifest.webmanifest`、`sw.js`、`icons/`、`README.txt`） |
| `scripts/make-macos-app.sh` | macOS 自包含 `星尘之网.app` |
| `deploy/docker/load-and-run.sh` | 离线 Docker 内网 Web 包：`docker load` → 打标签 → `docker compose up -d` |

## 4. GitHub Actions（`.github/workflows/release.yml`）

`resolve` → `build`（5 平台矩阵：CLI + 桌面 + 内网 Web + 规范资产 + 冒烟）→ `mobile`（移动端 PWA 包）→ `docker`（多架构推送 GHCR/可选 Docker Hub + 离线内网 Web Docker 包）→ `release`（下载全部 artifact，校验各版本产物齐全，生成 `checksums.json`，可选 Ed25519 签名，发布 Release）。

触发：推送 `v*` tag，或 `workflow_dispatch` 输入版本号。

本地验证：

```bash
bash -n scripts/ci-package.sh scripts/ci-package-mobile.sh
bash scripts/ci-package-mobile.sh 0.1.0 /tmp/sd-mobile-out
STARDUST_BIN_DIR=target/release bash scripts/ci-package.sh x86_64-apple-darwin x86_64-apple-darwin macos 0.1.0 /tmp/sd-stage
```
