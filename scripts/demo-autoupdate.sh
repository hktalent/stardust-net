#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# demo-autoupdate.sh — keep https://sdn.51pwn.com/ (local Docker demo) in sync
# with GitHub main automatically.
#
#   scripts/demo-autoupdate.sh once     # check once and update if needed
#   scripts/demo-autoupdate.sh watch    # loop forever (used by launchd)
#
# Flow (per check):
#   1. git fetch origin main; compare origin/main SHA with the deployed SHA marker;
#   2. if the working tree is clean and can fast-forward → merge it; otherwise
#      build from a detached git worktree at the target SHA (does not touch the
#      developer's dirty tree);
#   3. tag the current image as stardust-net-demo:rollback, build the new demo
#      image, refresh the static plugin distribution (build-demo.sh, best effort),
#      recreate the compose stack (stardust + site);
#   4. wait for /healthz + / to answer; on success record the deployed SHA, on
#      failure roll back to the previous image and retry after a cooldown.
#
# Submodules/plugins are built inside the Dockerfile; no host toolchain is
# strictly required (the static plugin distribution step is best effort).
# ---------------------------------------------------------------------------
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# launchd starts with a minimal PATH; make sure the host Rust toolchain (for build-demo.sh) is visible.
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
STATE_DIR="$ROOT/deploy/demo/.autoupdate"
MARK_SHA="$STATE_DIR/deployed-sha"
FAIL_FILE="$STATE_DIR/failed"
LOG="$STATE_DIR/autoupdate.log"
LOCK="$STATE_DIR/lock"
WORKTREE="${DEMO_AUTOUPDATE_WORKTREE:-/tmp/stardust-demo-src}"
BRANCH="${DEMO_AUTOUPDATE_BRANCH:-main}"
REMOTE="${DEMO_AUTOUPDATE_REMOTE:-origin}"
POLL="${DEMO_AUTOUPDATE_POLL:-30}"
HEALTH_URL="${DEMO_AUTOUPDATE_HEALTH_URL:-http://127.0.0.1:9788/healthz}"
SITE_URL="${DEMO_AUTOUPDATE_SITE_URL:-http://127.0.0.1:9788/}"
FAIL_COOLDOWN="${DEMO_AUTOUPDATE_FAIL_COOLDOWN:-900}"
PROJECT="${DEMO_AUTOUPDATE_PROJECT:-stardust-demo}"
IMAGE="stardust-net-demo:local"
ROLLBACK_IMAGE="stardust-net-demo:rollback"

mkdir -p "$STATE_DIR"
LOCK_HELD=0
# If watch exits (SIGTERM etc.) while holding the lock, release it.
trap '[ "$LOCK_HELD" = "1" ] && rm -rf "$LOCK"' EXIT

log() {
  printf '[%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" >>"$LOG"
  printf '%s\n' "$*"
}

now_ms() { python3 -c 'import time; print(int(time.time()*1000))'; }

acquire_lock() {
  if ! mkdir "$LOCK" 2>/dev/null; then
    # stale lock older than 3 hours (or from a dead pid) → break it
    local owner alive=1
    owner="$(cat "$LOCK/pid" 2>/dev/null || true)"
    if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then alive=0; fi
    if [ "$alive" = "1" ] || [ -n "$(find "$LOCK" -maxdepth 0 -mmin +180 2>/dev/null)" ]; then
      rm -rf "$LOCK"
      mkdir "$LOCK" 2>/dev/null || return 1
    else
      return 1
    fi
  fi
  echo $$ >"$LOCK/pid" 2>/dev/null || true
  LOCK_HELD=1
  return 0
}

container_running() {
  [ "$(docker inspect -f '{{.State.Running}}' stardust-demo-web 2>/dev/null)" = "true" ]
}

healthy() {
  curl -fsS --max-time 5 "$HEALTH_URL" >/dev/null 2>&1 && curl -fsS --max-time 8 -o /dev/null "$SITE_URL" 2>/dev/null
}

wait_healthy() {
  local tries="${1:-45}" i=0
  while [ "$i" -lt "$tries" ]; do
    if container_running && healthy; then return 0; fi
    sleep 2
    i=$((i + 1))
  done
  return 1
}

prepare_source() { # $1 = target sha → echoes source dir
  local target="$1" src="$ROOT"
  local dirty
  dirty="$(git -C "$ROOT" status --porcelain 2>/dev/null | grep -v 'deploy/demo/.autoupdate' | head -1 || true)"
  if [ -z "$dirty" ] && git -C "$ROOT" merge-base --is-ancestor HEAD "$target" 2>/dev/null; then
    if [ "$(git -C "$ROOT" rev-parse HEAD)" != "$target" ]; then
      git -C "$ROOT" merge --ff-only --quiet "$target" >/dev/null 2>&1 || true
    fi
    src="$ROOT"
  else
    # Dirty tree or diverged history: never touch the developer's checkout, build from a detached worktree.
    if [ -e "$WORKTREE/.git" ]; then
      git -C "$ROOT" worktree remove --force "$WORKTREE" >/dev/null 2>&1 || rm -rf "$WORKTREE"
    elif [ -d "$WORKTREE" ]; then
      rm -rf "$WORKTREE"
    fi
    mkdir -p "$(dirname "$WORKTREE")"
    git -C "$ROOT" worktree add --force --detach "$WORKTREE" "$target" >/dev/null 2>&1 || return 1
    src="$WORKTREE"
  fi
  echo "$src"
}

fail_cooldown_active() { # $1 target sha
  [ -f "$FAIL_FILE" ] || return 1
  local sha ts
  sha="$(cut -d' ' -f1 "$FAIL_FILE" 2>/dev/null)"
  ts="$(cut -d' ' -f2 "$FAIL_FILE" 2>/dev/null)"
  [ "$sha" = "$1" ] || return 1
  local now age
  now="$(now_ms)"; ts="${ts:-0}"; age=$((now - ts))
  [ "$age" -lt "$((FAIL_COOLDOWN * 1000))" ]
}

update_once() {
  if ! acquire_lock; then log "另一个自动更新进程正在运行，跳过本轮"; return 0; fi
  update_locked
  local rc=$?
  rm -rf "$LOCK"
  LOCK_HELD=0
  return $rc
}

update_locked() {
  if ! git -C "$ROOT" fetch --quiet "$REMOTE" "$BRANCH" 2>>"$LOG"; then
    log "WARN git fetch 失败（网络问题？稍后重试）"
    return 1
  fi
  local target deployed
  target="$(git -C "$ROOT" rev-parse "$REMOTE/$BRANCH" 2>/dev/null || true)"
  [ -n "$target" ] || { log "WARN 无法解析 $REMOTE/$BRANCH"; return 1; }
  deployed="$(cat "$MARK_SHA" 2>/dev/null || true)"
  if [ "$target" = "$deployed" ] && container_running && healthy; then
    return 0
  fi
  if fail_cooldown_active "$target"; then
    return 0
  fi
  log "发现新版本：目标 ${target:0:12}，当前部署 ${deployed:0:12}，开始更新"

  local src
  src="$(prepare_source "$target")" || { log "ERROR 无法准备源码树"; printf '%s %s\n' "$target" "$(now_ms)" >"$FAIL_FILE"; return 1; }
  local -a compose
  compose=(docker compose -p "$PROJECT" -f "$src/deploy/demo/docker-compose.yml")

  docker tag "$IMAGE" "$ROLLBACK_IMAGE" >/dev/null 2>&1 || true

  if ! "${compose[@]}" build stardust >>"$LOG" 2>&1; then
    log "ERROR 镜像构建失败（${target:0:12}），保留旧镜像与旧容器"
    printf '%s %s\n' "$target" "$(now_ms)" >"$FAIL_FILE"
    return 1
  fi

  # 刷新站点上的子模块分发包（index.json + 各平台插件）；需要本机 rust 工具链，失败不影响核心镜像更新。
  if [ "$src" = "$ROOT" ]; then
    if ! bash "$ROOT/scripts/build-demo.sh" >>"$LOG" 2>&1; then
      log "WARN build-demo.sh 静态插件分发包刷新失败（不影响镜像更新）"
    fi
  fi

  if ! "${compose[@]}" up -d --force-recreate --no-build >>"$LOG" 2>&1; then
    log "ERROR compose 重建失败，回滚到旧镜像"
    rollback "$src"
    printf '%s %s\n' "$target" "$(now_ms)" >"$FAIL_FILE"
    return 1
  fi

  if wait_healthy 45; then
    local img_id
    img_id="$(docker inspect -f '{{.Image}}' stardust-demo-web 2>/dev/null | cut -c8-19 || true)"
    printf '%s\n' "$target" >"$MARK_SHA"
    printf '%s %s %s\n' "$target" "$(date '+%Y-%m-%d %H:%M:%S')" "$img_id" >"$STATE_DIR/deployed-info"
    rm -f "$FAIL_FILE"
    log "更新完成：${target:0:12} 已上线（image ${img_id}）"
    return 0
  else
    log "ERROR 新版本健康检查失败，回滚到旧镜像"
    rollback "$src"
    printf '%s %s\n' "$target" "$(now_ms)" >"$FAIL_FILE"
    return 1
  fi
}

rollback() {
  local src="$1"
  if docker image inspect "$ROLLBACK_IMAGE" >/dev/null 2>&1; then
    docker tag "$ROLLBACK_IMAGE" "$IMAGE" >/dev/null 2>&1 || true
    docker compose -p "$PROJECT" -f "$src/deploy/demo/docker-compose.yml" up -d --force-recreate --no-build >>"$LOG" 2>&1 || true
    wait_healthy 30 || log "ERROR 回滚后健康检查仍失败，请人工检查"
  else
    log "WARN 没有可用的回滚镜像"
  fi
}

case "${1:-once}" in
  once)
    update_once
    ;;
  watch)
    log "自动更新监视启动（轮询 ${POLL}s，分支 $REMOTE/$BRANCH）"
    while true; do
      update_once || true
      sleep "$POLL"
    done
    ;;
  *)
    echo "用法: $0 once|watch" >&2
    exit 2
    ;;
esac
