# syntax=docker/dockerfile:1
# ---------------------------------------------------------------------------
# Stardust Net — Docker image (demo instance)
#
#   builder : Debian bookworm + Rust (installed through rsproxy mirror) compiles
#             the core binary and the four submodule cdylibs for linux/<arch>.
#   runtime : Debian bookworm slim with the core binary + submodule libraries.
#             The entrypoint initialises a fresh node, installs the bundled
#             submodules into the data directory and starts the local web
#             console (`stardust web`, loopback only).
#
# Build:  docker compose -f deploy/demo/docker-compose.yml build
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS builder

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_DIST_SERVER=https://rsproxy.cn \
    RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup

RUN sed -i -e 's|deb.debian.org|mirrors.aliyun.com|g' -e 's|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list 2>/dev/null || true \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl build-essential pkg-config \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fsSL https://rsproxy.cn/rustup-init.sh | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/usr/local/cargo/bin:$PATH

WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release \
      -p stardust-net \
      -p stardust-plugin-social \
      -p stardust-plugin-tunnel \
      -p stardust-plugin-sync \
      -p stardust-plugin-dedup

# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN sed -i -e 's|deb.debian.org|mirrors.aliyun.com|g' -e 's|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list 2>/dev/null || true \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin stardust \
 && mkdir -p /data /opt/stardust/plugins \
 && chown -R stardust:stardust /data

COPY --from=builder /src/target/release/stardust /opt/stardust/stardust
COPY --from=builder /src/target/release/libstardust_plugin_social.so /opt/stardust/plugins/
COPY --from=builder /src/target/release/libstardust_plugin_tunnel.so /opt/stardust/plugins/
COPY --from=builder /src/target/release/libstardust_plugin_sync.so /opt/stardust/plugins/
COPY --from=builder /src/target/release/libstardust_plugin_dedup.so /opt/stardust/plugins/
COPY deploy/demo/entrypoint.sh /usr/local/bin/stardust-entrypoint
RUN chmod 0755 /usr/local/bin/stardust-entrypoint

USER stardust
ENV STARDUST_DATA_DIR=/data
VOLUME ["/data"]
# The console listens on loopback inside the container (127.0.0.1:9787) and is
# fronted by the nginx container that shares this network namespace.
EXPOSE 9787
ENTRYPOINT ["/usr/local/bin/stardust-entrypoint"]