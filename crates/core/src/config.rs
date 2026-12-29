//! 路径与基础配置。

use std::path::{Path, PathBuf};

/// 数据目录布局，全部位于 `--data-dir`（默认 `~/.stardust`，可用 `STARDUST_HOME` 覆盖）。
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Paths { root: root.into() }
    }

    pub fn default_root() -> PathBuf {
        if let Ok(p) = std::env::var("STARDUST_HOME") {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".stardust")
    }

    pub fn identity_key(&self) -> PathBuf {
        self.root.join("identity.key")
    }
    pub fn profile(&self) -> PathBuf {
        self.root.join("profile.json")
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config.json")
    }
    pub fn policy(&self) -> PathBuf {
        self.root.join("policy.json")
    }
    pub fn trust(&self) -> PathBuf {
        self.root.join("trust.json")
    }
    pub fn quality_file(&self) -> PathBuf {
        self.root.join("quality.json")
    }
    /// 控制台多用户令牌（局域网多用户共用 1 个实例时使用，见 `stardust web-user`）。
    pub fn web_users(&self) -> PathBuf {
        self.root.join("web_users.json")
    }
    pub fn plugins_dir(&self) -> PathBuf {
        self.root.join("plugins")
    }
    pub fn plugin_manifest(&self) -> PathBuf {
        self.plugins_dir().join("manifest.json")
    }
    pub fn kv_dir(&self) -> PathBuf {
        self.root.join("kv")
    }
    pub fn plugin_data_dir(&self, plugin: &str) -> PathBuf {
        self.root.join("data").join(plugin)
    }
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }
    pub fn downloads_dir(&self) -> PathBuf {
        self.root.join("downloads")
    }
    pub fn trash_dir(&self) -> PathBuf {
        self.root.join("trash")
    }
    pub fn daemon_log(&self) -> PathBuf {
        self.root.join("daemon.log")
    }
    pub fn daemon_pid(&self) -> PathBuf {
        self.root.join("daemon.pid")
    }
    #[cfg(unix)]
    pub fn ipc_socket(&self) -> PathBuf {
        self.root.join("ipc.sock")
    }
    #[cfg(windows)]
    pub fn ipc_socket(&self) -> PathBuf {
        self.root.join("ipc.port")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        for d in [
            self.plugins_dir(),
            self.kv_dir(),
            self.blobs_dir(),
            self.downloads_dir(),
            self.trash_dir(),
        ] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }
}

/// 节点级配置（`config.json`）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NodeConfig {
    /// 配置结构版本；用于一次性迁移旧版本自动写入的 `enabled_plugins`。
    #[serde(default)]
    pub config_version: u32,
    /// 启动时自动加载的插件（守护进程）。默认空：只加载主程序，子模块全部按需加载。
    #[serde(default = "default_plugins")]
    pub enabled_plugins: Vec<String>,
    /// 是否使用公共 relay / DNS 发现（iroh presets::N0）。`false` 时仅本机/局域网直连（presets::Minimal）。
    #[serde(default = "default_true")]
    pub use_relay: bool,
    /// 已知引导节点（node id 或 node ticket），用于在无发现服务时加入网络。
    #[serde(default)]
    pub bootstrap_peers: Vec<String>,
    /// 自定义 relay 列表（逗号分隔的 https:// 地址）；留空且 use_relay=true 时使用 iroh 公共 N0 relay。
    #[serde(default)]
    pub relay_url: String,
    /// 发往对端的 ALPN 应用协议标识。
    #[serde(default = "default_alpn")]
    pub alpn_prefix: String,
    /// 守护进程 IPC 端口（仅 Windows 使用 TCP 回环）。
    #[serde(default)]
    pub ipc_port: u16,
    /// 点击「加载」子程序时是否并发检查并安装最新版本（默认开启；启动时不检查）。
    #[serde(default = "default_true")]
    pub plugin_update_on_load: bool,
    /// 子程序描述符来源模板（含 `{name}`、`{platform}` 占位符）；留空 = 默认 sdn.51pwn.com + GitHub Releases。
    #[serde(default)]
    pub plugin_update_sources: Vec<String>,
    /// 关闭匿名模式时显示的昵称等（聊天展示用，profile 由 social 插件维护）。
    #[serde(default)]
    pub extra: serde_json::Value,
    /// 优质节点 / 路由 / 目录推送 / 版本信息相关配置。
    #[serde(default)]
    pub quality: QualityConfig,
    /// 局域网自动发现（UDP 组播信标，签名票据）；默认开启。关闭后不发送、不监听组播。
    #[serde(default = "default_true")]
    pub lan_discovery: bool,
    /// 局域网发现组播地址（IPv4，端口固定包含在地址中）。
    #[serde(default = "default_lan_group")]
    pub lan_multicast: String,
    /// 局域网信标广播间隔（秒）。
    #[serde(default = "default_lan_interval")]
    pub lan_interval_s: u64,
    /// 站点种子 / 信标节点模式：常在线、承担站点内发现与桥接（`stardust beacon` 会置为 true）。
    #[serde(default)]
    pub site_seed: bool,
    /// 通过 `stardust beacon` 启动时的额外提示（不参与传输）。
    #[serde(default)]
    pub site_seed_note: String,
    /// 可扩展传输选路配置。
    #[serde(default)]
    pub transport: TransportConfig,
}

/// 传输选路策略：并发直连/relay 取最先成功；慢/失败路径自动降权。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TransportConfig {
    /// 同时竞速直连与 relay（默认开）。
    #[serde(default = "default_true")]
    pub race_direct_relay: bool,
    /// 路径竞速窗口（毫秒）；窗口内均失败则退回完整地址长超时尝试。
    #[serde(default = "default_race_timeout_ms")]
    pub race_timeout_ms: u64,
    /// 判定路径“慢”的阈值（毫秒，供诊断/后续调度参考）。
    #[serde(default = "default_slow_ms")]
    pub slow_threshold_ms: u64,
    /// 周期探测目标（tcp:// tls:// ws:// wss:// icmp://），用于判断网络可用协议与端口。
    #[serde(default)]
    pub probe_targets: Vec<String>,
    /// TCP carrier 监听地址（tunnel 在 QUIC 不可用时的自动回退通道）；设为 null 可关闭。
    #[serde(default = "default_carrier_listen")]
    pub carrier_tcp_listen: Option<String>,
    /// WSS carrier 监听地址（自签 TLS + 证书指纹固定）；null 关闭。
    #[serde(default = "default_carrier_wss_listen")]
    pub carrier_wss_listen: Option<String>,
    /// UDP carrier（KCP + NAT 打洞）监听地址；null 关闭。
    #[serde(default = "default_carrier_udp_listen")]
    pub carrier_udp_listen: Option<String>,
    /// STUN 服务器（用于发现本机 UDP 公网映射地址）；null 只用本地地址。
    #[serde(default = "default_stun_server")]
    pub stun_server: Option<String>,
}
fn default_carrier_wss_listen() -> Option<String> { Some("0.0.0.0:46501".to_string()) }
fn default_carrier_udp_listen() -> Option<String> { Some("0.0.0.0:0".to_string()) }
fn default_stun_server() -> Option<String> { Some("stun.l.google.com:19302".to_string()) }
fn default_carrier_listen() -> Option<String> { Some("0.0.0.0:46500".to_string()) }
fn default_race_timeout_ms() -> u64 { 2500 }
fn default_slow_ms() -> u64 { 800 }
impl Default for TransportConfig {
    fn default() -> Self { Self { race_direct_relay: true, race_timeout_ms: default_race_timeout_ms(), slow_threshold_ms: default_slow_ms(), probe_targets: Vec::new(), carrier_tcp_listen: default_carrier_listen(), carrier_wss_listen: default_carrier_wss_listen(), carrier_udp_listen: default_carrier_udp_listen(), stun_server: default_stun_server() } }
}

/// 优质节点（Quality Node）与路由相关配置。
///
/// 优质节点条件：网速快（本地测得的 RTT / 下载吞吐）+ 长时间在线 + 存储空间充足 + 信任分良好。
/// 优质节点承担：节点目录缓存与向新上线节点推送、主程序版本信息推送、公开频道缓存推送、P2P 子程序分发优先路由。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QualityConfig {
    /// 是否启用优质节点评分与目录/版本/频道缓存推送。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 成为优质节点的最低综合分（0~1000）。
    #[serde(default = "default_quality_min_score")]
    pub min_score: u32,
    /// 强制把本节点标记为优质节点（局域网/演示/测试用）。
    #[serde(default)]
    pub force_quality: bool,
    /// 成为优质节点的最低信任分（策略库奖惩账本，默认 0：负信任分节点不能成为优质节点）。
    #[serde(default)]
    pub min_trust: i32,
    /// 成为优质节点所需的最短在线资历（秒，默认 3600 = 1 小时；新节点不能立刻充当优质节点）。
    #[serde(default = "default_min_uptime")]
    pub min_uptime_s: u64,
    /// 质量公告与节点目录广播间隔（秒）。
    #[serde(default = "default_quality_interval")]
    pub announce_interval_s: u64,
    /// 新节点目录推送里最多携带的活跃节点数。
    #[serde(default = "default_directory_entries")]
    pub max_directory_entries: usize,
    /// 主动检查主程序新版本（GitHub 发布）间隔（秒），0 表示不主动检查（只响应对等节点推送）。
    #[serde(default = "default_release_interval")]
    pub release_check_interval_s: u64,
}

fn default_quality_min_score() -> u32 {
    600
}
fn default_min_uptime() -> u64 {
    3600
}
fn default_quality_interval() -> u64 {
    10
}
fn default_directory_entries() -> usize {
    32
}
fn default_release_interval() -> u64 {
    6 * 3600
}

impl Default for QualityConfig {
    fn default() -> Self {
        QualityConfig {
            enabled: true,
            min_score: default_quality_min_score(),
            force_quality: false,
            min_trust: 0,
            min_uptime_s: default_min_uptime(),
            announce_interval_s: default_quality_interval(),
            max_directory_entries: default_directory_entries(),
            release_check_interval_s: default_release_interval(),
        }
    }
}

/// 默认不加载任何子模块：所有子模块都按需加载（用户在控制台点击「加载」或执行
/// `stardust plugin load <name>` 时才从 sdn / GitHub / P2P 获取并经 GitHub 校验清单验真）。
fn default_plugins() -> Vec<String> {
    Vec::new()
}
/// 当前配置结构版本。
/// v1：清空旧版本默认写入的 `enabled_plugins`，确保升级后首次启动只加载主程序。
pub const CONFIG_VERSION: u32 = 1;
fn default_true() -> bool {
    true
}
fn default_lan_group() -> String {
    "239.255.42.99:47420".into()
}
fn default_lan_interval() -> u64 {
    5
}
fn default_alpn() -> String {
    "/stardust/1".into()
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            config_version: CONFIG_VERSION,
            enabled_plugins: default_plugins(),
            use_relay: true,
            bootstrap_peers: Vec::new(),
            relay_url: String::new(),
            alpn_prefix: default_alpn(),
            ipc_port: 0,
            plugin_update_on_load: true,
            plugin_update_sources: Vec::new(),
            extra: serde_json::Value::Null,
            quality: QualityConfig::default(),
            lan_discovery: true,
            lan_multicast: default_lan_group(),
            lan_interval_s: default_lan_interval(),
            site_seed: false,
            site_seed_note: String::new(),
            transport: TransportConfig::default(),
        }
    }
}

impl NodeConfig {
    pub fn load(path: &Path) -> Self {
        let mut cfg: NodeConfig = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if cfg.config_version < CONFIG_VERSION {
            // 旧版本默认把 social/tunnel/sync/dedup 写入 enabled_plugins，导致“默认加载了 4 个子模块”。
            // 一次性迁移：清空自动加载列表并落盘；之后用户主动加载的子模块仍会正常持久化。
            let had = !cfg.enabled_plugins.is_empty();
            cfg.enabled_plugins.clear();
            cfg.config_version = CONFIG_VERSION;
            if had || path.exists() {
                let _ = cfg.save(path);
            }
        }
        cfg
    }
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self).unwrap_or_default())
    }
}

/// 读取 JSON 文件，不存在或损坏时返回默认值。
/// 文件存在但不是合法 JSON 时，将其备份为 `<name>.corrupt-<ms>` 再返回默认值，避免静默丢失现场并允许后续恢复/诊断。
pub fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(path) else {
        return T::default();
    };
    match serde_json::from_str::<T>(&text) {
        Ok(v) => v,
        Err(e) => {
            let backup = path.with_extension(format!(
                "{}.corrupt-{}",
                path.extension().and_then(|s| s.to_str()).unwrap_or("json"),
                crate::util::now_ms()
            ));
            let _ = std::fs::rename(path, &backup);
            eprintln!(
                "[config] 状态文件损坏，已备份到 {} 并使用默认值: {e}",
                backup.display()
            );
            T::default()
        }
    }
}

/// 原子写入 JSON 文件（先写临时文件再重命名）。
pub fn save_json<T: serde::Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(value).unwrap_or_default())?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stardust-cfg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.json")
    }

    #[test]
    fn corrupt_json_is_backed_up_and_defaulted() {
        let dir = std::env::temp_dir().join(format!("stardust-cfg-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("state.json");
        std::fs::write(&p, b"{ this is not json").unwrap();
        let v: serde_json::Value = load_json(&p);
        assert!(v.is_null() || v.is_object());
        assert!(!p.exists(), "corrupt file should be moved aside");
        let backups: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-")).collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), "{ this is not json");
        // 不存在时静默返回默认值
        let missing = dir.join("missing.json");
        let v2: serde_json::Value = load_json(&missing);
        assert!(v2.is_null() || v2.is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_has_no_plugins() {
        let cfg = NodeConfig::default();
        assert!(cfg.enabled_plugins.is_empty());
        assert_eq!(cfg.config_version, CONFIG_VERSION);
    }

    #[test]
    fn legacy_config_migrates_to_core_only() {
        let p = tmp("legacy");
        std::fs::write(&p, r#"{"enabled_plugins":["social","tunnel","sync","dedup"],"use_relay":false}"#).unwrap();
        let cfg = NodeConfig::load(&p);
        assert!(cfg.enabled_plugins.is_empty(), "legacy auto-loaded plugins must be cleared");
        assert_eq!(cfg.config_version, CONFIG_VERSION);
        // 迁移结果已落盘：再次读取不会恢复旧列表
        let again = NodeConfig::load(&p);
        assert!(again.enabled_plugins.is_empty());
        assert!(std::fs::read_to_string(&p).unwrap().contains(&format!("\"config_version\": {CONFIG_VERSION}")));
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn explicit_plugins_survive_after_migration() {
        let p = tmp("explicit");
        std::fs::write(&p, format!(r#"{{"config_version":{CONFIG_VERSION},"enabled_plugins":["social"]}}"#)).unwrap();
        let cfg = NodeConfig::load(&p);
        assert_eq!(cfg.enabled_plugins, vec!["social".to_string()]);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}
