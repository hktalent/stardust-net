//! 守护进程运行时：iroh 端点 + gossip + blobs + 应用流协议 + 插件宿主 + IPC + 发现与心跳。

use crate::config::{NodeConfig, Paths};
use crate::effects::{handle_app_connection, handle_effect, EffectCtx};
use crate::gossip_hub::{GossipHub, HubEvent};
use crate::identity::Identity;
use crate::ipc::{self, IpcListener};
use crate::plugins::{self, PluginHost, PluginRuntimeCfg};
use crate::policy::{Action, PolicyEngine};
use crate::state::{PeerInfo, Shared};
use crate::util::{fmt_ts, now_ms};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode};
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::BlobsProtocol;
use iroh_gossip::Gossip;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const DISCOVERY_DOMAIN: &str = "stardust.discovery.v1";

/// 解析节点票据：支持 iroh node ticket；也接受裸 node id（无直连地址）。
pub fn parse_node_ticket(s: &str) -> Result<EndpointAddr, String> {
    let t = s.trim();
    if let Ok(ticket) = t.parse::<iroh_tickets::endpoint::EndpointTicket>() {
        return Ok(ticket.endpoint_addr().clone());
    }
    if let Ok(id) = t.parse::<iroh::EndpointId>() {
        return Ok(EndpointAddr::from(id));
    }
    // 兼容旧版 peers.json 中保存的 EndpointAddr JSON 形式（{id, addrs}）
    if t.starts_with('{') {
        if let Ok(addr) = serde_json::from_str::<EndpointAddr>(t) {
            return Ok(addr);
        }
    }
    Err("不是合法的 node ticket 或节点 ID".to_string())
}

/// 把节点地址编码为标准 EndpointTicket 字符串（可持久化，也可直接传给 `peer add`）。
pub fn addr_to_ticket(addr: &EndpointAddr) -> String {
    iroh_tickets::endpoint::EndpointTicket::new(addr.clone()).to_string()
}

/// 内置子模块目录（按需加载，默认全部不加载）。
pub const BUILTIN_PLUGINS: [&str; 7] = ["social", "tunnel", "sync", "dedup", "rcm", "mplay", "assist"];

/// 内置子模块的元数据定义。每个子模块**至少**包含介绍/描述属性：
/// `name` / `title{zh,en}` / `description{zh,en}` / `icon` / `category` / `version` / `upstream` / `tags` / `default_loaded`。
/// 控制台卡片、`stardust plugin list`、以及各子模块的 `meta` 命令返回同一份描述。
pub fn builtin_meta(name: &str) -> Option<Value> {
    let v = match name {
        "social" => json!({
            "name": "social",
            "title": {"zh": "高匿社交", "en": "Anonymous Social"},
            "description": {
                "zh": "高匿名社交：公开/匿名频道聊天，图片、视频、文件 P2P 传输，发现规则、头像，消息定时自动删除。",
                "en": "Anonymous social: public/anonymous channels, P2P text, image, video and file transfer, discovery rules, avatars, timed message auto-delete."
            },
            "icon": "💬", "category": "social", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/stardust-net",
            "tags": ["chat", "p2p", "social", "channels"], "default_loaded": false, "local_only": false,
            "needs_external_service": false,
        }),
        "tunnel" => json!({
            "name": "tunnel",
            "title": {"zh": "本地服务转发", "en": "Local Service Tunnel"},
            "description": {
                "zh": "P2P 反向/正向代理：把内网 Web/SSH/远程桌面/数据库服务映射为 txxx://名.数字，任何对等节点可访问。",
                "en": "P2P reverse/forward proxy: map LAN web/SSH/RDP/database services to txxx://name.number, reachable by any peer."
            },
            "icon": "⇄", "category": "network", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/stardust-net",
            "tags": ["tunnel", "proxy", "ssh", "web", "rdp"], "default_loaded": false, "local_only": false,
            "needs_external_service": false,
        }),
        "sync" => json!({
            "name": "sync",
            "title": {"zh": "工作成果同步", "en": "Work Sync"},
            "description": {
                "zh": "多设备工作目录同步：公司/家里自动双向同步，口令派生加密频道，块级增量传输，文件版本历史与一键回滚，设备信任名单，单向/双向模式，冲突保留副本。",
                "en": "Multi-device work-folder sync: automatic two-way sync between office and home, password-derived encrypted topic, block-level delta transfer, per-file version history with one-click rollback, trusted-device allowlist, one-way/two-way modes, conflict copies."
            },
            "icon": "⟳", "category": "sync", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/stardust-net",
            "tags": ["sync", "files", "folders", "backup"], "default_loaded": false, "local_only": false,
            "needs_external_service": false,
        }),
        "dedup" => json!({
            "name": "dedup",
            "title": {"zh": "重复文件清理", "en": "Duplicate Cleanup"},
            "description": {
                "zh": "重复文件清理：相同文件只留一个真身、其余硬链接；0 字节文件与临时文件移入回收站（纯本地执行）。",
                "en": "Duplicate cleanup: keep one real copy and hard-link the rest; zero-byte and temp files go to trash (runs locally)."
            },
            "icon": "✦", "category": "storage", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/stardust-net",
            "tags": ["dedup", "hardlink", "cleanup", "local"], "default_loaded": false, "local_only": true,
            "needs_external_service": false,
        }),
        "rcm" => json!({
            "name": "rcm",
            "title": {"zh": "远程连接管理（RCM）", "en": "Remote Connect Manager"},
            "description": {
                "zh": "Remote Connect Manager 连接管理台：SSH / VNC / RDP / Telnet 连接卡片、历史截图幻灯、Web Netcat 与在线工具集，在控制台内嵌并可配置 RCM 地址。",
                "en": "Remote Connect Manager console: SSH / VNC / RDP / Telnet connection cards, screenshot history slideshow, Web Netcat and online tools, embedded in the console with a configurable RCM endpoint."
            },
            "icon": "🖥️", "category": "remote-access", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/remote-connect-manager",
            "tags": ["ssh", "vnc", "rdp", "telnet", "remote", "console"], "default_loaded": false, "local_only": false,
            "needs_external_service": true, "default_endpoint": "http://127.0.0.1:8088",
        }),
        "mplay" => json!({
            "name": "mplay",
            "title": {"zh": "mplay 媒体库", "en": "mplay Media Library"},
            "description": {
                "zh": "自托管音视频媒体库与播放器：扫描本地曲库、歌词与字幕匹配、DLNA / OpenSubsonic、多用户、P2P 曲库共享。",
                "en": "Self-hosted audio/video media library and player: library scanning, lyrics/subtitles, DLNA / OpenSubsonic, multi-user, P2P library sharing."
            },
            "icon": "🎵", "category": "media", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/mplay",
            "homepage": "https://m.51pwn.com/",
            "tags": ["media", "music", "video", "player", "dlna", "subsonic", "self-hosted"], "default_loaded": false, "local_only": false,
            "needs_external_service": true, "default_endpoint": "http://127.0.0.1:8737",
        }),
        "assist" => json!({
            "name": "assist",
            "title": {"zh": "远程协助", "en": "Remote Assistance"},
            "description": {
                "zh": "远程协助：在聊天头像或任意位置右键发起邀请；对方点击接受后无需密码，经加密 P2P 流实时查看并操作发起方桌面（本机启动远程桌面服务并远程映射）。全部能力由子模块实现并注册到主程序。",
                "en": "Remote assistance: right-click a chat avatar or anywhere to invite a peer; once accepted they view and control the initiator's desktop in real time without a password over an encrypted P2P stream (a local remote-desktop service is started and mapped). Implemented and registered by the submodule."
            },
            "icon": "🤝", "category": "remote-access", "version": env!("CARGO_PKG_VERSION"),
            "upstream": "https://github.com/hktalent/stardust-net",
            "tags": ["remote", "assist", "desktop", "control", "screen", "p2p"], "default_loaded": false, "local_only": false,
            "needs_external_service": false,
        }),
        _ => return None,
    };
    Some(v)
}

#[derive(Clone)]
pub struct AppProtocol {
    shared: Arc<Shared>,
    plugins: PluginHost,
}

impl std::fmt::Debug for AppProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AppProtocol")
    }
}

impl ProtocolHandler for AppProtocol {
    async fn accept(&self, conn: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        let peer = conn.remote_id().to_string();
        let d = self.shared.policy.check(Action::Stream, &peer);
        if !d.allowed {
            crate::log_line("warn", &format!("拒绝来自 {peer} 的入站应用流: {}", d.reason));
            conn.close(iroh::endpoint::VarInt::from_u32(1), b"policy denied");
            return Ok(());
        }
        self.shared.touch_peer(&peer, None);
        let shared = self.shared.clone();
        let plugins = self.plugins.clone();
        tokio::spawn(async move {
            handle_app_connection(shared, plugins, conn, peer).await;
        });
        Ok(())
    }
}

/// 运行时句柄：IPC 分发与各后台任务共用。
pub struct RuntimeHandle {
    pub shared: Arc<Shared>,
    pub hub: Arc<GossipHub>,
    pub plugins: PluginHost,
    pub shutdown: tokio::sync::watch::Sender<bool>,
    pub discovery_topic: String,
    pub lib_dir: Option<std::path::PathBuf>,
    pub peers_dirty: std::sync::atomic::AtomicBool,
}

impl RuntimeHandle {
    pub async fn dispatch_ipc(&self, req: &Value) -> Value {
        let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
        // 演示节点只读护栏（核心侧二次校验，防止绕过 Web 层直接走本地 IPC 或其它入口）。
        if let Some(reason) = crate::web::demo_guard(req) {
            return json!({"ok": false, "error": reason, "demo_readonly": true});
        }
        // 关键管理操作写入企业审计日志（失败也不影响主流程；脱敏：只记录动作与目标 ID）
        match cmd {
            "plugin_load" | "plugin_unload" | "plugin_check_update" | "policy_set" | "policy_block" | "policy_unblock" | "device_unlink" | "stop" => {
                let target = req
                    .get("name")
                    .or_else(|| req.get("peer"))
                    .or_else(|| req.get("plugin"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                crate::audit::log(&self.shared.paths.root, "core", cmd, &target, true, json!({}));
            }
            _ => {}
        }
        match cmd {
            "call" => {
                let plugin = req.get("plugin").and_then(Value::as_str).unwrap_or("").to_string();
                let args: Vec<String> = req
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect())
                    .unwrap_or_default();
                if args.is_empty() {
                    return json!({"ok": false, "error": "缺少命令"});
                }
                let resp = self
                    .plugins
                    .call(&plugin, json!({"op": "command", "cmd": args[0], "args": args[1..]}))
                    .await;
                match resp.get("ok").and_then(Value::as_bool) {
                    Some(true) => json!({"ok": true, "output": resp.get("output").cloned().unwrap_or(Value::Null)}),
                    _ => json!({"ok": false, "error": resp.get("error").cloned().unwrap_or(json!("子程序执行失败"))}),
                }
            }
            // 汇总所有已加载子模块自带的界面包（HTML/CSS/JS/文案/标题）。
            // 界面归子模块所有：子模块没加载就没有它的界面。
            "ui_list" => {
                let mut uis = Vec::new();
                if let Some(list) = self.plugins.list().await.as_array().cloned() {
                    for p in list {
                        let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        if name.is_empty() {
                            continue;
                        }
                        let resp = self
                            .plugins
                            .call(&name, json!({"op": "command", "cmd": "ui", "args": []}))
                            .await;
                        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                            if let Some(u) = resp.get("output") {
                                if u.is_object() {
                                    uis.push(u.clone());
                                }
                            }
                        }
                    }
                }
                uis.sort_by_key(|u| u.get("order").and_then(Value::as_i64).unwrap_or(0));
                json!({"ok": true, "output": {"plugins": uis}})
            }
            // ---- 高匿洋葱路由（Onion Circuit） ----
            "anon_send" => {
                let to = req.get("to").and_then(Value::as_str).unwrap_or("").trim().to_string();
                if to.is_empty() {
                    return json!({"ok": false, "error": "缺少接收方节点 ID（to）"});
                }
                let hops = req.get("hops").and_then(Value::as_u64).unwrap_or(3).clamp(1, 5) as usize;
                let timeout_ms = req.get("timeout_ms").and_then(Value::as_u64).unwrap_or(20000);
                let payload = match crate::anonymity::build_payload(
                    req.get("text").and_then(Value::as_str),
                    req.get("payload_b64").and_then(Value::as_str),
                    req.get("topic").and_then(Value::as_str),
                    req.get("body"),
                ) {
                    Ok(p) => p,
                    Err(e) => return json!({"ok": false, "error": e}),
                };
                match crate::anonymity::send_anon(&self.shared, &to, &payload, hops, timeout_ms).await {
                    Ok(r) => json!({"ok": true, "output": {"hops": r.circuit.len(), "reply": r.reply}}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "anon_inbox" => {
                let drain = req.get("drain").and_then(Value::as_bool).unwrap_or(false);
                let mut inbox = self.shared.anon_inbox.lock().unwrap_or_else(|e| e.into_inner());
                let items: Vec<Value> = if drain { std::mem::take(&mut *inbox) } else { inbox.clone() };
                json!({"ok": true, "output": {"items": items, "count": items.len()}})
            }
            "anon_status" => {
                let forwarded = self.shared.anon_forwarded.load(std::sync::atomic::Ordering::Relaxed);
                let received = self.shared.anon_received.load(std::sync::atomic::Ordering::Relaxed);
                let pending = self.shared.anon_inbox.lock().unwrap_or_else(|e| e.into_inner()).len();
                let active = self.shared.anon_relay_active.load(std::sync::atomic::Ordering::Relaxed);
                let replay_hits = self.shared.anon_replay_hits.load(std::sync::atomic::Ordering::Relaxed);
                let relay_peers = self.shared.anon_relay_peers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let sybil = crate::anonymity::sybil_report(&self.shared).await;
                json!({"ok": true, "output": {"forwarded": forwarded, "received": received, "inbox": pending, "active_relays": active, "replay_hits": replay_hits, "relay_peers": relay_peers, "sybil_guard": sybil, "padding": crate::anonymity::PAD_BUCKETS, "jitter_ms": crate::anonymity::RELAY_JITTER_MS, "default_hops": 3, "protocols": ["__anon/onion", "__anon/deliver"]}})
            }
            "net_doctor" => {
                let cfg = NodeConfig::load(&self.shared.paths.config());
                json!({"ok": true, "output": crate::discovery::doctor_view(&self.shared, &cfg)})
            }
            "net_probe" => {
                let mut targets: Vec<String> = req.get("targets").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if let Some(t) = req.get("target").and_then(Value::as_str) { targets.push(t.to_string()); }
                if let Some(arr) = req.get("targets").and_then(Value::as_array) {
                    let mut clean: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect();
                    if let Some(t) = req.get("target").and_then(Value::as_str) { clean.push(t.trim().to_string()); }
                    targets = clean;
                }
                if targets.is_empty() { targets = NodeConfig::load(&self.shared.paths.config()).transport.probe_targets; }
                let out = crate::transport::run_probes(&self.shared, &targets).await;
                json!({"ok": true, "output": {"results": out}})
            }
            // ---- 企业审计日志 ----
            "audit_list" => {
                let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let prefix = req.get("action").and_then(Value::as_str);
                json!({"ok": true, "output": crate::audit::list(&self.shared.paths.root, limit, prefix)})
            }
            "audit_stats" => json!({"ok": true, "output": crate::audit::stats(&self.shared.paths.root)}),
            // ---- 岗位场景模板（只读，供控制台一键启用相关应用） ----
            "roles_list" => json!({"ok": true, "output": crate::roles::catalog()}),
            // ---- 消息库 ----
            "msg_stats" => json!({"ok": true, "output": self.shared.msgstore.stats()}),
            "msg_channels" => json!({"ok": true, "output": self.shared.msgstore.channels()}),
            "msg_query" => {
                let channel = req.get("channel").and_then(Value::as_str).unwrap_or("");
                let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
                let before_ts = req.get("before_ts").and_then(Value::as_u64);
                let q = req.get("q").and_then(Value::as_str);
                json!({"ok": true, "output": self.shared.msgstore.query(channel, limit, before_ts, q)})
            }
            "msg_search" => {
                let q = req.get("q").and_then(Value::as_str).unwrap_or("");
                let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                json!({"ok": true, "output": self.shared.msgstore.search(q, limit)})
            }
            "msg_since" => {
                let since_ts = req.get("since_ts").and_then(Value::as_u64).unwrap_or(0);
                let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
                json!({"ok": true, "output": self.shared.msgstore.since(since_ts, limit)})
            }
            // ---- 多端同步 ----
            "devices" => json!({"ok": true, "output": crate::devsync::list(&self.shared)}),
            "device_pair_start" => {
                let name = req.get("name").and_then(Value::as_str);
                match crate::devsync::pair_start(&self.shared, name).await {
                    Ok(v) => json!({"ok": true, "output": v}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "device_join" => {
                let code = req.get("code").and_then(Value::as_str).unwrap_or("");
                let name = req.get("name").and_then(Value::as_str);
                match crate::devsync::join(&self.shared, code, name).await {
                    Ok(v) => json!({"ok": true, "output": v}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "device_remove" => {
                let id = req.get("node_id").and_then(Value::as_str).unwrap_or("");
                json!({"ok": true, "output": crate::devsync::remove(&self.shared, id)})
            }
            "device_unlink" => json!({"ok": true, "output": crate::devsync::unlink_all(&self.shared)}),
            "device_sync_now" => match crate::devsync::sync_now(&self.shared).await {
                Ok(v) => json!({"ok": true, "output": v}),
                Err(e) => json!({"ok": false, "error": e}),
            },
            "msg_clear" => {
                let ch = req.get("channel").and_then(Value::as_str).unwrap_or("");
                json!({"ok": true, "output": {"cleared": self.shared.msgstore.clear(ch)}})
            }
            "msg_append" => {
                let ch = req.get("channel").and_then(Value::as_str).unwrap_or("");
                let Some(msg) = req.get("msg") else { return json!({"ok": false, "error": "msg_append 需要 msg"}) };
                let added = self.shared.msgstore.append(ch, msg);
                if added {
                    self.shared.msgstore.touch_channel(ch);
                    crate::devsync::enqueue_local(&self.shared, ch, msg);
                }
                json!({"ok": true, "output": {"added": added}})
            }
            "status" => {
                let peers = self.shared.peers_snapshot();
                let online = peers.iter().filter(|p| p["online"] == json!(true)).count();
                json!({"ok": true, "output": {
                    "node_id": self.shared.node_id(),
                    "version": self.shared.version,
                    "quality": {
                        "score": crate::quality::status_view(&self.shared)["score"],
                        "is_quality": crate::quality::status_view(&self.shared)["is_quality"],
                        "min_score": crate::quality::status_view(&self.shared)["min_score"],
                        "latest_release": crate::quality::status_view(&self.shared)["latest_release"],
                    },
                    "data_dir": self.shared.paths.root.to_string_lossy(),
                    "uptime_s": now_ms().saturating_sub(self.shared.started_ms) / 1000,
                    "use_relay": self.shared.use_relay,
                    "relay_url": NodeConfig::load(&self.shared.paths.config()).relay_url,
                    "site_seed": NodeConfig::load(&self.shared.paths.config()).site_seed,
                    "lan_discovery": NodeConfig::load(&self.shared.paths.config()).lan_discovery,
                    "transport": self.shared.transport.view(),
                    "bridge_traffic": {
                        "bytes_up": self.shared.bridge_bytes_up.load(Ordering::Relaxed),
                        "bytes_down": self.shared.bridge_bytes_down.load(Ordering::Relaxed),
                        "connections": self.shared.bridge_conns.load(Ordering::Relaxed),
                    },
                    "ticket": iroh_tickets::endpoint::EndpointTicket::new(self.shared.endpoint.addr()).to_string(),
                    "addr": self.shared.endpoint.addr(),
                    "peers_total": peers.len(),
                    "peers_online": online,
                    "topics": self.hub.topic_list().await,
                    "plugins": self.plugins.list().await,
                    "bridges": self.shared.bridges.lock().unwrap().len(),
                    "open_streams": self.shared.handles.lock().unwrap().len(),
                }})
            }
            // 把本地 blob 存储里的内容导出到某子模块的缓存目录（供本地 Web 控制台流式内联预览图片/音视频）。
            // 缓存落在 data/<plugin>/cache/preview/ 下，子模块卸载时随 cache 一并清除；重复请求直接命中缓存。
            "blob_preview" => {
                let hash_hex = req.get("hash").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
                let plugin = req
                    .get("plugin")
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or("social")
                    .to_string();
                let hash = match crate::effects::parse_hash(&hash_hex) {
                    Ok(h) => h,
                    Err(e) => return json!({"ok": false, "error": e}),
                };
                let dir = self.shared.paths.plugin_data_dir(&plugin).join("cache").join("preview");
                let dest = dir.join(&hash_hex);
                if !dest.exists() {
                    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                        return json!({"ok": false, "error": format!("创建预览缓存目录失败: {e}")});
                    }
                    let tmp = dir.join(format!(".{}.tmp-{}", hash_hex, crate::util::random_hex(4)));
                    match self.shared.store.blobs().export(hash, &tmp).await {
                        Ok(_bytes) => {
                            if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
                                let _ = tokio::fs::remove_file(&tmp).await;
                                return json!({"ok": false, "error": format!("预览缓存落盘失败: {e}")});
                            }
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return json!({"ok": false, "error": format!("blob 尚未就绪或不存在: {e}")});
                        }
                    }
                }
                json!({"ok": true, "output": {"path": dest.to_string_lossy(), "hash": hash_hex}})
            }
            "stop" => {
                let _ = self.shutdown.send(true);
                json!({"ok": true, "output": "守护进程正在退出"})
            }
            "add_peer" => {
                let ticket = req.get("ticket").and_then(Value::as_str).unwrap_or("").trim();
                match parse_node_ticket(ticket) {
                    Ok(addr) => {
                        self.shared.memory_lookup.set_endpoint_info(addr.clone());
                        let id = addr.id;
                        self.shared.touch_peer(&id.to_string(), Some(addr_to_ticket(&addr)));
                        self.hub.join_peer_everywhere(id).await;
                        self.peers_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        json!({"ok": true, "output": {"node_id": id.to_string()}})
                    }
                    Err(e) => json!({"ok": false, "error": format!("无法解析节点票据（需要 node id 或 iroh node ticket）: {e}")}),
                }
            }
            "plugin_load" => {
                let name = req.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if name.is_empty() {
                    return json!({"ok": false, "error": "需要 name"});
                }
                let cfg_path = self.shared.paths.config();
                let mut cfg = NodeConfig::load(&cfg_path);
                // 启动时不检查更新；只有用户点击「加载」时才并发查询 sdn / GitHub / P2P，
                // 选择最新版本，校验（BLAKE3）后安装，再加载。更新失败自动回退本地版本。
                let mut update = Value::Null;
                // 回滚点：更新前备份当前动态库与 manifest.json；新版本安装后若无法加载，则恢复旧版本（防「更新变砖」）
                let plugins_dir = self.shared.paths.plugins_dir();
                let lib_dest = plugins_dir.join(plugins::lib_file_name(&name));
                let lib_backup = plugins_dir.join(format!(".rollback-{}", plugins::lib_file_name(&name)));
                let manifest_path = self.shared.paths.plugin_manifest();
                let manifest_backup = plugins_dir.join(".rollback-manifest.json");
                let had_lib = if lib_dest.exists() { std::fs::copy(&lib_dest, &lib_backup).is_ok() } else { false };
                let had_manifest = if manifest_path.exists() { std::fs::copy(&manifest_path, &manifest_backup).is_ok() } else { false };
                if cfg.plugin_update_on_load && crate::plugin_update::enabled() {
                    // 已加载的先卸载：释放旧动态库（Windows 需先卸载才能替换文件），随后统一加载
                    if self.plugins.has(&name).await {
                        let _ = self.plugins.unload(&name).await;
                        let _ = self.hub.leave_all(&name).await;
                    }
                    update = crate::plugin_update::check_and_update(&self.shared, &self.hub, &self.plugins, &name).await;
                }
                let updated = update.get("updated").and_then(Value::as_bool) == Some(true);
                match self.plugins.load(&name).await {
                    Ok(mut v) => {
                        let _ = std::fs::remove_file(&lib_backup);
                        let _ = std::fs::remove_file(&manifest_backup);
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("update".to_string(), update);
                        }
                        // 持久化：加入 config.enabled_plugins（下次启动自动加载）
                        if !cfg.enabled_plugins.contains(&name) {
                            cfg.enabled_plugins.push(name.clone());
                            let _ = cfg.save(&cfg_path);
                        }
                        json!({"ok": true, "output": v})
                    }
                    Err(e) => {
                        // 更新后的新版本加载失败：回滚到旧动态库 + 旧 manifest 并重新加载
                        if updated && had_lib {
                            crate::log_line("warn", &format!("子程序 {name} 更新后加载失败（{e}），回滚到旧版本"));
                            let restored = std::fs::copy(&lib_backup, &lib_dest).is_ok();
                            if had_manifest {
                                let _ = std::fs::copy(&manifest_backup, &manifest_path);
                            }
                            let _ = std::fs::remove_file(&lib_backup);
                            let _ = std::fs::remove_file(&manifest_backup);
                            if restored {
                                if let Ok(mut v) = self.plugins.load(&name).await {
                                    if let Some(obj) = v.as_object_mut() {
                                        obj.insert("rolled_back".to_string(), json!(true));
                                        obj.insert("rollback_reason".to_string(), json!(e));
                                        obj.insert("update".to_string(), update);
                                    }
                                    if !cfg.enabled_plugins.contains(&name) {
                                        cfg.enabled_plugins.push(name.clone());
                                        let _ = cfg.save(&cfg_path);
                                    }
                                    return json!({"ok": true, "output": v, "rolled_back": true});
                                }
                            }
                        } else {
                            let _ = std::fs::remove_file(&lib_backup);
                            let _ = std::fs::remove_file(&manifest_backup);
                        }
                        json!({"ok": false, "error": e, "update": update})
                    }
                }
            }
            "plugin_check_update" => {
                let name = req.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if name.is_empty() {
                    return json!({"ok": false, "error": "需要 name"});
                }
                let rep = crate::plugin_update::check_and_update(&self.shared, &self.hub, &self.plugins, &name).await;
                json!({"ok": true, "output": rep})
            }
            "plugin_unload" => {
                let name = req.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if name.is_empty() {
                    return json!({"ok": false, "error": "需要 name"});
                }
                match self.plugins.unload(&name).await {
                    Ok(v) => {
                        let left = self.hub.leave_all(&name).await;
                        let cfg_path = self.shared.paths.config();
                        let mut cfg = NodeConfig::load(&cfg_path);
                        cfg.enabled_plugins.retain(|x| x != &name);
                        let _ = cfg.save(&cfg_path);
                        // 卸载即清理该子模块的临时/缓存数据（上传暂存、下载中转、缓存目录）；
                        // 用户数据（频道/资料/同步目录等 kv）保留，重新加载后可继续使用。
                        let mut purged: Vec<String> = Vec::new();
                        let base = self.shared.paths.plugin_data_dir(&name);
                        for sub in ["tmp", "cache"] {
                            let d = base.join(sub);
                            if d.exists() && std::fs::remove_dir_all(&d).is_ok() {
                                purged.push(d.to_string_lossy().to_string());
                            }
                        }
                        json!({"ok": true, "output": {"name": name, "loaded": false, "left_topics": left.len(), "enabled_plugins": cfg.enabled_plugins, "purged": purged, "detail": v}})
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "plugin_list" => {
                let manifest = plugins::read_manifest(&self.shared.paths);
                let loaded = self.plugins.list().await;
                let loaded_names: Vec<String> = loaded
                    .as_array()
                    .map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str).map(String::from)).collect())
                    .unwrap_or_default();
                let pol = self.shared.policy.snapshot();
                // 内置子模块目录：未安装也会列出，点击「加载」时按需从 GitHub 校验清单 / sdn / P2P 获取
                let builtin = BUILTIN_PLUGINS;
                let mut names: Vec<String> = builtin.iter().map(|s| s.to_string()).collect();
                if let Some(obj) = manifest.get("plugins").and_then(Value::as_object) {
                    for k in obj.keys() {
                        if !names.contains(k) {
                            names.push(k.clone());
                        }
                    }
                }
                for n in &pol.allowed_plugins {
                    if !names.contains(n) {
                        names.push(n.clone());
                    }
                }
                let items: Vec<Value> = names
                    .iter()
                    .map(|n| {
                        let lib = plugins::find_plugin_lib(n, &self.shared.paths, self.lib_dir.as_deref());
                        json!({
                            "name": n,
                            "loaded": loaded_names.contains(n),
                            "in_whitelist": pol.allowed_plugins.contains(n),
                            "installed": lib.is_some(),
                            "available": builtin.contains(&n.as_str()),
                            "lib": lib.map(|p| p.to_string_lossy().to_string()),
                            "manifest": manifest.pointer(&format!("/plugins/{n}")).cloned().unwrap_or(Value::Null),
                            "local_only": n == "dedup",
                            // 模块定义元数据：每个子模块至少包含介绍/描述属性（title/description/icon/upstream/tags…）
                            "meta": builtin_meta(n).unwrap_or_else(|| json!({
                                "name": n,
                                "title": {"zh": n, "en": n},
                                "description": {"zh": "第三方子模块", "en": "Third-party submodule"},
                                "icon": "🧩", "category": "third-party", "default_loaded": false,
                            })),
                        })
                    })
                    .collect();
                json!({"ok": true, "output": {
                    "plugins": items,
                    "loaded": loaded,
                    "plugins_dir": self.shared.paths.plugins_dir().to_string_lossy(),
                    "manifest": manifest,
                    "lib_dir": self.lib_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                }})
            }
            "config_show" => {
                let cfg = NodeConfig::load(&self.shared.paths.config());
                json!({"ok": true, "output": {
                    "config": cfg,
                    "data_dir": self.shared.paths.root.to_string_lossy(),
                    "config_path": self.shared.paths.config().to_string_lossy(),
                    "alpn": String::from_utf8_lossy(self.shared.app_alpn()).to_string(),
                }})
            }
            "config_set" => {
                let cfg_path = self.shared.paths.config();
                let mut cfg = NodeConfig::load(&cfg_path);
                let before = cfg.clone();
                if let Some(b) = req.get("use_relay").and_then(Value::as_bool) {
                    cfg.use_relay = b;
                }
                if let Some(b) = req.get("lan_discovery").and_then(Value::as_bool) {
                    cfg.lan_discovery = b;
                }
                if let Some(s) = req.get("lan_multicast").and_then(Value::as_str) {
                    if let Err(e) = crate::discovery::parse_multicast(s) {
                        return json!({"ok": false, "error": e});
                    }
                    cfg.lan_multicast = s.trim().to_string();
                }
                if let Some(n) = req.get("lan_interval_s").and_then(Value::as_u64) {
                    if !(1..=60).contains(&n) {
                        return json!({"ok": false, "error": "lan_interval_s 需在 1~60 秒之间"});
                    }
                    cfg.lan_interval_s = n;
                }
                if let Some(b) = req.get("site_seed").and_then(Value::as_bool) {
                    cfg.site_seed = b;
                }
                if let Some(arr) = req.get("enabled_plugins").and_then(Value::as_array) {
                    let names: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .collect();
                    cfg.enabled_plugins = names;
                }
                if let Some(v) = req.get("relay_url").and_then(Value::as_str) {
                    cfg.relay_url = v.trim().to_string();
                }
                if let Some(arr) = req.get("bootstrap_peers").and_then(Value::as_array) {
                    cfg.bootstrap_peers = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                if let Some(t) = req.get("transport").and_then(Value::as_object) {
                    if let Some(b) = t.get("race_direct_relay").and_then(Value::as_bool) {
                        cfg.transport.race_direct_relay = b;
                    }
                    if let Some(n) = t.get("race_timeout_ms").and_then(Value::as_u64) {
                        if !(300..=30000).contains(&n) {
                            return json!({"ok": false, "error": "transport.race_timeout_ms 需在 300~30000 之间"});
                        }
                        cfg.transport.race_timeout_ms = n;
                    }
                    if let Some(n) = t.get("slow_threshold_ms").and_then(Value::as_u64) {
                        if !(50..=10000).contains(&n) {
                            return json!({"ok": false, "error": "transport.slow_threshold_ms 需在 50~10000 之间"});
                        }
                        cfg.transport.slow_threshold_ms = n;
                    }
                    if let Some(arr) = t.get("probe_targets").and_then(Value::as_array) {
                        cfg.transport.probe_targets = arr.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect();
                    }
                }
                if let Some(s) = req.get("alpn_prefix").and_then(Value::as_str) {
                    let s = s.trim();
                    if !s.is_empty() && !s.contains(char::is_whitespace) && s.len() <= 64 {
                        cfg.alpn_prefix = s.to_string();
                    }
                }
                match cfg.save(&cfg_path) {
                    Ok(()) => {
                        let restart = before.use_relay != cfg.use_relay || before.relay_url != cfg.relay_url || before.alpn_prefix != cfg.alpn_prefix || before.ipc_port != cfg.ipc_port || before.lan_discovery != cfg.lan_discovery || before.lan_multicast != cfg.lan_multicast || before.lan_interval_s != cfg.lan_interval_s;
                        json!({"ok": true, "output": {"config": cfg, "restart_required": restart, "note": if restart { "use_relay / relay_url / alpn_prefix / lan_* 的改动需重启守护进程后生效（stardust stop 后再执行任意命令）" } else { "已保存" }}})
                    }
                    Err(e) => json!({"ok": false, "error": format!("保存配置失败: {e}")}),
                }
            }
            "policy_set" => {
                // 仅接受白名单字段的部分更新；任何非法值直接拒绝且不落盘
                let cur = self.shared.policy.snapshot();
                let mut next = cur.clone();
                let mut err: Option<String> = None;
                if let Some(v) = req.get("allowed_plugins").and_then(Value::as_array) {
                    let mut list: Vec<String> = Vec::new();
                    for x in v {
                        match x.as_str() {
                            Some(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') => {
                                if !list.contains(&s.to_string()) {
                                    list.push(s.to_string());
                                }
                            }
                            _ => {
                                err = Some("allowed_plugins 含非法子程序名".into());
                                break;
                            }
                        }
                    }
                    if err.is_none() && list.is_empty() {
                        err = Some("allowed_plugins 不能为空".into());
                    }
                    if err.is_none() {
                        next.allowed_plugins = list;
                    }
                }
                if err.is_none() {
                    if let Some(b) = req.get("allow_plugin_distribution").and_then(Value::as_bool) {
                        next.allow_plugin_distribution = b;
                    }
                    if let Some(n) = req.get("min_trust_for_plugin_distribution").and_then(Value::as_i64) {
                        next.min_trust_for_plugin_distribution = n.clamp(-1000, 1000) as i32;
                    }
                    if let Some(n) = req.get("ban_below").and_then(Value::as_i64) {
                        next.ban_below = n.clamp(-1000, 0) as i32;
                    }
                    if let Some(n) = req.get("initial_trust").and_then(Value::as_i64) {
                        next.initial_trust = n.clamp(-100, 100) as i32;
                    }
                    if let Some(b) = req.get("accept_inbound_streams").and_then(Value::as_bool) {
                        next.accept_inbound_streams = b;
                    }
                    if let Some(l) = req.get("limits") {
                        macro_rules! lim_u64 {
                            ($k:expr, $field:ident, $min:expr, $max:expr) => {
                                if let Some(v) = l.get($k).and_then(Value::as_u64) {
                                    if v < $min || v > $max {
                                        err = Some(format!("limits.{} 需在 {}~{} 之间", $k, $min, $max));
                                    } else {
                                        next.limits.$field = v as _;
                                    }
                                }
                            };
                        }
                        lim_u64!("max_blob_bytes", max_blob_bytes, 1024, 1 << 50);
                        lim_u64!("max_gossip_bytes", max_gossip_bytes, 4096, 16 << 20);
                        lim_u64!("max_attachment_bytes", max_attachment_bytes, 0, 1 << 50);
                        lim_u64!("max_sync_file_bytes", max_sync_file_bytes, 0, 1 << 50);
                        lim_u64!("max_streams_per_peer", max_streams_per_peer, 1, 4096);
                        if let Some(v) = l.get("max_stream_opens_per_min").and_then(Value::as_u64) {
                            if v == 0 || v > 100_000 {
                                err = Some("limits.max_stream_opens_per_min 需在 1~100000 之间".into());
                            } else {
                                next.limits.max_stream_opens_per_min = v as u32;
                            }
                        }
                        if let Some(v) = l.get("auto_file_limit").and_then(Value::as_bool) {
                            next.limits.auto_file_limit = v;
                        }
                        if let Some(v) = l.get("file_limit_percent").and_then(Value::as_u64) {
                            if v == 0 || v > 100 {
                                err = Some("limits.file_limit_percent 需在 1~100 之间".into());
                            } else {
                                next.limits.file_limit_percent = v as u8;
                            }
                        }
                        if next.limits.max_streams_per_peer > 4096 {
                            err = Some("limits.max_streams_per_peer 过大".into());
                        }
                    }
                }
                if let Some(e) = err {
                    return json!({"ok": false, "error": e});
                }
                let next2 = next.clone();
                match self.shared.policy.update(|p| *p = next2) {
                    Ok(p) => json!({"ok": true, "output": {"policy": p, "note": "allowed_plugins / 限额改动立即生效；已加载的禁用子程序不会自动卸载"}}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "plugin_fetch" => {
                let peer = req.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
                let hash_hex = req.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
                let name = req.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let d = self.shared.policy.check(Action::PluginInstall, &peer);
                if !d.allowed {
                    return json!({"ok": false, "error": d.reason});
                }
                let peer_id: iroh::EndpointId = match peer.parse() {
                    Ok(p) => p,
                    Err(_) => return json!({"ok": false, "error": "非法提供方节点 ID"}),
                };
                let hash = match crate::effects::parse_hash(&hash_hex) {
                    Ok(h) => h,
                    Err(e) => return json!({"ok": false, "error": e}),
                };
                let tmp = self.shared.paths.plugins_dir().join(format!(".fetch-{}.{}", name, plugins::lib_ext()));
                let _ = std::fs::remove_file(&tmp);
                let dl = self.shared.downloader.clone();
                match tokio::time::timeout(Duration::from_secs(120), dl.download(hash, vec![peer_id])).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return json!({"ok": false, "error": format!("下载子程序失败: {e}")}),
                    Err(_) => return json!({"ok": false, "error": "下载子程序超时"}),
                }
                if let Err(e) = self.shared.store.blobs().export(hash, &tmp).await {
                    return json!({"ok": false, "error": format!("导出子程序失败: {e}")});
                }
                let r = plugins::install_local_plugin(&self.shared.paths, &tmp, Some(name.clone()));
                let _ = std::fs::remove_file(&tmp);
                match r {
                    Ok(v) => {
                        let _ = self.shared.policy.report_trust(&peer, 2, "分发子程序");
                        json!({"ok": true, "output": v})
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "policy_show" => json!({"ok": true, "output": {
                "policy": self.shared.policy.snapshot(),
                "trust": self.shared.policy.trust_ledger(),
            }}),
            "policy_trust" => {
                let peer = req.get("peer").and_then(Value::as_str).unwrap_or("");
                let delta = req.get("delta").and_then(Value::as_i64).unwrap_or(0) as i32;
                let reason = req.get("reason").and_then(Value::as_str).unwrap_or("人工调整");
                if peer.is_empty() || delta == 0 {
                    return json!({"ok": false, "error": "需要 peer 与非零 delta"});
                }
                let score = self.shared.policy.report_trust(peer, delta, reason);
                json!({"ok": true, "output": {"peer": peer, "score": score}})
            }
            "policy_block" | "policy_unblock" => {
                let peer = req.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
                if peer.is_empty() {
                    return json!({"ok": false, "error": "需要 peer"});
                }
                let block = cmd == "policy_block";
                match self.shared.policy.update(|p| {
                    p.blocked_peers.retain(|x| x != &peer);
                    if block {
                        p.blocked_peers.push(peer.clone());
                    }
                }) {
                    Ok(p) => json!({"ok": true, "output": {"blocked_peers": p.blocked_peers}}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "policy_dist" => {
                let allow = req.get("allow").and_then(Value::as_bool).unwrap_or(false);
                match self.shared.policy.update(|p| p.allow_plugin_distribution = allow) {
                    Ok(p) => json!({"ok": true, "output": {"allow_plugin_distribution": p.allow_plugin_distribution}}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "peers" => json!({"ok": true, "output": self.shared.peers_snapshot()}),
            "quality_status" => json!({"ok": true, "output": crate::quality::status_view(&self.shared)}),
            "directory" => {
                let cfg = NodeConfig::load(&self.shared.paths.config());
                json!({"ok": true, "output": crate::quality::directory_entries(&self.shared, cfg.quality.max_directory_entries)})
            }
            "quality_set" => {
                let cfg_path = self.shared.paths.config();
                let mut cfg = NodeConfig::load(&cfg_path);
                if let Some(b) = req.get("enabled").and_then(Value::as_bool) {
                    cfg.quality.enabled = b;
                }
                if let Some(b) = req.get("force_quality").and_then(Value::as_bool) {
                    cfg.quality.force_quality = b;
                }
                if let Some(n) = req.get("min_trust").and_then(Value::as_i64) {
                    cfg.quality.min_trust = (n as i32).clamp(-100, 100);
                }
                if let Some(n) = req.get("min_uptime_s").and_then(Value::as_u64) {
                    cfg.quality.min_uptime_s = n.min(30 * 86400);
                }
                if let Some(n) = req.get("min_score").and_then(Value::as_u64) {
                    if n > 1000 {
                        return json!({"ok": false, "error": "min_score 需在 0~1000 之间"});
                    }
                    cfg.quality.min_score = n as u32;
                }
                if let Some(n) = req.get("announce_interval_s").and_then(Value::as_u64) {
                    if n == 0 || n > 3600 {
                        return json!({"ok": false, "error": "announce_interval_s 需在 1~3600 之间"});
                    }
                    cfg.quality.announce_interval_s = n;
                }
                if let Some(n) = req.get("max_directory_entries").and_then(Value::as_u64) {
                    cfg.quality.max_directory_entries = (n as usize).clamp(4, 256);
                }
                if let Some(n) = req.get("release_check_interval_s").and_then(Value::as_u64) {
                    cfg.quality.release_check_interval_s = n.min(7 * 86400);
                }
                match cfg.save(&cfg_path) {
                    Ok(()) => json!({"ok": true, "output": {"quality": cfg.quality}}),
                    Err(e) => json!({"ok": false, "error": format!("保存配置失败: {e}")}),
                }
            }
            "release_info" => {
                let st = self.shared.quality.lock().unwrap();
                json!({"ok": true, "output": {
                    "current": self.shared.version,
                    "platform": crate::plugin_update::platform(),
                    "latest_release": st.latest_release,
                    "update_enabled": crate::upgrade::enabled(),
                }})
            }
            "upgrade_check" => {
                let rep = crate::upgrade::check_core_update(&self.shared, Some(&self.hub)).await;
                json!({"ok": true, "output": rep})
            }
            "upgrade_apply" => {
                match crate::upgrade::apply_core_update(&self.shared).await {
                    Ok(rep) => {
                        let updated = rep.get("updated").and_then(Value::as_bool) == Some(true);
                        if updated {
                            // 先回复再重启：拉起新进程（等待旧进程退出后接管），随后关闭当前守护进程
                            if let Ok(exe) = std::env::current_exe() {
                                let pid = std::process::id().to_string();
                                let log = std::fs::OpenOptions::new().create(true).append(true).open(self.shared.paths.daemon_log()).ok();
                                let mut cmd = std::process::Command::new(exe);
                                cmd.arg("daemon").arg("--takeover").arg(&pid);
                                if let Some(l) = log {
                                    if let Ok(l2) = l.try_clone() {
                                        cmd.stdout(std::process::Stdio::from(l2));
                                    }
                                    cmd.stderr(std::process::Stdio::from(l));
                                }
                                let _ = cmd.spawn();
                            }
                            let tx = self.shutdown.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(600)).await;
                                let _ = tx.send(true);
                            });
                        }
                        json!({"ok": true, "output": rep})
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            other => json!({"ok": false, "error": format!("未知 IPC 命令: {other}")}),
        }
    }
}

/// 启动守护进程（阻塞直到收到停止信号）。
pub async fn run_daemon(
    paths: Paths,
    cfg: NodeConfig,
    lib_dir: Option<std::path::PathBuf>,
    plugins_override: Option<Vec<String>>,
) -> anyhow::Result<()> {
    // 0. 公约：必须先同意
    let rec = crate::identity::load_init_record(&paths);
    if rec.node_id.is_empty() || !crate::covenant::is_current_covenant(&rec.covenant_hash) {
        anyhow::bail!("尚未同意当前版本《星尘之网社区公约》，请先运行: stardust init");
    }
    paths.ensure()?;
    let identity = Identity::load_or_create(&paths)?;
    if rec.node_id != identity.node_id() {
        anyhow::bail!("身份密钥与 init 记录不一致（init 属于其它节点），请重新运行 stardust init");
    }
    let policy = Arc::new(PolicyEngine::open(&paths));
    let limits = policy.limits();

    // 1. 端点
    let memory_lookup = MemoryLookup::new();
    let custom_relays: Vec<&str> = cfg.relay_url.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let builder = if !cfg.use_relay {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else if !custom_relays.is_empty() {
        let map = RelayMap::try_from_iter(custom_relays).map_err(|e| anyhow::anyhow!("relay_url 无效: {e}"))?;
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(map))
    } else {
        Endpoint::builder(presets::N0)
    };
    let endpoint = builder
        .secret_key(identity.secret.clone())
        .address_lookup(memory_lookup.clone())
        .bind()
        .await
        .map_err(|e| anyhow::anyhow!("创建 iroh 端点失败: {e}"))?;
    crate::log_line("info", &format!("节点 {} 已绑定 UDP 端点", identity.node_id()));

    // 2. Blob 存储与下载器
    let store = FsStore::load(paths.blobs_dir()).await.map_err(|e| anyhow::anyhow!("打开 blob 存储失败: {e}"))?;
    let downloader = store.downloader(&endpoint);
    let gossip = Gossip::builder().max_message_size(limits.max_gossip_bytes.max(64 * 1024)).spawn(endpoint.clone());

    // 3. 共享状态
    let (events_tx, _) = tokio::sync::broadcast::channel::<(String, Value)>(2048);
    let app_alpn = format!("{}/app", cfg.alpn_prefix.trim_end_matches('/')).into_bytes();
    let shared = Arc::new(Shared {
        paths: paths.clone(),
        identity: identity.clone(),
        policy: policy.clone(),
        endpoint: endpoint.clone(),
        memory_lookup: memory_lookup.clone(),
        store: store.clone(),
        downloader,
        peers: std::sync::Mutex::new(HashMap::new()),
        kv: std::sync::Mutex::new(HashMap::new()),
        bridges: std::sync::Mutex::new(HashMap::new()),
        handles: std::sync::Mutex::new(HashMap::new()),
        next_handle: AtomicU64::new(0),
        rt: tokio::runtime::Handle::current(),
        app_alpn: app_alpn.clone(),
        events_tx,
        started_ms: now_ms(),
        use_relay: cfg.use_relay,
        version: env!("CARGO_PKG_VERSION").to_string(),
        bw_kbps: AtomicU64::new(0),
        quality: std::sync::Mutex::new(crate::quality::QualityState::default()),
        loaded_plugins: std::sync::Mutex::new(Vec::new()),
        lan_peers: std::sync::Mutex::new(HashMap::new()),
        lan_sent: AtomicU64::new(0),
        lan_recv: AtomicU64::new(0),
        lan_error: std::sync::Mutex::new(None),
        transport: crate::transport::TransportState::load(&paths.root.join("transport.json")),
        bridge_bytes_up: AtomicU64::new(0),
        bridge_bytes_down: AtomicU64::new(0),
        bridge_conns: AtomicU64::new(0),
        carrier_addr: std::sync::Mutex::new(None),
        carrier_addrs: std::sync::Mutex::new(HashMap::new()),
        wss_url: std::sync::Mutex::new(None),
        wss_fp: std::sync::Mutex::new(None),
        peer_wss: std::sync::Mutex::new(HashMap::new()),
        udp_addr: std::sync::Mutex::new(None),
        peer_udp_addrs: std::sync::Mutex::new(HashMap::new()),
        carrier_udp: std::sync::Mutex::new(None),
        mailbox_relay: std::sync::Mutex::new(crate::mailbox::MailboxStore::load(&paths.root.join("mailbox_relay.json"))),
        mailbox_inbox: std::sync::Mutex::new(crate::mailbox::MailboxStore::load(&paths.root.join("mailbox_inbox.json"))),
        mailbox_outgoing: std::sync::Mutex::new(crate::mailbox::load_outgoing(&paths.root.join("mailbox_outgoing.json"))),
        mailbox_del: std::sync::Mutex::new(Vec::new()),
        hub: std::sync::OnceLock::new(),
        msgstore: crate::msgstore::MsgStore::open(paths.root.join("msgstore")),
        devsync: std::sync::Mutex::new(crate::devsync::DevSyncState::default()),
        hub_evt: std::sync::OnceLock::new(),
        anon_inbox: std::sync::Mutex::new(Vec::new()),
        anon_forwarded: AtomicU64::new(0),
        anon_received: AtomicU64::new(0),
        anon_failed_relays: std::sync::Mutex::new(HashMap::new()),
        anon_relay_active: AtomicU64::new(0),
        anon_deliver_cache: std::sync::Mutex::new(HashMap::new()),
        anon_replay_hits: AtomicU64::new(0),
        anon_relay_peers: std::sync::Mutex::new(Vec::new()),
        relay_reputation: std::sync::Mutex::new(HashMap::new()),
    });
    // 优质节点状态（first_seen / 目录缓存 / 最新版本缓存）从 quality.json 恢复
    *shared.quality.lock().unwrap() = crate::quality::QualityState::load(&shared);
    crate::quality::save(&shared);

    // 4. 插件宿主 + effect 执行器
    let (effect_tx, mut effect_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    let initial_plugins = plugins_override.unwrap_or_else(|| cfg.enabled_plugins.clone());
    let (plugin_host, _plugin_thread) = plugins::spawn_plugin_host(
        PluginRuntimeCfg { paths: paths.clone(), policy: policy.clone(), shared: shared.clone(), lib_dir: lib_dir.clone(), initial: initial_plugins },
        effect_tx,
    );

    // 5. Gossip 中心 + 事件通道
    let (hub_evt_tx, mut hub_evt_rx) = tokio::sync::mpsc::unbounded_channel::<HubEvent>();
    let _ = shared.hub_evt.set(hub_evt_tx.clone());
    let hub = GossipHub::new(gossip.clone(), shared.clone(), hub_evt_tx);
    let _ = shared.hub.set(hub.clone());

    // 6. 路由：gossip / blobs / app
    let router = Router::builder(endpoint.clone())
        .accept(iroh_gossip::ALPN, gossip.clone())
        .accept(iroh_blobs::ALPN, BlobsProtocol::new(&store, None))
        .accept(app_alpn.clone(), AppProtocol { shared: shared.clone(), plugins: plugin_host.clone() })
        .spawn();

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let discovery_topic = Shared::derive_topic(DISCOVERY_DOMAIN, &[]);
    let rt = Arc::new(RuntimeHandle {
        shared: shared.clone(),
        hub: hub.clone(),
        plugins: plugin_host.clone(),
        shutdown: shutdown_tx.clone(),
        discovery_topic: discovery_topic.clone(),
        lib_dir,
        peers_dirty: std::sync::atomic::AtomicBool::new(false),
    });

    // 6b. TCP carrier 监听（tunnel 回退链路 + 地址通过 discovery hello 交换）
    if let Some(listen) = cfg.transport.carrier_tcp_listen.clone() {
        if let Err(e) = crate::carrier_bridge::start_carrier_listener(shared.clone(), plugin_host.clone(), &listen) {
            crate::log_line("warn", &format!("{e}；回退到 127.0.0.1:0 临时端口"));
            if let Err(e2) = crate::carrier_bridge::start_carrier_listener(shared.clone(), plugin_host.clone(), "127.0.0.1:0") {
                crate::log_line("warn", &format!("TCP carrier 未启动（tunnel 将只走 QUIC）: {e2}"));
            }
        }
    }

    // 6b2. WSS carrier（自签 TLS + 证书指纹固定；WebSocket 二进制帧承载 SDC2 握手与流帧）
    if let Some(listen) = cfg.transport.carrier_wss_listen.clone() {
        if let Err(e) = crate::carrier_bridge::start_wss_carrier(shared.clone(), plugin_host.clone(), &listen) {
            crate::log_line("warn", &format!("{e}；回退到 127.0.0.1:0 临时端口"));
            if let Err(e2) = crate::carrier_bridge::start_wss_carrier(shared.clone(), plugin_host.clone(), "127.0.0.1:0") {
                crate::log_line("warn", &format!("WSS carrier 未启动: {e2}"));
            }
        }
    }

    // 6c. UDP carrier（KCP + NAT 打洞）：绑定套接字、STUN 发现公网映射、监听打洞与 KCP 请求
    if let Some(listen) = cfg.transport.carrier_udp_listen.clone() {
        let stun = cfg.transport.stun_server.clone();
        if let Err(e) = crate::carrier_bridge::start_udp_carrier(shared.clone(), plugin_host.clone(), &listen, stun.as_deref()).await {
            crate::log_line("warn", &format!("UDP carrier 未启动（KCP/NAT 打洞不可用）: {e}"));
        }
    }

    // 7. effect 执行器
    {
        let ctx = EffectCtx { shared: shared.clone(), hub: hub.clone(), plugins: plugin_host.clone() };
        tokio::spawn(async move {
            while let Some((plugin, eff)) = effect_rx.recv().await {
                let ctx = ctx.clone();
                tokio::spawn(async move { handle_effect(ctx, plugin, eff).await });
            }
        });
    }

    // 8. 已知节点（持久化 + 引导节点）
    // 无 relay 模式下持久化的直连地址在进程重启后通常已失效（随机 UDP 端口变化）：
    // 只信任配置里的 bootstrap_peers + 局域网发现/对端 hello 的实时票据，避免用陈旧地址建立 gossip mesh。
    let mut tickets: Vec<String> = if cfg.use_relay {
        let saved: HashMap<String, PeerInfo> = crate::config::load_json(&shared.peers_file());
        saved.into_values().filter_map(|p| p.ticket).collect()
    } else {
        Vec::new()
    };
    tickets.extend(cfg.bootstrap_peers.clone());
    for t in tickets {
        if let Ok(addr) = parse_node_ticket(&t) {
            memory_lookup.add_endpoint_info(addr.clone());
            let id = addr.id.to_string();
            if id != identity.node_id() {
                shared.touch_peer(&id, Some(addr_to_ticket(&addr)));
            }
        } else {
            crate::log_line("warn", &format!("忽略无效的节点票据: {}", crate::util::short(&t, 40)));
        }
    }

    // 9. 加入发现主题与子程序发布主题（供点击「加载」时向对等节点查询最新版本）
    crate::plugin_update::ensure_crypto_provider();
    if let Err(e) = hub.join("", &discovery_topic).await {
        crate::log_line("warn", &format!("加入发现主题失败: {e}"));
    }
    let release_topic = crate::plugin_update::release_topic();
    if let Err(e) = hub.join("", &release_topic).await {
        crate::log_line("warn", &format!("加入子程序发布主题失败: {e}"));
    }
    if let Err(e) = hub.join("", &crate::mailbox::mailbox_topic()).await {
        crate::log_line("warn", &format!("加入加密信箱 Gossip 主题失败: {e}"));
    }
    // 消息库：加载已落盘的频道消息；多端同步：恢复同步组主题订阅
    let loaded_channels = shared.msgstore.load_all();
    if loaded_channels > 0 {
        crate::log_line("info", &format!("消息库已加载 {loaded_channels} 个频道"));
    }
    crate::devsync::ensure_joined(&shared).await;

    // 9.5 局域网多播发现（同网段零配置发现；跨网段依赖 bootstrap_peers 站点种子）
    crate::discovery::spawn_lan_discovery(shared.clone(), hub.clone(), cfg.clone());

    // 10. gossip 事件循环
    {
        let shared = shared.clone();
        let hub = hub.clone();
        let plugins = plugin_host.clone();
        let discovery = discovery_topic.clone();
        let rt2 = rt.clone();
        tokio::spawn(async move {
            while let Some(ev) = hub_evt_rx.recv().await {
                match ev {
                    HubEvent::Gossip { topic, from, body } => {
                        if from == shared.node_id() {
                            continue;
                        }
                        shared.touch_peer(&from, None);
                        if topic == discovery {
                            if body.get("t").and_then(Value::as_str) == Some("hello") {
                                handle_discovery_hello(&shared, &hub, &from, &body, &rt2).await;
                            } else {
                                crate::quality::handle_gossip(&shared, &hub, &from, &body, &rt2.peers_dirty).await;
                            }
                            continue;
                        }
                        if topic == crate::mailbox::mailbox_topic() {
                            crate::mailbox::handle_gossip(&shared, &hub, &from, &body).await;
                            continue;
                        }
                        if topic == crate::plugin_update::release_topic() {
                            crate::plugin_update::handle_release_gossip(&shared, &hub, &from, &body).await;
                            continue;
                        }
                        // 多端同步 / 设备配对协议（核心拦截，不走普通插件分发）
                        if crate::devsync::accepts_topic(&shared, &topic, &body) {
                            let evs = crate::devsync::handle_gossip(&shared, &hub, &topic, &from, &body).await;
                            for (plugin, event) in evs {
                                plugins.call(&plugin, json!({"op": "event", "event": event})).await;
                            }
                            continue;
                        }
                        for plugin in hub.subscribers(&topic).await {
                            let event = json!({"type": "gossip", "topic": topic, "from": from, "data": body});
                            plugins.call(&plugin, json!({"op": "event", "event": event})).await;
                        }
                    }
                    HubEvent::NeighborUp { topic, peer } => {
                        shared.touch_peer(&peer, None);
                        if topic == discovery {
                            let addr = shared.endpoint.addr();
                            let mut hello = json!({"t": "hello", "addr": addr});
                if let Some(c) = shared.carrier_addr() { hello["carrier"] = json!(c); }
                if let Some(u) = shared.udp_addr() { hello["udp"] = json!(u); }
                {
                    let (wurl, wfp) = shared.wss();
                    if let Some(u) = wurl { hello["wss"] = json!(u); }
                    if let Some(f) = wfp { hello["wss_fp"] = json!(f); }
                }
                let _ = hub.send(&discovery, &hello).await;
                            if let Ok(id) = peer.parse::<iroh::EndpointId>() {
                                hub.join_peer_everywhere(id).await;
                            }
                            rt2.peers_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                            // 新节点上线：向优质节点请求活跃节点目录与最新版本信息
                            crate::quality::request_directory(&shared, &hub).await;
                        }
                        for plugin in hub.subscribers(&topic).await {
                            plugins.call(&plugin, json!({"op": "event", "event": {"type": "peer", "peer": peer, "online": true}})).await;
                        }
                    }
                    // 匿名投递注入的 gossip 消息：发送者显示为 anonymous，不把来源中继记成对等节点
                    HubEvent::AnonGossip { topic, body } => {
                        if topic == discovery {
                            continue;
                        }
                        for plugin in hub.subscribers(&topic).await {
                            let event = json!({"type": "gossip", "topic": topic, "from": "anonymous", "data": body, "anon": true});
                            plugins.call(&plugin, json!({"op": "event", "event": event})).await;
                        }
                    }
                    HubEvent::NeighborDown { topic, peer } => {
                        for plugin in hub.subscribers(&topic).await {
                            plugins.call(&plugin, json!({"op": "event", "event": {"type": "peer", "peer": peer, "online": false}})).await;
                        }
                    }
                }
            }
        });
    }

    // 11. 心跳：每秒向子程序发 tick；每 5 秒广播发现 hello；周期重连与落盘
    let next_release_check = Arc::new(std::sync::Mutex::new(now_ms() + 8000));
    {
        let shared = shared.clone();
        let hub = hub.clone();
        let plugins = plugin_host.clone();
        let discovery = discovery_topic.clone();
        let next_release_check = next_release_check.clone();
        let mut tick: u64 = 0;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // 各子模块的 tick 独立并发执行并带超时：单个模块卡顿/阻塞不会拖慢其他模块和主程序
            let inflight: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
                Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
            loop {
                interval.tick().await;
                tick += 1;
                if let Some(names) = plugins.list().await.as_array().cloned() {
                    for p in names {
                        if let Some(name) = p.get("name").and_then(Value::as_str).map(String::from) {
                            {
                                let mut g = inflight.lock().unwrap_or_else(|e| e.into_inner());
                                if !g.insert(name.clone()) {
                                    continue; // 上一个 tick 尚未返回：跳过本轮，避免堆积
                                }
                            }
                            let plugins = plugins.clone();
                            let inflight = inflight.clone();
                            tokio::spawn(async move {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(3),
                                    plugins.call(&name, json!({"op": "event", "event": {"type": "tick"}})),
                                )
                                .await;
                                inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&name);
                            });
                        }
                    }
                }
                if tick % 60 == 0 {
                    let cfg = NodeConfig::load(&shared.paths.config());
                    if !cfg.transport.probe_targets.is_empty() {
                        let sh = shared.clone();
                        tokio::spawn(async move { crate::transport::run_probes(&sh, &cfg.transport.probe_targets).await; });
                    }
                }
                if tick % 5 == 0 {
                    let addr = shared.endpoint.addr();
                    let mut hello = json!({"t": "hello", "addr": addr});
                if let Some(c) = shared.carrier_addr() { hello["carrier"] = json!(c); }
                if let Some(u) = shared.udp_addr() { hello["udp"] = json!(u); }
                {
                    let (wurl, wfp) = shared.wss();
                    if let Some(u) = wurl { hello["wss"] = json!(u); }
                    if let Some(f) = wfp { hello["wss_fp"] = json!(f); }
                }
                let _ = hub.send(&discovery, &hello).await;
                    if tick % 15 == 0 {
                        hub.rejoin_all().await;
                    }
                }
                // 加密信箱：每 10 秒推送发件箱、拉取寄给本节点的信封
                if tick % 10 == 0 {
                    crate::mailbox::tick(&shared, &hub, tick % 30 == 0).await;
                }
                // 多端同步：每秒把本地新消息广播到同步组；每 15 秒确保同步/配对主题已订阅
                {
                    let sent = crate::devsync::tick(&shared).await;
                    if sent > 0 {
                        crate::log_line("info", &format!("多端同步：已广播 {sent} 条消息"));
                    }
                    if tick % 15 == 0 {
                        crate::devsync::ensure_joined(&shared).await;
                    }
                }
                // 优质节点：周期广播自身质量公告 + 给未知 RTT 的节点测速；每 30 秒持久化目录
                {
                    let qcfg = crate::config::NodeConfig::load(&shared.paths.config()).quality;
                    let iv = qcfg.announce_interval_s.max(2);
                    if tick % iv == 0 {
                        crate::quality::tick(&shared, &hub).await;
                    }
                    if tick % 30 == 0 {
                        crate::quality::save(&shared);
                        // 刷新已加载子程序列表（质量公告里展示）
                        let names: Vec<String> = plugins
                            .list()
                            .await
                            .as_array()
                            .map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str).map(String::from)).collect())
                            .unwrap_or_default();
                        *shared.loaded_plugins.lock().unwrap() = names;
                    }
                    // 主程序版本检查（默认每 6 小时；启动约 8 秒后做第一次）
                    let rel_iv = qcfg.release_check_interval_s;
                    let next = *next_release_check.lock().unwrap();
                    if rel_iv > 0 && crate::upgrade::enabled() && now_ms() >= next {
                        *next_release_check.lock().unwrap() = now_ms() + rel_iv.saturating_mul(1000);
                        let shared2 = shared.clone();
                        let hub2 = hub.clone();
                        tokio::spawn(async move {
                            let _ = crate::upgrade::check_core_update(&shared2, Some(&hub2)).await;
                            crate::quality::save(&shared2);
                        });
                    }
                }
            }
        });
    }
    // 节点表落盘
    {
        let shared = shared.clone();
        let rt2 = rt.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3));
            loop {
                interval.tick().await;
                if rt2.peers_dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    shared.save_peers();
                }
            }
        });
    }

    // 12. IPC 服务
    let listener = Arc::new(IpcListener::bind(&paths).map_err(|e| anyhow::anyhow!("绑定 IPC 失败: {e}"))?);
    {
        let rt2 = rt.clone();
        let listener2 = listener.clone();
        tokio::spawn(async move {
            loop {
                match listener2.accept().await {
                    Ok(stream) => {
                        let rt3 = rt2.clone();
                        tokio::spawn(async move { ipc::serve_conn(stream, rt3).await });
                    }
                    Err(e) => {
                        crate::log_line("warn", &format!("IPC accept 失败: {e}"));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
    }
    std::fs::write(paths.daemon_pid(), std::process::id().to_string()).ok();

    // 13. 上线（relay / 地址发现）
    if cfg.use_relay {
        match tokio::time::timeout(Duration::from_secs(15), endpoint.online()).await {
            Ok(()) => crate::log_line("info", "已上线（relay 与地址发现就绪）"),
            Err(_) => crate::log_line("warn", "等待 relay 上线超时，继续以直连模式运行"),
        }
    }
    crate::log_line("info", &format!("守护进程就绪，节点 ID: {}", identity.node_id()));

    // 14. 信号
    {
        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut term = match signal(SignalKind::terminate()) {
                    Ok(s) => s,
                    Err(_) => return,
                };
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = term.recv() => {},
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            let _ = tx.send(true);
        });
    }

    // 15. 等待退出信号
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
    crate::log_line("info", "收到停止信号，正在关闭…");
    let _ = router.shutdown().await;
    let _ = endpoint.close().await;
    listener.cleanup(&paths);
    let _ = std::fs::remove_file(paths.daemon_pid());
    crate::log_line("info", "守护进程已退出");
    Ok(())
}

async fn handle_discovery_hello(shared: &Arc<Shared>, hub: &Arc<GossipHub>, from: &str, body: &Value, rt: &Arc<RuntimeHandle>) {
    if body.get("t").and_then(Value::as_str) != Some("hello") {
        return;
    }
    let Some(addr_v) = body.get("addr") else { return };
    let Ok(addr) = serde_json::from_value::<EndpointAddr>(addr_v.clone()) else { return };
    if addr.id.to_string() != from {
        return;
    }
    shared.memory_lookup.set_endpoint_info(addr.clone());
    if let Some(c) = body.get("carrier").and_then(Value::as_str) {
        // 仅接受 host:port 形式，防止把任意字符串当连接地址
        if c.len() <= 128 && c.rsplit_once(':').map(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok()).unwrap_or(false) {
            shared.set_peer_carrier_addr(from, c);
        }
    }
    if let Some(u) = body.get("udp").and_then(Value::as_str) {
        if u.len() <= 128 && u.rsplit_once(':').map(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok()).unwrap_or(false) {
            shared.set_peer_udp_addr(from, u);
        }
    }
    if let (Some(w), Some(fp)) = (body.get("wss").and_then(Value::as_str), body.get("wss_fp").and_then(Value::as_str)) {
        if w.starts_with("wss://") && w.len() <= 256 && fp.len() == 64 && fp.chars().all(|c| c.is_ascii_hexdigit()) {
            shared.set_peer_wss(from, w, fp);
        }
    }
    let is_new = shared.touch_peer(from, Some(addr_to_ticket(&addr)));
    rt.peers_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    if is_new {
        crate::log_line("info", &format!("发现新节点 {from}"));
        hub.join_peer_everywhere(addr.id).await;
    }
    // 优质节点向新上线节点推送活跃节点目录 + 最新版本信息；所有节点互相 ping 测 RTT
    crate::quality::on_peer_hello(shared, hub, from, is_new, &rt.peers_dirty).await;
}

/// 日志：带 UTC 时间戳写到 stderr（守护进程模式下被重定向到 daemon.log）。
pub fn log_line(level: &str, msg: &str) {
    eprintln!("[{}] [{}] {}", fmt_ts(now_ms()), level, msg);
}
#[cfg(test)]
mod meta_tests {
    use super::*;

    /// 每个内置子模块的定义都必须至少包含介绍/描述属性，且默认不加载。
    #[test]
    fn every_builtin_plugin_has_descriptive_meta() {
        assert_eq!(BUILTIN_PLUGINS.len(), 7);
        assert!(BUILTIN_PLUGINS.contains(&"rcm") && BUILTIN_PLUGINS.contains(&"mplay") && BUILTIN_PLUGINS.contains(&"assist"));
        for name in BUILTIN_PLUGINS {
            let m = builtin_meta(name).unwrap_or_else(|| panic!("missing meta for {name}"));
            assert_eq!(m["name"], name);
            for lang in ["zh", "en"] {
                assert!(!m["title"][lang].as_str().unwrap_or("").is_empty(), "{name} title.{lang}");
                assert!(m["description"][lang].as_str().unwrap_or("").len() >= 12, "{name} description.{lang}");
            }
            assert!(!m["icon"].as_str().unwrap_or("").is_empty(), "{name} icon");
            assert!(!m["category"].as_str().unwrap_or("").is_empty(), "{name} category");
            assert!(!m["version"].as_str().unwrap_or("").is_empty(), "{name} version");
            assert!(m["upstream"].as_str().unwrap_or("").starts_with("https://github.com/"), "{name} upstream");
            assert!(m["tags"].as_array().map(|a| !a.is_empty()).unwrap_or(false), "{name} tags");
            assert_eq!(m["default_loaded"], false, "{name} must default to not loaded");
        }
        assert_eq!(builtin_meta("rcm").unwrap()["upstream"], "https://github.com/hktalent/remote-connect-manager");
        assert_eq!(builtin_meta("mplay").unwrap()["upstream"], "https://github.com/hktalent/mplay");
        assert_eq!(builtin_meta("mplay").unwrap()["default_endpoint"], "http://127.0.0.1:8737");
        assert!(builtin_meta("unknown").is_none());
    }

    /// 默认配置不加载任何子模块；子模块目录默认全部在白名单里可一键按需加载。
    #[test]
    fn default_plugins_empty_but_catalog_whitelisted() {
        let cfg = crate::config::NodeConfig::default();
        assert!(cfg.enabled_plugins.is_empty(), "no submodule may be loaded by default");
        let pol = crate::policy::Policy::default();
        for name in BUILTIN_PLUGINS {
            assert!(pol.allowed_plugins.iter().any(|p| p == name), "{name} should be whitelisted");
        }
    }
}
