//! 子程序（插件）按需更新。
//!
//! 程序启动时不检查更新；只有用户点击「加载」某个子程序时才并发查询多个来源：
//! 1. `sdn.51pwn.com` 分发索引：`https://sdn.51pwn.com/stardust/plugins/{name}/{platform}.json`
//! 2. GitHub Releases 最新版：`https://github.com/hktalent/stardust-net/releases/latest/download/{name}-{platform}.json`
//! 3. P2P 对等节点：gossip 主题 `stardust.plugin.release.v1` 上 query/offer 交换描述符，二进制经 iroh-blobs 按 BLAKE3 拉取
//!
//! 描述符 JSON 统一字段：`{ "name", "platform", "version", "blake3", "size", "url"?, "notes"? }`。
//! 选择规则：语义版本号更高者胜；版本相同但 BLAKE3 与本地不同视为新构建（来源优先级 sdn > github > http > p2p）；
//! BLAKE3 与本地相同则无需更新。下载后校验 BLAKE3（描述符给出时）再安装；任何一步失败都回退为加载本地版本。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::config::NodeConfig;
use crate::gossip_hub::GossipHub;
use crate::plugins::{self, PluginHost};
use crate::policy::Action;
use crate::state::Shared;

/// gossip 主题域（经域分离 BLAKE3 派生实际 topic）。
pub const RELEASE_TOPIC_DOMAIN: &str = "stardust.plugin.release.v1";
pub const DEFAULT_SDN_BASE: &str = "https://sdn.51pwn.com/stardust/plugins";
pub const DEFAULT_GITHUB_BASE: &str = "https://github.com/hktalent/stardust-net/releases/latest/download";
const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
const DESCRIPTOR_TIMEOUT: Duration = Duration::from_secs(4);
const BINARY_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_P2P_WAIT_MS: u64 = 1800;

/// 当前平台标识（Rust target triple 风格，如 `x86_64-apple-darwin`、`aarch64-unknown-linux-gnu`）。
pub fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-gnu",
        "windows" => "pc-windows-msvc",
        other => other,
    };
    format!("{}-{}", std::env::consts::ARCH, os)
}

/// P2P 发布主题（hex）。
pub fn release_topic() -> String {
    Shared::derive_topic(RELEASE_TOPIC_DOMAIN, &[])
}

/// 为 reqwest 的 `rustls-no-provider` 安装进程级 CryptoProvider（使用已在依赖树中的 ring）。
pub fn ensure_crypto_provider() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 是否允许访问该 URL：只允许 https，或本机回环地址上的 http（便于离线测试）。
pub fn is_allowed_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase();
    let loopback = host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]";
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    scheme.eq_ignore_ascii_case("http") && loopback
}

fn source_label(url: &str) -> &'static str {
    let host = url.split_once("://").map(|(_, r)| r).unwrap_or(url).split('/').next().unwrap_or("").to_ascii_lowercase();
    if host == "sdn.51pwn.com" || host.ends_with(".sdn.51pwn.com") {
        "sdn"
    } else if host.contains("github.com") || host.contains("githubusercontent.com") {
        "github"
    } else {
        "http"
    }
}

fn source_rank(source: &str) -> u8 {
    match source {
        "sdn" => 0,
        "github" => 1,
        "http" => 2,
        "p2p" => 3,
        _ => 4,
    }
}

/// 更新检查开关（环境变量 `STARDUST_PLUGIN_UPDATE=0` 可关闭）。
pub fn enabled() -> bool {
    !matches!(std::env::var("STARDUST_PLUGIN_UPDATE").ok().as_deref(), Some("0") | Some("false") | Some("off"))
}

/// 描述符来源模板列表（按优先级排列）。支持环境变量覆盖（测试 / 私有分发）：
/// - `STARDUST_PLUGIN_SOURCES`：逗号分隔的完整模板列表（含 `{name}`、`{platform}` 占位符），设了就只用这些
/// - `STARDUST_PLUGIN_SDN_BASE`：替换 sdn 基础地址
/// - `STARDUST_PLUGIN_GITHUB_BASE`：替换 GitHub release 基础地址
pub fn templates(cfg: &NodeConfig) -> Vec<String> {
    if let Ok(v) = std::env::var("STARDUST_PLUGIN_SOURCES") {
        let list: Vec<String> = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if !list.is_empty() {
            return list;
        }
    }
    if !cfg.plugin_update_sources.is_empty() {
        return cfg.plugin_update_sources.clone();
    }
    let sdn_base = std::env::var("STARDUST_PLUGIN_SDN_BASE").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_SDN_BASE.to_string());
    let gh_base = std::env::var("STARDUST_PLUGIN_GITHUB_BASE").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_GITHUB_BASE.to_string());
    vec![
        format!("{}/{{name}}/{{platform}}.json", sdn_base.trim_end_matches('/')),
        format!("{}/{{name}}-{{platform}}.json", gh_base.trim_end_matches('/')),
    ]
}

fn p2p_wait_ms() -> u64 {
    std::env::var("STARDUST_PLUGIN_P2P_WAIT_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_P2P_WAIT_MS)
}

fn bin_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    }
}

/// 与当前平台匹配的动态库文件名约定：`libstardust_plugin_<name>-<platform>.<ext>`（Windows 无 `lib` 前缀）。
fn platform_bin_name(name: &str, platform: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("stardust_plugin_{name}-{platform}.dll")
    } else {
        format!("libstardust_plugin_{name}-{platform}.{}", bin_ext())
    }
}

fn join_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    if let Some((scheme, rest)) = base.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        if rel.starts_with('/') {
            return format!("{scheme}://{authority}{rel}");
        }
        let dir = base.rsplit_once('/').map(|(d, _)| d).unwrap_or(base);
        return format!("{dir}/{rel}");
    }
    rel.to_string()
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub source: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    pub blake3: Option<String>,
    pub size: Option<u64>,
    pub url: Option<String>,
    pub peer: Option<String>,
    pub notes: Option<String>,
}

impl Candidate {
    fn to_json(&self) -> Value {
        json!({
            "source": self.source,
            "name": self.name,
            "platform": self.platform,
            "version": self.version,
            "blake3": self.blake3,
            "size": self.size,
            "url": self.url,
            "peer": self.peer,
            "notes": self.notes,
        })
    }
}

/// 解析并校验 HTTP 来源的描述符 JSON。
pub fn parse_descriptor(v: &Value, base_url: &str, want_name: &str, want_platform: &str) -> Result<Candidate, String> {
    let obj = v.as_object().ok_or("描述符不是 JSON 对象")?;
    let name = obj.get("name").and_then(Value::as_str).unwrap_or(want_name);
    if name != want_name {
        return Err(format!("描述符名称 {name} 与请求 {want_name} 不符"));
    }
    if let Some(p) = obj.get("platform").and_then(Value::as_str) {
        if p != want_platform {
            return Err(format!("描述符平台 {p} 与当前平台 {want_platform} 不符"));
        }
    }
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or("描述符缺少合法 version")?;
    let blake3 = match obj.get("blake3").and_then(Value::as_str) {
        Some(h) => {
            let h = h.to_ascii_lowercase();
            if !is_hex64(&h) {
                return Err("描述符 blake3 字段不是 64 位十六进制".into());
            }
            Some(h)
        }
        None => None,
    };
    let size = obj.get("size").and_then(Value::as_u64);
    let url = match obj.get("url").and_then(Value::as_str).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(u) if u.starts_with("http://") || u.starts_with("https://") => Some(u.to_string()),
        Some(u) => Some(join_url(base_url, u)),
        None => Some(join_url(base_url, &platform_bin_name(want_name, want_platform))),
    };
    if let Some(u) = &url {
        if !is_allowed_url(u) {
            return Err(format!("描述符下载地址不是 https（且非本机回环）: {u}"));
        }
    }
    Ok(Candidate {
        source: source_label(base_url).to_string(),
        name: name.to_string(),
        platform: want_platform.to_string(),
        version,
        blake3,
        size,
        url,
        peer: None,
        notes: obj.get("notes").and_then(Value::as_str).map(|s| s.to_string()),
    })
}

pub(crate) fn build_client(timeout: Duration, connect_timeout: Duration) -> Result<reqwest::Client, String> {
    ensure_crypto_provider();
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(concat!("stardust-net/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))
}

/// 从单个 HTTP 来源抓取描述符。
pub async fn http_descriptor(client: &reqwest::Client, url: &str, name: &str) -> Result<Candidate, String> {
    if !is_allowed_url(url) {
        return Err(format!("不安全的来源地址（仅允许 https 或本机 http）: {url}"));
    }
    let resp = client.get(url).header("accept", "application/json").send().await.map_err(|e| format!("请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_DESCRIPTOR_BYTES {
            return Err("描述符过大".into());
        }
    }
    let bytes = resp.bytes().await.map_err(|e| format!("读取响应失败: {e}"))?;
    if bytes.len() > MAX_DESCRIPTOR_BYTES {
        return Err("描述符过大".into());
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| format!("描述符解析失败: {e}"))?;
    parse_descriptor(&v, url, name, &platform())
}

/// 通过 HTTP 下载二进制到临时文件，返回 (临时文件路径, blake3, 字节数)。给出期望 blake3 时会校验。
pub async fn download_http(client: &reqwest::Client, url: &str, expect_hash: Option<&str>, dest_dir: &std::path::Path) -> Result<(PathBuf, String, u64), String> {
    if !is_allowed_url(url) {
        return Err(format!("不安全的下载地址（仅允许 https 或本机 http）: {url}"));
    }
    let resp = client.get(url).send().await.map_err(|e| format!("下载失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("下载 HTTP {}", status.as_u16()));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_BINARY_BYTES {
            return Err("子程序体积超过上限".into());
        }
    }
    let bytes = resp.bytes().await.map_err(|e| format!("读取子程序失败: {e}"))?;
    if bytes.len() as u64 > MAX_BINARY_BYTES {
        return Err("子程序体积超过上限".into());
    }
    let actual = blake3::hash(&bytes).to_hex().to_string();
    if let Some(exp) = expect_hash {
        if !actual.eq_ignore_ascii_case(exp) {
            return Err(format!("子程序校验和不匹配（期望 {exp}，实际 {actual}）"));
        }
    }
    let tmp = dest_dir.join(format!(".update-{}.{}", crate::util::random_hex(8), bin_ext()));
    tokio::fs::write(&tmp, &bytes).await.map_err(|e| format!("写入临时文件失败: {e}"))?;
    Ok((tmp, actual, bytes.len() as u64))
}

/// 版本号比较：按点分数字段逐段比较（忽略前导 `v`）。无法解析的段按 0 处理。
pub fn cmp_version(a: &str, b: &str) -> Ordering {
    fn parts(s: &str) -> Vec<u64> {
        s.trim().trim_start_matches(['v', 'V']).split('.').map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        }).collect()
    }
    let (pa, pb) = (parts(a), parts(b));
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// 该候选是否值得替换本地版本。
pub fn is_update(c: &Candidate, local_version: &str, local_hash: Option<&str>) -> bool {
    if local_version.is_empty() {
        return true;
    }
    match cmp_version(&c.version, local_version) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => match (c.blake3.as_deref(), local_hash) {
            // 同版本但内容不同 → 视为新构建（例如同 tag 重新打包），来源优先级决定取哪个
            (Some(ch), Some(lh)) => !ch.eq_ignore_ascii_case(lh),
            _ => false,
        },
    }
}

/// 从候选集合里挑出最优更新：版本高者优先，同版本按来源优先级 sdn > github > http > p2p。
pub fn choose_best(mut cands: Vec<Candidate>, local_version: &str, local_hash: Option<&str>) -> Option<Candidate> {
    cands.retain(|c| is_update(c, local_version, local_hash));
    cands.sort_by(|a, b| {
        cmp_version(&b.version, &a.version)
            .then_with(|| source_rank(&a.source).cmp(&source_rank(&b.source)))
            .then_with(|| a.blake3.cmp(&b.blake3))
    });
    cands.into_iter().next()
}

fn pending_offers() -> &'static Mutex<HashMap<String, Vec<Value>>> {
    static P: OnceLock<Mutex<HashMap<String, Vec<Value>>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 处理 P2P 发布主题上的 gossip 消息（由 runtime 的 gossip 事件循环调用）。
/// - `query`：本节点已安装该子程序且动态库校验通过 → 把动态库加入 blob store 并回报 `offer`
/// - `offer`：收集到等待中的 nonce 列表，供 `p2p_candidates` 汇总
pub async fn handle_release_gossip(shared: &Arc<Shared>, hub: &Arc<GossipHub>, from: &str, body: &Value) {
    let t = body.get("t").and_then(Value::as_str).unwrap_or("");
    match t {
        "query" => {
            let name = body.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let plat = body.get("platform").and_then(Value::as_str).unwrap_or("").to_string();
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
            if name.is_empty() || nonce.is_empty() || nonce.len() > 64 || plat != platform() {
                return;
            }
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return;
            }
            let manifest = plugins::read_manifest(&shared.paths);
            let Some(entry) = manifest.pointer(&format!("/plugins/{name}")).cloned() else { return };
            let (Some(version), Some(hash), Some(file)) = (
                entry.get("version").and_then(Value::as_str).map(|s| s.to_string()),
                entry.get("blake3").and_then(Value::as_str).map(|s| s.to_ascii_lowercase()),
                entry.get("file").and_then(Value::as_str).map(|s| s.to_string()),
            ) else {
                return;
            };
            if !is_hex64(&hash) {
                return;
            }
            let path = shared.paths.plugins_dir().join(&file);
            let shared = shared.clone();
            let hub = hub.clone();
            tokio::spawn(async move {
                let Ok(data) = tokio::fs::read(&path).await else { return };
                let actual = blake3::hash(&data).to_hex().to_string();
                if actual != hash {
                    return;
                }
                let Ok(h) = crate::effects::parse_hash(&hash) else { return };
                // 幂等：已在 store 中则不会重复写入
                if shared.store.blobs().add_path(&path).await.is_err() {
                    return;
                }
                let _ = h;
                let topic = release_topic();
                let _ = hub
                    .send(
                        &topic,
                        &json!({
                            "t": "offer",
                            "nonce": nonce,
                            "name": name,
                            "platform": plat,
                            "version": version,
                            "blake3": hash,
                            "size": data.len() as u64,
                            "node": shared.node_id(),
                        }),
                    )
                    .await;
            });
        }
        "offer" => {
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
            if nonce.is_empty() {
                return;
            }
            let mut map = pending_offers().lock().await;
            if let Some(list) = map.get_mut(&nonce) {
                if list.len() < 32 {
                    list.push(body.clone());
                }
            }
        }
        _ => {}
    }
    let _ = from;
}

/// 向已知对等节点广播 query，等待 offer，返回 P2P 候选列表。
async fn p2p_candidates(shared: &Arc<Shared>, hub: &Arc<GossipHub>, name: &str) -> Result<Vec<Candidate>, String> {
    let nonce = crate::util::random_hex(16);
    pending_offers().lock().await.insert(nonce.clone(), Vec::new());
    let topic = release_topic();
    hub.join("", &topic).await.map_err(|e| format!("加入发布主题失败: {e}"))?;
    for id in shared.known_peer_ids() {
        hub.join_peer_everywhere(id).await;
    }
    let q = json!({"t": "query", "name": name, "platform": platform(), "nonce": nonce});
    if let Err(e) = hub.send(&topic, &q).await {
        pending_offers().lock().await.remove(&nonce);
        return Err(format!("广播查询失败: {e}"));
    }
    let wait = p2p_wait_ms();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
    let mut got: Vec<Value> = Vec::new();
    loop {
        {
            let mut map = pending_offers().lock().await;
            if let Some(list) = map.get_mut(&nonce) {
                if !list.is_empty() {
                    got = std::mem::take(list);
                }
            }
        }
        if !got.is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    pending_offers().lock().await.remove(&nonce);
    let plat = platform();
    let mut out: Vec<Candidate> = Vec::new();
    for o in got {
        let oname = o.get("name").and_then(Value::as_str).unwrap_or("");
        let oplat = o.get("platform").and_then(Value::as_str).unwrap_or("");
        let peer = o.get("node").and_then(Value::as_str).unwrap_or("").to_string();
        let version = o.get("version").and_then(Value::as_str).unwrap_or("").to_string();
        let hash = o.get("blake3").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        if oname != name || oplat != plat || version.is_empty() || !is_hex64(&hash) || peer.is_empty() {
            continue;
        }
        if out.iter().any(|c| c.peer.as_deref() == Some(peer.as_str()) && c.blake3.as_deref() == Some(hash.as_str())) {
            continue;
        }
        out.push(Candidate {
            source: "p2p".into(),
            name: oname.to_string(),
            platform: oplat.to_string(),
            version,
            blake3: Some(hash),
            size: o.get("size").and_then(Value::as_u64),
            url: None,
            peer: Some(peer),
            notes: None,
        });
    }
    // 路由：优质节点（质量分高者）的提供优先
    out.sort_by(|a, b| {
        let sa = a.peer.as_deref().map(|p| crate::quality::peer_score(shared, p)).unwrap_or(0);
        let sb = b.peer.as_deref().map(|p| crate::quality::peer_score(shared, p)).unwrap_or(0);
        sb.cmp(&sa)
    });
    Ok(out)
}

/// 应用选中的候选：按来源下载/拉取 → 用 GitHub 发布校验清单（SHA-256 + BLAKE3）校验 → 安装 → 预加入 blob store。
async fn apply_candidate(shared: &Arc<Shared>, c: &Candidate, trusted: &crate::upgrade::TrustFile) -> Result<Value, String> {
    let paths = &shared.paths;
    let plugins_dir = paths.plugins_dir();
    let tmp: PathBuf;
    let actual_hash: String;
    let actual_size: u64;
    if let Some(peer) = &c.peer {
        let d = shared.policy.check(Action::PluginInstall, peer);
        if !d.allowed {
            return Err(format!("策略拒绝从节点 {} 安装子程序: {}", crate::util::short(peer, 16), d.reason));
        }
        let peer_id: iroh::EndpointId = peer.parse().map_err(|_| "P2P 候选提供方节点 ID 非法".to_string())?;
        let hash_hex = c.blake3.clone().ok_or("P2P 候选缺少 blake3")?;
        let hash = crate::effects::parse_hash(&hash_hex)?;
        let dl = shared.downloader.clone();
        match tokio::time::timeout(Duration::from_secs(90), dl.download(hash, vec![peer_id])).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("从节点 {} 拉取子程序失败: {e}", crate::util::short(peer, 16))),
            Err(_) => return Err("从节点拉取子程序超时".into()),
        }
        tmp = plugins_dir.join(format!(".update-p2p-{}.{}", crate::util::random_hex(8), bin_ext()));
        let _ = std::fs::remove_file(&tmp);
        shared.store.blobs().export(hash, &tmp).await.map_err(|e| format!("导出子程序失败: {e}"))?;
        let data = tokio::fs::read(&tmp).await.map_err(|e| format!("读取下载子程序失败: {e}"))?;
        actual_hash = blake3::hash(&data).to_hex().to_string();
        actual_size = data.len() as u64;
        if !actual_hash.eq_ignore_ascii_case(&hash_hex) {
            let _ = std::fs::remove_file(&tmp);
            return Err("P2P 拉取内容校验和不匹配".into());
        }
        let _ = shared.policy.report_trust(peer, 1, "分发子程序更新");
    } else {
        let url = c.url.as_deref().ok_or("候选缺少下载地址")?;
        let client = build_client(BINARY_TIMEOUT, Duration::from_secs(5))?;
        let (t, h, sz) = download_http(&client, url, c.blake3.as_deref(), &plugins_dir).await?;
        let data = tokio::fs::read(&t).await.map_err(|e| format!("读取下载子程序失败: {e}"))?;
        if let Err(e) = crate::upgrade::verify_bytes_against(&data, trusted) {
            let _ = std::fs::remove_file(&t);
            return Err(format!("下载内容未通过 GitHub 发布校验信息: {e}"));
        }
        tmp = t;
        actual_hash = h;
        actual_size = sz;
    }
    // P2P 来源同样必须与 GitHub 发布校验清单一致
    {
        let data = tokio::fs::read(&tmp).await.map_err(|e| format!("读取待安装子程序失败: {e}"))?;
        if let Err(e) = crate::upgrade::verify_bytes_against(&data, trusted) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("待安装子程序未通过 GitHub 发布校验信息: {e}"));
        }
    }
    let version = c.version.clone();
    let name = c.name.clone();
    let r = plugins::install_local_plugin_versioned(paths, &tmp, Some(name.clone()), Some(version.clone()));
    let _ = std::fs::remove_file(&tmp);
    let v = r?;
    // 预加入 blob store：本节点以后也能在 P2P 上向其他节点分发这个版本
    let dest = plugins_dir.join(plugins::lib_file_name(&name));
    let _ = shared.store.blobs().add_path(&dest).await;
    Ok(json!({
        "name": name,
        "version": version,
        "blake3": actual_hash,
        "size": actual_size,
        "file": v.get("file").cloned().unwrap_or(Value::Null),
    }))
}

/// 并发检查所有来源并应用最新版本。
///
/// 防伪：先从 GitHub 发布版本拉取 `checksums.json`（可选 Ed25519 签名），
/// 只有与清单 `sha256` + `blake3` + `version` 完全一致的候选才会被下载安装；
/// sdn / P2P 来源只作为「去哪下载」的镜像线索，不能自证校验和。
/// 拉不到 GitHub 校验信息时拒绝任何远程更新（回退本地版本）。不会返回 Err，所有失败都记录在报告中。
pub async fn check_and_update(shared: &Arc<Shared>, hub: &Arc<GossipHub>, plugins: &PluginHost, name: &str) -> Value {
    let _ = plugins;
    let manifest_local = plugins::read_manifest(&shared.paths);
    let entry = manifest_local.pointer(&format!("/plugins/{name}")).cloned();
    let local_version = entry.as_ref().and_then(|e| e.get("version")).and_then(Value::as_str).unwrap_or("").to_string();
    let local_hash = entry.as_ref().and_then(|e| e.get("blake3")).and_then(Value::as_str).map(|s| s.to_string());
    if !enabled() {
        return json!({"checked": false, "updated": false, "reason": "disabled", "local_version": local_version});
    }
    let cfg = NodeConfig::load(&shared.paths.config());
    let plat = platform();
    // 1) 从 GitHub 发布版本获取可信校验清单（信任锚）
    let trust = match crate::upgrade::fetch_trust_manifest(&cfg).await {
        Ok(m) => m,
        Err(e) => {
            crate::log_line("warn", &format!("子程序 {name} 跳过更新：无法从 GitHub 发布版本获取校验信息: {e}"));
            return json!({
                "checked": false,
                "updated": false,
                "verified": false,
                "local_version": local_version,
                "error": format!("无法从 GitHub 发布版本获取校验信息，已拒绝未验证更新: {e}"),
            });
        }
    };
    let verified_by = trust.source.clone();
    let Some(trusted) = trust.plugin_entry(name, &plat).cloned() else {
        return json!({
            "checked": true,
            "updated": false,
            "verified": true,
            "verified_by": verified_by,
            "local_version": local_version,
            "latest": trust.version,
            "note": format!("GitHub 发布 {} 中没有 {} 的 {} 产物，无需更新", trust.tag, name, plat),
        });
    };
    let trusted_cand = Candidate {
        source: "github-release".into(),
        name: name.to_string(),
        platform: plat.clone(),
        version: trusted.version.clone(),
        blake3: Some(trusted.blake3.clone()),
        size: Some(trusted.size),
        url: trust.download_url(&trusted),
        peer: None,
        notes: None,
    };
    if !is_update(&trusted_cand, &local_version, local_hash.as_deref()) {
        return json!({
            "checked": true,
            "updated": false,
            "verified": true,
            "verified_by": verified_by,
            "local_version": local_version,
            "latest": trusted.version,
            "sources": [],
        });
    }
    // 2) 并发收集候选来源（sdn / github 描述符 / P2P），只保留与 GitHub 校验清单一致的
    let tpls: Vec<String> = templates(&cfg)
        .into_iter()
        .map(|t| t.replace("{name}", name).replace("{platform}", &plat))
        .collect();
    let client = match build_client(DESCRIPTOR_TIMEOUT, Duration::from_secs(3)) {
        Ok(c) => c,
        Err(e) => return json!({"checked": false, "updated": false, "verified": true, "verified_by": verified_by, "error": e, "local_version": local_version}),
    };
    let name_owned = name.to_string();
    let http_futs = tpls.iter().map(|url| {
        let client = client.clone();
        let url = url.clone();
        let name = name_owned.clone();
        async move {
            let r = http_descriptor(&client, &url, &name).await;
            (url, r)
        }
    });
    let (http_results, p2p_result) = tokio::join!(futures::future::join_all(http_futs), p2p_candidates(shared, hub, name));
    let mut sources: Vec<Value> = Vec::new();
    let mut cands: Vec<Candidate> = Vec::new();
    let mut rejected = 0usize;
    let matches_trust = |c: &Candidate| -> bool {
        c.version == trusted.version && c.blake3.as_deref().map(|h| h.eq_ignore_ascii_case(&trusted.blake3)).unwrap_or(false)
    };
    for (url, r) in http_results {
        match r {
            Ok(c) => {
                sources.push(json!({"source": c.source, "url": url, "ok": true, "version": c.version, "blake3": c.blake3}));
                if matches_trust(&c) {
                    cands.push(c);
                } else {
                    rejected += 1;
                }
            }
            Err(e) => sources.push(json!({"source": source_label(&url), "url": url, "ok": false, "error": e})),
        }
    }
    match &p2p_result {
        Ok(list) => {
            let versions: Vec<String> = list.iter().map(|c| c.version.clone()).collect();
            sources.push(json!({"source": "p2p", "ok": true, "offers": list.len(), "versions": versions}));
            for c in list {
                if matches_trust(c) {
                    cands.push(c.clone());
                } else if !c.version.is_empty() {
                    rejected += 1;
                }
            }
        }
        Err(e) => sources.push(json!({"source": "p2p", "ok": false, "error": e})),
    }
    // 3) 选下载路径：GitHub 资产优先（最权威），其次 sdn/http，最后 P2P（优质节点优先）
    let github_trusted = trusted_cand.clone();
    cands.push(github_trusted); // source = github-release，优先级最高
    let best = choose_best(cands, &local_version, local_hash.as_deref());
    let Some(best) = best else {
        return json!({
            "checked": true,
            "updated": false,
            "verified": true,
            "verified_by": verified_by,
            "local_version": local_version,
            "latest": trusted.version,
            "sources": sources,
            "error": "没有可用的下载来源（GitHub 资产与镜像均不可用）",
        });
    };
    crate::log_line("info", &format!("子程序 {name} 发现新版本 {}（本地 {}，来源 {}，校验来源 {verified_by}）", best.version, if local_version.is_empty() { "未安装" } else { &local_version }, best.source));
    match apply_candidate(shared, &best, &trusted).await {
        Ok(info) => {
            crate::log_line("info", &format!("子程序 {name} 已更新到 {}（来源 {}，已通过 {verified_by} 校验）", best.version, best.source));
            json!({
                "checked": true,
                "updated": true,
                "verified": true,
                "verified_by": verified_by,
                "from": best.source,
                "local_version_before": local_version,
                "version": best.version,
                "blake3": info.get("blake3").cloned().unwrap_or(Value::Null),
                "sha256": trusted.sha256,
                "size": info.get("size").cloned().unwrap_or(Value::Null),
                "rejected_untrusted": rejected,
                "sources": sources,
            })
        }
        Err(e) => {
            crate::log_line("warn", &format!("子程序 {name} 更新到 {} 失败，回退本地版本: {e}", best.version));
            json!({
                "checked": true,
                "updated": false,
                "verified": true,
                "verified_by": verified_by,
                "error": e,
                "candidate": best.to_json(),
                "local_version": local_version,
                "sources": sources,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ordering() {
        assert_eq!(cmp_version("0.2.0", "0.1.9"), Ordering::Greater);
        assert_eq!(cmp_version("0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(cmp_version("v1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(cmp_version("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(cmp_version("0.1.0", "0.1.1"), Ordering::Less);
    }

    #[test]
    fn descriptor_validation() {
        let plat = platform();
        let base = format!("https://sdn.51pwn.com/stardust/plugins/social/{plat}.json");
        let h = "a".repeat(64);
        let v = json!({"name":"social","platform":plat,"version":"0.2.0","blake3":h,"size":123});
        let c = parse_descriptor(&v, &base, "social", &plat).unwrap();
        assert_eq!(c.source, "sdn");
        assert_eq!(c.version, "0.2.0");
        assert!(c.url.unwrap().ends_with(&format!("/stardust/plugins/social/libstardust_plugin_social-{plat}.{}", bin_ext())));
        // 名称不符
        assert!(parse_descriptor(&v, &base, "tunnel", &plat).is_err());
        // 平台不符
        let v2 = json!({"name":"social","platform":"other-plat","version":"0.2.0"});
        assert!(parse_descriptor(&v2, &base, "social", &plat).is_err());
        // 非 https 远程地址被拒
        let v3 = json!({"name":"social","platform":plat,"version":"0.2.0","url":"http://evil.example/x.dylib"});
        assert!(parse_descriptor(&v3, &base, "social", &plat).is_err());
        // 相对 url 以描述符为基准解析
        let v4 = json!({"name":"social","platform":plat,"version":"0.2.0","url":"bin/social.dylib"});
        let c4 = parse_descriptor(&v4, &base, "social", &plat).unwrap();
        assert!(c4.url.unwrap().ends_with("/stardust/plugins/social/bin/social.dylib"));
        // 非法 blake3
        let v5 = json!({"name":"social","platform":plat,"version":"0.2.0","blake3":"xyz"});
        assert!(parse_descriptor(&v5, &base, "social", &plat).is_err());
    }

    #[test]
    fn choose_prefers_higher_version_then_priority() {
        let mk = |source: &str, version: &str, hash: &str| Candidate {
            source: source.into(),
            name: "social".into(),
            platform: platform(),
            version: version.into(),
            blake3: Some(hash.repeat(64)),
            size: None,
            url: None,
            peer: None,
            notes: None,
        };
        let local_hash = "c".repeat(64);
        // 版本高者胜，即使来自 p2p
        let best = choose_best(vec![mk("sdn", "0.2.0", "a"), mk("p2p", "0.3.0", "b")], "0.1.0", Some(&local_hash)).unwrap();
        assert_eq!((best.source.as_str(), best.version.as_str()), ("p2p", "0.3.0"));
        // 同版本按 sdn > github > p2p
        let best = choose_best(vec![mk("p2p", "0.2.0", "a"), mk("github", "0.2.0", "b"), mk("sdn", "0.2.0", "c")], "0.1.0", Some(&local_hash)).unwrap();
        assert_eq!(best.source, "sdn");
        // 与本地同 hash 不算更新
        assert!(choose_best(vec![mk("sdn", "0.2.0", "c")], "0.2.0", Some(&local_hash)).is_none());
        // 与本地同版本但 hash 不同 → 视为新构建
        let best = choose_best(vec![mk("sdn", "0.2.0", "a")], "0.2.0", Some(&local_hash)).unwrap();
        assert_eq!(best.source, "sdn");
        // 版本更低不更新
        assert!(choose_best(vec![mk("sdn", "0.1.0", "a")], "0.2.0", Some(&local_hash)).is_none());
        // 本地未安装 → 任何候选都可
        assert!(choose_best(vec![mk("github", "0.1.0", "a")], "", None).is_some());
    }

    /// 用极简 HTTP 服务器验证描述符抓取 + 下载 + 校验 + 带版本安装。
    #[tokio::test]
    async fn http_descriptor_and_verified_install() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path().to_path_buf());
        paths.ensure().unwrap();
        let payload: &[u8] = b"fake-plugin-binary-update-payload";
        let hash = blake3::hash(payload).to_hex().to_string();
        let plat = platform();
        let desc = json!({"name":"social","platform":plat,"version":"9.9.9","blake3":hash,"size":payload.len()}).to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bin_url = format!("/stardust/plugins/social/libstardust_plugin_social-{plat}.{}", bin_ext());
        let desc_path = format!("/stardust/plugins/social/{plat}.json");
        let srv_payload = payload.to_vec();
        let desc_path_srv = desc_path.clone();
        let bin_url_srv = bin_url.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                let body: Vec<u8> = if path == desc_path_srv { desc.clone().into_bytes() } else if path == bin_url_srv { srv_payload.clone() } else { b"not found".to_vec() };
                let status = if path == desc_path_srv || path == bin_url_srv { "200 OK" } else { "404 Not Found" };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n\r\n", body.len());
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&body).await.unwrap();
                let _ = s.shutdown().await;
            }
        });
        let client = build_client(Duration::from_secs(4), Duration::from_secs(2)).unwrap();
        let url = format!("http://127.0.0.1:{port}{desc_path}");
        let c = http_descriptor(&client, &url, "social").await.unwrap();
        assert_eq!(c.version, "9.9.9");
        assert_eq!(c.blake3.as_deref(), Some(hash.as_str()));
        let (tmp, actual, sz) = download_http(&client, c.url.as_deref().unwrap(), c.blake3.as_deref(), &paths.plugins_dir()).await.unwrap();
        assert_eq!(actual, hash);
        assert_eq!(sz as usize, payload.len());
        // 校验和不匹配时必须拒绝
        let bad = download_http(&client, c.url.as_deref().unwrap(), Some(&"0".repeat(64)), &paths.plugins_dir()).await;
        assert!(bad.is_err());
        // 安装（带版本号）
        let r = plugins::install_local_plugin_versioned(&paths, &tmp, Some("social".into()), Some(c.version.clone())).unwrap();
        assert_eq!(r["version"], "9.9.9");
        let m = plugins::read_manifest(&paths);
        assert_eq!(m["plugins"]["social"]["version"], "9.9.9");
        assert_eq!(m["plugins"]["social"]["blake3"], hash);
        let _ = std::fs::remove_file(&tmp);
        srv.await.unwrap();
    }
}