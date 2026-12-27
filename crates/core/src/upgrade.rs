//! 独立升级与更新防伪（主程序 + 子程序）。
//!
//! 防伪原则：**校验信息只信任 GitHub 发布版本（`hktalent/stardust-net` Releases）**。
//! - 发布时在 GitHub Release 上传 `checksums.json`（列出每个产物的 `sha256` + `blake3` + 版本 + 平台），
//!   可选附带 `checksums.json.sig`（Ed25519 分离签名；配置了发布公钥时强制校验）；
//! - 任何节点（主程序自升级、子程序更新）都先从 GitHub Releases 拉取 `checksums.json`，
//!   再拿它去校验从任意来源（sdn 镜像 / P2P 节点 / 其他镜像）下载的二进制；
//! - 描述符（sdn / P2P）只是「去哪下载」的线索，**不能**自证校验和；与 GitHub 校验清单不符的候选一律丢弃；
//! - 拉不到 GitHub 校验信息时，拒绝任何远程更新（可用 `STARDUST_UPDATE_CHECK=0` 彻底关闭检查）。

use crate::config::NodeConfig;
use crate::gossip_hub::GossipHub;
use crate::quality::ReleaseInfo;
use crate::state::Shared;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPO: &str = "hktalent/stardust-net";
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com/repos/hktalent/stardust-net/releases/latest";
pub const CHECKSUMS_ASSET: &str = "checksums.json";
pub const CHECKSUMS_SIG_ASSET: &str = "checksums.json.sig";
/// 编译期内置的发布签名公钥（hex Ed25519）。非空时要求 `checksums.json.sig` 存在且验签通过。
pub const RELEASE_PUBKEY_HEX: &str = "5a6401c497383616e9302728f6906f79b13d15293386fdd410c38d6502c0ebad";

const MAX_MANIFEST_BYTES: usize = 512 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(6);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// 发布清单里的单个产物。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrustFile {
    /// `core`（主程序）或 `plugin`（子程序）
    pub kind: String,
    /// 主程序为 `stardust`；子程序为 `social` / `tunnel` / `sync` / `dedup` 等
    pub name: String,
    pub platform: String,
    /// Release 里的资产文件名，例如 `stardust-x86_64-apple-darwin`、`libstardust_plugin_social-x86_64-apple-darwin.dylib`
    pub file: String,
    /// 所属发布版本（解析清单时由顶层 version 填充）
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub size: u64,
    pub sha256: String,
    pub blake3: String,
    /// 可选：发布清单里直接给出的下载地址（默认用 GitHub Release 资产地址）
    #[serde(default)]
    pub url: Option<String>,
}

/// GitHub 发布校验清单（`checksums.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustManifest {
    pub schema: u32,
    pub version: String,
    #[serde(default)]
    pub tag: String,
    pub files: Vec<TrustFile>,
    /// 资产文件名 -> 下载地址（来自 GitHub Release API，不参与序列化）
    #[serde(skip)]
    pub asset_urls: HashMap<String, String>,
    #[serde(skip)]
    pub source: String,
}

impl TrustManifest {
    pub fn core_entry(&self, platform: &str) -> Option<&TrustFile> {
        self.files.iter().find(|f| f.kind == "core" && f.platform == platform)
    }
    pub fn plugin_entry(&self, name: &str, platform: &str) -> Option<&TrustFile> {
        self.files.iter().find(|f| f.kind == "plugin" && f.name == name && f.platform == platform)
    }
    pub fn entry_by_file(&self, file: &str) -> Option<&TrustFile> {
        self.files.iter().find(|f| f.file == file)
    }
    pub fn download_url(&self, f: &TrustFile) -> Option<String> {
        f.url.clone().or_else(|| self.asset_urls.get(&f.file).cloned())
    }
}

/// 校验信息来源（默认 GitHub Releases；可用环境变量覆盖，便于测试 / 私有镜像；本机回环 http 仅用于测试）。
#[derive(Debug, Clone)]
pub struct TrustSource {
    /// 直接指向 `checksums.json` 的地址（设置后跳过 GitHub API）
    pub trust_url: Option<String>,
    /// GitHub Releases API（latest）地址
    pub github_api: String,
    /// 发布签名公钥（hex Ed25519），非空时强制校验 `checksums.json.sig`
    pub pubkey_hex: String,
}

pub fn trust_source() -> TrustSource {
    let env_nonempty = |k: &str| std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let pubkey = env_nonempty("STARDUST_UPDATE_PUBKEY").unwrap_or_else(|| RELEASE_PUBKEY_HEX.to_string());
    TrustSource {
        trust_url: env_nonempty("STARDUST_UPDATE_TRUST_URL"),
        github_api: env_nonempty("STARDUST_UPDATE_GITHUB_API").unwrap_or_else(|| DEFAULT_GITHUB_API.to_string()),
        pubkey_hex: pubkey,
    }
}

/// 是否启用版本检查（`STARDUST_UPDATE_CHECK=0` 可关闭，用于离线/测试环境）。
pub fn enabled() -> bool {
    !matches!(std::env::var("STARDUST_UPDATE_CHECK").ok().as_deref(), Some("0") | Some("false") | Some("off"))
}

fn is_hex_n(s: &str, n: usize) -> bool {
    s.len() == n && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn valid_rel_file_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains("..")
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// SHA-256（hex，小写）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in d.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 解析并校验 `checksums.json`。
pub fn parse_manifest(bytes: &[u8]) -> Result<TrustManifest, String> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err("checksums.json 过大".into());
    }
    let mut m: TrustManifest = serde_json::from_slice(bytes).map_err(|e| format!("checksums.json 解析失败: {e}"))?;
    if m.schema != 1 {
        return Err(format!("不支持的 checksums.json schema: {}", m.schema));
    }
    if m.version.trim().is_empty() || m.version.len() > 64 {
        return Err("checksums.json 缺少合法 version".into());
    }
    if m.files.is_empty() || m.files.len() > 512 {
        return Err("checksums.json files 为空或过多".into());
    }
    let manifest_version = m.version.clone();
    for f in m.files.iter_mut() {
        if f.version.trim().is_empty() {
            f.version = manifest_version.clone();
        } else if f.version != manifest_version {
            return Err(format!("{} 的 version {} 与清单版本 {} 不一致", f.file, f.version, manifest_version));
        }
        if !matches!(f.kind.as_str(), "core" | "plugin") {
            return Err(format!("未知产物类型: {}", f.kind));
        }
        if f.kind == "plugin" && !f.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err(format!("非法子程序名: {}", f.name));
        }
        if !valid_rel_file_name(&f.file) {
            return Err(format!("非法文件名: {}", f.file));
        }
        f.sha256 = f.sha256.to_ascii_lowercase();
        f.blake3 = f.blake3.to_ascii_lowercase();
        if !is_hex_n(&f.sha256, 64) || !is_hex_n(&f.blake3, 64) {
            return Err(format!("{} 的 sha256/blake3 字段不合法", f.file));
        }
        if let Some(u) = &f.url {
            if !crate::plugin_update::is_allowed_url(u) {
                return Err(format!("{} 的下载地址只允许 https（或本机回环）", f.file));
            }
        }
    }
    m.source = format!("github-release:{}", if m.tag.is_empty() { m.version.clone() } else { m.tag.clone() });
    Ok(m)
}

/// Ed25519 验签（hex 公钥、hex 签名）。
pub fn verify_signature(pubkey_hex: &str, data: &[u8], sig_hex: &str) -> bool {
    let (Some(pk_b), Some(sig_b)) = (crate::identity::hex_decode(pubkey_hex), crate::identity::hex_decode(sig_hex)) else { return false };
    if pk_b.len() != 32 || sig_b.len() != 64 {
        return false;
    }
    let mut pk = [0u8; 32];
    pk.copy_from_slice(&pk_b);
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&sig_b);
    let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(&pk) else { return false };
    let signature = ed25519_dalek::Signature::from_bytes(&sig);
    vk.verify_strict(data, &signature).is_ok()
}

/// 用 Ed25519 私钥种子（32 字节 hex，或 64 字节 hex 含公钥）对清单字节签名，返回 hex 签名。
/// 仅供发布脚本本地离线签名使用（`stardust upgrade sign`）。
pub fn sign_manifest(seed_hex: &str, data: &[u8]) -> Result<String, String> {
    use ed25519_dalek::{Signer, SigningKey};
    let clean: String = seed_hex.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = crate::identity::hex_decode(&clean).ok_or_else(|| "私钥不是合法 hex".to_string())?;
    let seed: [u8; 32] = match bytes.len() {
        32 => bytes.as_slice().try_into().unwrap(),
        64 => bytes[..32].try_into().unwrap(),
        n => return Err(format!("私钥长度应为 32 或 64 字节，实际 {n}")),
    };
    let sk = SigningKey::from_bytes(&seed);
    let sig = sk.sign(data);
    Ok(crate::identity::hex_encode(&sig.to_bytes()))
}

/// 从 Ed25519 私钥推导对应公钥（hex），用于配置 `STARDUST_UPDATE_PUBKEY` / `RELEASE_PUBKEY_HEX`。
pub fn pubkey_from_seed(seed_hex: &str) -> Result<String, String> {
    use ed25519_dalek::SigningKey;
    let clean: String = seed_hex.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = crate::identity::hex_decode(&clean).ok_or_else(|| "私钥不是合法 hex".to_string())?;
    let seed: [u8; 32] = match bytes.len() {
        32 => bytes.as_slice().try_into().unwrap(),
        64 => bytes[..32].try_into().unwrap(),
        n => return Err(format!("私钥长度应为 32 或 64 字节，实际 {n}")),
    };
    Ok(crate::identity::hex_encode(SigningKey::from_bytes(&seed).verifying_key().as_bytes()))
}

async fn get_bytes(client: &reqwest::Client, url: &str, max: usize) -> Result<Vec<u8>, String> {
    if !crate::plugin_update::is_allowed_url(url) {
        return Err(format!("不安全的地址（仅允许 https 或本机 http）: {url}"));
    }
    let resp = client.get(url).header("accept", "application/json, text/plain, */*").send().await.map_err(|e| format!("请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let bytes = resp.bytes().await.map_err(|e| format!("读取响应失败: {e}"))?;
    if bytes.len() > max {
        return Err("响应过大".into());
    }
    Ok(bytes.to_vec())
}

async fn check_sig(src: &TrustSource, client: &reqwest::Client, bytes: &[u8], sig_url: &str) -> Result<(), String> {
    if src.pubkey_hex.is_empty() {
        return Ok(());
    }
    let b = get_bytes(client, sig_url, 4096).await.map_err(|e| format!("获取发布签名失败: {e}"))?;
    let sig_hex = String::from_utf8_lossy(&b).trim().to_string();
    if !verify_signature(&src.pubkey_hex, bytes, &sig_hex) {
        return Err("checksums.json 的发布签名校验失败（疑似被伪造/篡改）".into());
    }
    Ok(())
}

/// 从 GitHub Releases（或测试用来源）获取并校验发布校验清单。
pub async fn fetch_trust_manifest_with(src: &TrustSource) -> Result<TrustManifest, String> {
    let client = crate::plugin_update::build_client(API_TIMEOUT, Duration::from_secs(4))?;
    if let Some(url) = &src.trust_url {
        let bytes = get_bytes(&client, url, MAX_MANIFEST_BYTES).await.map_err(|e| format!("获取校验清单失败: {e}"))?;
        check_sig(src, &client, &bytes, &format!("{url}.sig")).await?;
        return parse_manifest(&bytes);
    }
    let api_bytes = get_bytes(&client, &src.github_api, MAX_MANIFEST_BYTES).await.map_err(|e| format!("查询 GitHub Release 失败: {e}"))?;
    let api: Value = serde_json::from_slice(&api_bytes).map_err(|e| format!("GitHub Release JSON 解析失败: {e}"))?;
    let tag = api.get("tag_name").and_then(Value::as_str).unwrap_or("").to_string();
    let assets = api.get("assets").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut checksums_url: Option<String> = None;
    let mut sig_url: Option<String> = None;
    let mut asset_urls: HashMap<String, String> = HashMap::new();
    for a in &assets {
        let (Some(name), Some(url)) = (a.get("name").and_then(Value::as_str), a.get("browser_download_url").and_then(Value::as_str)) else { continue };
        if !crate::plugin_update::is_allowed_url(url) {
            continue;
        }
        asset_urls.insert(name.to_string(), url.to_string());
        if name == CHECKSUMS_ASSET {
            checksums_url = Some(url.to_string());
        } else if name == CHECKSUMS_SIG_ASSET {
            sig_url = Some(url.to_string());
        }
    }
    let Some(cu) = checksums_url else {
        return Err(format!("GitHub Release {} 缺少 {}，无法校验更新", if tag.is_empty() { "(未知 tag)" } else { &tag }, CHECKSUMS_ASSET));
    };
    let bytes = get_bytes(&client, &cu, MAX_MANIFEST_BYTES).await.map_err(|e| format!("下载 checksums.json 失败: {e}"))?;
    if src.pubkey_hex.is_empty() {
        // 未配置发布公钥：信任锚为到 github.com 的 TLS
    } else {
        let Some(su) = sig_url.as_deref() else {
            return Err(format!("已配置发布公钥但 Release {} 缺少 {}", tag, CHECKSUMS_SIG_ASSET));
        };
        check_sig(src, &client, &bytes, su).await?;
    }
    let mut m = parse_manifest(&bytes)?;
    let tv = tag.trim_start_matches(['v', 'V']);
    if !tv.is_empty() && tv != m.version {
        return Err(format!("checksums.json 版本 {} 与 GitHub Release tag {} 不一致", m.version, tag));
    }
    if !tag.is_empty() {
        m.tag = tag.clone();
        m.source = format!("github-release:{tag}");
    }
    m.asset_urls = asset_urls;
    Ok(m)
}

pub async fn fetch_trust_manifest(cfg: &NodeConfig) -> Result<TrustManifest, String> {
    let _ = cfg;
    fetch_trust_manifest_with(&trust_source()).await
}

// ---------------------------------------------------------------------------
// 主程序自升级
// ---------------------------------------------------------------------------

fn core_asset_name(platform: &str) -> String {
    let ext = if platform.contains("windows") { ".exe" } else { "" };
    format!("stardust-{platform}{ext}")
}

/// 校验下载到的二进制与发布清单一致（大小 + SHA-256 + BLAKE3）。
pub fn verify_bytes_against(bytes: &[u8], f: &TrustFile) -> Result<(), String> {
    if f.size > 0 && bytes.len() as u64 != f.size {
        return Err(format!("大小不符（期望 {}，实际 {}）", f.size, bytes.len()));
    }
    let sha = sha256_hex(bytes);
    if !sha.eq_ignore_ascii_case(&f.sha256) {
        return Err(format!("SHA-256 不匹配（期望 {}，实际 {}）", f.sha256, sha));
    }
    let b3 = blake3::hash(bytes).to_hex().to_string();
    if !b3.eq_ignore_ascii_case(&f.blake3) {
        return Err(format!("BLAKE3 不匹配（期望 {}，实际 {}）", f.blake3, b3));
    }
    Ok(())
}

/// 检查主程序是否有新版本；结果写入质量缓存并通过 gossip 广播 `release`。
pub async fn check_core_update(shared: &std::sync::Arc<Shared>, hub: Option<&std::sync::Arc<GossipHub>>) -> Value {
    let local = shared.version.clone();
    if !enabled() {
        return json!({"checked": false, "available": false, "current": local, "reason": "disabled"});
    }
    let plat = crate::plugin_update::platform();
    let manifest = match fetch_trust_manifest(&NodeConfig::load(&shared.paths.config())).await {
        Ok(m) => m,
        Err(e) => {
            crate::log_line("warn", &format!("检查主程序更新失败（无法获取 GitHub 发布校验信息）: {e}"));
            return json!({"checked": false, "available": false, "current": local, "error": e});
        }
    };
    let Some(entry) = manifest.core_entry(&plat) else {
        return json!({"checked": true, "available": false, "current": local, "latest": manifest.version, "tag": manifest.tag, "source": manifest.source, "error": format!("发布清单中没有当前平台 {plat} 的主程序产物")});
    };
    let available = crate::plugin_update::cmp_version(&entry.version, &local) == std::cmp::Ordering::Greater;
    let rel = ReleaseInfo {
        kind: "core".into(),
        name: "stardust".into(),
        platform: plat,
        version: entry.version.clone(),
        tag: manifest.tag.clone(),
        sha256: Some(entry.sha256.clone()),
        blake3: Some(entry.blake3.clone()),
        url: manifest.download_url(entry),
        ts_ms: crate::util::now_ms(),
    };
    {
        let mut st = shared.quality.lock().unwrap();
        let replace = st.latest_release.as_ref().map(|cur| crate::plugin_update::cmp_version(&rel.version, &cur.version) != std::cmp::Ordering::Less).unwrap_or(true);
        if replace {
            st.latest_release = Some(rel.clone());
        }
    }
    crate::quality::save(shared);
    if let Some(hub) = hub {
        let topic = crate::quality::discovery_topic();
        let _ = hub.send(&topic, &json!({"t": "release", "r": rel})).await;
    }
    json!({
        "checked": true,
        "available": available,
        "current": local,
        "latest": entry.version,
        "tag": manifest.tag,
        "source": manifest.source,
        "blake3": entry.blake3,
        "sha256": entry.sha256,
        "url": manifest.download_url(entry),
    })
}

/// 原子替换可执行文件：写临时文件 → 备份旧文件为 `.old` → 新文件改名就位。返回备份路径。
pub fn replace_executable(exe: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = exe.parent().ok_or("可执行文件没有父目录")?;
    let name = exe.file_name().and_then(|s| s.to_str()).ok_or("可执行文件名非法")?;
    let tmp = dir.join(format!(".{name}.new-{}", crate::util::random_hex(4)));
    let backup = dir.join(format!("{name}.old"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入新版本失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    let _ = std::fs::remove_file(&backup);
    // Unix 允许重命名正在运行的可执行文件；Windows 同样允许重命名运行中的 exe
    if let Err(e) = std::fs::rename(exe, &backup) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("备份旧版本失败: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, exe) {
        // 回滚
        let _ = std::fs::rename(&backup, exe);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换可执行文件失败: {e}"));
    }
    Ok(backup)
}

/// 下载并应用主程序更新。返回报告；调用方（runtime）负责在回复后重启守护进程。
pub async fn apply_core_update(shared: &std::sync::Arc<Shared>) -> Result<Value, String> {
    if !enabled() {
        return Err("更新检查已关闭（STARDUST_UPDATE_CHECK=0）".into());
    }
    let local = shared.version.clone();
    let plat = crate::plugin_update::platform();
    let manifest = fetch_trust_manifest(&NodeConfig::load(&shared.paths.config())).await.map_err(|e| format!("无法从 GitHub 发布版本获取校验信息，已拒绝未验证更新: {e}"))?;
    let entry = manifest.core_entry(&plat).ok_or_else(|| format!("发布清单中没有当前平台 {plat} 的主程序产物"))?.clone();
    if crate::plugin_update::cmp_version(&entry.version, &local) != std::cmp::Ordering::Greater {
        return Ok(json!({"updated": false, "reason": "already_latest", "current": local, "latest": entry.version, "source": manifest.source}));
    }
    let url = manifest.download_url(&entry).ok_or("发布清单中没有该主程序产物的下载地址")?;
    let client = crate::plugin_update::build_client(DOWNLOAD_TIMEOUT, Duration::from_secs(6))?;
    let bytes = get_bytes(&client, &url, MAX_BINARY_BYTES as usize).await.map_err(|e| format!("下载主程序新版本失败: {e}"))?;
    verify_bytes_against(&bytes, &entry)?;
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件: {e}"))?;
    let backup = replace_executable(&exe, &bytes)?;
    crate::log_line("info", &format!("主程序已从 {} 更新到 {}（{}，校验通过）", local, entry.version, manifest.source));
    Ok(json!({
        "updated": true,
        "current": local,
        "version": entry.version,
        "tag": manifest.tag,
        "source": manifest.source,
        "blake3": entry.blake3,
        "sha256": entry.sha256,
        "backup": backup.to_string_lossy(),
        "restarting": true,
    }))
}

/// 离线（守护进程未运行）时直接对当前可执行文件执行主程序升级。
pub async fn apply_core_update_offline() -> Result<Value, String> {
    if !enabled() {
        return Err("更新检查已关闭（STARDUST_UPDATE_CHECK=0）".into());
    }
    let local = env!("CARGO_PKG_VERSION").to_string();
    let plat = crate::plugin_update::platform();
    let manifest = fetch_trust_manifest_with(&trust_source()).await.map_err(|e| format!("无法从 GitHub 发布版本获取校验信息，已拒绝未验证更新: {e}"))?;
    let entry = manifest.core_entry(&plat).ok_or_else(|| format!("发布清单中没有当前平台 {plat} 的主程序产物"))?.clone();
    if crate::plugin_update::cmp_version(&entry.version, &local) != std::cmp::Ordering::Greater {
        return Ok(json!({"updated": false, "reason": "already_latest", "current": local, "latest": entry.version, "source": manifest.source}));
    }
    let url = manifest.download_url(&entry).ok_or("发布清单中没有该主程序产物的下载地址")?;
    let client = crate::plugin_update::build_client(DOWNLOAD_TIMEOUT, Duration::from_secs(6))?;
    let bytes = get_bytes(&client, &url, MAX_BINARY_BYTES as usize).await.map_err(|e| format!("下载主程序新版本失败: {e}"))?;
    verify_bytes_against(&bytes, &entry)?;
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件: {e}"))?;
    let backup = replace_executable(&exe, &bytes)?;
    Ok(json!({
        "updated": true,
        "current": local,
        "version": entry.version,
        "tag": manifest.tag,
        "source": manifest.source,
        "blake3": entry.blake3,
        "sha256": entry.sha256,
        "backup": backup.to_string_lossy(),
        "note": "守护进程未运行；下次启动即为新版本（若正在运行的管理端/控制台仍指向旧进程，请重启它）",
    }))
}

/// 等待旧守护进程退出（新进程以 `daemon --takeover <pid>` 启动时调用）。
pub fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::Signer;
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn good_manifest(version: &str, payload: &[u8]) -> String {
        json!({
            "schema": 1,
            "version": version,
            "files": [{
                "kind": "core",
                "name": "stardust",
                "platform": crate::plugin_update::platform(),
                "file": core_asset_name(&crate::plugin_update::platform()),
                "size": payload.len(),
                "sha256": sha256_hex(payload),
                "blake3": blake3::hash(payload).to_hex().to_string()
            }]
        })
        .to_string()
    }

    /// 固定公钥必须是空串（未配置）或 64 位小写 hex（32 字节 Ed25519 公钥）。
    #[test]
    fn pinned_pubkey_format() {
        let pk = RELEASE_PUBKEY_HEX;
        assert!(pk.is_empty() || (pk.len() == 64 && pk.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())),
            "RELEASE_PUBKEY_HEX 必须是 64 位小写 hex，实际: {pk:?}");
        if !pk.is_empty() {
            assert!(!trust_source().pubkey_hex.is_empty());
        }
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn manifest_rejects_bad_entries() {
        let p = b"x";
        let ok = parse_manifest(good_manifest("1.2.3", p).as_bytes()).unwrap();
        assert_eq!(ok.version, "1.2.3");
        assert_eq!(ok.files.len(), 1);
        let bad = good_manifest("1.2.3", p).replace("stardust-", "../evil-");
        assert!(parse_manifest(bad.as_bytes()).is_err());
        let bad = good_manifest("1.2.3", p).replace(&sha256_hex(p), "zz");
        assert!(parse_manifest(bad.as_bytes()).is_err());
        let bad = good_manifest("1.2.3", p).replace("\"schema\":1", "\"schema\":2");
        assert!(parse_manifest(bad.as_bytes()).is_err());
        let mut v: Value = serde_json::from_str(&good_manifest("1.2.3", p)).unwrap();
        v["files"][0]["url"] = json!("http://evil.example/x");
        assert!(parse_manifest(v.to_string().as_bytes()).is_err());
    }

    #[test]
    fn verify_bytes_detects_tamper() {
        let payload = b"stardust-core-binary-v9.9.9";
        let m = parse_manifest(good_manifest("9.9.9", payload).as_bytes()).unwrap();
        let f = m.core_entry(&crate::plugin_update::platform()).unwrap();
        assert!(verify_bytes_against(payload, f).is_ok());
        assert!(verify_bytes_against(b"stardust-core-binary-v9.9.8", f).is_err());
    }

    #[test]
    fn signature_roundtrip_and_forgery_rejected() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let pk_hex = crate::identity::hex_encode(sk.verifying_key().as_bytes());
        let data = b"{\"schema\":1}";
        let sig_hex = crate::identity::hex_encode(&sk.sign(data).to_bytes());
        assert!(verify_signature(&pk_hex, data, &sig_hex));
        assert!(!verify_signature(&pk_hex, b"{\"schema\":2}", &sig_hex));
        let other = ed25519_dalek::SigningKey::from_bytes(&[8u8; 32]);
        let other_pk = crate::identity::hex_encode(other.verifying_key().as_bytes());
        assert!(!verify_signature(&other_pk, data, &sig_hex));
        assert!(!verify_signature("zz", data, &sig_hex));
    }

    /// 启动一个极简 HTTP 服务，按路径返回预设内容（模拟 GitHub Releases API + 资产下载）。
    async fn serve_with_api(routes: HashMap<String, Vec<u8>>, requests: usize) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            for _ in 0..requests {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
                match routes.get(&path) {
                    Some(body) => {
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n\r\n", body.len());
                        let _ = s.write_all(head.as_bytes()).await;
                        let _ = s.write_all(body).await;
                    }
                    None => {
                        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                }
                let _ = s.shutdown().await;
            }
        });
        (port, h)
    }

    fn api_json(port: u16) -> String {
        json!({
            "tag_name": "v9.9.9",
            "assets": [
                {"name": "checksums.json", "browser_download_url": format!("http://127.0.0.1:{port}/dl/checksums.json")},
                {"name": "checksums.json.sig", "browser_download_url": format!("http://127.0.0.1:{port}/dl/checksums.json.sig")},
                {"name": core_asset_name(&crate::plugin_update::platform()), "browser_download_url": format!("http://127.0.0.1:{port}/dl/stardust-bin")}
            ]
        })
        .to_string()
    }

    fn routes(port: u16, manifest: &[u8], sig: Option<&[u8]>, bin: &[u8]) -> HashMap<String, Vec<u8>> {
        let mut r: HashMap<String, Vec<u8>> = HashMap::new();
        r.insert("/api/latest".into(), api_json(port).into_bytes());
        r.insert("/dl/checksums.json".into(), manifest.to_vec());
        if let Some(s) = sig {
            r.insert("/dl/checksums.json.sig".into(), s.to_vec());
        }
        r.insert("/dl/stardust-bin".into(), bin.to_vec());
        r
    }

    #[tokio::test]
    async fn trust_manifest_from_github_api_with_and_without_signature() {
        let bin = b"stardust-new-binary-v9.9.9".to_vec();
        let manifest = good_manifest("9.9.9", &bin).into_bytes();
        let sk = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let pk_hex = crate::identity::hex_encode(sk.verifying_key().as_bytes());
        let sig_hex = crate::identity::hex_encode(&sk.sign(&manifest).to_bytes());
        let wrong_sig = crate::identity::hex_encode(&ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).sign(&manifest).to_bytes());

        // 先占一个端口号，再按该端口构造 API JSON 里的资产地址
        async fn start(manifest: Vec<u8>, sig: Option<Vec<u8>>, bin: Vec<u8>, requests: usize) -> (u16, tokio::task::JoinHandle<()>) {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            drop(l);
            serve_with_api(routes(port, &manifest, sig.as_deref(), &bin), requests).await
        }
        // 上面 serve_with_api 自己 bind 的端口与 port 可能不同 —— 改为直接让 serve_with_api 接受闭包不可行，
        // 因此这里先 bind 再交给子任务（见 start_on）。
        async fn start_on(l: tokio::net::TcpListener, manifest: Vec<u8>, sig: Option<Vec<u8>>, bin: Vec<u8>, requests: usize) -> tokio::task::JoinHandle<()> {
            let port = l.local_addr().unwrap().port();
            let routes = routes(port, &manifest, sig.as_deref(), &bin);
            tokio::spawn(async move {
                for _ in 0..requests {
                    let Ok((mut s, _)) = l.accept().await else { break };
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
                    match routes.get(&path) {
                        Some(body) => {
                            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(head.as_bytes()).await;
                            let _ = s.write_all(body).await;
                        }
                        None => {
                            let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                    }
                    let _ = s.shutdown().await;
                }
            })
        }
        let _ = start;

        // 1) 无公钥：GitHub API + checksums.json，校验清单可用于验证二进制
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = start_on(l, manifest.clone(), None, bin.clone(), 2).await;
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: String::new() };
        let m = fetch_trust_manifest_with(&src).await.unwrap();
        assert_eq!(m.version, "9.9.9");
        assert_eq!(m.tag, "v9.9.9");
        assert_eq!(m.source, "github-release:v9.9.9");
        let entry = m.core_entry(&crate::plugin_update::platform()).unwrap();
        assert!(m.download_url(entry).unwrap().ends_with("/dl/stardust-bin"));
        assert!(verify_bytes_against(&bin, entry).is_ok());
        assert!(verify_bytes_against(b"tampered", entry).is_err());
        h.await.unwrap();

        // 2) 配置公钥且签名正确 → 通过
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = start_on(l, manifest.clone(), Some(sig_hex.clone().into_bytes()), bin.clone(), 3).await;
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: pk_hex.clone() };
        assert!(fetch_trust_manifest_with(&src).await.is_ok());
        h.await.unwrap();

        // 3) 配置公钥但签名伪造 → 拒绝
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = start_on(l, manifest.clone(), Some(wrong_sig.into_bytes()), bin.clone(), 3).await;
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: pk_hex.clone() };
        let e = fetch_trust_manifest_with(&src).await.unwrap_err();
        assert!(e.contains("签名"), "err={e}");
        h.await.unwrap();

        // 4) 配置公钥但 Release 缺少签名 → 拒绝
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = start_on(l, manifest.clone(), None, bin.clone(), 2).await;
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: pk_hex.clone() };
        assert!(fetch_trust_manifest_with(&src).await.is_err());
        h.await.unwrap();

        // 5) GitHub Release 缺少 checksums.json → 拒绝
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let Ok((mut s, _)) = l.accept().await else { return };
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).await;
            let body = json!({"tag_name":"v9.9.9","assets":[{"name":"stardust-x","browser_download_url":"https://example.invalid/x"}]}).to_string();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(body.as_bytes()).await;
            let _ = s.shutdown().await;
        });
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: String::new() };
        let e = fetch_trust_manifest_with(&src).await.unwrap_err();
        assert!(e.contains("checksums.json"), "err={e}");
        h.await.unwrap();
    }

    #[tokio::test]
    async fn github_api_tag_version_mismatch_rejected() {
        let bin = b"bin-v1".to_vec();
        let manifest = good_manifest("1.0.0", &bin).into_bytes(); // 清单版本 1.0.0，但 API tag 是 v9.9.9
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = api_json(port);
        let h = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = s.read(&mut buf).await;
                let n = String::from_utf8_lossy(&buf).to_string();
                let path = n.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
                let body = if path == "/api/latest" { api.clone().into_bytes() } else { manifest.clone() };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&body).await;
                let _ = s.shutdown().await;
            }
        });
        let src = TrustSource { trust_url: None, github_api: format!("http://127.0.0.1:{port}/api/latest"), pubkey_hex: String::new() };
        let e = fetch_trust_manifest_with(&src).await.unwrap_err();
        assert!(e.contains("不一致"), "err={e}");
        h.await.unwrap();
    }

    #[test]
    fn replace_executable_swaps_and_keeps_backup() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("stardust-test-bin");
        std::fs::write(&exe, b"old-binary").unwrap();
        let backup = replace_executable(&exe, b"new-binary").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o111, 0o111);
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".new-")).collect();
        assert!(leftovers.is_empty());
    }
}
