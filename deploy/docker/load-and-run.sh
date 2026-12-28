#!/usr/bin/env sh
# 星尘之网 · 内网 Web 版（Docker 离线包一键加载并启动）
# 用法：在解压后的 stardust-net-intranet-web-docker 目录里执行
#   STARDUST_WEB_TOKEN='<强随机管理令牌>' ./load-and-run.sh
# 脚本会：加载镜像 tar.gz → 打上 compose 需要的镜像标签 → docker compose up -d
set -eu
DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$DIR"
VERSION="${STARDUST_VERSION:-$(ls stardust-net-image-*.tar.gz 2>/dev/null | head -n1 | sed -e 's/^stardust-net-image-//' -e 's/\.tar\.gz$//')}"
[ -n "$VERSION" ] || { echo "未找到 stardust-net-image-*.tar.gz，请在解压后的目录里运行" >&2; exit 1; }
[ -f "stardust-net-image-${VERSION}.tar.gz" ] || { echo "缺少 stardust-net-image-${VERSION}.tar.gz" >&2; exit 1; }
if [ -z "${STARDUST_WEB_TOKEN:-}" ]; then
  echo "请先设置管理员令牌：STARDUST_WEB_TOKEN='<强随机值>' ./load-and-run.sh" >&2
  exit 1
fi
echo "[1/3] docker load stardust-net-image-${VERSION}.tar.gz"
docker load -i "stardust-net-image-${VERSION}.tar.gz"
echo "[2/3] tag image -> ghcr.io/hktalent/stardust-net:${VERSION}"
docker tag "stardust-net:${VERSION}" "ghcr.io/hktalent/stardust-net:${VERSION}"
echo "[3/3] docker compose up -d"
[ -f .env ] || cp .env.example .env
STARDUST_VERSION="$VERSION" STARDUST_WEB_TOKEN="$STARDUST_WEB_TOKEN" docker compose -f docker-compose.yml up -d
IP="$( (hostname -I 2>/dev/null | awk '{print $1}') || true )"
[ -n "$IP" ] || IP="<本机局域网IP>"
echo "已启动：管理员控制台 http://$IP:9787/?token=$STARDUST_WEB_TOKEN"
echo "手机 / 移动端访问：http://$IP:9787/mobile"
echo "新增用户令牌：docker exec -it stardust-net stardust --data-dir /data web-user add <用户名>"
