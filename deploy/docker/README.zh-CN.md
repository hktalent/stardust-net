# 星尘之网 · 内网 Web 版（Docker 单实例，多用户共用）

一个容器 = 一个星尘之网节点实例。局域网内的同事（电脑、平板、手机浏览器）共用这个实例：
管理员令牌拥有完整权限；每位普通用户使用自己的令牌，可以聊天、传文件、转发服务、同步目录，但不能改策略、装卸应用、升级或停掉服务。

## 方式 A：在线镜像（推荐，能访问镜像仓库时）

```sh
cp .env.example .env    # 修改 STARDUST_WEB_TOKEN / STARDUST_WEB_USERS
docker compose up -d
```

镜像：`ghcr.io/hktalent/stardust-net:<版本>`（多架构 `linux/amd64` + `linux/arm64`）。

## 方式 B：离线发行包（断网/纯内网）

发行页下载 `stardust-net-intranet-web-docker-<版本>.tar.gz`，解压后：

```sh
STARDUST_WEB_TOKEN='换成强随机管理令牌' ./load-and-run.sh
```

脚本会 `docker load` 镜像、打 compose 需要的标签并启动。等价手工步骤：

```sh
docker load -i stardust-net-image-<版本>.tar.gz
docker tag stardust-net:<版本> ghcr.io/hktalent/stardust-net:<版本>
STARDUST_VERSION=<版本> docker compose up -d
```

## 访问地址

| 用途 | 地址 |
| --- | --- |
| 管理员控制台 | `http://<服务器局域网IP>:9787/?token=<管理员令牌>` |
| 普通用户 | `http://<服务器局域网IP>:9787/?token=<个人令牌>` |
| 手机 / 移动端引导页（可“添加到主屏幕”） | `http://<服务器局域网IP>:9787/mobile` |

## 给同事分配个人令牌

```sh
docker exec -it stardust-net stardust --data-dir /data web-user add alice
# 输出里会打印 alice 的访问令牌；也可加 --role admin 创建管理员
docker exec -it stardust-net stardust --data-dir /data web-user list
```

或写在 `.env` 的 `STARDUST_WEB_USERS=alice:<token>,bob:<token>:admin`。

## 常用环境变量

| 变量 | 说明 |
| --- | --- |
| `STARDUST_WEB_TOKEN` | 管理员令牌（必改） |
| `STARDUST_WEB_USERS` | 多用户令牌表：`name:token[:admin],...` |
| `STARDUST_WEB_LISTEN` | 容器内监听地址，默认 `0.0.0.0:9787` |
| `STARDUST_WEB_ALLOW_LAN` | 允许非本机来源访问，默认 `1` |
| `STARDUST_UPDATE_CHECK` | `0` 关闭 GitHub 更新检查（断网内网） |

## 移动端

- 每台节点都内置移动端（移动 Web / PWA）：手机打开 `http://<服务器IP>:9787/mobile`，输入服务器地址与令牌，进入控制台后选「添加到主屏幕」。
- 纯 HTTP 内网：iOS 从主屏幕打开即全屏运行；Android 为快捷方式。若需要完整 PWA 离线外壳，前置 nginx + HTTPS 即可。
- 数据都在 `/data` 卷里（`stardust-data`），升级镜像不丢数据。

## 反向代理 / HTTPS（可选）

把 9787 反代到 HTTPS 域名（例如 `https://stardust.example.internal`）时，保留 `Upgrade` / `Connection` 头（SSE 事件流需要关闭代理缓冲，`proxy_buffering off;`），大文件上传调大 `client_max_body_size`。
