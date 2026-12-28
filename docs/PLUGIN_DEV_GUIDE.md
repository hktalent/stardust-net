# Stardust Net Submodule Developer Guide

> 中文版：[PLUGIN_DEV_GUIDE.zh-CN.md](PLUGIN_DEV_GUIDE.zh-CN.md)

Anyone can build a Stardust Net submodule (plugin). A submodule is a **`cdylib` shared library** that is loaded by the host core at runtime, ships its **own UI bundle**, and can **never run on its own** — it talks to the outside world only through the host (encrypted P2P gossip/blobs/streams, KV storage, policy, quality routing). This guide is the complete contract: copy `plugins/rcm/` as a starting point.

---

## 1. How submodules fit into the system

```
┌──────────────────────────── stardust (core binary) ───────────────────────────┐
│ iroh endpoint · encrypted P2P · gossip(domain topics) · blob store            │
│ stream multiplexer · policy engine · quality routing · upgrade trust manifest │
│ plugin host: loads <data>/plugins/libstardust_plugin_<name>.<so|dylib|dll>   │
│ web console: shell + nav + SSE + /api/rpc → IPC → daemon                      │
└───────────────┬───────────────────────────────┬───────────────────────────────┘
        ABI v1  │ HostApi { call, free }        │ ui bundle {html, css, js, i18n}
                ▼                               ▼
   submodule (cdylib, state machine)      console tab (rendered only while loaded)
   e.g. social, tunnel, sync, dedup, rcm
```

Key rules (enforced by the core):

| Rule | Why |
| --- | --- |
| Submodules are **not loaded at startup by default** (`enabled_plugins = []`). The user loads one from the console ("Load") or with `stardust plugin load <name>`. | Small attack surface, fast cold start, the submodule only exists on disk when needed. |
| Loading triggers an **on-demand update check**: the core fetches the GitHub Release `checksums.json`, then fetches candidate builds in parallel from the GitHub Release assets, sdn (`sdn.51pwn.com/stardust/plugins/<name>/<platform>.json`) and P2P peers (gossip offers, quality nodes first), accepts **only** candidates whose `version` and `blake3` match the GitHub manifest, verifies the hash after download and rolls back on failure. | Supply-chain integrity: a malicious node or mirror cannot inject code. |
| A submodule only gets what `HostApi` exposes — no direct filesystem, network or process access. | Sandboxing by construction. |
| Each submodule owns its UI (`ui/html/css/js/i18n`) and the core renders it **only while loaded**; unloading removes the tab and cleans its temporary data. | Modules are optional features, not core bloat. |
| Submodules live in the same workspace version and are packaged by `scripts/ci-package.sh` as `libstardust_plugin_<name>-<platform>.<ext>` with a `checksums.json` entry (`kind: "plugin"`). | Self-upgrade per module, independent of the core version. |

---

## 2. Repository layout for a new submodule

```
plugins/<name>/
├── Cargo.toml           # cdylib crate; name = "stardust-plugin-<name>", lib name = "stardust_plugin_<name>"
├── src/lib.rs           # plugin state machine (the only Rust source needed in most cases)
└── ui/
    ├── ui.html          # HTML fragment injected into the console (no <html>/<body>)
    ├── ui.css           # scoped styles
    ├── ui.js            # behaviour; runs inside the console page
    └── ui.i18n.json     # {"zh": {...}, "en": {...}} translations keyed "<name>.xxx"
```

1. `cargo new --lib plugins/<name>` is not enough — copy `plugins/rcm` and rename.
2. Add `"plugins/<name>"` to `[workspace] members` in the root `Cargo.toml`.
3. Register `<name>` in these places (all one-liners):
   - `crates/core/src/runtime.rs` — the `builtin` catalog array in `plugin_list`, and (if it should be loadable on a fresh node without a local file) nothing else is required; the core will fetch it on `plugin load`.
   - `crates/core/src/policy.rs` — `default_allowed_plugins()` (whitelist; otherwise users must enable it under Policy).
   - `scripts/build_plugins.sh`, `scripts/ci-package.sh` (`PLUGINS=(...)`), `scripts/release.sh`, `.github/workflows/release.yml` (`got != [...]` completeness check), `Dockerfile` (build/copy the `.so`).
   - `crates/core/src/web_ui.html` — optional `pluginMeta` entry (`icon`, `color`) and `plugin.<name>.desc` zh/en strings.
4. Build and smoke test:

```bash
cargo build --release -p stardust-plugin-<name>
cargo test --release -p stardust-plugin-<name>
cargo run --release -p stardust-net -- --data-dir /tmp/sd-dev --plugin-dir target/release plugin load <name>
cargo run --release -p stardust-net -- --data-dir /tmp/sd-dev <name> meta
```

---

## 3. The crate manifest

```toml
[package]
name = "stardust-plugin-hello"
description = "星尘之网子程序：示例"
version.workspace = true
edition.workspace = true
license.workspace = true

[lib]
name = "stardust_plugin_hello"
crate-type = ["cdylib"]

[dependencies]
stardust-sdk = { workspace = true }
serde = { workspace = true }
serde_json = { workspace = true }
```

Rules: the crate must be `cdylib` only; do not pull in `tokio`/`iroh`; keep dependencies tiny (the host already ships them — currently only `serde` + `serde_json` are re-exported via the SDK). The built file name must be `libstardust_plugin_<name>.<ext>` on macOS/Linux (the host looks for `libstardust_plugin_<name>.dylib|.so`, `stardust_plugin_<name>.dll` on Windows). No `println!` — use `host.log`.

---

## 4. The ABI (SDK v1)

`stardust_sdk::export_plugin!(MyPlugin);` exports the five C symbols (`stardust_plugin_abi_version/new/dispatch/free_string/free`). The host checks `ABI_VERSION == 1`; **breaking the trait or the host API requires bumping `ABI_VERSION`** and rebuilding all submodules.

```rust
pub trait Plugin: Sized + Send + 'static {
    fn new(host: Host) -> Self;                                          // read kv_get("config") here
    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String>;
    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {}                  // gossip, blob_done, stream_in, tick…
    fn on_start(&mut self, cx: &mut Ctx) {}                              // join topics / resume background work
    fn on_stop(&mut self, cx: &mut Ctx) {}
}
```

### 4.1 Commands

- `stardust <name> <cmd> [args...]` (CLI) or `{"cmd":"call","plugin":"<name>","args":["<cmd>", ...]}` over `/api/rpc` / IPC. `args[0]` is the command name, the rest are strings.
- **Required commands:** `meta`, `ui`, `info`.
  - `meta` — **module descriptor; every submodule definition must at least carry an introduction/description attribute.** It returns a static JSON object (same shape as the core catalog entry shown on the console card and in `stardust plugin list` → `plugins[].meta`). Minimum fields: `name`, `title{zh,en}`, `description{zh,en}` (required, both languages, one clear sentence of what the module does), `icon`, `category`, `version`, `upstream`, `tags[]`, `default_loaded` (must be `false`: submodules are loaded on demand); service-backed modules also set `needs_external_service: true` and `default_endpoint` (see `plugins/rcm`, `plugins/mplay`).
  - `ui` — returns the UI bundle (see §5).
  - `info` — name/title/version + human-readable live status.
  Put the heavy logic in pure helper functions so they can be unit-tested without a host.

Descriptor example (also replicate it in `crates/core/src/runtime.rs::builtin_meta` so the card shows the description before the module is installed):

```json
{
  "name": "hello",
  "title": {"zh": "示例子模块", "en": "Hello Submodule"},
  "description": {"zh": "至少一句话说明这个子模块做什么。", "en": "At least one sentence describing what this submodule does."},
  "icon": "🧩", "category": "tools", "version": "0.1.0",
  "upstream": "https://github.com/<you>/<repo>", "tags": ["hello", "example"],
  "default_loaded": false,
  "needs_external_service": false
}
```
- Return JSON (`Value`) on success, `Err(String)` with a **user-facing zh message** on failure. Never `panic!` on user input — the host catches panics per call, but a panic aborts that command.
- Validate every argument: lengths, characters, URL schemes (see `sanitize_endpoint` in `plugins/rcm/src/lib.rs`).

### 4.2 Host capabilities (`Host`, cheap JSON calls into the core)

| Method | Purpose |
| --- | --- |
| `host.log(level, msg)` | Write to the node log (`debug|info|warn|error`); never log secrets. |
| `host.node_info()` | `{node_id, nickname, platform, version, ...}`. |
| `host.now_ms()` | Wall clock (ms). |
| `host.topic(domain, &[parts])` | Derive the canonical gossip topic for a domain (`social`, `tunnel`, `sync`, `plugin:<name>`, …). Always use this instead of inventing topic strings. |
| `host.kv_get(key)` / `host.kv_set(key, &Value)` | JSON KV persisted by the core (per plugin, inside `<data>/plugins_kv/<name>.json`). Use it for settings and small state. |
| `host.storage_dir()` | Absolute path of the plugin's private data directory (`<data>/plugin_data/<name>`); usable for larger files. |
| `host.peers()` | Currently known peers `{node_id, status, ...}`. |
| `host.policy_check(action, peer)` | Ask the policy engine (`(allowed, reason)`); respect it for every inbound/outbound action. |
| `host.trust_report(peer, delta, reason)` | Adjust a peer's trust score (used by anti-spam / abuse handling). |
| `host.quality_self()` / `host.quality_peers()` | Quality-node self score and ranked quality peers (prefer them for caching / routing). |
| `host.random_hex(n)` | Cryptographically random hex (use for ids / nonces). |

### 4.3 Effects (`Ctx::effect`) — how a submodule reaches the network

A plugin never blocks on I/O: it emits an effect and the host performs it asynchronously, delivering the result later through `on_event`.

```rust
use stardust_sdk::*;

// join / leave a gossip topic (e.g. in on_start)
cx.effect(eff_gossip_join(&topic));
// publish a JSON message on a topic (broadcast to peers on that topic, encrypted in transit)
cx.effect(eff_gossip_send(&topic, json!({"type": "hello", "msg": text})));
// large files: chunked, async, parallel transfer via the iroh blob store
cx.effect(eff_blob_add("up-1", &path));                 // → on_event {kind:"blob_added", req_id, hash, size}
cx.effect(eff_blob_download("dn-1", &hash, &dest));     // → on_event {kind:"blob_done", req_id, hash, path}
cx.effect(eff_blob_export("ex-1", &hash, &dest));
// direct peer streams (chat presence, tunnel traffic, RDP…)
cx.effect(eff_stream_open("s1", &peer, "<name>", "proto", json!({})));
cx.effect(eff_stream_write(handle, &b64));
cx.effect(eff_stream_eof(handle));  cx.effect(eff_stream_close(handle));
// UI push (SSE) and notifications
cx.effect(eff_notify("hello", json!({"text": "hi"})));
// trust adjustment
cx.effect(eff_trust(&peer, -10, "spam"));
```

Inbound events arrive as `on_event(ev)` where `ev["kind"]` is one of `gossip` (with `topic`, `data`, `from`), `blob_added`, `blob_done`, `blob_exported`, `stream_open`, `stream_data`, `stream_closed`, `tick`, … — inspect the existing plugins (`plugins/social/src/lib.rs`, `plugins/sync/src/lib.rs`, `plugins/tunnel/src/lib.rs`) for complete examples.

### 4.4 Lifecycle

1. `new(host)` — instantiate, load persisted settings (`host.kv_get("config")`).
2. `on_start(cx)` — join topics, resume broadcasts, report ready.
3. `command` / `on_event` — serve RPC and network events.
4. `on_stop(cx)` — flush state, leave topics. The core then deletes the module's tab and temporary data; `plugin_data/<name>` and KV persist unless the user removes them.

---

## 5. The UI bundle contract

The `ui` command returns:

```json
{
  "id": "<name>",
  "order": 50,
  "icon": "🧩",
  "title": {"zh": "中文标题", "en": "English title"},
  "html": "<div class=\"grid\">…</div>",
  "css": "…",
  "js": "(function(){ … })();",
  "i18n": {"zh": {"<name>.title": "…"}, "en": {"<name>.title": "…"}}
}
```

- **HTML** is a fragment (no `<html>`, `<head>` or `<body>`), inserted into the console content area when the tab is opened. It is re-inserted on every open — keep ids prefixed with `<name>-` to avoid collisions.
- **CSS** is injected into a `<style>` while the module is loaded and removed on unload. Do not use global element selectors; scope with your prefix.
- **JS** runs once when the module is loaded (wrapped in an IIFE to avoid globals leaking; expose only `window.<name>…` handlers referenced by `onclick`). Available helpers inside the console page:
  - `$(id)` — `document.getElementById`; `esc(s)` — HTML escape; `t(key, vars)` — i18n lookup (your `i18n` bundle is merged with the console dictionary; `data-i="key"` attributes are auto-translated and re-rendered on language switch);
  - `toast(msg, kind)` — `kind` ∈ `ok|err|''`; `fmtSize(n)`; `short(id)`;
  - `ipc({cmd, ...})` — raw console RPC; `call('<name>', cmd, ...args)` — invoke your own `command` (same as `stardust <name> <cmd>`);
  - `SD.on({show: async () => {...}})` — register a callback that runs every time the tab is opened. Use it to fetch state and (re)load data.
- Always set `data-i="<name>.key"` for visible text and provide both `zh` and `en` strings.
- Do not use external CDNs, inline `<script>` tags or `eval`; the console enforces a strict CSP. `iframe` to a local/remote service is allowed (see `plugins/rcm`).
- Escape every dynamic value with `esc()` before injecting into `innerHTML`; never trust network data.

---

## 6. Security & privacy checklist (reviewer will verify)

- [ ] No secrets in logs or errors; tokens/passwords never returned by `info`/`status`.
- [ ] All command arguments validated (length, charset, scheme for URLs); no path traversal when using `host.storage_dir()`.
- [ ] Every network action respects `host.policy_check`; abuse reports via `host.trust_report`.
- [ ] Gossip payloads are treated as untrusted: size limits, schema check, ignore malformed messages silently (count them, don't crash).
- [ ] The plugin never tries to spawn processes, open sockets or read arbitrary files (it can't — but don't design around files you don't own).
- [ ] Unloading the module is safe at any time: `on_stop` flushes state; no background threads.
- [ ] UI escapes all dynamic content (`esc()`), uses `rel="noopener noreferrer"` for external links, never puts tokens in `href`.
- [ ] Deterministic behaviour under `cargo test`; at least one negative test per public command.

---

## 7. Testing & local end-to-end

```bash
# unit tests (pure logic, run without a host)
cargo test --release -p stardust-plugin-hello

# run a throw-away node with your locally built plugins
cargo build --release --workspace
./target/release/stardust --data-dir /tmp/sd-dev init --agree-covenant
STARDUST_UPDATE_CHECK=0 ./target/release/stardust --data-dir /tmp/sd-dev --plugin-dir target/release web --no-open --token dev-token-123 &
# open http://127.0.0.1:9787/?token=dev-token-123 → Modules → Load your module
./target/release/stardust --data-dir /tmp/sd-dev plugin list
./target/release/stardust --data-dir /tmp/sd-dev call hello info

# two-node P2P test: scripts/e2e_smoke.sh shows the pattern (temp dirs + ports 18911/18912)
bash scripts/e2e_smoke.sh target/release/stardust
```

On-demand distribution test (what CI produces): build artifacts with `bash scripts/ci-package.sh <platform> <target> <linux|macos|windows> <version> <out-dir>`, serve `<out-dir>` + a fake GitHub API (`STARDUST_UPDATE_GITHUB_API=http://127.0.0.1:<port>`) and confirm `plugin load` verifies `checksums.json` before loading — see `scripts/e2e_smoke.sh` step 8 for a working mock.

---

## 8. Packaging, release and distribution

- Version = workspace version (`Cargo.toml`). Bump once, everything ships together, but each submodule can be **updated independently** because the manifest has one entry per `(name, platform)`.
- The CI workflow `.github/workflows/release.yml` runs `scripts/ci-package.sh`, which copies:
  - `stardust-<platform>[.exe]` (core, `kind: "core"`)
  - `libstardust_plugin_<name>-<platform>.<so|dylib|dll>` (`kind: "plugin"`, `name: "<name>"`)
- The release job writes `checksums.json` (schema 1: `kind, name, platform, file, version, size, sha256, blake3`) and refuses to publish if any platform's plugin list is incomplete (update the list in `release.yml`).
- Optional mirrors: put a descriptor at `deploy/demo/site/stardust/plugins/<name>/<platform>.json`:

```json
{
  "schema": 1,
  "name": "hello",
  "version": "0.1.0",
  "platform": "x86_64-unknown-linux-gnu",
  "blake3": "<from checksums.json>",
  "blake3_hex": "<same>",
  "size": 123456,
  "url": "https://sdn.51pwn.com/stardust/plugins/hello/libstardust_plugin_hello-x86_64-unknown-linux-gnu.so"
}
```
  Mirrors are only used as **transport**: the core still requires the candidate's `version` + `blake3` to equal the GitHub Release manifest entry before executing a single byte of it.
- P2P distribution: download offers are exchanged on the plugin's topic; any node that has a cached verified build can serve it, but again only after matching the GitHub manifest. Quality nodes (`quality_peers()`) are preferred.

---

## 8.1 Registering console context-menu items (plugin-owned UI)

The core only provides a generic right-click registry; it has no knowledge of sync, assist or any other feature. A loaded plugin UI registers a provider on script evaluation; unloading the plugin automatically removes its items:

```js
// plugins/<name>/ui/ui.js — runs inside the console shell, so SD / t / state / call are available
SD.core.contextMenu.register((ctx) => {
  // ctx = { type: 'social.message' | 'social.chat' | 'any', nodeId, nickname, channel, ... }
  if (ctx.type !== 'social.message' && ctx.type !== 'any') return [];
  return [{
    id: 'hello.ping', icon: '👋', label: ctx.nickname ? `Ping ${ctx.nickname}` : 'Ping…',
    action: async (c) => { await call('hello', 'ping', c.nodeId || ''); }
  }];
});
```

- Context sources: any element with `data-ctx="social.message"` and `data-node-id` / `data-nickname` (chat message rows, avatars) or `data-ctx="social.chat"` (the chat card); otherwise `type: 'any'`.
- Modals rendered by a plugin UI should be moved to `document.body` when opened (`document.body.appendChild(modal)`) because the plugin's own view section is `display:none` while another view is active; remove portal nodes in the `destroy` hook.
- Reference: `plugins/sync` (quick folder share) and `plugins/assist` (remote assistance menu + invite/accept protocol using `eff_gossip_send` / `bridge_listen` / `stream_connect_tcp`).

---

## 9. Pull-request checklist

1. `cargo fmt --all` and `cargo clippy --workspace --release` clean (no new warnings). `meta` returns `title` + `description` in both zh and en, `default_loaded: false`, and the same descriptor exists in the core catalog.
2. `cargo test --release --workspace` passes; new commands covered by unit tests.
3. Docs: short paragraph in `README.md` + `README.zh-CN.md` module list, i18n entries for both languages.
4. All registries updated (§2.3) and `cargo build --release --workspace` produces `libstardust_plugin_<name>.<ext>`.
5. No secrets, no personal paths, no hard-coded production URLs in tests.
6. Module loads and unloads cleanly in the console; tab appears/disappears; unload clears temporary data.

Questions / design discussion: open a GitHub issue on `hktalent/stardust-net` with the `submodule` label. Reference implementations: `plugins/mplay` (mplay media library) and `plugins/rcm` (remote-connect-manager) — they show `meta` descriptors, argument validation, KV config, on-demand loading and a self-contained iframe UI in ~160 lines.
