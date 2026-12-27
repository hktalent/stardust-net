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
    /// 启动时自动加载的插件（守护进程）。
    #[serde(default = "default_plugins")]
    pub enabled_plugins: Vec<String>,
    /// 是否使用公共 relay / DNS 发现（iroh presets::N0）。`false` 时仅本机/局域网直连（presets::Minimal）。
    #[serde(default = "default_true")]
    pub use_relay: bool,
    /// 已知引导节点（node id 或 node ticket），用于在无发现服务时加入网络。
    #[serde(default)]
    pub bootstrap_peers: Vec<String>,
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
}

fn default_plugins() -> Vec<String> {
    vec!["social".into(), "tunnel".into(), "sync".into(), "dedup".into()]
}
fn default_true() -> bool {
    true
}
fn default_alpn() -> String {
    "/stardust/1".into()
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            enabled_plugins: default_plugins(),
            use_relay: true,
            bootstrap_peers: Vec::new(),
            alpn_prefix: default_alpn(),
            ipc_port: 0,
            plugin_update_on_load: true,
            plugin_update_sources: Vec::new(),
            extra: serde_json::Value::Null,
        }
    }
}

impl NodeConfig {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self).unwrap_or_default())
    }
}

/// 读取 JSON 文件，不存在或损坏时返回默认值。
pub fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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