# Stardust Net — Deep Design Review

> 中文版：[DESIGN_REVIEW.zh-CN.md](DESIGN_REVIEW.zh-CN.md) · Scope: core (`stardust`), submodules (`social / tunnel / sync / dedup / rcm / mplay`), delivery across CLI, desktop (Windows / macOS / Linux), Docker LAN edition and the web entry `https://sdn.51pwn.com/`.

This review lists what the system gets right, what is missing, and what was implemented in this round versus what remains on the roadmap. Status tags: **[done]** implemented & verified · **[this round]** implemented in this round · **[backlog]** designed, not yet implemented.

---

## 1. Architecture

**Current shape (sound):** one static Rust core owns identity, encrypted P2P (iroh), gossip domains, blob store, streams, policy, quality routing, upgrade trust and the plugin host. Every feature is a `cdylib` submodule that cannot run alone, ships its own UI bundle and talks to the network only through host effects. The web console is a thin local HTTP shell over the daemon IPC; the same daemon serves CLI, desktop, Docker and the public demo.

| # | Gap found | Recommendation | Status |
| --- | --- | --- | --- |
| A1 | `enabled_plugins` defaulted to all four submodules, contradicting "on-demand modules". | Empty default; `plugin_list` exposes the built-in catalog (`available: true`) so a fresh node can click **Load**; first load fetches + verifies the module, then persists it as user opt-in. | **[this round]** |
| A2 | `plugin list` CLI only showed local manifest; CLI refused plugins outside a hard-coded trio (`social/tunnel/sync`) so `rcm` could not be called. | CLI routes every plugin through the daemon `call` (unknown/unloaded plugins get a clear error) and lists the catalog + per-plugin `loaded/installed/available/in_whitelist`. | **[this round]** |
| A3 | No machine-readable module catalog (title, description, capabilities). | Add `catalog` entries to `plugin_list`: `{name, title, desc, capabilities[], min_core_version, size}` and expose them on sdn as `catalog.json` for the console and docs. | **[backlog]** |
| A4 | Submodule ABI v1 has no compatibility declaration per plugin; a core upgrade could load an ABI-mismatched library (host checks version, but no per-plugin `min_core`). | Add `min_core_version` + `abi_version` to the plugin manifest; refuse load with an actionable message; keep ABI v1 additive. | **[backlog]** |
| A5 | Quality nodes cache channel directories and version info, but not plugin binaries/descriptors. | Add plugin descriptors + verified builds to the quality-node cache (P2P offers already exist; descriptor gossip for "which plugin versions I host" would make cold starts offline-friendly). | **[backlog]** |
| A6 | Single process: a buggy third-party cdylib runs in the daemon address space (panic is caught, memory corruption is not). | Document the trust model (only install modules signed by the GitHub manifest); optionally run untrusted third-party modules in a child process using the same ABI over IPC. | **[backlog]** |

## 2. Core functionality — what is still missing

- **Identity portability:** export/import an encrypted node identity + data directory (for "move my node from home PC to laptop"). Required for real cross-device continuity. **[backlog]**
- **Service management:** Linux `systemd --user` unit, macOS `launchd` plist, Windows Task Scheduler / service wrapper, plus `stardust autostart on|off`; today the daemon is spawned on demand only. **[backlog]**
- **Health & diagnostics:** `stardust doctor` (checks ports, data-dir permissions, relay reachability, disk, clock skew, plugin ABI), downloadable redacted log bundle. **[backlog]**
- **Backup/restore:** `stardust backup --out file` / `restore` (config + KV + identity, optional blob index). **[backlog]**
- **Time & replay safety:** gossip messages carry no monotonic sequence/nonce; add per-topic message-id + dedup window to block replay floods. **[backlog]**
- **Observability:** metrics endpoint (counts/bytes/peer RTT/histogram) behind admin token; current console shows only snapshot counters. **[backlog]**

## 3. Security

| # | Finding | Mitigation now / recommendation | Status |
| --- | --- | --- | --- |
| S1 | Update trust root is the GitHub account + optional Ed25519 signature; by default `RELEASE_PUBKEY_HEX` is empty, so integrity = TLS + GitHub account security. | Keep the manifest as the single gate (already enforced: sdn/P2P candidates must match GitHub `version`+`blake3`, hash re-verified after download, failed update rolls back). **Operational rec:** configure `STARDUST_RELEASE_KEY` and pin `RELEASE_PUBKEY_HEX` so nodes reject unsigned manifests. | **[backlog: ops]** |
| S2 | Web console token in URL query (`?token=`) can leak via browser history / proxy logs. | Support `X-Stardust-Token` header (already), add a one-time exchange (`/auth?ticket=` → HttpOnly `SameSite=Strict` cookie) and document reverse-proxy TLS for LAN. | **[backlog]** |
| S3 | LAN mode speaks plain HTTP; tokens are visible on the LAN wire. | Document: front with nginx/Caddy TLS or run inside WireGuard/Tailscale; keep `--lan` opt-in and log a warning banner on startup when bound to non-loopback without TLS. | **[backlog]** |
| S4 | Login rate limiting is a fixed 150 ms delay per failure; no per-IP quota or lockout. | Add per-IP token-bucket (e.g. 10 failures / 5 min → exponential delay + temporary 429) and admin lockout recovery via CLI. | **[backlog]** |
| S5 | Remote-connect-manager (RCM) integration embeds a user-supplied endpoint in an `<iframe>`; a malicious endpoint could try clickjacking/social engineering inside the console. | Module state is per-user, endpoint must be http/https; console uses strict CSP + `referrerpolicy="no-referrer"`; recommendation: add a visible origin badge and optional allowlist in policy. | **[this round: basic]** / **[backlog: allowlist]** |
| S6 | Plugin commands are a JSON string API; no per-command capability scopes. | Enforce policy capabilities (`net.gossip`, `blob`, `stream`, `fs.plugin_dir`, …) per plugin in the host before applying effects; policy already has `allowed_plugins` whitelist and action checks. | **[backlog]** |
| S7 | Audit trail: admin actions (config/policy/module load/upgrade) are logged in `stardust.log` but not structured. | Add JSONL audit log with actor (`admin token name`) + action + result; expose last 200 events to admins. | **[backlog]** |
| S8 | Supply chain hardening beyond hashes. | Reproducible builds, SBOM, pinned toolchain (`rust-toolchain.toml`), dependency review in CI, signed tags. | **[backlog]** |

## 4. Performance, speed and caching

| # | Finding | Recommendation | Status |
| --- | --- | --- | --- |
| P1 | Every `plugin load` / upgrade check re-fetches the GitHub `checksums.json` and sdn descriptors. | Add short-TTL (60 s) in-memory cache for the trust manifest and sdn descriptors, keyed by URL, with `STARDUST_TRUST_CACHE_MS=0` escape hatch; parallel module loads then cost one GitHub call. | **[backlog]** |
| P2 | Fresh modules need a network round-trip at load time. | Prefetch the manifest in the background on daemon start (does not download code — only the tiny JSON), so **Load** only downloads the module binary. | **[backlog]** |
| P3 | Blob transfers: async, chunked, multi-threaded (verified earlier: parallel chunk workers). | Expose per-transfer progress + concurrency in the console; tune chunk size per LAN vs WAN; reuse blob cache between sync/social. | **[partly done]** |
| P4 | Desktop cold start: console starts daemon + loads config; modules are no longer loaded at start (this round) → measurably faster start & lower RSS. | Measure & record baseline in `docs/VERIFICATION.md`; add `stardust perf` self-benchmark. | **[this round: effect]** / **[backlog: measure]** |
| P5 | Web console assets are inlined in one HTML (no extra RTT — good); SSE stream has no backpressure/queue limit. | Cap per-connection SSE queue (drop oldest with a `lagged` event) to protect the daemon from slow clients. | **[backlog]** |
| P6 | Dedup/sync do filesystem walks on demand; no incremental scan cache. | Persist file-index cache (path, size, mtime, inode, blake3) in SQLite; incremental rescan; bounded I/O threads. | **[backlog]** |
| P7 | Docker desktop/LAN instances all hit GitHub for manifest on module load; a LAN with 20 users shares the daemon cache. | One daemon = one cache (after P1). For multi-container LANs, point `STARDUST_PLUGIN_DIST_URLS` at an internal mirror descriptor (sdn or local nginx) — integrity still pinned to GitHub manifest. | **[backlog]** |

**Caching layers — current vs target**

| Layer | Now | Target |
| --- | --- | --- |
| Peer directory / quality peers | pushed by quality nodes, pruned TTL 10 min (done) | persist across restarts |
| Trust manifest (GitHub checksums.json) | fetched per load | TTL cache + startup prefetch (P1/P2) |
| sdn plugin descriptors | fetched per load | TTL cache |
| Plugin binaries | cached in `<data>/plugins` + added to blob store for P2P re-serving; rollback copy kept during upgrade | keep N-1 version for offline downgrade/rollback |
| Channel directory (public channels) | cached on quality nodes & pushed to new nodes (done) | page/version incremental update |
| Web console assets | inline single HTML, `Cache-Control: no-store` | unchanged (tiny + always fresh) |

## 5. Per-module upgrade (independent of the core)

**Implemented:** manifest schema 1 (`kind/name/platform/file/version/size/sha256/blake3`), GitHub trust anchor, parallel candidate collection (GitHub Release / sdn / P2P gossip offers, quality nodes preferred), exact `version+blake3` match required, post-download verification, automatic rollback if the new library fails to load, plugin binaries re-seeded into the blob store for P2P serving, `upgrade check/apply/sign`, CI release pipeline for 5 platforms + multi-arch Docker.

**Remaining:** prerelease/beta channel selection; downgrade pin (`STARDUST_PIN_PLUGIN=social=0.1.0`); optional automatic check interval with user notification (never silent install); per-plugin changelog display in the console; signature pinning as default once the release key is configured (S1); revocation list for a compromised version.

## 6. Usability

**This round:** one-line remote installers on `sdn.51pwn.com` for macOS/Linux (`install.sh`, `--desktop` supported) and Windows (`install.ps1`), each verifying SHA-256/BLAKE3 against the GitHub release manifest before installing; click-to-copy buttons (with fallback for non-secure contexts); module cards show "not installed · fetched on Load" and the Load button is enabled for catalog modules, so a fresh node truly installs modules on demand with one click.

**Backlog:** first-run wizard (nickname/avatar/import ticket), QR code ticket sharing, tray/menu-bar app for the desktop editions (open console / quit / autostart), in-console log viewer, human-readable error codes with "what to do" hints, one-click "copy LAN URL + token" for admin to distribute to colleagues, i18n of CLI errors.

## 7. Desktop (Windows / macOS / Linux) × Docker LAN × Web linkage, sync, update & delivery

**One product, five delivery channels**

| Channel | Entry | Module source | Update path |
| --- | --- | --- | --- |
| CLI (5 platforms) | `stardust` binary from `install.sh` / `install.ps1` or release zip/tar | on-demand: GitHub manifest → GitHub asset / sdn / P2P | `stardust upgrade check|apply`, same for plugins |
| Desktop (macOS `.app`, Linux `.desktop` + launcher, Windows `.bat`+exe) | double-click → starts local daemon + console `127.0.0.1:9787` → default browser | same (shared data dir `~/.stardust` / `%USERPROFILE%\.stardust`) | desktop bundle updates via installer/release; modules and core inside use the same self-upgrade |
| Docker LAN (single instance, many users) | `ghcr.io/hktalent/stardust-net:<version>` + `deploy/docker/docker-compose.yml`; users open `http://<lan-ip>:9787/?token=<own token>` | admin loads modules; the shared node caches verified builds for everyone; descriptors can be pointed to an internal mirror | image tag bump (watchtower/compose pull); admin upgrades modules/core from the console |
| Public web `https://sdn.51pwn.com/` | landing page + online demo console (`/console?token=…`) + install scripts + plugin descriptor/binary distribution | demo instance's modules come from the same release manifest | rebuilt from the same repo, bind-mounted site dir |
| GitHub Release | single source of truth: 5 platform assets, desktop archives, `checksums.json` (+ optional `.sig`), multi-arch image | trust anchor for every channel above | tag `v*` → workflow |

**Linkage & sync recommendations**

1. **Identity & data are portable across channels** because every channel uses the same `<data>` layout (`config.json`, `web_users.json`, `plugins/`, `plugin_data/`, blob store). Add `stardust export/import` (A) and document moving a data dir between desktop and Docker.
2. **Web is a first-class client, not a separate product:** `sdn.51pwn.com` hosts the installers, the plugin mirrors and a demo console; it must never become a required server — all real traffic stays P2P. The public site should show `latest version` + release notes fetched from GitHub at build time (already static-friendly).
3. **Docker LAN edition shares one node:** roles (`admin`/`user`) are implemented; add per-user social/workspace separation or documented trust boundary ("one LAN node = one team, shared social graph and sync state"); recommended for a team where members trust each other, or run one container per team.
4. **Update propagation:** a tag builds once; GitHub Release is canonical; Docker image and installers derive from it. A node that updates a plugin re-seeds the blob so other nodes can fetch it P2P (still manifest-verified). Add a "fleet" view for admins: show which modules/versions are loaded on the node and their verification source.
5. **Offline / air-gapped LAN:** allow an admin to pre-seed `<data>/plugins/*.so` and a local `checksums.json` signature; the loader should accept a local manifest signed by the pinned key (`STARDUST_TRUST_URL=file:///...` is already the pattern) — document and test.

## 8. Submodule-by-submodule notes

| Module | What to add next | Integration with core |
| --- | --- | --- |
| **social** | Per-message auto-delete timer (already available), MLS-style forward secrecy for long-lived channels, spam scoring fed by `trust_report`, message search (local index), push-to-notify on desktop, QR invite for channels. | Use `host.topic("social", …)`, quality-node channel cache; publish moderation events on the existing `social` topic; never bypass `policy_check`. |
| **tunnel** | Per-service auth (password / shared token), TLS termination option, RDP profile hints, bandwidth cap per tunnel, abuse reporting; "private by default" toggle for new mappings. | Use stream effects `stream_open/write/close` with `proto` tags; register `txxx://` handler in desktop builds; show active tunnels in the console's Net view. |
| **sync** | Version history (keep last N versions as blobs), `.stardustignore`, bandwidth limits, conflict UI, sync pause per folder, password KDF upgrade (Argon2id) and per-device keys. | Reuse blob store (dedup already content-addressed); emit progress via `eff_notify("sync", …)`; respect policy `allowed_plugins` and storage quota. |
| **dedup** | Scheduled scan, trash retention policy (days/size), preview-before-link mode, exclusions for system dirs, cross-platform reparse-point/symlink safety warnings. | Runs locally, no daemon required for CLI; expose scan reports to the console via `call dedup …`; keep it the reference for "optional local-only submodule". |
| **mplay** (new) | Embed the mplay self-hosted media library (default `http://127.0.0.1:8737`) as an on-demand submodule; next: verified mplay binary bootstrap, optional auth/header injection when reached through `tunnel`. |
| **rcm** (new) | Bundle a pinned, checksum-verified RCM server binary download (or docker run helper); optional auth header support when RCM is proxied via `tunnel`; deep-link `stardust rcm open <conn-id>`; per-user endpoint allowlist policy. | On-demand module: renders an iframe to a configurable `http(s)` endpoint, stores `endpoint` in host KV, validates URL schemes; loads from the same GitHub manifest as all modules; removing the module removes the tab entirely. |

**Cross-cutting guidance for submodule authors:** see the bilingual guide [PLUGIN_DEV_GUIDE.md](PLUGIN_DEV_GUIDE.md) / [PLUGIN_DEV_GUIDE.zh-CN.md](PLUGIN_DEV_GUIDE.zh-CN.md). Golden rules: state machine only (no runtime), validate all inputs, respect policy, use host topics/effects, ship i18n for both languages, keep the UI bundle self-contained and scoped.

## 9. Priority roadmap (next two iterations)

| Priority | Item | Why |
| --- | --- | --- |
| P0 | Configure Ed25519 release key & pin `RELEASE_PUBKEY_HEX`; per-IP web login throttle; TLS guidance in Docker compose (Caddy/nginx sample) | Closes the only two "medium-high" security gaps. |
| P1 | Trust-manifest TTL cache + startup prefetch; SSE backpressure; `stardust doctor` | Perceived speed & reliability. |
| P1 | RCM binary bootstrap inside `rcm` module (verified download), endpoint allowlist | Makes RCM a true one-click module. |
| P2 | Service autostart (`systemd --user` / `launchd` / Windows), tray app, identity export/import, backup/restore | Desktop product completeness. |
| P2 | Plugin catalog metadata + capability scopes + audit JSONL; incremental scan caches for sync/dedup | Ecosystem scalability & enterprise readiness. |
| P3 | Beta channel, version pinning, revocation list, fleet/admin view | Operational maturity at scale. |
