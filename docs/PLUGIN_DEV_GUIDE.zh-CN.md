# 星尘之网子模块开发指南

> English version: [PLUGIN_DEV_GUIDE.md](PLUGIN_DEV_GUIDE.md)

任何人都可以为星尘之网开发子模块（插件）。子模块是一个由主程序在运行时加载的 **`cdylib` 动态库**，自带**界面包**，**不能独立运行**——它只能通过宿主（加密 P2P 的 gossip / blob / 流、KV 存储、策略、优质节点路由）与外界交互。本文是完整契约，直接复制 `plugins/rcm/` 改名即可起步。

---

## 一、子模块在系统中的位置

```
┌──────────────────────────── stardust（主程序二进制）──────────────────────────┐
│ iroh 端点 · 加密 P2P · gossip（按域划分 topic）· blob 存储                     │
│ 流复用 · 策略引擎 · 优质节点路由 · 升级校验清单（GitHub checksums.json）      │
│ 插件宿主：加载 <数据目录>/plugins/libstardust_plugin_<name>.<so|dylib|dll>     │
│ Web 控制台：外壳 + 导航 + SSE + /api/rpc → IPC → 守护进程                     │
└───────────────┬───────────────────────────────┬───────────────────────────────┘
        ABI v1  │ HostApi { call, free }        │ 界面包 {html, css, js, i18n}
                ▼                               ▼
   子模块（cdylib 状态机）              控制台标签页（仅在该模块已加载时存在）
   例：social、tunnel、sync、dedup、rcm
```

核心强制规则：

| 规则 | 原因 |
| --- | --- |
| **默认不加载任何子模块**（`enabled_plugins = []`）。用户在控制台点「加载」或执行 `stardust plugin load <name>` 时才加载。 | 缩小攻击面、冷启动更快、磁盘上只在需要时存在子模块。 |
| 加载时触发**按需更新检查**：先取 GitHub Release 的 `checksums.json`，再并发从 GitHub Release 资产、sdn（`sdn.51pwn.com/stardust/plugins/<name>/<platform>.json`）与 P2P 节点（gossip 广播的下载源，优质节点优先）获取候选；**只接受** `version` 与 `blake3` 与 GitHub 清单一致的候选，下载后再校验哈希，失败自动回滚旧版本。 | 供应链完整性：恶意节点或镜像无法注入代码。 |
| 子模块只能使用 `HostApi` 暴露的能力——不能直接访问文件系统、网络或启动进程。 | 结构性沙箱。 |
| 每个子模块自带界面（`ui/html/css/js/i18n`），主程序**只在加载时**渲染；卸载后标签页消失、临时数据清除。 | 模块是可选功能，不给主程序增肥。 |
| 子模块与主程序共用 workspace 版本号，由 `scripts/ci-package.sh` 打包为 `libstardust_plugin_<name>-<platform>.<ext>`，在 `checksums.json` 中对应 `kind: "plugin"` 条目。 | 可按模块独立升级，与主程序版本解耦。 |

---

## 二、新子模块的仓库结构

```
plugins/<name>/
├── Cargo.toml           # cdylib；package 名 stardust-plugin-<name>，lib 名 stardust_plugin_<name>
├── src/lib.rs           # 插件状态机（多数情况下唯一需要的 Rust 源码）
└── ui/
    ├── ui.html          # 注入控制台的 HTML 片段（不要 <html>/<body>）
    ├── ui.css           # 局部样式
    ├── ui.js            # 行为脚本，运行在控制台页面内
    └── ui.i18n.json     # {"zh": {...}, "en": {...}}，key 以 "<name>." 开头
```

1. 直接复制 `plugins/rcm` 并改名。
2. 在根 `Cargo.toml` 的 `[workspace] members` 中加入 `"plugins/<name>"`。
3. 在以下位置登记 `<name>`（都是一行改动）：
   - `crates/core/src/runtime.rs`：`plugin_list` 中的 `builtin` 目录数组（这样全新节点即便本地没有动态库也会列出该模块，点击加载时由主程序按需获取）。
   - `crates/core/src/policy.rs`：`default_allowed_plugins()` 白名单（否则用户需先在「策略库」勾选）。
   - `scripts/build_plugins.sh`、`scripts/ci-package.sh`（`PLUGINS=(...)`）、`scripts/release.sh`、`.github/workflows/release.yml`（`got != [...]` 完整性检查）、`Dockerfile`（编译并 COPY `.so`）。
   - `crates/core/src/web_ui.html`：可选 `pluginMeta` 条目（`icon`、`color`）和 `plugin.<name>.desc` 中英文案。
4. 构建与冒烟：

```bash
cargo build --release -p stardust-plugin-<name>
cargo test --release -p stardust-plugin-<name>
cargo run --release -p stardust-net -- --data-dir /tmp/sd-dev --plugin-dir target/release plugin load <name>
cargo run --release -p stardust-net -- --data-dir /tmp/sd-dev <name> meta
```

---

## 三、Cargo.toml 模板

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

要求：只能是 `cdylib`；不要引入 `tokio` / `iroh`；依赖尽量少（宿主已提供，SDK 目前只暴露 `serde` + `serde_json`）。产物文件名必须符合：macOS/Linux 为 `libstardust_plugin_<name>.dylib|.so`，Windows 为 `stardust_plugin_<name>.dll`。不要用 `println!`，一律 `host.log`。

---

## 四、ABI（SDK v1）

`stardust_sdk::export_plugin!(MyPlugin);` 会导出 5 个 C 符号（`stardust_plugin_abi_version/new/dispatch/free_string/free`）。宿主校验 `ABI_VERSION == 1`；**任何破坏 trait 或宿主接口的改动都必须提升 `ABI_VERSION`** 并重新构建全部子模块。

```rust
pub trait Plugin: Sized + Send + 'static {
    fn new(host: Host) -> Self;                                          // 在此读取 kv_get("config")
    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String>;
    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {}                  // gossip、blob、流、tick 等事件
    fn on_start(&mut self, cx: &mut Ctx) {}                              // 加入 topic、恢复广播
    fn on_stop(&mut self, cx: &mut Ctx) {}
}
```

### 4.1 命令约定

- 调用方式：命令行 `stardust <name> <cmd> [args...]`（如 `stardust mplay meta`）；`/api/rpc` 或 IPC：`{"cmd":"call","plugin":"<name>","args":["<cmd>", ...]}`。`args[0]` 是命令名，其余为字符串参数。
- **必须提供：`meta`、`ui`、`info`。**
  - `meta` —— **模块定义，至少包含介绍/描述属性**。返回静态 JSON 描述（与主程序目录、控制台卡片、`stardust plugin list` 的 `plugins[].meta` 同构）。最小字段：`name`、`title{zh,en}`、`description{zh,en}`（必需，中英各一句清楚说明模块做什么）、`icon`、`category`、`version`、`upstream`、`tags[]`、`default_loaded`（必须为 `false`：子模块按需加载）；依赖外部服务的模块（如 rcm、mplay）另加 `needs_external_service: true` 与 `default_endpoint`。
  - `ui` —— 返回界面包（见第五节）。
  - `info` —— 名称、标题、版本与可读的实时状态。
  复杂逻辑抽成纯函数便于单元测试。

描述示例（同时在 `crates/core/src/runtime.rs::builtin_meta` 登记一份，这样未安装时控制台卡片也能显示描述）：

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
- 成功返回 JSON（`Value`），失败返回 `Err(String)`（面向用户的中文提示）。用户输入绝不能触发 `panic!`。
- 每个参数都要校验：长度、字符集、URL scheme（参考 `plugins/rcm/src/lib.rs` 的 `sanitize_endpoint`）。

### 4.2 宿主能力（`Host`，对主程序的轻量 JSON 调用）

| 方法 | 用途 |
| --- | --- |
| `host.log(level, msg)` | 写节点日志（`debug|info|warn|error`）；严禁打印密钥/令牌。 |
| `host.node_info()` | `{node_id, nickname, platform, version, ...}` |
| `host.now_ms()` | 当前毫秒时间戳。 |
| `host.topic(domain, &[parts])` | 生成规范的 gossip topic（`social`、`tunnel`、`sync`、`plugin:<name>` 等）；不要自己拼 topic 字符串。 |
| `host.kv_get(key)` / `host.kv_set(key, &Value)` | 主程序持久化的 JSON KV（按插件隔离，位于 `<data>/plugins_kv/<name>.json`），用于配置和小状态。 |
| `host.storage_dir()` | 插件私有数据目录（`<data>/plugin_data/<name>`），适合较大文件。 |
| `host.peers()` | 当前已知节点 `{node_id, status, ...}`。 |
| `host.policy_check(action, peer)` | 查询策略引擎，返回 `(allowed, reason)`；每个进出动作都要遵守。 |
| `host.trust_report(peer, delta, reason)` | 调整节点信任分（反垃圾/滥用上报）。 |
| `host.quality_self()` / `host.quality_peers()` | 自身优质节点评分与排序后的优质节点列表（缓存/路由优先用它们）。 |
| `host.random_hex(n)` | 密码学随机 hex（生成 id / nonce）。 |

### 4.3 效果指令（`Ctx::effect`）——子模块触达网络的方式

插件不做阻塞 I/O：发出效果指令，由宿主异步执行，结果通过 `on_event` 回调。

```rust
use stardust_sdk::*;

cx.effect(eff_gossip_join(&topic));                              // 加入 topic（例如 on_start 中）
cx.effect(eff_gossip_send(&topic, json!({"type":"hello","msg":text}))); // 在 topic 内广播（传输加密）
cx.effect(eff_blob_add("up-1", &path));                          // 大文件：异步、分块、并发多线程传输
cx.effect(eff_blob_download("dn-1", &hash, &dest));
cx.effect(eff_blob_export("ex-1", &hash, &dest));
cx.effect(eff_stream_open("s1", &peer, "<name>", "proto", json!({}))); // 定向流
cx.effect(eff_stream_write(handle, &b64));
cx.effect(eff_stream_eof(handle));  cx.effect(eff_stream_close(handle));
cx.effect(eff_notify("hello", json!({"text":"hi"})));            // 推送到控制台（SSE）
cx.effect(eff_trust(&peer, -10, "spam"));                        // 调整信任分
```

入站事件在 `on_event(ev)` 中处理，`ev["kind"]` 包括 `gossip`（含 `topic`、`data`、`from`）、`blob_added`、`blob_done`、`stream_open`、`stream_data`、`stream_closed`、`tick` 等；完整示例见 `plugins/social`、`plugins/sync`、`plugins/tunnel`。

### 4.4 生命周期

1. `new(host)`——实例化并读取持久化配置（`host.kv_get("config")`）。
2. `on_start(cx)`——加入 topic、恢复广播、报告就绪。
3. `command` / `on_event`——处理 RPC 与网络事件。
4. `on_stop(cx)`——落盘状态、离开 topic。随后主程序移除模块标签页与临时数据；`plugin_data/<name>` 与 KV 保留，除非用户主动清理。

---

## 五、界面包契约

`ui` 命令返回：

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

- **HTML** 是片段（无 `<html>/<head>/<body>`），打开标签页时插入控制台内容区，每次打开都会重新插入——id 统一加 `<name>-` 前缀避免冲突。
- **CSS** 在模块加载期间注入 `<style>`，卸载即移除。不要写全局元素选择器，用前缀限定作用域。
- **JS** 在模块加载时执行一次（用 IIFE 包裹，避免污染全局；只暴露 `onclick` 需要的 `window.<name>…` 处理函数）。控制台页面内可用：
  - `$(id)` 取元素；`esc(s)` HTML 转义；`t(key, vars)` 取文案（你的 `i18n` 会与主词典合并；`data-i="key"` 会自动翻译并在切换语言时刷新）；
  - `toast(msg, kind)`（`kind` ∈ `ok|err|''`）、`fmtSize(n)`、`short(id)`；
  - `ipc({cmd, ...})` 原始控制台 RPC；`call('<name>', cmd, ...args)` 调用你自己的 `command`（等价于 `stardust <name> <cmd>`）；
  - `SD.on({show: async () => {...}})` 注册每次打开标签页都会执行的回调，用于拉取状态、加载数据。
- 所有可见文字都用 `data-i="<name>.key"`，并同时提供 `zh` 与 `en`。
- 禁止外链 CDN、内联 `<script>` 与 `eval`（控制台启用严格 CSP）。允许 `iframe` 嵌入本地/远端服务（见 `plugins/rcm`）。
- 任何动态值注入 `innerHTML` 前必须 `esc()`；网络数据一律视为不可信。

---

## 六、安全与隐私检查表（评审逐项核对）

- [ ] 日志与错误信息不含密钥；`info`/`status` 不回显令牌、密码。
- [ ] 所有命令参数均校验（长度、字符集、URL scheme）；使用 `host.storage_dir()` 时防路径穿越。
- [ ] 每个网络动作都经过 `host.policy_check`；滥用通过 `host.trust_report` 上报。
- [ ] gossip 载荷视为不可信：限制大小、校验结构、畸形消息静默丢弃并计数，不崩溃。
- [ ] 不尝试启动进程、开 socket、读任意文件（虽然做不到，也别按这种思路设计）。
- [ ] 任何时刻卸载都安全：`on_stop` 落盘状态；不创建后台线程。
- [ ] 界面所有动态内容已 `esc()`；外链带 `rel="noopener noreferrer"`；令牌绝不出现在 `href`。
- [ ] `cargo test` 行为确定；每个公开命令至少有一条负面用例。

---

## 七、测试与本地端到端

```bash
cargo test --release -p stardust-plugin-hello          # 纯逻辑单元测试，无需宿主
cargo build --release --workspace
./target/release/stardust --data-dir /tmp/sd-dev init --agree-covenant
STARDUST_UPDATE_CHECK=0 ./target/release/stardust --data-dir /tmp/sd-dev --plugin-dir target/release web --no-open --token dev-token-123 &
# 浏览器打开 http://127.0.0.1:9787/?token=dev-token-123 → 「子模块」→ 加载你的模块
./target/release/stardust --data-dir /tmp/sd-dev plugin list
./target/release/stardust --data-dir /tmp/sd-dev call hello info
bash scripts/e2e_smoke.sh target/release/stardust    # 双节点 P2P 回归（临时目录 + 端口 18911/18912）
```

按需分发测试（与 CI 产出一致）：用 `bash scripts/ci-package.sh <platform> <target> <linux|macos|windows> <version> <out-dir>` 产出规范资产，把 `<out-dir>` 与一个模拟 GitHub API（`STARDUST_UPDATE_GITHUB_API=http://127.0.0.1:<port>`）一起提供，确认 `plugin load` 先校验 `checksums.json` 再加载——`scripts/e2e_smoke.sh` 第 8 步有可用的 mock。

---

## 八、打包、发布与分发

- 版本号跟随 workspace（根 `Cargo.toml`）；但清单按 `(name, platform)` 分条，因此每个子模块可**独立升级**。
- CI 工作流 `.github/workflows/release.yml` 调用 `scripts/ci-package.sh`，产出：
  - `stardust-<platform>[.exe]`（主程序，`kind: "core"`）
  - `libstardust_plugin_<name>-<platform>.<so|dylib|dll>`（`kind: "plugin"`，`name: "<name>"`）
- 发布任务生成 `checksums.json`（schema 1：`kind, name, platform, file, version, size, sha256, blake3`）；任何平台的插件列表不齐会中止发布（记得同步 `release.yml` 里的完整性列表）。
- 可选镜像：在 `deploy/demo/site/stardust/plugins/<name>/<platform>.json` 放描述文件：

```json
{
  "schema": 1,
  "name": "hello",
  "version": "0.1.0",
  "platform": "x86_64-unknown-linux-gnu",
  "blake3": "<取自 checksums.json>",
  "blake3_hex": "<同上>",
  "size": 123456,
  "url": "https://sdn.51pwn.com/stardust/plugins/hello/libstardust_plugin_hello-x86_64-unknown-linux-gnu.so"
}
```
  镜像只承担**传输**角色：核心仍要求候选的 `version` + `blake3` 与 GitHub Release 清单条目一致，才会执行其中任何字节。
- P2P 分发：插件 topic 上交换下载源；任何缓存了已校验构建的节点都可提供下载，但同样必须匹配 GitHub 清单；优质节点（`quality_peers()`）优先。

---

## 8.1 注册控制台右键菜单项（界面逻辑归子模块所有）

核心只提供通用的右键菜单注册表，不知道同步、远程协助等任何具体功能。子模块界面脚本加载时注册 provider；卸载子模块时其菜单项自动移除：

```js
// plugins/<name>/ui/ui.js —— 运行在控制台 shell 中，可直接用 SD / t / state / call
SD.core.contextMenu.register((ctx) => {
  // ctx = { type: 'social.message' | 'social.chat' | 'any', nodeId, nickname, channel, ... }
  if (ctx.type !== 'social.message' && ctx.type !== 'any') return [];
  return [{
    id: 'hello.ping', icon: '👋', label: ctx.nickname ? `向 ${ctx.nickname} 打招呼` : '打个招呼…',
    action: async (c) => { await call('hello', 'ping', c.nodeId || ''); }
  }];
});
```

- 上下文来源：带 `data-ctx="social.message"` 及 `data-node-id`/`data-nickname` 的元素（聊天消息行、头像），或 `data-ctx="social.chat"`（聊天卡片）；其它位置为 `type: 'any'`。
- 子模块自己渲染的浮层弹窗，打开时应挂到 `document.body`（`document.body.appendChild(modal)`），因为当前视图不是该子模块时它所在的视图区域是 `display:none`；在 `destroy` 钩子里移除这些 portal 节点。
- 参考实现：`plugins/sync`（快速分享目录）与 `plugins/assist`（远程协助右键菜单 + 基于 `eff_gossip_send` / `bridge_listen` / `stream_connect_tcp` 的邀请/接受协议）。

---

## 九、PR 检查表

1. `cargo fmt --all`、`cargo clippy --workspace --release` 无新增告警；`meta` 的 `title`/`description` 中英齐全、`default_loaded: false`，且主程序目录中有同一条描述。
2. `cargo test --release --workspace` 通过；新命令有单元测试覆盖。
3. 文档：在 `README.md` 与 `README.zh-CN.md` 模块列表中补一段简介，补齐中英文案。
4. 已按第二节第 3 条完成全部登记，`cargo build --release --workspace` 产出 `libstardust_plugin_<name>.<ext>`。
5. 无密钥、无个人路径、测试中不写死生产地址。
6. 控制台内加载/卸载干净：标签页出现/消失，卸载清理临时数据。

问题与设计讨论：在 `hktalent/stardust-net` 提 issue 并加 `submodule` 标签。参考实现：`plugins/mplay`（mplay 媒体库）与 `plugins/rcm`（remote-connect-manager）——约 160 行代码覆盖 `meta` 描述、参数校验、KV 配置、按需加载与自包含 iframe 界面。
