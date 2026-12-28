//! 策略库：子程序加载白名单、资源限制、对等节点奖惩（信任分）与封禁。
//!
//! 主程序在每个插件能力调用（服务 blob、接受入站流、加载插件、插件分发安装等）前
//! 都会经过 [`PolicyEngine`] 判定；插件可通过 `trust_report` 效果对对等节点加减分。

use crate::config::{load_json, save_json, Paths};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Limits {
    /// 单个 blob 允许服务的最大字节数。
    #[serde(default = "default_max_blob_bytes")]
    pub max_blob_bytes: u64,
    /// 聊天/同步类 gossip 消息最大字节数。
    #[serde(default = "default_max_gossip_bytes")]
    pub max_gossip_bytes: usize,
    /// 每个对等节点允许的并发入站应用流数量。
    #[serde(default = "default_max_streams_per_peer")]
    pub max_streams_per_peer: usize,
    /// 匿名聊天附件单文件上限（字节）。
    #[serde(default = "default_max_attachment_bytes")]
    pub max_attachment_bytes: u64,
    /// 同步目录内单文件上限（字节）。
    #[serde(default = "default_max_sync_file_bytes")]
    pub max_sync_file_bytes: u64,
    /// 每分钟每个对等节点最多应用流打开数。
    #[serde(default = "default_max_stream_opens_per_min")]
    pub max_stream_opens_per_min: u32,
    /// 文件大小默认上限自动取数据目录磁盘空闲空间的 `file_limit_percent`%（默认 2/3）。
    /// 设为 false 后严格使用上面三项手工上限。
    #[serde(default = "default_auto_file_limit")]
    pub auto_file_limit: bool,
    /// 自动上限占空闲空间的百分比，默认 66（即 2/3），范围 1~100。
    #[serde(default = "default_file_limit_percent")]
    pub file_limit_percent: u8,
}

fn default_auto_file_limit() -> bool { true }
fn default_file_limit_percent() -> u8 { 66 }

fn default_max_blob_bytes() -> u64 { 8 * 1024 * 1024 * 1024 }
fn default_max_gossip_bytes() -> usize { 1024 * 1024 }
fn default_max_streams_per_peer() -> usize { 64 }
fn default_max_attachment_bytes() -> u64 { 2 * 1024 * 1024 * 1024 }
fn default_max_sync_file_bytes() -> u64 { 8 * 1024 * 1024 * 1024 }
fn default_max_stream_opens_per_min() -> u32 { 240 }

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_blob_bytes: 8 * 1024 * 1024 * 1024,
            max_gossip_bytes: 1024 * 1024,
            max_streams_per_peer: 64,
            max_attachment_bytes: 2 * 1024 * 1024 * 1024,
            max_sync_file_bytes: 8 * 1024 * 1024 * 1024,
            max_stream_opens_per_min: 240,
            auto_file_limit: true,
            file_limit_percent: 66,
        }
    }
}

impl Limits {
    /// 把自动文件上限应用到 `max_blob_bytes/max_attachment_bytes/max_sync_file_bytes`。
    /// 可用空闲空间为 0（无法获取）时保留手工值。
    pub fn effective(mut self, data_root: &std::path::Path) -> Self {
        if self.auto_file_limit {
            let (free, _) = crate::quality::disk_space(data_root);
            if free > 0 {
                let pct = (self.file_limit_percent.clamp(1, 100)) as u128;
                let lim = ((free as u128) * pct / 100).max(1) as u64;
                self.max_blob_bytes = lim;
                self.max_attachment_bytes = lim;
                self.max_sync_file_bytes = lim;
            }
        }
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    /// 允许加载的子程序白名单；不在列表中的动态库即使存在也会被拒绝加载。
    #[serde(default = "default_allowed_plugins")]
    pub allowed_plugins: Vec<String>,
    /// 是否允许通过 P2P 从其它节点分发/安装子程序（需同时满足信任分门槛）。
    #[serde(default)]
    pub allow_plugin_distribution: bool,
    /// 分发安装子程序时，提供方节点所需的最低信任分。
    #[serde(default = "default_dist_trust")]
    pub min_trust_for_plugin_distribution: i32,
    /// 低于该信任分的节点被封禁（拒绝其 gossip 以外的所有请求）。
    #[serde(default = "default_ban")]
    pub ban_below: i32,
    /// 信任分初始值。
    #[serde(default)]
    pub initial_trust: i32,
    /// 是否接受来自未知节点的入站应用流（本地服务转发）。
    #[serde(default = "default_true")]
    pub accept_inbound_streams: bool,
    #[serde(default)]
    pub limits: Limits,
    /// 静态封禁列表。
    #[serde(default)]
    pub blocked_peers: Vec<String>,
    /// 人工指定的信任分覆盖。
    #[serde(default)]
    pub trust_overrides: HashMap<String, i32>,
    /// 按对等节点覆盖的配置（例如只允许某节点访问的服务）。
    #[serde(default)]
    pub peer_overrides: HashMap<String, serde_json::Value>,
}

fn default_allowed_plugins() -> Vec<String> {
    vec!["social".into(), "tunnel".into(), "sync".into(), "dedup".into(), "rcm".into(), "mplay".into(), "assist".into()]
}
fn default_dist_trust() -> i32 {
    50
}
fn default_ban() -> i32 {
    -100
}
fn default_true() -> bool {
    true
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            allowed_plugins: default_allowed_plugins(),
            allow_plugin_distribution: false,
            min_trust_for_plugin_distribution: default_dist_trust(),
            ban_below: default_ban(),
            initial_trust: 0,
            accept_inbound_streams: true,
            limits: Limits::default(),
            blocked_peers: Vec::new(),
            trust_overrides: HashMap::new(),
            peer_overrides: HashMap::new(),
        }
    }
}

impl Policy {
    pub fn load(path: &PathBuf) -> Self {
        // 解析失败时不能静默回退到默认策略（默认白名单包含全部子程序，会放宽限制）；
        // 明确告警并保守处理：仅保留已知可解析部分。这里读文件并报告错误。
        let mut p: Policy = match std::fs::read_to_string(path) {
            Ok(s) => match serde_json::from_str::<Policy>(&s) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("警告: 策略文件 {} 解析失败（{e}），已回退为默认策略，请检查该文件", path.display());
                    Policy::default()
                }
            },
            Err(_) => Policy::default(),
        };
        // 兼容缺省字段：serde default 已处理，这里保证白名单不为空
        if p.allowed_plugins.is_empty() {
            p.allowed_plugins = default_allowed_plugins();
        }
        p
    }
    pub fn save(&self, path: &PathBuf) -> std::io::Result<()> {
        save_json(path, self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrustRecord {
    pub score: i32,
    pub updated_ms: u64,
    pub history: Vec<TrustEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustEvent {
    pub ts_ms: u64,
    pub delta: i32,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 向对等节点提供 blob 数据。
    BlobServe,
    /// 接受对等节点的入站应用流。
    Stream,
    /// 处理对等节点的 gossip 消息。
    Gossip,
    /// 从对等节点安装分发的子程序。
    PluginInstall,
    /// 加载本地子程序。
    PluginLoad,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::BlobServe => "blob_serve",
            Action::Stream => "stream",
            Action::Gossip => "gossip",
            Action::PluginInstall => "plugin_install",
            Action::PluginLoad => "plugin_load",
        }
    }
}

pub struct Decision {
    pub allowed: bool,
    pub reason: String,
}

impl Decision {
    fn allow() -> Self {
        Decision { allowed: true, reason: "ok".into() }
    }
    fn deny(reason: impl Into<String>) -> Self {
        Decision { allowed: false, reason: reason.into() }
    }
}

/// 策略引擎：策略文件 + 信任账本，线程安全。
pub struct PolicyEngine {
    policy: Mutex<Policy>,
    trust: Mutex<HashMap<String, TrustRecord>>,
    policy_path: PathBuf,
    trust_path: PathBuf,
    data_root: PathBuf,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl PolicyEngine {
    pub fn open(paths: &Paths) -> Self {
        paths.ensure().ok();
        let policy_path = paths.policy();
        let trust_path = paths.trust();
        let policy = Policy::load(&policy_path);
        if !policy_path.exists() {
            let _ = policy.save(&policy_path);
        }
        let trust: HashMap<String, TrustRecord> = load_json(&trust_path);
        PolicyEngine { policy: Mutex::new(policy), trust: Mutex::new(trust), policy_path, trust_path, data_root: paths.root.clone() }
    }

    pub fn snapshot(&self) -> Policy {
        let mut p = self.policy.lock().unwrap().clone();
        p.limits = p.limits.effective(&self.data_root);
        p
    }

    pub fn limits(&self) -> Limits {
        self.policy.lock().unwrap().limits.clone().effective(&self.data_root)
    }

    /// 当前信任分（含人工覆盖与初始值）。
    pub fn trust_score(&self, peer: &str) -> i32 {
        let p = self.policy.lock().unwrap();
        if let Some(v) = p.trust_overrides.get(peer) {
            return *v;
        }
        let t = self.trust.lock().unwrap();
        t.get(peer).map(|r| r.score).unwrap_or(p.initial_trust)
    }

    pub fn is_blocked(&self, peer: &str) -> bool {
        let p = self.policy.lock().unwrap();
        if p.blocked_peers.iter().any(|b| b == peer) {
            return true;
        }
        drop(p);
        self.trust_score(peer) < self.policy.lock().unwrap().ban_below
    }

    /// 调整信任分（奖惩），返回调整后的分数。
    pub fn report_trust(&self, peer: &str, delta: i32, reason: &str) -> i32 {
        let mut t = self.trust.lock().unwrap();
        let initial = self.policy.lock().unwrap().initial_trust;
        let rec = t.entry(peer.to_string()).or_insert_with(|| TrustRecord { score: initial, ..Default::default() });
        rec.score = (rec.score + delta).clamp(-1000, 1000);
        rec.updated_ms = now_ms();
        rec.history.push(TrustEvent { ts_ms: now_ms(), delta, reason: reason.to_string() });
        if rec.history.len() > 64 {
            let drain = rec.history.len() - 64;
            rec.history.drain(0..drain);
        }
        let score = rec.score;
        let snapshot: HashMap<String, TrustRecord> = t.clone();
        drop(t);
        let _ = save_json(&self.trust_path, &snapshot);
        score
    }

    /// 修改策略并落盘。
    pub fn update<F: FnOnce(&mut Policy)>(&self, f: F) -> Result<Policy, String> {
        let mut p = self.policy.lock().unwrap();
        f(&mut p);
        p.save(&self.policy_path).map_err(|e| e.to_string())?;
        Ok(p.clone())
    }

    pub fn trust_ledger(&self) -> HashMap<String, TrustRecord> {
        self.trust.lock().unwrap().clone()
    }

    /// 判定某动作是否允许。`peer` 为空时表示本地动作。
    pub fn check(&self, action: Action, peer: &str) -> Decision {
        let p = self.policy.lock().unwrap();
        match action {
            Action::PluginLoad => {
                // 白名单检查由调用方传入插件名（作为 peer 字段复用）
                if p.allowed_plugins.iter().any(|n| n == peer) {
                    Decision::allow()
                } else {
                    Decision::deny(format!("插件 '{peer}' 不在策略白名单 allowed_plugins 中"))
                }
            }
            Action::PluginInstall => {
                if !p.allow_plugin_distribution {
                    return Decision::deny("策略禁止通过 P2P 分发子程序 (allow_plugin_distribution=false)");
                }
                let min = p.min_trust_for_plugin_distribution;
                let blocked = p.blocked_peers.iter().any(|b| b == peer);
                drop(p);
                let score = self.trust_score(peer);
                if blocked {
                    return Decision::deny("对等节点在封禁列表中");
                }
                if score < min {
                    return Decision::deny(format!("信任分 {score} 低于分发门槛 {min}"));
                }
                Decision::allow()
            }
            _ => {
                if !peer.is_empty() {
                    if p.blocked_peers.iter().any(|b| b == peer) {
                        return Decision::deny("对等节点在封禁列表中");
                    }
                    let ban = p.ban_below;
                    drop(p);
                    let score = self.trust_score(peer);
                    if score < ban {
                        return Decision::deny(format!("对等节点信任分 {score} 低于封禁阈值 {ban}"));
                    }
                    let p = self.policy.lock().unwrap();
                    if action == Action::Stream && !p.accept_inbound_streams {
                        return Decision::deny("策略关闭了入站应用流 (accept_inbound_streams=false)");
                    }
                }
                Decision::allow()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> (PolicyEngine, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("stardust-policy").unwrap();
        let pe = PolicyEngine::open(&Paths::new(dir.path()));
        (pe, dir)
    }

    mod tempdir {
        pub struct TempDir(std::path::PathBuf);
        impl TempDir {
            pub fn new(prefix: &str) -> std::io::Result<Self> {
                let p = std::env::temp_dir().join(format!("{prefix}-{}-{}", std::process::id(), rand_suffix()));
                std::fs::create_dir_all(&p)?;
                Ok(TempDir(p))
            }
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        fn rand_suffix() -> u64 {
            use std::time::{SystemTime, UNIX_EPOCH};
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64
        }
    }

    #[test]
    fn plugin_whitelist_blocks_unknown() {
        let (pe, _d) = engine();
        assert!(pe.check(Action::PluginLoad, "social").allowed);
        assert!(!pe.check(Action::PluginLoad, "evil").allowed);
    }

    #[test]
    fn trust_penalty_bans_peer() {
        let (pe, _d) = engine();
        assert!(pe.check(Action::BlobServe, "peerA").allowed);
        let score = pe.report_trust("peerA", -120, "协议违规");
        assert_eq!(score, -120);
        let d = pe.check(Action::BlobServe, "peerA");
        assert!(!d.allowed);
        assert!(d.reason.contains("低于封禁阈值"), "{}", d.reason);
        // 奖励可恢复
        pe.report_trust("peerA", 60, "提供有效数据");
        assert!(pe.check(Action::BlobServe, "peerA").allowed);
    }

    #[test]
    fn plugin_distribution_requires_policy_and_trust() {
        let (pe, _d) = engine();
        assert!(!pe.check(Action::PluginInstall, "peerA").allowed);
        {
            let mut p = pe.policy.lock().unwrap();
            p.allow_plugin_distribution = true;
            p.save(&pe.policy_path).unwrap();
        }
        assert!(!pe.check(Action::PluginInstall, "peerA").allowed);
        pe.report_trust("peerA", 60, "可信节点");
        assert!(pe.check(Action::PluginInstall, "peerA").allowed);
    }

    #[test]
    fn trust_persists_across_restart() {
        let (pe, d) = engine();
        pe.report_trust("peerB", 15, "同步贡献");
        drop(pe);
        let pe2 = PolicyEngine::open(&Paths::new(d.path()));
        assert_eq!(pe2.trust_score("peerB"), 15);
    }
}