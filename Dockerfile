# syntax=docker/dockerfile:1
# ---------------------------------------------------------------------------
# Stardust Net — Docker image (Intranet Web edition: single instance, many LAN
# users; also used for the public demo https://sdn.51pwn.com)
#
# Editions: Desktop (Windows/macOS/Linux) · Intranet Web (this image + native
# launcher packages) · Mobile (mobile web / PWA served by every node at /mobile)
#
#   builder : Debian bookworm + Rust (installed through rsproxy mirror) compiles
#             the core binary and the four submodule cdylibs for linux/<arch>.
#   runtime : Debian bookworm slim with the core binary + submodule libraries.
#             The entrypoint initialises a fresh node, installs the bundled
#             submodules into the data directory and starts the local web
#             console (`stardust web`).
#             Default: loopback only, fronted by nginx in the demo compose.
#             LAN mode: STARDUST_WEB_ALLOW_LAN=1 + STARDUST_WEB_LISTEN=0.0.0.0:9787
#             (+ STARDUST_WEB_USERS / web_users.json) lets one container serve
#             many LAN users, each with their own token/role.
#
# Build (demo):  docker compose -f deploy/demo/docker-compose.yml build
# Build (LAN):   docker build -t stardust-net:local .
# CI publishes multi-arch (linux/amd64 + linux/arm64) images on version tags:
#   ghcr.io/hktalent/stardust-net:<version>|latest
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS builder

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_DIST_SERVER=https://rsproxy.cn \
    RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup

ENV PATH=/usr/local/cargo/bin:$PATH
RUN set -eux; \
    sed -i -e 's|deb.debian.org|mirrors.aliyun.com|g' -e 's|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list 2>/dev/null || true; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl build-essential pkg-config; \
    rm -rf /var/lib/apt/lists/*; \
    curl -fsSL --retry 5 --retry-delay 3 https://rsproxy.cn/rustup-init.sh -o /tmp/rustup-init.sh; \
    sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain stable; \
    rm -f /tmp/rustup-init.sh; \
    cargo --version

WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release \
      -p stardust-net \
      -p stardust-plugin-social \
      -p stardust-plugin-tunnel \
      -p stardust-plugin-sync \
      -p stardust-plugin-dedup \
      -p stardust-plugin-rcm \
      -p stardust-plugin-mplay \
      -p stardust-plugin-assist \
 && mkdir -p /out \
 && cp target/release/stardust target/release/libstardust_plugin_*.so /out/

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN sed -i -e 's|deb.debian.org|mirrors.aliyun.com|g' -e 's|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list 2>/dev/null || true \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl python3 \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin stardust \
 && mkdir -p /data /opt/stardust/plugins \
 && chown -R stardust:stardust /data

COPY --from=builder /out/stardust /opt/stardust/stardust
COPY --from=builder /out/libstardust_plugin_social.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_tunnel.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_sync.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_dedup.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_rcm.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_mplay.so /opt/stardust/plugins/
COPY --from=builder /out/libstardust_plugin_assist.so /opt/stardust/plugins/
COPY deploy/demo/relay.py /opt/stardust/relay.py
COPY deploy/demo/entrypoint.sh /usr/local/bin/stardust-entrypoint
RUN chmod 0755 /usr/local/bin/stardust-entrypoint \
 && ln -sf /opt/stardust/stardust /usr/local/bin/stardust

USER stardust
ENV STARDUST_DATA_DIR=/data
VOLUME ["/data"]
# Default: console listens on loopback inside the container (127.0.0.1:9787)
# and is fronted by the nginx container sharing this network namespace.
# LAN mode (STARDUST_WEB_ALLOW_LAN=1, STARDUST_WEB_LISTEN=0.0.0.0:9787):
# publish 9787 directly, see deploy/docker/docker-compose.yml.
EXPOSE 9787
ENTRYPOINT ["/usr/local/bin/stardust-entrypoint"]