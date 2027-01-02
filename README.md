# Stardust Net

**English** | [简体中文](README.zh-CN.md)

[![GitHub release](https://img.shields.io/github/v/release/hktalent/stardust-net?style=flat-square)](https://github.com/hktalent/stardust-net/releases/latest)
[![GitHub stars](https://img.shields.io/github/stars/hktalent/stardust-net?style=flat-square)](https://github.com/hktalent/stardust-net/stargazers)
[![Rust](https://img.shields.io/badge/Rust-1.85%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![Docker](https://img.shields.io/badge/Docker-multi--arch-blue?style=flat-square&logo=docker)](https://github.com/hktalent/stardust-net/pkgs/container/stardust-net)

A decentralized, anonymous, end-to-end encrypted P2P communication network. **No sign-up, no servers, no central authority**: a node's identity is an Ed25519 key pair generated locally, nodes connect to each other through [iroh](https://iroh.computer) (QUIC + relay hole-punching / direct connections), and every message and file travels peer to peer.

[![Stardust Net overview](deploy/demo/site/og.jpg)](https://sdn.51pwn.com)

**Try it in 30 seconds:** [Open the live console](https://sdn.51pwn.com/console?token=sd-demo-7f3a9c1e5b2d4a60) · [Control your home computer from a phone](https://sdn.51pwn.com/m) · [Download the latest release](https://github.com/hktalent/stardust-net/releases/latest) · [Read the Chinese README](README.zh-CN.md)

## Why Stardust Net?

- **One small core, seven on-demand submodules** — chat & file transfer, LAN service tunnel, versioned folder sync, duplicate cleanup, remote connection manager, media library, and remote desktop. Nothing is loaded until you need it.
- **Remote desktop without a domain** — start `stardust assist mobile --public`, get an 8-digit pairing code, and control that computer from a phone browser; use the native CLI viewer when you need full keyboard shortcuts.
- **Built for teams** — enterprise channels with join approval, member roles, read-only announcements, kick/ban, recall, export and audit logs; folder sync keeps per-file version history and rollback.
- **Yours to host** — single binary for Windows/macOS/Linux, a LAN multi-user Docker image, and an intranet web edition; no account, no vendor cloud.

> Current stage: **Phase 1 (desktop: Windows / macOS / Linux)** — a Rust host program plus seven on-demand submodules shipped as dynamic libraries (social, tunnel, sync, dedup, rcm, mplay, assist).

---

## Live demo & Docker

- **Demo site:** <https://sdn.51pwn.com> — a real node running in Docker behind the project's public submodule distribution index, hosted through the `startAllSs-admin` service registry (`sdn` service, Cloudflare tunnel ingress `sdn.51pwn.com` → `127.0.0.1:9788`).
  - Landing page: `https://sdn.51pwn.com/` (bilingual, shared site-links footer, lists available submodule builds per platform).
  - Live web console: `https://sdn.51pwn.com/console?token=<STARDUST_DEMO_TOKEN>` (isolated demo node, demo-only token — see `deploy/demo/docker-compose.yml`).
  - Submodule distribution API consumed by every node: `https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json` (descriptor `{name, platform, version, blake3, size, url}`) plus the library binary next to it.
- **Run it yourself:**

```bash
docker compose -f deploy/demo/docker-compose.yml up -d --build
# landing + distribution : http://127.0.0.1:9788/
# web console            : http://127.0.0.1:9788/console?token=<STARDUST_DEMO_TOKEN>
./scripts/build-demo.sh   # rebuild the image, extract linux libs, re-stage descriptors + index.json for both platforms
```

The stack is two containers sharing a network namespace: `stardust-demo-web` (Rust core + embedded console, loopback-only `127.0.0.1:9787`) and `stardust-demo-site` (nginx: landing page, `/stardust/plugins/*` distribution files, proxy for `/console` and `/api/*`). The host port is bound to `127.0.0.1:9788` and published by the Cloudflare tunnel.

### Docker: one instance shared by many LAN users

`deploy/docker/docker-compose.yml` runs a single container as a **LAN multi-user node** (published as `ghcr.io/hktalent/stardust-net:<version>` / `:latest`, linux/amd64 + linux/arm64):

```bash
STARDUST_WEB_TOKEN='<admin-token>' \
STARDUST_WEB_USERS='alice:<alice-token>:user,bob:<bob-token>:admin' \
  docker compose -f deploy/docker/docker-compose.yml up -d
# every user opens:  http://<server-lan-ip>:9787/?token=<their-own-token>
# add a user later (persisted in /data/web_users.json, effective immediately, no restart):
docker exec -it stardust-net stardust web-user add carol
```

The container runs `stardust web --lan --listen 0.0.0.0:9787`. The startup token (`STARDUST_WEB_TOKEN`) is always an **admin**; per-user tokens are either mounted/added through `stardust web-user add|list|remove` or passed in `STARDUST_WEB_USERS="name:token[:admin],..."`. Admins have full control; ordinary users share the same node (same social graph, tunnel routes and sync state) and can chat, send files, use the service tunnel and sync, but **cannot** change policy/limits, load/unload/upgrade modules, stop the daemon or edit node settings — those RPCs return `403` with the offending user name. Requests without a valid token get `401` (after a short delay to slow online guessing). Tokens are compared in constant time. Without `--lan`, non-loopback clients are dropped even if the listener is bound to `0.0.0.0`.

---

## 1. Design Highlights

| Requirement | How it is done |
| --- | --- |
| Rust as the primary language | The whole repository is Rust (workspace: `crates/core`, `crates/sdk`, `plugins/*`) |
| Encrypted P2P at the lowest layer | The host is built directly on `iroh` 1.x: `Endpoint` (QUIC/TLS 1.3), `iroh-gossip` (group broadcast), `iroh-blobs` (BLAKE3 content-addressed file transfer) |
| Basic file transfer | The host owns blob storage and downloads (`iroh-blobs`, with identity checks and size limits from the policy) |
| Policy engine (rewards/limits/distribution) | `policy.rs` in the host: submodule whitelist, traffic and size limits, trust score (reward/penalty ledger), blocklist, P2P submodule distribution switch |
| Submodule distribution | Submodules are `cdylib` libraries (`.dylib`/`.so`/`.dll`) managed by `plugin install / fetch / load / check-update`; **they cannot run on their own**. Loading a submodule checks `sdn.51pwn.com`, GitHub Releases and P2P peers in parallel, installs the newest version after BLAKE3 verification, and falls back to the local copy if anything fails |
| Shared dependencies live in the host | Submodules depend only on `stardust-sdk` (~300 lines, plain JSON FFI) and `serde_json`; tokio / iroh / crypto / storage all live in the host binary |
| Minimal footprint | Submodules link no network or crypto libraries; each release submodule is ~0.4–0.5 MB while the host is ~8.5 MB; unused submodules are never loaded |
| Command-line operation | `stardust <submodule> <command> ...`, e.g. `stardust social send general hello`; the daemon is started on demand in the background |
| Covenant (item 0) | `stardust covenant` shows the Stardust Net Community Covenant v1.0; `stardust init --agree-covenant` records consent in `init.json` (with the covenant BLAKE3 digest and node ID); the daemon refuses to start without consent or if the record is tampered with |

---

## 2. Build

Requirements: Rust 1.85+ (stable) and a C compiler (needed by some iroh dependencies).

```bash
# The repo ships .cargo/config.toml (rsproxy sparse mirror for faster builds in mainland China; delete it if you don't need it)
cargo build --release --workspace
# Artifacts:
#   target/release/stardust                         host program
#   target/release/libstardust_plugin_social.dylib (Linux: .so / Windows: stardust_plugin_social.dll)
#   target/release/libstardust_plugin_tunnel.*
#   target/release/libstardust_plugin_sync.*
#   target/release/libstardust_plugin_dedup.*
#   target/release/libstardust_plugin_rcm.*      (Remote Connect Manager submodule)
#   target/release/libstardust_plugin_mplay.*    (mplay media library submodule)
#   target/release/libstardust_plugin_assist.*   (Remote Assistance submodule)
```

**One-line remote install** (verifies SHA-256 / BLAKE3 against the GitHub Release `checksums.json` before installing):

```bash
# macOS / Linux (CLI; add `-s -- --desktop` for the desktop build)
curl -fsSL https://sdn.51pwn.com/install.sh | sh
# Windows (PowerShell)
irm https://sdn.51pwn.com/install.ps1 | iex
```

Install the submodules (pick one):

```bash
# Option 1: keep the submodule libraries next to the host executable (or set STARDUST_PLUGIN_DIR)
# Option 2: register them in the data directory (recommended, with BLAKE3 checksums)
./scripts/build_plugins.sh
stardust plugin install target/release/libstardust_plugin_social.dylib
stardust plugin install target/release/libstardust_plugin_tunnel.dylib
stardust plugin install target/release/libstardust_plugin_sync.dylib
stardust plugin install target/release/libstardust_plugin_dedup.dylib
stardust plugin install target/release/libstardust_plugin_rcm.dylib
stardust plugin install target/release/libstardust_plugin_mplay.dylib
stardust plugin install target/release/libstardust_plugin_assist.dylib
```

> **No submodule is loaded by default.** `enabled_plugins` starts empty; load one from the console ("Load") or with `stardust plugin load <name>`. On first load the core fetches the submodule from the GitHub Release (verified against `checksums.json`), sdn or P2P peers — whichever is fastest — and only executes it after the hash matches the GitHub manifest. User-selected modules are remembered for the next start.

The data directory defaults to `~/.stardust` (override with `--data-dir <DIR>` or `STARDUST_HOME`).

---

## 3. Quick Start (two machines, or two data directories on one machine)

```bash
# Node A -------------------------------------------------------------------
stardust init --agree-covenant            # read and accept the covenant, generate a random identity
stardust social whoami                    # starts the daemon on demand; prints node ID and random nickname
stardust status                           # prints the node ticket
stardust social channel create stardust-lounge --desc "first test channel"

# Node B (use --data-dir to separate two nodes on one machine) -------------
stardust --data-dir /tmp/node-b init --agree-covenant
stardust --data-dir /tmp/node-b peer add <A's node ticket>   # starts B's daemon and connects directly to A
stardust --data-dir /tmp/node-b social discover              # search public channels
stardust --data-dir /tmp/node-b social channel join stardust-lounge
stardust --data-dir /tmp/node-b social send stardust-lounge "hello, stardust"
# On node A:
stardust social recv stardust-lounge
```

> On the public internet you don't need `peer add`: iroh's public relay and address discovery (N0) are enabled by default, and peers meet through the discovery topic once both are online. For private networks or tests, `stardust daemon --no-relay` disables relay and keeps direct connections only.
> Event streams: `stardust subscribe social/`, `stardust subscribe tunnel/`, `stardust subscribe sync/` print incoming messages, files and tunnel events in real time.

---

## 4. Desktop UI (Local Web Console)

The host ships a local console: `stardust web`. It **is** the desktop UI — it listens on loopback only (`127.0.0.1`) and opens in your system browser. **No Electron, no Node dependencies**: the HTML/CSS/JS is embedded in the host binary.

```bash
stardust init --agree-covenant     # first run
stardust web                       # start the console (default 127.0.0.1:9787) and open the default browser
# Options: --listen 127.0.0.1:9787  --no-open  --token <custom admin token, ≥8 chars>
#          --lan  allow non-loopback clients (LAN multi-user mode, see below)
```

On macOS, generate a self-contained double-click app bundle (core binary + all submodule libraries embedded in `Contents/MacOS`):

```bash
bash scripts/make-macos-app.sh     # creates ~/Applications/星尘之网.app (double-click → start console → open browser)
# To build an arbitrary release:  APP_DIR=dist STARDUST_VERSION=0.1.0 bash scripts/make-macos-app.sh target/x86_64-apple-darwin/release/stardust
open ~/Applications/星尘之网.app
```

**LAN multi-user mode.** `stardust web --lan --listen 0.0.0.0:9787 --token <admin-token>` serves colleagues on the LAN from one node. Manage extra tokens with the host CLI (stored in `<data>/web_users.json`, mode 0600, re-read on every request):

```bash
stardust web-user add alice               # prints a random token; role=user (default) or --role admin
stardust web-user list                    # names + roles, token never printed in full
stardust web-user remove alice
# or ephemeral: STARDUST_WEB_USERS="alice:tok1:user,bob:tok2:admin" stardust web --lan ...
```

`stardust web` starts the daemon on demand; each run generates a random access token and prints a URL like `http://127.0.0.1:9787/?token=sd<32 hex chars>`. **Only requests carrying the token may call `/api/rpc`**, so other local programs or web pages cannot borrow the console.

The UI is **bilingual (English / 简体中文)**: the language defaults to your system/browser language and can be switched at any time with the language button in the top bar (the choice is remembered).

Layout: the sidebar contains Dashboard + Policy + Node Settings plus **one entry per loaded submodule**; the top bar shows online peers, network mode and loaded modules; a shared floating footer (generated from the site-links repository) stays visible at the bottom.

**Module-provided UI (the host page is only a shell).** Each submodule owns its own interface: `plugins/<name>/ui/ui.{html,css,js,i18n.json}` is embedded in the plugin and returned by the plugin's `ui` command; the host aggregates them via the `ui_list` IPC command and injects them into the shell at runtime. A module's navigation entry, view, CSS, translations and browser-side state (`state.<module>`, `localStorage` keys prefixed `sd.<module>.`) exist **only while that submodule is loaded**. Unloading a submodule (Dashboard card or `stardust plugin unload <name>`) makes its UI disappear immediately and unreachable (any attempt to open it falls back to the Dashboard); reloading it brings the UI back. Unloading also purges the module's temporary/cache data (`<data>/data/<module>/tmp`, `<data>/data/<module>/cache`, including staged chat uploads); user data (profile, channels, sync folders, …) is kept.

**Only the host starts by default.** A one-time config migration (`config_version: 1`) clears the legacy auto-loaded `enabled_plugins` list written by older builds, so an upgraded node boots with no submodule loaded; modules you explicitly load afterwards are still remembered.

**Every submodule can run in its own window.** Click **⧉ Standalone** on a loaded module's card (or the ⧉ icon next to its sidebar entry) to open `/standalone?standalone=<module>&token=…` in a separate browser window. That window mounts only that module's UI and subscribes only to its event topics — closing or reloading one module's window never affects the main console or other modules, and unloading the module replaces its standalone view with a notice that recovers automatically when it is loaded again. All loaded submodules keep running in the daemon simultaneously; the per-second tick is dispatched concurrently with a timeout so one slow plugin cannot stall the host or the other modules.

| Page | What you can do |
| --- | --- |
| Dashboard | Node ID / ticket (one-click copy), runtime metrics, **on/off cards for the six submodules** — none loaded at startup; clicking **Load** fetches and verifies the module on demand and persists your choice to `enabled_plugins`; loading/unloading adds/removes the module's UI; loaded cards also offer **⧉ Standalone** to run that module in its own window, add peers (paste a ticket), live event stream |
| Anonymous Social | The left side is a slim **icon rail** (👤 profile, 🏷 discovery rules, #️⃣ channels, 🔍 discover public channels) — nothing is expanded by default; clicking an icon opens a **floating panel** (close with ×, Esc or a click on the backdrop) for editing and saving. **Channels** (create public / create anonymous, join by token, the joined-channel list, switch channel) live in the #️⃣ floating panel. Edit nickname / gender / avatar / download folder and discovery rules; create public or anonymous channels, join, leave, search public channels; chat with text, images, videos and files. The composer stays pinned to the bottom while messages scroll (the panel fills the viewport on desktop). Click **＋** to pick files, or **drag & drop / paste** them into the chat card — files are staged as chips (removable, with upload progress), the text box becomes the caption of the first file, and Send delivers everything; open a channel to read messages and attachment paths. **Create / start a chat:** every creation input is pre-filled with a random default (channel name, description, local label, anonymous token — 🎲 re-rolls them); **press Enter in any of them to start chatting at once** — Enter in name/description creates and enters a public channel, Enter in label/token starts an anonymous channel (if you paste someone else's token first, Enter joins theirs); an anonymous channel's token can be copied from the chat header |
| Service Tunnel | Expose a local/LAN service (`host:port` → `txxx://label.number`, broadcast or private); browse discovered public services and open a local forward in one click; manage active local forwards (click the URL to open it in the browser) |
| Work Sync | Add sync folders (folder ID + shared password, never stored), see file count / size / online devices / pending downloads per folder, sync now, pause/resume, remove, live sync events |
| Duplicate Cleanup | Dry-run or apply cleanup on multiple folders (hard-link dedup + empty/temp files to trash), inspect per-item results and freed space |
| Policy | Submodule whitelist, submodule distribution switch, inbound stream switch, trust thresholds (distribution / ban / initial), six resource limits; trust reward/penalty ledger; block/unblock |
| Node Settings | `use_relay`, `alpn_prefix`, bootstrap peers, auto-loaded submodules; runtime info; stop the daemon |

Security model: `/api/rpc` forwards requests verbatim to the daemon IPC (`ipc.sock`) after the role check; the token goes in the `X-Stardust-Token` header or the `token` query parameter. `/api/events` streams submodule pushes (`social/`, `tunnel/`, `sync/`, `dedup/`, `rcm/`, `mplay/`, `assist/`) to the page as SSE. Non-loopback connections are rejected unless `--lan` (or `STARDUST_WEB_ALLOW_LAN=1`) is set; ordinary LAN users are denied admin-only RPCs (`stop`, `config_set`, `policy_*`, `plugin_*`, `add_peer`, `quality_set`, `upgrade_*`); every response sets `Cache-Control: no-store`.

---

## 5. Submodules and Commands

### 5.1 `social` — Anonymous social (phase 1)

| Capability | Details |
| --- | --- |
| No sign-up | Node identity is the identity; a random nickname such as `星尘旅人4821` can be changed at will |
| Avatar / gender | `profile set --avatar <image>` (avatars are synced on demand to channel members via blobs), `--gender m|f|o|n` |
| Public channels | The channel name derives the gossip topic; the channel is announced periodically on the public discovery topic and is searchable; when all members go offline the channel is removed and stops broadcasting |
| Anonymous channels | The topic is derived from a 128-bit invite token; the channel name and real nicknames are never broadcast — members appear as `anon·xxxxxxxx` |
| Messages and files | Text / image / audio (voice) / video / generic files; attachments go through iroh-blobs and are saved to `~/.stardust/data/social/received/<channel>/` |
| Inline media | Images render inline (click opens the original in a new window); video and voice/audio attachments get built-in `<video>` / `<audio>` players with seeking (the console serves them from `/api/blob` with HTTP Range support, only raster images / audio / video are served inline — SVG, HTML and unknown types are forced to download) |
| Links in messages | `http(s)://` links in message text are auto-linked and open in a new window (`target="_blank" rel="noopener noreferrer"`); HTML is escaped first, so no script injection |
| Voice messages | The 🎤 button in the composer records from the microphone (`MediaRecorder`, Opus/WebM→`.weba`, Ogg→`.ogg`, MP4→`.m4a`), auto-uploads and sends it as an `audio` attachment that both sides can play inline |
| Encrypted transport | Messages and blobs travel only over iroh QUIC (TLS 1.3, endpoint public keys are the node identities) plus Ed25519-signed envelopes; the relay only forwards ciphertext |
| Async, chunked, concurrent transfer | `send-file` returns immediately (it only streams the file into the local blob store and publishes its hash); the receiver pulls chunks on demand — iroh-blobs splits every file into 16 KiB BLAKE3 (Bao) chunks (256 KiB chunk groups) verified while streaming; each upload/download effect runs in its own `tokio::spawn` task on the multi-threaded runtime (one worker per CPU core), so several files transfer in parallel |
| Discovery rules | `profile set --rule <keyword>` adds keywords matched against nicknames, channel names and descriptions; matches push `social/discover` notifications |
| Receive filter | `send-file` respects the channel's `--receive image,video,file` filter; sending above the policy `max_attachment_bytes` is rejected |
| Auto-delete (TTL) | **On by default: every message is deleted 1 minute (60 s) after this node received it.** Each message shows a live countdown (`⏳ 42s`); the plugin's 1-second tick removes expired messages from the local store and emits `social/expired`. `social profile set --auto-delete <seconds>` changes the TTL (1–86400 s) and `--auto-delete off` disables it (also a checkbox + seconds box in the console's chat toolbar). When a countdown reaches zero the message is removed from the UI immediately and the view reconciles with the daemon (`social recv` also filters expired messages), so no message ever stays on "deleting…". The countdown is per receiving node and local-only — it does not recall the copy already stored on a peer |
| Clear messages | One click on **Clear messages** in the chat toolbar (`social clear <channel>`; `social clear --all` for every channel) wipes the local chat history of that channel after a confirmation prompt |
| Phase 2 | Paid services / resource sharing (interfaces reserved, not enabled in phase 1) |

```bash
stardust social whoami
stardust social profile set --nick star --gender m --avatar ~/avatar.png
stardust social profile set --rule stardust --rule alice
stardust social channel create stardust-lounge --desc "public channel" --receive image,video,audio,file
stardust social channel create --anon                       # prints the anonymous invite token
stardust social channel join --token <token> --name secret-group
stardust social channels
stardust social discover [--rule <keyword>] [--all]
stardust social send stardust-lounge "hello"
stardust social send-file stardust-lounge ~/Pictures/a.png --text "caption"
stardust social send-file stardust-lounge ~/voice-1.weba   # audio attachments are classified as kind=audio
stardust social recv stardust-lounge [--limit 50]
stardust social channel leave stardust-lounge
stardust social profile set --auto-delete 60      # default: delete each message 60 s after receipt; use 'off' to disable
stardust social clear stardust-lounge            # clear local chat history of a channel (--all for every channel)
```

### 5.2 `tunnel` — Local service mapping and P2P forwarding (forward/reverse proxy)

Maps an intranet service (web / SSH / RDP / database / any TCP) to a public service name `label.number` (e.g. `xnxbbhsf.482913`), visible to every peer, and any peer can open a local forward through the host:

```bash
# A: map intranet 172.26.90.66:8879 as a public service (broadcast by default)
stardust tunnel expose 172.26.90.66:8879 --name xnxbbhsf --title "intranet web" --kind web
# Without --name the label defaults to svc; --private means no broadcast (peers must know the full service name and node ID)
# Returns public_url: txxx://xnxbbhsf.482913

# B: discover and open
stardust tunnel services
stardust tunnel open txxx://xnxbbhsf.482913          # web services open automatically in the system browser at http://127.0.0.1:<port>
stardust tunnel open xnxbbhsf.482913 --peer <node ID> --listen 127.0.0.1:18080   # private service / custom local port
# Traffic to 127.0.0.1:18080 now flows through the encrypted iroh QUIC tunnel straight to 172.26.90.66:8879 on A
stardust tunnel close <req_id>
stardust tunnel unexpose xnxbbhsf.482913
```

- How it works: B's host listens on a local port and pipes each TCP connection through an encrypted P2P stream to A; A's `tunnel` submodule verifies the service belongs to A, then the host connects the stream to the local `host:port`.
- Service announcements are re-broadcast every 10 seconds with a 45-second TTL, and disappear from B's list when A goes offline; announcements are signed with the gossip envelope and require `node == from`, so they cannot be spoofed.
- Remote desktop (phase-2 mini service): planned integration with [dchapyshev/aspia](https://github.com/dchapyshev/aspia) for RDP/VNC; phase 1 already forwards `--kind rdp` (port 3389).
- `txxx://` scheme: CLI entry points `stardust tunnel open txxx://...` / `stardust tunnel browse txxx://...`; OS-level scheme registration (clicking `txxx://` links in a browser) is shown in `scripts/register-txxx-macos.sh` (example script, adapt as needed).

#### Quick configuration (v17): `-L` / `-F` and INI files

```bash
# One-liner: publish local port 22 as port 2222 on the forwarding server SERVER_IP:8080
stardust tunnel quick -L "tcp://127.0.0.1:22" -F "rtcp://SERVER_IP:8080" --remote-port 2222 --token '<token>'
stardust tunnel serve --listen 0.0.0.0:8080 --token '<token>' --allow-ports 2000-9000   # built-in forwarding server
stardust tunnel config -c ./tunnel.ini    # validate INI ([common] server_addr/server_port/token + per-rule type/local_ip/local_port/remote_port)
stardust tunnel run -c ./tunnel.ini       # start all rules; rolls back if any rule fails
stardust tunnel quick-status              # list active forwards; quick-stop [id]
```

Details: `docs/RELIABLE_SYNC_TUNNEL_v17.zh-CN.md`.

### 5.3 `sync` — Work sync (with version history & rollback)

```bash
# Office computer
stardust sync add ~/work/project --id work --secret 'my-sync-password'
# Home computer (same id + same password to join the same sync channel)
stardust sync add ~/work/project --id work --secret 'my-sync-password'
stardust sync status            # file count / tombstones / online devices / pending downloads
stardust sync now               # scan and broadcast immediately
stardust sync pause work / stardust sync resume work
stardust sync list / stardust sync remove work

# Modes, device trust, versions and rollback
stardust sync add ~/work/project --id work --secret 'my-sync-password' --mode send-only   # both | send-only | receive-only
stardust sync mode work receive-only
stardust sync trust work <device-id> / stardust sync untrust work <device-id> / stardust sync trusted work
stardust sync versions work [path]                 # per-file version history (last 10 by default, --max-versions N)
stardust sync restore work path/to/file [--version <id>]   # roll back; restored content syncs to peers as a new version
stardust sync stats [work]                         # uploads/downloads/bytes/blocks/conflicts/restores/versions

# v16: selective sync, retention, bandwidth limit, chain verify, diff, discovery & relay
stardust sync select work --set docs,src/app       # sync only these sub-paths (--add/--remove/--all; empty = all)
stardust sync retention work --days 30 --bytes 104857600   # keep versions by age and total size (0 = unlimited)
stardust sync limit work --kbps 2000               # per-folder bandwidth cap (0 = unlimited)
stardust sync verify work                          # verify version blobs and the version hash chain
stardust sync diff work docs/a.md [--from <id>] [--to <id|current>]   # version diff preview (line-level for text)
stardust sync discover work on / stardust sync relay work on / stardust sync discovered   # global discovery / rendezvous relay / list discovered
```

- Each synced content state is archived under `<storage>/versions/<folder>/` (also the local content overwritten or deleted by a peer), so `restore` works as an undo for sync; version entries carry a `prev/chain` hash chain that `verify` checks. `.stardustignore` in the folder root (one rule per line, `#` comments, supports `*`/`?`/`**`/`!` negation, ignored itself) is local-only and not synced.
- v16 sync additions: blocks ≥512 B are LZ4-compressed on the wire when that saves ≥5%; downloaded files get mtime and Unix permission bits restored (creation time is recorded only); selective sync scans/downloads only whitelisted sub-paths; the ⚙ button on each folder opens an advanced panel (selective sync / retention / limit / discovery / relay / verify) and ± on a version row shows a diff preview. Benchmark: `python3 bench/bench_sync.py --md docs/BENCH_SYNC.md`.
- Per-folder device allowlist (`trust`): when non-empty, index/manifest/block messages from any other device are ignored; folder add/remove, trust changes, mode changes and restores are written to the core audit log.
- The sync password is never stored: only the gossip topic derived from it (BLAKE3, domain `stardust.sync.folder.v1`) is persisted; you can also pass it via `STARDUST_SYNC_SECRET`.
- The index (relative path / size / mtime / BLAKE3 / tombstone) is broadcast in gossip chunks and merged with a "newest wins" rule; file contents travel through iroh-blobs.
- Local deletions create tombstones and sync to peers; when both sides modify the same file, the local copy is saved as `<name>.conflict-<timestamp>` and keeps syncing.
- Ignore rules: `.git`, `node_modules`, `__pycache__`, `.DS_Store`, `*.tmp`, `*.swp`, `~$*` etc. are skipped by default; `--ignore '*.log,cache/'` adds more.
- Path safety: absolute paths, `..`, drive letters, backslashes and control characters are rejected; every written path must stay inside the sync folder.

- **Same-network direct sync (non-P2P, LAN Sync)**: `stardust lansync serve --dir <NAS-dir> --listen 0.0.0.0:9791 --token <secret>` runs a lightweight HTTP direct-sync service on a NAS or another LAN machine (no daemon, plugins, domain or relay needed); on your laptop run `stardust lansync sync --dir <local-dir> --peer http://<NAS-IP>:9791 --token <secret> [--delete] [--watch 30] [--mode both|push|pull] [--dry-run]` for two-way sync/backup with BLAKE3 verification, atomic writes, pre-overwrite version snapshots and trash on deletion (`--delete` only propagates deletions of files unchanged since the last sync). One `docker run --entrypoint /opt/stardust/stardust ... lansync serve` is enough on a NAS. Details: [docs/LANSYNC.zh-CN.md](docs/LANSYNC.zh-CN.md).

- v17 sync additions: native real-time watcher (FSEvents / inotify / ReadDirectoryChangesW, 200 ms debounce); content-defined chunking (CDC 64 KB–512 KB, 256 KB average) so a mid-file edit only transfers the affected block; preserves permission bits, mtime, owner uid:gid, xattrs (including Linux ACLs) and symlinks; no false tombstones while a remote version is being applied. Stress test: `python3 bench/bench_sync_10k.py --files 10000 --md docs/BENCH_SYNC_STRESS.md`.
- v18 sync transport: LAN discovery now also sends limited broadcast, per-interface subnet directed broadcast and multicast TTL=4 (zero-config discovery and direct connection on the same LAN / across VLANs); CDC block fetching tracks holders and pulls missing blocks in parallel from up to 4 providers with targeted `blk_req` replies and in-flight de-duplication. Details: `docs/SYNC_TRANSPORT_OPTIMIZATION_v18.zh-CN.md`.
- v19 anonymity & swarm: core onion circuits (per-hop X25519 + end-to-end bidirectional keys, 3 random relays by default, `anon_send` / `anon_inbox` / `anon_status` IPC and `anon_send` effect; relays and exit cannot read content, recipient cannot see the sender); sync block scheduling upgraded to BitTorrent-style multi-source piece concurrency (16 blocks/request × 8 groups × 8 providers, targeted replies, in-flight dedup, failover rotation, new `piece_swarm` transport entry). Details: `docs/ANONYMITY_AND_SWARM_v19.zh-CN.md`.
- v20 anonymity hardening: all onion hop / end-to-end envelopes are padded to fixed buckets (512 B / 2 KB / 8 KB / 32 KB / 128 KB / 512 KB) so message size no longer leaks; end-to-end envelope is sealed once per send and retried idempotently, receivers keep a 10-minute replay/idempotency cache and answer repeats with the cached encrypted reply; relays are capped at 64 concurrent circuits and add 0-120 ms random jitter per hop; anonymous channels now deliver every message over onion circuits to online members (sender shown as `anonymous`, no signed gossip, no signed ACK, no outbox retry, refuses to send instead of downgrading to signed broadcast). Details: `docs/ANONYMITY_HARDENING_v20.zh-CN.md`.
- v21 ephemeral transport identity: every onion circuit attempt now binds a fresh temporary iroh endpoint (random Ed25519 key, no discovery/announcement, closed right after the circuit) so the first-hop relay never sees the sender's real node ID at the transport layer; `anon_status.relay_peers` exposes what relays observe. Details: `docs/ANONYMITY_EPHEMERAL_ID_v21.zh-CN.md`.
- v22 Sybil resistance: relay selection now enforces network-bucket diversity (one relay per public IPv4 /16, public IPv6 /48, private host:port or loopback port, NAT peers grouped by their public address) plus local relay-reputation weighting (Efraimidis-Spirakis weighted sampling; fresh fake identities start at weight 1), and exposes a `sybil_guard` report in `anon_status`. Details: `docs/SYBIL_RESISTANCE_v22.zh-CN.md`.
- Demo auto-update: `scripts/demo-autoupdate.sh` (launchd-installed via `scripts/demo-autoupdate-install.sh`) polls GitHub `main`, rebuilds the demo image, refreshes the static plugin index, recreates the compose stack and health-checks it, rolling back on failure. Details: `docs/DEMO_AUTOUPDATE.zh-CN.md`.

### 5.4 `dedup` — Duplicate / empty / temp file cleanup

A purely local submodule — **no daemon needed**:

```bash
stardust dedup scan ~/Downloads ~/work            # dry run (no changes)
stardust dedup scan ~/Downloads ~/work --apply    # apply
stardust dedup scan ~/work --keep newest          # keep policy: oldest (default) / newest / path
stardust dedup config --trash ~/.Trash/stardust   # custom trash folder (default ~/.stardust/data/dedup/trash)
```

- Files with identical content (same BLAKE3) keep one real copy; the others are replaced by **hard links** to it (they share the same inode, so space is freed).
- Zero-byte files and temp/backup files (`*.tmp`, `*.bak`, `~$*`, `.DS_Store`, `Thumbs.db`, ...) are **moved to trash** (never deleted outright) under `timestamp/random-dir/original-name`.
- Skips `.git`, `node_modules`, `$RECYCLE.BIN`, `System Volume Information` and similar folders.

### 5.5 `rcm` — Remote Connect Manager (on-demand submodule)

Wraps <https://github.com/hktalent/remote-connect-manager> (SSH / VNC / RDP / Telnet connection cards, screenshot slideshow, Web Netcat) as an on-demand submodule. The module stores one setting (`endpoint`, default `http://127.0.0.1:8088`, http/https only) in host KV and renders the RCM console in an iframe inside the Stardust Net console; the RCM server itself runs separately (local binary, `hktalent/remote-connect-manager` Docker container, or a remote instance exposed via `tunnel`).

```bash
stardust plugin load rcm                 # not loaded by default; fetched + verified on demand
stardust rcm info                        # name/version/endpoint/upstream
stardust rcm status
stardust rcm endpoint http://127.0.0.1:8088
stardust rcm reset
```

### 5.6 `mplay` — mplay Media Library (on-demand submodule)

Wraps <https://github.com/hktalent/mplay> (self-hosted audio/video media library and player: lyrics & subtitles, DLNA / OpenSubsonic, multi-user, P2P library sharing) as an on-demand submodule. The module stores one setting (`endpoint`, default `http://127.0.0.1:8737`, http/https only, max 300 chars) in host KV, embeds the mplay web UI in an iframe inside the Stardust Net console, and offers a "new window" link. The mplay server runs separately (local binary `mplay -addr 127.0.0.1:8737 -media ~/Music`, `docker run -p 8737:8737 -v ~/Music:/media hktalent/mplay`, or a remote instance exposed via `tunnel`).

```bash
stardust plugin load mplay               # not loaded by default; fetched + verified on demand
stardust mplay meta                      # descriptor: title / description (zh+en) / icon / category / upstream / tags
stardust mplay info                      # name/version/endpoint/upstream/description
stardust mplay status
stardust mplay endpoint http://127.0.0.1:8737
stardust mplay reset
```

### 5.7 `assist` — Remote Assistance (on-demand submodule)

Right-click a chat avatar/message (or anywhere in the console) → **Start remote assistance**, or use the module form with the peer's node ID. The initiator (`host`) starts a loopback-only local remote-desktop gateway (live MJPEG screen + mouse/keyboard injection via the embedded helper, Python 3 required) and sends an encrypted gossip invite (session `sid` + one-time `token`). The peer receives it in real time (SSE), clicks **Accept & open screen**: a loopback port on the peer is bridged over an encrypted P2P stream to the initiator's local service after the plugin validates `sid + token + peer node ID`. No extra password: accepting is the authorization. Ending the session kills the helper and closes the bridge. All logic lives in the submodule; the core only provides a generic `SD.core.contextMenu.register()` registry and stream bridge. On macOS, grant Accessibility to the terminal/Stardust Net for input injection (or install `cliclick`); Linux needs `scrot`/`import` + `xdotool`; Windows uses PowerShell.

**License: AGPL-3.0.** The project is now licensed under AGPL-3.0 — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md); the source for the running demo is this repository.

**Rust native media engine (macOS phase 3: VideoToolbox H.264 + native Rust WebRTC).** Each assist session starts an in-process Rust media service (`plugins/assist/src/native.rs`, loopback-only with a per-session random token). On macOS it uses CGDisplayStream/IOSurface push capture adapted from RustDesk `libs/scrap/quartz`, a **VideoToolbox hardware H.264 encoder** (`VTCompressionSession`, realtime / no B-frames / Baseline AutoLevel, status `videotoolbox-h264-hw`), CGEvent mouse/keyboard/text injection, and multi-display selection (`GET /displays`, `POST /config {"display": n}`). **Native Rust WebRTC** (`plugins/assist/src/native_rtc.rs`, built on the MIT/Apache `webrtc` crate) handles ICE, DTLS-SRTP, H.264 RTP (RFC 6184) and SCTP DataChannels `input` / `clipboard` directly in the helper — aiortc is now only a fallback. An AIMD rate controller adjusts the VideoToolbox bitrate from RTP write latency/congestion (`GET /rtc/status` exposes target kbps, drops and per-session counters), and a forced IDR keyframe is emitted as soon as a viewer connects. JPEG/MJPEG is encoded only on demand while a JPEG viewer is active, so it no longer competes with the H.264 path. Stress run (`bench/stress_assist_media.py`, 60fps synthetic desktop animation): 1080p30 ≈28fps decoded / 6.3Mbps, 1080p60 ≈26fps decoded / 7.6Mbps (35.8fps server-side send), 2880×1800@30 ≈27fps decoded / 6.9Mbps, connect ≈0.11s, p95 frame gap ≈50–62ms; earlier isolated fMP4/Annex-B/RTP benchmarks reached ~56fps at 18ms/frame. Non-macOS hosts or native start failure fall back automatically. See [docs/ASSIST_PERFORMANCE.zh-CN.md](docs/ASSIST_PERFORMANCE.zh-CN.md) for benchmarks and remaining work.

**Phone remote control without a domain.** In the console, click **Start public mobile remote (no domain)** or run `stardust assist mobile --public`. The local helper registers an 8-digit random code with the demo pairing relay at `https://sdn.51pwn.com`, and the phone opens `https://sdn.51pwn.com/m` and enters the code. **Pairing is approval-based**: knowing the code only creates a pending request; the desktop owner must click **Approve** in the assist card before any WebRTC signalling, input or screen data is relayed (unknown/denied requests are rejected). Tick **View only** when starting the session to let the phone watch the screen while the helper blocks mouse/keyboard injection, clipboard access and file transfer (`--view-only`). The phone page prefers WebRTC H.264 P2P and automatically falls back to a low-bandwidth `/frame` JPEG loop through the relay when WebRTC is unavailable or NAT traversal fails. The relay keeps rooms in memory only (no disk, no logs), forwards a fixed whitelist of assist API paths, and never runs commands or proxies arbitrary URLs. See `docs/ASSIST_MOBILE.zh-CN.md` for the step-by-step guide and security notes.

**Keyboard shortcuts in the browser viewer.** The viewer has two ways to send remote hotkeys: (1) **Keyboard capture** (`键盘捕获`) — turn it on, click the screen area, then press shortcuts such as `Ctrl+C`, `Ctrl+Shift+Tab`, `Alt+F4`; the browser event is prevented and the helper injects the chord at OS level (macOS Accessibility is required). (2) **Combo sender** (`组合键发送`) — preset buttons plus a free-form field (`ctrl+shift+tab`, `cmd+space`, `f5`...). Use the combo sender for browser/OS reserved shortcuts such as `Cmd+W`, `Cmd+Q`, `Cmd+Space`, `Ctrl+W`, `Ctrl+T`, and `Alt+Tab` on systems where the browser cannot intercept them; `Ctrl+Alt+Delete` (Windows secure attention) cannot be injected by any normal user-space remote tool. The mobile keypad also has Esc/Tab/Enter/Backspace/Ctrl+C/Ctrl+V/Ctrl+Z/Alt+Tab buttons.

**Native CLI viewer (better shortcut capture).** Run `stardust assist join <code>` (or `connect`) to start a native Tk window instead of a browser tab: it joins the same public pairing code, renders the remote screen, captures application-level shortcut combinations (Ctrl+C/V/X/Z/A/S/W/T, Cmd+..., arrows, F-keys) in the window and injects them at OS level. It needs Python `tkinter` and `ffmpeg` on the viewer machine. OS-global shortcuts (macOS Cmd+Tab/Cmd+Space, Windows Alt+Tab/Ctrl+Alt+Delete) can still be intercepted by the local system; the browser viewer's combo-sender buttons remain the fallback for those. See `docs/ASSIST_CLI_VIEWER.zh-CN.md`.

```bash
stardust plugin load assist             # not loaded by default; fetched + verified on demand
stardust assist meta                    # descriptor with zh/en description
stardust assist invite <peer-node-id> [--note "help me check this"] [--target 127.0.0.1:5900]
stardust assist sessions                # incoming invites + active/ended sessions
stardust assist accept <sid>            # open loopback mapping, then open local_url in a browser
stardust assist decline <sid>
stardust assist end <sid>
stardust assist mobile [--code <code>] [--public [https://sdn.51pwn.com]] [--view-only]
                                        # LAN or public phone remote desktop (auto 8-digit pairing code)
stardust assist mobile-approve <sid> <peer>   # approve a pending public phone/CLI connection request
stardust assist mobile-deny <sid> <peer>      # deny a pending request
stardust assist join <code> [--server https://sdn.51pwn.com]
stardust assist connect <code> [--server https://sdn.51pwn.com]
                                        # native Tk CLI viewer: captures shortcuts, no browser required
```

### 5.8 `social` interaction updates

- Auto-delete TTL is an icon-only `⏱` control in the chat toolbar (badge e.g. `60s`); hover/focus pops the checkbox + seconds editor, hidden otherwise.
- Channel list is refreshed by SSE (`social/channels`) **and** a 3-second polling fallback + window focus/visibility refresh; a channel created in another browser/node appears automatically (toast + auto-select when nothing was selected).
- Own vs received bubbles: right-aligned (mine) vs left-aligned (other) with avatars; in a shared single-node instance (Docker demo / LAN multi-user) each browser gets its own persisted `client_id`, so messages from another browser on the same node are shown on the left and trigger the incoming-message sound, while your own stay on the right.
- Plugin right-click items come from loaded submodules only: Work Sync registers "Share a folder via Work Sync…" (directory path + random ID/password → creates sync folder, copies invite, inserts it into the chat input); Assist registers "Start remote assistance…" anywhere, with the peer ID auto-filled when invoked on a chat avatar/message.

### 5.9 Submodule descriptors (`meta`) — every submodule has at least a description

Each submodule definition carries descriptive metadata, available in three equivalent places: the core catalog (`stardust plugin list` → `plugins[].meta`, also shown on the console cards), the plugin's own `stardust <name> meta` command, and the dev guide. Minimum fields: `name`, `title{zh,en}`, `description{zh,en}` (required), `icon`, `category`, `version`, `upstream`, `tags[]`, `default_loaded`; service-backed modules (rcm, mplay) also declare `needs_external_service` and `default_endpoint`. Run `stardust plugin list` to see all seven descriptors.

### 5.6 Submodule update on load (three sources, verified against GitHub Releases)

> **Trust anchor:** every remote update (submodule or host) must match the `checksums.json` published in the GitHub Release of `hktalent/stardust-net`. The `sdn` / P2P descriptors are only *hints about where to download from*; a candidate whose version or `blake3` is not listed in the GitHub manifest is discarded, and if the manifest cannot be fetched no remote update is installed at all. See §5.8.


Nothing is checked at startup. Each time you click **Load** on a submodule (console card) or run `stardust plugin load <name>`, the daemon queries all sources **in parallel**, picks the newest version, verifies it, installs it and then loads it (if every source fails or is unreachable, the local copy is loaded and the check report says why):

| Source | Descriptor URL | Binary |
| --- | --- | --- |
| `sdn` | `https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json` | `url` field, or a sibling `libstardust_plugin_{name}-{platform}.{dylib,so,dll}` |
| `github` | `https://github.com/hktalent/stardust-net/releases/latest/download/{name}-{platform}.json` | `url` field, or a sibling asset with the same name convention |
| `p2p` | gossip topic `stardust.plugin.release.v1`: `{"t":"query","name","platform","nonce"}` → `{"t":"offer","nonce","name","platform","version","blake3","size","node"}` | iroh-blobs by BLAKE3 from the offering peer |

- Descriptor JSON: `{ "name", "platform", "version", "blake3", "size", "url"?, "notes"? }`; `platform` is a Rust target triple style string (`x86_64-apple-darwin`, `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, ...). Only `https://` URLs are accepted (plus loopback `http://` for local tests).
- Selection: higher semantic version wins; same version with a different `blake3` counts as a new build (source priority `sdn` > `github` > `http` > `p2p`); identical `blake3` means no update. Downloads must match the descriptor's `blake3`. P2P installs additionally require `allow_plugin_distribution=true` and the peer's trust score ≥ `min_trust_for_plugin_distribution`.
- Timing: HTTP requests time out after 4 s each, the P2P offer window is 1.8 s, so a click takes ~2–4 s in the worst case.
- Settings (`config.json`): `plugin_update_on_load` (default `true`, set `false` to only load the local copy) and `plugin_update_sources` (array of URL templates with `{name}` / `{platform}`; empty = the two defaults above). Environment overrides: `STARDUST_PLUGIN_UPDATE=0` disables the check, `STARDUST_PLUGIN_SOURCES` replaces the whole template list, `STARDUST_PLUGIN_SDN_BASE` / `STARDUST_PLUGIN_GITHUB_BASE` replace the two base URLs, `STARDUST_PLUGIN_P2P_WAIT_MS` changes the P2P wait.
- The console shows the version from `manifest.json` on each card, disables the button with “Checking…” while querying and reports the result as a toast (`updated x → y (source …)` / `already up to date` / `update failed, loaded local copy`). `stardust plugin check-update <name>` prints the same check report without loading.

### 5.6 Host commands

```bash
stardust covenant                                   # covenant text + digest + consent status
stardust init [--agree-covenant]                    # initialize the node
stardust daemon [--no-relay] [--plugins social,tunnel] [--peer <ticket>]...   # run the daemon in the foreground
stardust status [--json]                            # status (includes node ticket)
stardust stop
stardust peer list | stardust peer add <node ticket|node id>
stardust policy show | trust <peer> <+/-score> [reason] | block <peer> | unblock <peer> | allow-dist [--enable]
stardust plugin list | install <library> | load <name> | fetch <node> <hash> <name> | check-update <name>
stardust subscribe social/ tunnel/ sync/            # subscribe to event streams
stardust web [--listen 127.0.0.1:9787] [--no-open] [--token <token>]   # local web console (desktop UI)
stardust quality [--json] [--min-score N] [--force-quality true|false] [--enabled true|false]   # quality-node status, routing table & settings
stardust upgrade check | apply | info                 # independent host upgrade (verified via GitHub Release)
stardust upgrade sign checksums.json --key <file> [--out checksums.json.sig]   # release signing (publishers)
```

### 5.7 Quality nodes: scoring, routing, directory & version push

**Definition.** Any node computes a 0–1000 quality score from five measurable signals; a node is a *quality node* when **all** of the following hold: `score >= min_score` (default 600), `trust >= min_trust` (default 0 — a node punished to negative trust cannot claim quality status), and `uptime >= min_uptime_s` (default 3600 s — a freshly started node cannot act as a quality node immediately). `force_quality` overrides all thresholds for LAN/demo/testing. A node's own RTT is never counted as 0 ms (self-measurement is meaningless and would give new nodes 240 free points); it uses the same "unknown" baseline as peers. All thresholds live in `config.json → quality` and can be changed from the console's *Quality & Upgrade* page or with `stardust quality --min-score/--min-trust`.

| Signal | Max | How it is measured |
| --- | --- | --- |
| Latency (RTT) | 240 | Ping/pong over the discovery topic; 240 at ≤5 ms falling to 0 at ≥800 ms (48 when not yet measured) |
| Throughput | 60 | EWMA of measured blob download throughput (`bw_kbps`, log-scaled to 100 Mbps) |
| Uptime / seniority | 250 | `1 + hours` since the node's first start (log-scaled, full score at 168 h) |
| Free storage | 250 | Free disk space on the data directory (log-scaled to 100 GB; 125 neutral when unknown) |
| Trust | 200 | Trust ledger score `-100..100` mapped to `0..200` |

**Special duties of a quality node**
- **Active-node directory:** keeps a bounded, persisted directory of online nodes (node id, endpoint ticket, score, quality flag, version, platform) and **pushes it immediately to every newly online node** (and at most once per 60 s to known nodes on repeated `hello`).
- **Latest host version:** caches the newest core release info and pushes it together with the directory; also gossips `release` updates on the discovery topic.
- **Routing:** gossip bootstrap, blob providers and submodule distribution queries prefer quality nodes (highest score first) through `Shared::known_peer_ids()`; the discovery topic protocol is `quality` (periodic announcement), `ping`/`pong` (RTT), `dir_req`/`dir` (directory pull/push) and `release`.
- **Public channel cache (social submodule):** a quality node persists public channel entries (15-minute TTL, up to 200) and pushes them to nodes that come online; any node answers a `cache_req` with its cache and replies with a `cache_diff` containing entries the requester does not have, so channel knowledge survives the original channel creator going offline.

**Anti-abuse hardening**
- **Directory poisoning guard:** a `dir` message is accepted only if it comes from a peer already known to be a quality node, or carries the nonce of a `dir_req` this node sent within the last 60 s. Entries with mismatching `ticket.id / node_id`, malformed ids or out-of-range scores are dropped.
- **Bounded persistence:** the cached directory is pruned on every insert and before every save — entries older than 10 minutes are removed and the rest are capped (quality first, then score, then recency; hard ceiling `max(max_directory_entries × 4, 128)`), so `quality.json` cannot grow without bound.
- **Self-reported metrics:** uptime, disk and throughput in a `quote` are self-reported; the score therefore combines them with locally measured RTT, local trust ledger and the deterministic thresholds above, and routing only prefers quality nodes — it never trusts a peer's own quality flag for policy decisions.
- **Console:** *Quality & Upgrade* page (`view-net`) shows score / trust / uptime / disk / cached channels, lets the operator edit the thresholds, lists the active-node directory and peer quality table, shows the cached release and provides *Check for updates* / *Download and upgrade core* buttons.

**Commands**
```bash
stardust quality                    # human-readable: score, threshold, routing table, peer quality, cache size
stardust quality --force-quality true   # become a quality node in this data directory
stardust quality --min-score 500        # lower/raise the bar
stardust quality --json                 # raw snapshot (also used by the console)
```
Settings live in `config.json → quality`: `enabled`, `min_score`, `force_quality`, `announce_interval_s`, `max_directory_entries`, `release_check_interval_s`.

### 5.8 Independent upgrades and anti-forgery verification

- **Separate upgrade paths.** The host upgrades itself with `stardust upgrade check|apply` (in-process replace + restart via `daemon --takeover <pid>`), each submodule upgrades independently through `stardust plugin check-update <name>` / the Load button. Nothing forces a host upgrade to ship new submodules or vice versa.
- **Single trust anchor — GitHub Releases.** Both paths fetch `https://api.github.com/repos/hktalent/stardust-net/releases/latest`, read the `checksums.json` asset and require `manifest.version == tag_name` (without the `v`).
- **Manifest schema** (`checksums.json` generated by `scripts/release.sh`):
  ```json
  {"schema":1,"version":"0.1.0","tag":"v0.1.0","files":[
    {"kind":"core","name":"stardust","platform":"x86_64-apple-darwin","file":"stardust-x86_64-apple-darwin",
     "version":"0.1.0","size":9487448,"sha256":"…","blake3":"…"},
    {"kind":"plugin","name":"social","platform":"x86_64-apple-darwin",
     "file":"libstardust_plugin_social-x86_64-apple-darwin.dylib","version":"0.1.0","size":632840,"sha256":"…","blake3":"…"}
  ]}
  ```
- **Double verification.** A downloaded binary must match the manifest's `blake3` (required) and, once the manifest entry is trusted, is re-checked with `sha256`, `blake3` and size before installation. Descriptor-provided hashes are never trusted on their own.
- **Optional Ed25519 signature.** `checksums.json.sig` (hex Ed25519 over the exact manifest bytes) is produced by `scripts/release.sh --sign`. When a public key is pinned (`RELEASE_PUBKEY_HEX` in `crates/core/src/upgrade.rs` or `STARDUST_UPDATE_PUBKEY`), the manifest must carry a valid signature or the update is refused.
- **Failure policy.** Missing manifest, wrong version, unknown artifact, hash mismatch or bad signature ⇒ update refused; the local binary is never replaced.
- **Submodule rollback.** Before a submodule update, the current library and `manifest.json` are copied aside; if the newly installed version fails to load, the old library + manifest are restored and reloaded (`rolled_back: true`), so a bad release cannot brick a submodule.
- **Environment overrides** (for mirrors / tests; loopback `http://` is only allowed on `127.0.0.1`): `STARDUST_UPDATE_CHECK=0` disables checks, `STARDUST_UPDATE_GITHUB_API`, `STARDUST_UPDATE_TRUST_URL`, `STARDUST_UPDATE_PUBKEY`.
- **Publishing a release (local helper):** `scripts/release.sh [--version X.Y.Z] [--docker-linux] [--sign --key key.hex] [--add kind:name:platform=/path]` builds the host and submodule binaries for the current platform, stages them in `dist/vX.Y.Z/`, writes `checksums.json` (+ `.sig`) and prints the `gh release create` command.
- **Publishing a release (automated, all platforms):** push a version tag (`git tag v0.1.0 && git push origin v0.1.0`) — the GitHub Actions workflow builds Windows / macOS / Linux (CLI + desktop), the multi-arch Docker image and the aggregated multi-platform `checksums.json`, then creates the GitHub Release (see §10).

---

## 6. Policy Engine (Rewards / Limits / Distribution)

Stored in `~/.stardust/policy.json`, inspectable and editable with `stardust policy ...` (or the Policy page in the console):

- `allowed_plugins`: whitelist of submodules that may load (default `social,tunnel,sync,dedup,rcm,mplay,assist`);
- `allow_plugin_distribution` / `min_trust_for_plugin_distribution` / `ban_below` / `initial_trust`: P2P submodule distribution switch, trust threshold, ban threshold, starting trust;
- `limits`: `max_blob_bytes`, `max_gossip_bytes`, `max_streams_per_peer`, `max_attachment_bytes`, `max_sync_file_bytes`, `max_streams_opens_per_min`;
- `blocked_peers`, `trust_overrides`, `peer_overrides`, and the trust ledger `trust.json` (every `trust_report` records reason and time);
- Submodules ask the host for permission via `policy_check`; malicious behaviour (unsigned messages, oversized packets, ...) is dropped and logged by the core.

---

## 7. Roadmap

- **Phase 1 (current)**: Windows / macOS / Linux desktop; anonymous social (chat, images/videos/files), service tunnel, work sync, duplicate cleanup, submodule distribution and policy engine.
- **Phase 2**: mobile — Android, iOS, HarmonyOS (Huawei). The core stays Rust + iroh and the submodule ABI is unchanged; mobile will host the same daemon logic in-process behind a system WebView / embedded UI (today it is `ipc.sock` / a local Windows port, which needs to be slimmed down to in-process calls).
- **Mini services**: integrate Aspia (`dchapyshev/aspia`) for remote desktop (RDP/VNC) and file management.
- **Social phase 2**: paid services and resource sharing (paid authorization driven by trust score + policy engine).

---

## 8. Security and Privacy Notes

- The node identity key lives in `~/.stardust/identity.key` (0600). Lose it and you lose the identity — keep a backup; **never export it on an untrusted machine**.
- All P2P traffic (gossip messages, blob chunks, app streams) runs over iroh QUIC connections encrypted with TLS 1.3; each endpoint authenticates with its node key, the relay never sees plaintext. Every gossip message additionally carries an application-layer Ed25519 envelope (`from / ts / nonce / body / sig`); messages with a time skew over 600 seconds or a bad signature are dropped. Blob downloads are verified against their BLAKE3 hash.
- Anonymous channels only hide the channel name and nicknames from broadcast; your public IP / direct addresses may still be visible to peers (as in every P2P network). For stronger anonymity use `--no-relay` on a trusted LAN, or put the node behind a system-level VPN/Tor.
- `--no-relay` uses iroh `Minimal` presets with relay disabled; the endpoint only accepts direct addresses from known node tickets.
- The repository contains no real credentials, domains or user data; tests use synthetic values.

---

## 9. Development

```bash
cargo test --workspace          # 34 unit tests: policy / covenant / envelope / submodule pure functions / plan generation
./scripts/e2e_smoke.sh          # two-node end-to-end smoke: social text+file, tunnel forwarding, bidirectional sync, dedup
bash scripts/build_plugins.sh   # release build and register the six submodules in the data directory
```

Architecture, submodule ABI, protocols and the web console API are documented in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). The deep design review (architecture, security, performance/caching, per-module upgrades, usability, desktop × Docker × web delivery, roadmap) is in [docs/DESIGN_REVIEW.md](docs/DESIGN_REVIEW.md) ([中文版](docs/DESIGN_REVIEW.zh-CN.md)); the bilingual submodule developer guide is [docs/PLUGIN_DEV_GUIDE.md](docs/PLUGIN_DEV_GUIDE.md) ([中文版](docs/PLUGIN_DEV_GUIDE.zh-CN.md)). The feature-by-feature verification matrix (101 items across core, social, tunnel, sync, dedup and the web console, plus the defects fixed during verification) is in [docs/VERIFICATION.md](docs/VERIFICATION.md) ([中文版](docs/VERIFICATION.zh-CN.md)). Remote assistance guides: [mobile remote control](docs/ASSIST_MOBILE.zh-CN.md) and [native CLI viewer](docs/ASSIST_CLI_VIEWER.zh-CN.md).

---

## 10. Release automation (GitHub Actions)

`.github/workflows/release.yml` publishes a complete release whenever a `v*` tag is pushed (`workflow_dispatch` with a version input also works).

```bash
git tag v0.1.0 && git push origin v0.1.0     # triggers the workflow
```

**Jobs**

| Job | Runner | What it does |
| --- | --- | --- |
| `resolve` | ubuntu-22.04 | Derives `version` (`v0.1.0` → `0.1.0`), `tag`, `major.minor` from the tag |
| `build` (matrix) | ubuntu-22.04, ubuntu-24.04-arm, macos-15-intel, macos-15, windows-latest | `cargo build --release --workspace --target <triple>`, packages **CLI + Desktop + Intranet Web** editions (`scripts/ci-package.sh`) and canonical update assets, smoke-tests the binary, uploads artifacts |
| `mobile` | ubuntu-22.04 | Packages the **Mobile edition** (mobile web / PWA bundle `stardust-net-mobile-<version>.zip`, `scripts/ci-package-mobile.sh`) |
| `docker` | ubuntu-22.04 + QEMU/Buildx | Builds `linux/amd64` + `linux/arm64` image from `Dockerfile` and pushes to `ghcr.io/<owner>/<repo>` with tags `<version>`, `<major.minor>`, `latest` (also Docker Hub when `DOCKERHUB_USERNAME` + `DOCKERHUB_TOKEN` secrets exist); additionally exports an **offline Intranet Web Docker bundle** (`docker save` image + compose + `load-and-run.sh`) as `stardust-net-intranet-web-docker-<version>.tar.gz` |
| `release` | ubuntu-22.04 | Downloads every artifact, verifies that all editions (CLI / Desktop / Intranet Web / Mobile / Intranet Web Docker) are present, writes the aggregated `checksums.json` (schema 1, sha256 + blake3, 5 platforms × core + 7 submodules), optionally signs it, and publishes the GitHub Release with all assets |

**Supported editions**

| Edition | Systems | Artifact |
| --- | --- | --- |
| Desktop | Windows / macOS (Intel + Apple silicon) / Linux (x86_64 + arm64) | `stardust-net-desktop-<platform>.app.zip / .tar.gz / .zip` |
| Intranet Web (single instance, many LAN users) | native launcher on all 5 platforms + Docker (linux/amd64 + arm64) | `stardust-net-intranet-web-<platform>.tar.gz|.zip` (run `./start-intranet-web.sh` or `Start Intranet Web.bat`, listens on `0.0.0.0:9787 --lan`), `stardust-net-intranet-web-docker-<version>.tar.gz` (offline `docker load` bundle), or `ghcr.io/hktalent/stardust-net:<version>` |
| Mobile (mobile web / PWA) | iOS Safari, Android Chrome/Edge (add to home screen), any mobile browser | served by every node at `http://<node>:9787/mobile` (plus `/manifest.webmanifest`, `/sw.js`, `/icons/*`); standalone bundle `stardust-net-mobile-<version>.zip` |
| CLI | all 5 platforms | `stardust-net-cli-<platform>.tar.gz|.zip` |

**Platforms and assets**

| Platform (`<platform>` in asset names) | Builds | CLI archive | Desktop archive | Intranet Web archive |
| --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | CLI + desktop + intranet web | `stardust-net-cli-<platform>.tar.gz` (`stardust`, `libstardust_plugin_*.so`, READMEs) | `stardust-net-desktop-<platform>.tar.gz` (`stardust-net-desktop` launcher, `stardust-net.desktop`, `install.sh` → adds menu entry + `~/.local/bin/stardust-net-desktop`) | `stardust-net-intranet-web-<platform>.tar.gz` (`start-intranet-web.sh`, `README-intranet-web.txt`, `mobile/` PWA assets) |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | CLI + desktop + intranet web | `stardust-net-cli-<platform>.tar.gz` | `stardust-net-desktop-<platform>.app.zip` (self-contained `星尘之网.app` built by `scripts/make-macos-app.sh`) | `stardust-net-intranet-web-<platform>.tar.gz` (`start-intranet-web.sh`, `mobile/`) |
| `x86_64-pc-windows-msvc` | CLI + desktop + intranet web | `stardust-net-cli-<platform>.zip` (`stardust.exe`, `stardust_plugin_*.dll`, READMEs) | `stardust-net-desktop-<platform>.zip` (`StardustNet/` with `stardust.exe`, DLLs and `Stardust Net.bat` launcher) | `stardust-net-intranet-web-<platform>.zip` (`Start Intranet Web.bat`, `mobile/`) |

**Mobile / PWA details.** Every node serves the mobile guide at `/mobile` (`/m`), the PWA manifest at `/manifest.webmanifest`, the shell-only service worker at `/sw.js` (never caches `/api/*`) and the icons at `/icons/*` + `/apple-touch-icon.png`. The console UI itself is responsive (off-canvas drawer for the sidebar, single-column cards, touch-friendly controls, safe-area padding) and declares `apple-mobile-web-app-capable` / `theme-color` so "Add to Home Screen" launches it full-screen on iOS. Over plain intranet HTTP, iOS runs full-screen and Android creates a shortcut; the full offline shell (Service Worker) activates over HTTPS or localhost. See `docs/PACKAGING.zh-CN.md` for all editions and the artifact matrix.

Every platform job also emits the canonical update assets consumed by self-upgrade and by `checksums.json`: `stardust-<platform>` (Windows: `.exe`) and `libstardust_plugin_<name>-<platform>.<so|dylib|dll>` for `social`, `tunnel`, `sync`, `dedup`, `rcm`. The release job refuses to continue unless all five core platforms and all five submodules per platform are present (30 manifest entries).

**Signing (optional, recommended).** Add a repository secret `STARDUST_RELEASE_KEY` containing a 32-byte Ed25519 seed in hex. The `release` job then runs `stardust upgrade sign release/checksums.json --key <file> --out release/checksums.json.sig` and uploads `checksums.json.sig` alongside the manifest. Pin the matching public key in `RELEASE_PUBKEY_HEX` (or `STARDUST_UPDATE_PUBKEY`) and nodes will refuse any manifest without a valid signature. Without the secret the release is still produced (hash-verified, unsigned).

**One-shot key rotation + release.** `scripts/rotate-release-key.sh` regenerates `~/.stardust-release.key`, uploads it as `STARDUST_RELEASE_KEY`, derives and pins the matching public key in `RELEASE_PUBKEY_HEX`, runs the signing tests, commits/pushes, bumps the workspace version, pushes the `v<version>` tag and (by default) waits for the Release workflow and verifies that a signed `checksums.json.sig` was published and accepted by the freshly built binary:

```bash
scripts/rotate-release-key.sh --yes                 # rotate key + publish next patch release
scripts/rotate-release-key.sh --no-release --yes    # rotate key only
scripts/rotate-release-key.sh --version 0.2.0 --yes # explicit version
scripts/rotate-release-key.sh --dry-run             # print the plan, change nothing
```

It refuses to run on a dirty tree, off `main`, or when GitHub Releases already exist (rotating invalidates the compile-time key of already published nodes) unless `--force` is given. The old seed is backed up next to the new one as `~/.stardust-release.key.bak.<timestamp>` (0600).

**Desktop notes**

- macOS bundles in this workflow are ad-hoc (unsigned / not notarized). If Gatekeeper quarantines the downloaded app: `xattr -dr com.apple.quarantine "/Applications/星尘之网.app"` (or right-click → Open).
- Linux desktop: unpack, run `./install.sh`, then launch "Stardust Net" from the application menu (starts the local console at `127.0.0.1:9787` and opens the browser).
- Windows desktop: unpack `StardustNet/` and double-click `Stardust Net.bat` (initialises the data directory on first run, then starts the console).
- Docker LAN shared instance: `deploy/docker/docker-compose.yml` pulls `ghcr.io/hktalent/stardust-net:${STARDUST_VERSION:-latest}`; for air-gapped LANs download `stardust-net-intranet-web-docker-<version>.tar.gz`, unpack and run `STARDUST_WEB_TOKEN='<strong-admin-token>' ./load-and-run.sh` (see `deploy/docker/README.zh-CN.md`).
- Intranet web archive: unpack, run `./start-intranet-web.sh` (Windows: `Start Intranet Web.bat`); it initialises `./data`, generates an admin token in `data/intranet-web-admin.token`, listens on `0.0.0.0:9787` with `--lan`, and prints the admin console URL and the `/mobile` phone URL. Per-user tokens: `stardust --data-dir ./data web-user add <name>`.
- Mobile: open `http://<node-ip>:9787/mobile` on the phone, enter the node address + a token, then "Add to Home Screen".

**Secrets used:** `GITHUB_TOKEN` (built-in, for GHCR + Release), optional `STARDUST_RELEASE_KEY`, optional `DOCKERHUB_USERNAME` / `DOCKERHUB_TOKEN`.

**Local dry-run of the packaging step** (no CI needed):

```bash
cargo build --release --workspace
bash scripts/ci-package.sh x86_64-apple-darwin x86_64-apple-darwin macos 0.1.0 dist-stage
```


## License

Stardust Net is released under the **GNU Affero General Public License v3.0 (AGPL-3.0)**. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Because AGPL-3.0 applies to network use, the running demo at https://sdn.51pwn.com/ and any modified network deployment must offer users the corresponding source; the canonical source is this repository. Portions of the macOS native capture path are adapted from RustDesk (`libs/scrap/quartz`, AGPL-3.0; upstream scrap MIT).
