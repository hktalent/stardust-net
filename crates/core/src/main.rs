//! 星尘之网主程序 CLI。
//!
//! 主程序本身只做「底座 + 调度」：加密 P2P、策略库、子程序分发/奖惩/限制。
//! 社交、本地服务转发、工作成果同步、重复文件清理都是子程序（cdylib），
//! 由主程序按需加载并通过 `stardust <子程序> <命令> ...` 调用。

use anyhow::Context;
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use stardust_core::config::{NodeConfig, Paths};
use stardust_core::{covenant, identity, ipc, plugins, policy, runtime, run_local_plugin};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "stardust",
    version,
    about = "星尘之网 —— 去中心化、高匿名、端到端加密的 P2P 通信网络（主程序）",
    long_about = "星尘之网主程序：底层实现加密 P2P、文件传输、策略库与子程序分发/奖惩/限制。\n\
子程序（social 社交 / tunnel 本地服务转发 / sync 工作成果同步 / dedup 重复文件清理 / rcm 远程连接管理 / mplay 媒体库）以库的形式由主程序加载，\n\
不能独立运行。直接运行 `stardust social ...` 等命令时会自动拉起守护进程。"
)]
struct Cli {
    /// 数据目录（默认 ~/.stardust，或环境变量 STARDUST_HOME）
    #[arg(long, global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// 子程序动态库搜索目录（开发用；默认自动在数据目录 plugins/、可执行文件旁、STARDUST_PLUGIN_DIR 中查找）
    #[arg(long, global = true, value_name = "DIR")]
    plugin_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 初始化节点：同意《社区公约》、生成随机身份（无需注册）
    Init {
        /// 确认已阅读并同意《星尘之网社区公约》
        #[arg(long)]
        agree_covenant: bool,
        /// 仅打印当前同意状态
        #[arg(long)]
        show: bool,
    },
    /// 查看《星尘之网社区公约》全文与摘要
    Covenant,
    /// 运行守护进程（前台；一般由其它命令自动拉起）
    Daemon {
        /// 不连接公共 relay / 地址发现（仅本机/局域网直连，用于内网或测试）
        #[arg(long)]
        no_relay: bool,
        /// 仅加载指定子程序（逗号分隔），例如 --plugins social,tunnel
        #[arg(long)]
        plugins: Option<String>,
        /// 引导节点票据（node id 或 node ticket），可重复
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// 接管模式：等待旧守护进程（升级前）退出后再启动
        #[arg(long, value_name = "PID")]
        takeover: Option<u32>,
    },
    /// 以站点种子/信标模式运行（常在线；默认开启局域网发现；可配合 --peer 指定其它站点种子）
    Beacon {
        /// 不连接公共 relay / 地址发现（纯内网部署）
        #[arg(long)]
        no_relay: bool,
        /// 其它站点种子或引导节点票据，可重复
        #[arg(long = "peer")]
        peers: Vec<String>,
    },
    /// 网络诊断（局域网发现、引导节点、在线节点、修复建议）
    Net {
        #[command(subcommand)]
        sub: NetCmd,
    },
    /// 停止守护进程
    Stop,
    /// 优质节点：查看综合评分、路由表与活跃节点目录；可修改优质节点配置
    #[command(alias = "q")]
    Quality {
        /// 输出原始 JSON
        #[arg(long)]
        json: bool,
        /// 设置成为优质节点的最低综合分（0~1000）
        #[arg(long)]
        min_score: Option<u32>,
        /// 强制本节点为优质节点（true/false）
        #[arg(long)]
        force_quality: Option<bool>,
        /// 启用/停用优质节点与缓存推送（true/false）
        #[arg(long)]
        enabled: Option<bool>,
        /// 成为优质节点的最低信任分（默认 0，负信任分节点不能成为优质节点）
        #[arg(long)]
        min_trust: Option<i64>,
    },
    /// 主程序独立升级（校验信息取自 GitHub 发布版本 checksums.json；可选 Ed25519 签名）
    Upgrade {
        #[command(subcommand)]
        sub: UpgradeCmd,
    },
    /// 查看守护进程与网络状态
    Status {
        #[arg(long)]
        json: bool,
    },
    /// 对等节点管理
    #[command(name = "peer", alias = "peers")]
    Peers {
        #[command(subcommand)]
        sub: PeersCmd,
    },
    /// 策略库：白名单、限制、奖惩（信任分）、封禁、子程序分发开关
    Policy {
        #[command(subcommand)]
        sub: PolicyCmd,
    },
    /// 子程序管理：安装、加载、查看、P2P 分发获取
    #[command(alias = "plugins")]
    Plugin {
        #[command(subcommand)]
        sub: PluginCmd,
    },
    /// 订阅并打印事件流（例如 social/ 或 tunnel/），Ctrl-C 退出
    Subscribe {
        /// 事件主题前缀
        topics: Vec<String>,
        /// 输出原始 JSON
        #[arg(long)]
        raw: bool,
    },
    /// 启动本地 Web 控制台（桌面界面：策略/参数/子模块加载与运行；默认自动打开系统浏览器）
    Web {
        /// 监听地址（默认回环 127.0.0.1:9787；加 --lan 后可用 0.0.0.0:9787 供局域网访问）
        #[arg(long, default_value = "127.0.0.1:9787")]
        listen: String,
        /// 不自动打开浏览器
        #[arg(long)]
        no_open: bool,
        /// 固定访问令牌（至少 8 个字符；不指定则每次随机生成）
        #[arg(long)]
        token: Option<String>,
        /// 允许局域网内其它主机访问（多用户共用 1 个实例：每位用户用自己的令牌；也可用 STARDUST_WEB_ALLOW_LAN=1）
        #[arg(long)]
        lan: bool,
    },
    /// 控制台多用户管理（局域网多用户共用 1 个实例时，为每位用户分配独立令牌；普通用户不能改策略/装卸模块/升级）
    WebUser {
        #[command(subcommand)]
        sub: WebUserCmd,
    },
    /// 同网络直连同步（非 P2P）：在 NAS/另一台电脑上启动直连服务，本机按目录双向同步
    #[command(name = "lansync", alias = "lan-sync")]
    LanSync {
        #[command(subcommand)]
        sub: LanSyncCmd,
    },
    /// 启动本地 Web 控制台（桌面界面：策略/参数/子模块加载与运行；默认自动打开系统浏览器）
    #[command(external_subcommand)]
    Ext(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum LanSyncCmd {
    /// 在 NAS / 被连接一方启动直连同步服务（HTTP + 口令鉴权）
    Serve {
        /// 同步目录（对方/本机将在这里读写文件；版本与回收站保存在其 `.stardust-lan/` 下）
        #[arg(long)]
        dir: std::path::PathBuf,
        /// 监听地址（默认 0.0.0.0:9791，局域网可访问）
        #[arg(long, default_value = "0.0.0.0:9791")]
        listen: String,
        /// 访问口令（至少 8 位；不指定则随机生成并打印）
        #[arg(long)]
        token: Option<String>,
        /// 显示名称（默认主机名）
        #[arg(long)]
        name: Option<String>,
        /// 只读模式：只允许下载，拒绝上传与删除
        #[arg(long)]
        read_only: bool,
    },
    /// 本机目录与 NAS/另一台电脑双向同步（含备份、版本归档与可选删除传播）
    Sync {
        /// 本地目录
        #[arg(long)]
        dir: std::path::PathBuf,
        /// 对方地址，如 http://192.168.1.10:9791
        #[arg(long)]
        peer: String,
        /// 访问口令（与 serve 一致；也可用环境变量 STARDUST_LANSYNC_TOKEN）
        #[arg(long, default_value = "")]
        token: String,
        /// 双向 both | 只上传 push | 只下载 pull
        #[arg(long, default_value = "both")]
        mode: String,
        /// 传播删除（仅当文件自上次同步后未再修改时才删除；删除进 `.stardust-lan/trash/`）
        #[arg(long)]
        delete: bool,
        /// 演练：只打印计划，不实际上传/下载/删除
        #[arg(long)]
        dry_run: bool,
        /// 每 N 秒重复同步（0 = 只执行一次）
        #[arg(long, default_value_t = 0)]
        watch: u64,
        /// 并发传输数
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// 输出 JSON 报告
        #[arg(long)]
        json: bool,
    },
    /// 查询对方同步服务信息
    Info {
        #[arg(long)]
        peer: String,
        /// 访问口令（也可用环境变量 STARDUST_LANSYNC_TOKEN）
        #[arg(long, default_value = "")]
        token: String,
        #[arg(long)]
        json: bool,
    },
    /// 查看对方同步状态面板地址与最近一次同步进度
    Status {
        #[arg(long)]
        peer: String,
        /// 访问口令（也可用环境变量 STARDUST_LANSYNC_TOKEN）
        #[arg(long, default_value = "")]
        token: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum NetCmd {
    /// 输出网络诊断与建议
    Doctor,
    /// 端口/协议探测：tcp:// tls:// ws:// wss:// icmp://；不带目标时使用 config.transport.probe_targets
    Probe {
        /// 探测目标，例如 tcp://127.0.0.1:443 wss://example.com:443/ws
        targets: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum UpgradeCmd {
    /// 检查主程序是否有新版本（校验信息来自 GitHub 发布版本）
    Check,
    /// 下载、校验并原子替换当前主程序（守护进程在运行时自动重启接管）
    Apply,
    /// 查看当前版本与本机缓存的最近发布信息
    Info,
    /// （发布者用）用 Ed25519 私钥对 checksums.json 签名，生成 checksums.json.sig；`--pubkey` 只打印对应公钥
    Sign {
        /// checksums.json 路径（或 `--pubkey` 时的私钥文件）
        #[arg(default_value = "checksums.json")]
        manifest: PathBuf,
        /// Ed25519 私钥种子文件（32/64 字节 hex），或 `env:变量名`
        #[arg(long)]
        key: Option<String>,
        /// 输出文件（默认与清单同目录的 checksums.json.sig）
        #[arg(long)]
        out: Option<PathBuf>,
        /// 只推导并打印公钥（hex），不签名
        #[arg(long)]
        pubkey: bool,
    },
}

#[derive(Subcommand, Debug)]
enum WebUserCmd {
    /// 新增（或覆盖同名）控制台用户并输出其访问令牌
    Add {
        /// 用户名（1~32 位字母/数字/_-.）
        name: String,
        /// 角色：user（默认，聊天/传文件/用转发/同步）或 admin（全部管理操作）
        #[arg(long, default_value = "user")]
        role: String,
        /// 指定令牌（至少 8 个字符；不指定则随机生成）
        #[arg(long)]
        token: Option<String>,
    },
    /// 列出控制台用户（不显示令牌明文）
    List,
    /// 删除控制台用户
    Remove { name: String },
}

#[derive(Subcommand, Debug)]
enum PeersCmd {
    /// 列出已知节点
    List,
    /// 添加引导节点（node id 或 iroh node ticket）
    Add { ticket: String },
}

#[derive(Subcommand, Debug)]
enum PolicyCmd {
    /// 查看策略与信任账本
    Show,
    /// 奖惩：调整某节点信任分（正数奖励、负数惩罚）
    Trust {
        peer: String,
        /// 可为负数（如 -50）
        #[arg(allow_hyphen_values = true)]
        delta: i32,
        #[arg(default_value = "人工调整")]
        reason: String,
    },
    /// 封禁节点
    Block { peer: String },
    /// 解除封禁
    Unblock { peer: String },
    /// 开启/关闭 P2P 子程序分发（带 --enable 开启，省略则关闭）
    AllowDist {
        /// 开启 P2P 子程序分发；不传该参数表示关闭
        #[arg(long)]
        enable: bool,
    },
}

#[derive(Subcommand, Debug)]
enum PluginCmd {
    /// 列出已安装与已加载的子程序
    List,
    /// 安装本地动态库到数据目录并登记校验和
    Install { file: PathBuf },
    /// 在运行中的守护进程里加载子程序
    Load { name: String },
    /// 在运行中的守护进程里卸载子程序（同时清理其临时/缓存数据）
    Unload { name: String },
    /// 从可信节点经 P2P 分发获取子程序（需策略允许且信任分达标）
    Fetch { peer: String, hash: String, name: String },
    /// 并发检查 sdn / GitHub / P2P 上该子程序的最新版本（有更新则校验并安装，不加载）
    CheckUpdate { name: String },
}

fn main() {
    let cli = Cli::parse();
    let paths = Paths::new(cli.data_dir.clone().unwrap_or_else(Paths::default_root));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = rt.block_on(async_main(cli, paths));
    std::process::exit(code);
}

async fn async_main(cli: Cli, paths: Paths) -> i32 {
    match run(cli, paths).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误: {e:#}");
            1
        }
    }
}

fn print_output(v: &Value) {
    match v {
        Value::String(s) => println!("{s}"),
        Value::Null => {}
        other => println!("{}", serde_json::to_string_pretty(other).unwrap_or_default()),
    }
}

async fn run(cli: Cli, paths: Paths) -> anyhow::Result<i32> {
    let lib_dir = cli.plugin_dir.clone();
    match cli.cmd {
        Cmd::Covenant => {
            println!("{}", covenant::COVENANT_TEXT);
            println!("版本: {}  摘要(BLAKE3): {}", covenant::COVENANT_VERSION, covenant::covenant_hash());
            let rec = identity::load_init_record(&paths);
            if covenant::is_current_covenant(&rec.covenant_hash) {
                println!("本节点已同意（{}）", stardust_core::util::fmt_ts(rec.agreed_at_ms));
            } else {
                println!("本节点尚未同意：请运行 stardust init --agree-covenant");
            }
            Ok(0)
        }
        Cmd::Init { agree_covenant, show } => {
            let rec = identity::load_init_record(&paths);
            if show {
                println!("{}", serde_json::to_string_pretty(&rec)?);
                return Ok(0);
            }
            if !agree_covenant {
                println!("{}", covenant::COVENANT_TEXT);
                println!("\n请阅读以上《星尘之网社区公约》。同意并初始化节点，请运行：\n  stardust init --agree-covenant");
                return Ok(2);
            }
            paths.ensure()?;
            let id = identity::Identity::load_or_create(&paths)?;
            let rec = identity::record_covenant_agreement(&paths, &id.node_id())?;
            println!("已同意《星尘之网社区公约》 v{}（摘要 {}）", covenant::COVENANT_VERSION, &rec.covenant_hash[..16]);
            println!("节点已初始化（无需注册，随机身份已生成）");
            println!("  节点 ID : {}", id.node_id());
            println!("  数据目录: {}", paths.root.display());
            println!("  身份密钥: {}（请妥善保管，丢失即丢失身份）", paths.identity_key().display());
            println!("\n下一步：stardust social whoami  （自动拉起守护进程）");
            Ok(0)
        }
        Cmd::Daemon { no_relay, plugins, peers, takeover } => {
            if let Some(pid) = takeover {
                stardust_core::upgrade::wait_for_pid_exit(pid, std::time::Duration::from_secs(20));
            }
            let mut cfg = NodeConfig::load(&paths.config());
            if no_relay {
                cfg.use_relay = false;
            }
            for p in peers {
                if !cfg.bootstrap_peers.contains(&p) {
                    cfg.bootstrap_peers.push(p);
                }
            }
            let _ = cfg.save(&paths.config());
            let plugins_override = plugins.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
            runtime::run_daemon(paths, cfg, lib_dir, plugins_override).await?;
            Ok(0)
        }
        Cmd::Beacon { no_relay, peers } => {
            let mut cfg = NodeConfig::load(&paths.config());
            cfg.site_seed = true;
            cfg.site_seed_note = "站点种子/信标：常在线，承担站点内发现、目录与桥接".into();
            cfg.lan_discovery = true;
            if no_relay {
                cfg.use_relay = false;
            }
            for p in peers {
                if !cfg.bootstrap_peers.contains(&p) {
                    cfg.bootstrap_peers.push(p);
                }
            }
            let _ = cfg.save(&paths.config());
            runtime::run_daemon(paths, cfg, lib_dir, None).await?;
            Ok(0)
        }
        Cmd::Net { sub } => match sub {
            NetCmd::Doctor => {
                if !ipc::daemon_alive(&paths).await {
                    eprintln!("守护进程未运行（先启动 stardust daemon / beacon 或任意子模块命令）");
                    return Ok(1);
                }
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "net_doctor"})).await?;
                print_output(resp.get("output").unwrap_or(&Value::Null));
                Ok(0)
            }
            NetCmd::Probe { targets } => {
                if !ipc::daemon_alive(&paths).await {
                    eprintln!("守护进程未运行（先启动 stardust daemon / beacon 或任意子模块命令）");
                    return Ok(1);
                }
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "net_probe", "targets": targets})).await?;
                print_output(resp.get("output").unwrap_or(&Value::Null));
                Ok(0)
            }
        },
        Cmd::Stop => {
            if !ipc::daemon_alive(&paths).await {
                println!("守护进程未运行");
                return Ok(0);
            }
            let resp = ipc::request(&paths, json!({"id": 1, "cmd": "stop"})).await?;
            if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                println!("守护进程已停止");
                Ok(0)
            } else {
                eprintln!("停止失败: {}", resp.get("error").cloned().unwrap_or(Value::Null));
                Ok(1)
            }
        }
        Cmd::Status { json } => {
            if !ipc::daemon_alive(&paths).await {
                if json {
                    println!("{}", json!({"running": false}));
                } else {
                    println!("守护进程未运行（运行任意子程序命令会自动拉起，或手动 stardust daemon）");
                }
                return Ok(1);
            }
            let resp = ipc::request(&paths, json!({"id": 1, "cmd": "status"})).await?;
            let out = resp.get("output").cloned().unwrap_or(Value::Null);
            if json {
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(0);
            }
            print_status(&out);
            Ok(0)
        }
        Cmd::Peers { sub } => match sub {
            PeersCmd::List => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "peers"})).await?;
                print_output(resp.get("output").unwrap_or(&Value::Null));
                Ok(0)
            }
            PeersCmd::Add { ticket } => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "add_peer", "ticket": ticket})).await?;
                if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                    println!("已添加引导节点 {}", resp.pointer("/output/node_id").and_then(Value::as_str).unwrap_or(""));
                    Ok(0)
                } else {
                    eprintln!("{}", resp.get("error").and_then(Value::as_str).unwrap_or("添加失败"));
                    Ok(1)
                }
            }
        },
        Cmd::Policy { sub } => {
            let req = match sub {
                PolicyCmd::Show => json!({"id": 1, "cmd": "policy_show"}),
                PolicyCmd::Trust { peer, delta, reason } => json!({"id": 1, "cmd": "policy_trust", "peer": peer, "delta": delta, "reason": reason}),
                PolicyCmd::Block { peer } => json!({"id": 1, "cmd": "policy_block", "peer": peer}),
                PolicyCmd::Unblock { peer } => json!({"id": 1, "cmd": "policy_unblock", "peer": peer}),
                PolicyCmd::AllowDist { enable } => json!({"id": 1, "cmd": "policy_dist", "allow": enable}),
            };
            if !ipc::daemon_alive(&paths).await {
                // 离线：直接读/改策略文件（仅展示与分发开关可离线完成）
                match req.get("cmd").and_then(Value::as_str) {
                    Some("policy_show") => {
                        let pe = policy::PolicyEngine::open(&paths);
                        print_output(&json!({"policy": pe.snapshot(), "trust": pe.trust_ledger()}));
                        return Ok(0);
                    }
                    Some("policy_dist") => {
                        let pe = policy::PolicyEngine::open(&paths);
                        let allow = req["allow"].as_bool().unwrap_or(false);
                        pe.update(|p| p.allow_plugin_distribution = allow).map_err(|e| anyhow::anyhow!(e))?;
                        println!("allow_plugin_distribution = {allow}");
                        return Ok(0);
                    }
                    _ => {
                        eprintln!("该策略操作需要守护进程运行（先运行任意子程序命令或 stardust daemon）");
                        return Ok(1);
                    }
                }
            }
            let resp = ipc::request(&paths, req).await?;
            print_resp(resp)
        }
        Cmd::Plugin { sub } => match sub {
            PluginCmd::List => {
                let manifest = plugins::read_manifest(&paths);
                let alive = ipc::daemon_alive(&paths).await;
                let loaded = if alive {
                    ipc::request(&paths, json!({"id": 1, "cmd": "status"})).await.ok().and_then(|r| r.pointer("/output/plugins").cloned()).unwrap_or(json!([]))
                } else {
                    json!([])
                };
                let plugins = if alive {
                    ipc::request(&paths, json!({"id": 1, "cmd": "plugin_list"})).await.ok().and_then(|r| r.pointer("/output/plugins").cloned()).unwrap_or(json!([]))
                } else {
                    json!([])
                };
                println!("{}", serde_json::to_string_pretty(&json!({
                    "catalog": runtime::BUILTIN_PLUGINS,
                    "manifest": manifest,
                    "loaded": loaded,
                    "plugins": plugins,
                    "plugins_dir": paths.plugins_dir(),
                }))?);
                Ok(0)
            }
            PluginCmd::Install { file } => {
                let r = plugins::install_local_plugin(&paths, &file, None).map_err(|e| anyhow::anyhow!(e))?;
                println!("已安装子程序: {}", serde_json::to_string_pretty(&r)?);
                if ipc::daemon_alive(&paths).await {
                    println!("提示：守护进程正在运行，可执行 stardust plugin load <名称> 立即加载");
                }
                Ok(0)
            }
            PluginCmd::Load { name } => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "plugin_load", "name": name})).await?;
                print_resp(resp)
            }
            PluginCmd::Unload { name } => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "plugin_unload", "name": name})).await?;
                print_resp(resp)
            }
            PluginCmd::Fetch { peer, hash, name } => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "plugin_fetch", "peer": peer, "hash": hash, "name": name})).await?;
                print_resp(resp)
            }
            PluginCmd::CheckUpdate { name } => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "plugin_check_update", "name": name})).await?;
                print_resp(resp)
            }
        },
        Cmd::Quality { json: as_json, min_score, force_quality, enabled, min_trust } => {
            if min_score.is_some() || force_quality.is_some() || enabled.is_some() || min_trust.is_some() {
                ipc::ensure_daemon(&paths).await?;
                let mut req = json!({"id": 1, "cmd": "quality_set"});
                if let Some(n) = min_score {
                    req["min_score"] = json!(n);
                }
                if let Some(b) = force_quality {
                    req["force_quality"] = json!(b);
                }
                if let Some(b) = enabled {
                    req["enabled"] = json!(b);
                }
                if let Some(n) = min_trust {
                    req["min_trust"] = json!(n);
                }
                let resp = ipc::request(&paths, req).await?;
                print_resp(resp)?;
            }
            if !ipc::daemon_alive(&paths).await {
                eprintln!("守护进程未运行（运行任意子程序命令会自动拉起，或手动 stardust daemon）");
                return Ok(1);
            }
            let resp = ipc::request(&paths, json!({"id": 1, "cmd": "quality_status"})).await?;
            let out = resp.get("output").cloned().unwrap_or(Value::Null);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(0);
            }
            print_quality(&out);
            Ok(0)
        }
        Cmd::Upgrade { sub } => match sub {
            UpgradeCmd::Info => {
                let q: Value = std::fs::read_to_string(paths.quality_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
                println!("{}", serde_json::to_string_pretty(&json!({
                    "current": env!("CARGO_PKG_VERSION"),
                    "platform": stardust_core::plugin_update::platform(),
                    "latest_release": q.get("latest_release").cloned().unwrap_or(Value::Null),
                    "update_enabled": stardust_core::upgrade::enabled(),
                    "trust_source": {
                        "github_api": stardust_core::upgrade::trust_source().github_api,
                        "trust_url": stardust_core::upgrade::trust_source().trust_url,
                        "pubkey_pinned": !stardust_core::upgrade::trust_source().pubkey_hex.is_empty(),
                    }
                }))?);
                Ok(0)
            }
            UpgradeCmd::Check => {
                ipc::ensure_daemon(&paths).await?;
                let resp = ipc::request(&paths, json!({"id": 1, "cmd": "upgrade_check"})).await?;
                print_resp(resp)
            }
            UpgradeCmd::Sign { manifest, key, out, pubkey } => {
                let key_spec = key.unwrap_or_else(|| "env:STARDUST_RELEASE_KEY".to_string());
                let seed = if let Some(var) = key_spec.strip_prefix("env:") {
                    std::env::var(var).map_err(|_| anyhow::anyhow!("环境变量 {var} 未设置（私钥种子 hex）"))?
                } else {
                    std::fs::read_to_string(&key_spec).map_err(|e| anyhow::anyhow!("读取私钥文件失败 {key_spec}: {e}"))?
                };
                if pubkey {
                    match stardust_core::upgrade::pubkey_from_seed(&seed) {
                        Ok(pk) => {
                            println!("{pk}");
                            Ok(0)
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            Ok(1)
                        }
                    }
                } else {
                    let data = match std::fs::read(&manifest) {
                        Ok(d) => d,
                        Err(e) => {
                            eprintln!("读取清单失败 {}: {e}", manifest.display());
                            return Ok(1);
                        }
                    };
                    // 清单必须能被解析，避免对坏文件签名
                    if let Err(e) = stardust_core::upgrade::parse_manifest(&data) {
                        eprintln!("清单无效，拒绝签名: {e}");
                        return Ok(1);
                    }
                    match stardust_core::upgrade::sign_manifest(&seed, &data) {
                        Ok(sig) => {
                            let out_path = out.unwrap_or_else(|| manifest.with_file_name("checksums.json.sig"));
                            std::fs::write(&out_path, format!("{sig}\n"))?;
                            println!("已写入签名: {} ({} 字符)", out_path.display(), sig.len());
                            Ok(0)
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            Ok(1)
                        }
                    }
                }
            }
            UpgradeCmd::Apply => {
                if ipc::daemon_alive(&paths).await {
                    let resp = ipc::request(&paths, json!({"id": 1, "cmd": "upgrade_apply"})).await?;
                    print_resp(resp)
                } else {
                    match stardust_core::upgrade::apply_core_update_offline().await {
                        Ok(v) => {
                            print_output(&v);
                            Ok(0)
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            Ok(1)
                        }
                    }
                }
            }
        },
        Cmd::Web { listen, no_open, token, lan } => {
            let env_lan = matches!(std::env::var("STARDUST_WEB_ALLOW_LAN").as_deref(), Ok("1") | Ok("true") | Ok("yes"));
            stardust_core::web::run_web(paths, listen, !no_open, token, lan || env_lan).await?;
            Ok(0)
        }
        Cmd::WebUser { sub } => {
            match sub {
                WebUserCmd::Add { name, role, token } => match stardust_core::web::add_web_user(&paths, &name, &role, token) {
                    Ok(u) => {
                        println!("已添加控制台用户 {} （角色: {}）", u.name, u.role);
                        println!("访问令牌: {}", u.token);
                        println!("访问地址格式: http://<主机>:<端口>/?token={}", u.token);
                        Ok(0)
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        Ok(1)
                    }
                },
                WebUserCmd::List => {
                    let users = stardust_core::web::load_users_file(&paths);
                    if users.is_empty() {
                        println!("尚无控制台用户（管理员令牌由 `stardust web --token` 或每次启动随机生成）");
                    }
                    for u in users {
                        println!("{}  role={}  令牌={}...  创建时间={}", u.name, u.role, &u.token.chars().take(6).collect::<String>(), u.created_ms);
                    }
                    Ok(0)
                }
                WebUserCmd::Remove { name } => match stardust_core::web::remove_web_user(&paths, &name) {
                    Ok(true) => {
                        println!("已删除控制台用户 {name}");
                        Ok(0)
                    }
                    Ok(false) => {
                        eprintln!("未找到用户 {name}");
                        Ok(1)
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        Ok(1)
                    }
                },
            }
        }
        Cmd::Subscribe { topics, raw } => {
            ipc::ensure_daemon(&paths).await?;
            ipc::subscribe(&paths, topics, raw).await?;
            Ok(0)
        }
        Cmd::LanSync { sub } => match sub {
            LanSyncCmd::Serve { dir, listen, token, name, read_only } => {
                stardust_core::lansync::serve_cli(dir, listen, token, name, read_only).await?;
                Ok(0)
            }
            LanSyncCmd::Sync { dir, peer, token, mode, delete, dry_run, watch, concurrency, json } => {
                stardust_core::lansync::sync_cli(dir, peer, token, mode, delete, dry_run, watch, json, concurrency).await
            }
            LanSyncCmd::Info { peer, token, json } => stardust_core::lansync::info_cli(peer, token, json).await,
            LanSyncCmd::Status { peer, token, json } => stardust_core::lansync::status_cli(peer, token, json).await,
        },
        Cmd::Ext(args) => {
            let Some(plugin) = args.first().cloned() else {
                eprintln!("缺少子程序名");
                return Ok(2);
            };
            let rest: Vec<String> = args.iter().skip(1).cloned().collect();
            if plugin == "dedup" {
                // 纯本地子程序：无需守护进程，直接离线加载执行
                let resp = run_local_plugin(&paths, "dedup", &rest)?;
                return finish_plugin_resp(resp);
            }
            // 其余子模块（social / tunnel / sync / rcm / 第三方）一律经守护进程路由；
            // 未加载的子模块由守护进程返回明确错误（不会自动加载，必须显式 plugin load）。
            ipc::ensure_daemon(&paths).await.context("拉起守护进程失败")?;
            let resp = ipc::request(&paths, json!({"id": 1, "cmd": "call", "plugin": plugin, "args": rest})).await?;
            finish_plugin_resp(resp)
        }
    }
}

fn finish_plugin_resp(resp: Value) -> anyhow::Result<i32> {
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        let out = resp.get("output").cloned().unwrap_or(Value::Null);
        print_output(&out);
        Ok(0)
    } else {
        eprintln!("{}", resp.get("error").and_then(Value::as_str).unwrap_or("执行失败"));
        Ok(1)
    }
}

fn print_resp(resp: Value) -> anyhow::Result<i32> {
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        print_output(resp.get("output").unwrap_or(&Value::Null));
        Ok(0)
    } else {
        eprintln!("{}", resp.get("error").and_then(Value::as_str).unwrap_or("操作失败"));
        Ok(1)
    }
}

fn print_status(out: &Value) {
    let s = |k: &str| out.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    println!("节点 ID   : {}", s("node_id"));
    println!("主程序版本: {}   优质节点: {}（评分 {} / 门槛 {}）", s("version"), if out["quality"]["is_quality"].as_bool() == Some(true) { "是" } else { "否" }, out["quality"]["score"], out["quality"]["min_score"]);
    println!("数据目录  : {}", s("data_dir"));
    println!("运行时长  : {} 秒", out.get("uptime_s").and_then(Value::as_u64).unwrap_or(0));
    let relay_url = out.get("relay_url").and_then(Value::as_str).unwrap_or("");
    println!("网络模式  : {}", if out.get("use_relay").and_then(Value::as_bool) == Some(true) {
        if relay_url.trim().is_empty() { "公共 relay + 地址发现 (N0)" } else { "自定义 relay + 直连" }
    } else { "无 relay / 仅直连" });
    if !relay_url.trim().is_empty() { println!("Relay     : {relay_url}"); }
    println!("在线节点  : {} / 已知 {}", out.get("peers_online").and_then(Value::as_u64).unwrap_or(0), out.get("peers_total").and_then(Value::as_u64).unwrap_or(0));
    println!("转发监听  : {} 个   打开的应用流: {}", out.get("bridges").and_then(Value::as_u64).unwrap_or(0), out.get("open_streams").and_then(Value::as_u64).unwrap_or(0));
    if let Some(ps) = out.get("plugins").and_then(Value::as_array) {
        let names: Vec<String> = ps.iter().filter_map(|p| p.get("name").and_then(Value::as_str).map(String::from)).collect();
        println!("已加载子程序: {}", if names.is_empty() { "（无）".into() } else { names.join(", ") });
    }
    if let Some(ts) = out.get("topics").and_then(Value::as_array) {
        println!("Gossip 主题 : {} 个", ts.len());
        for t in ts {
            let topic = t.get("topic").and_then(Value::as_str).unwrap_or("");
            let subs: Vec<String> = t.get("subscribers").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            println!("  - {}  订阅者: {}", stardust_core::util::short(topic, 16), if subs.is_empty() { "core/discovery".to_string() } else { subs.join(",") });
        }
    }
    if let Some(ticket) = out.get("ticket").and_then(Value::as_str) {
        println!("节点票据  : {ticket}");
        println!("  （其他节点可用 `stardust peer add <节点票据>` 引导加入）");
    }
}

fn print_quality(out: &Value) {
    let me = out.get("node_id").and_then(Value::as_str).unwrap_or("-");
    println!("本节点    : {me}");
    println!("优质节点  : {}（评分 {} / 门槛 {}，信任门槛 {}，强制: {}）", if out["is_quality"].as_bool() == Some(true) { "是" } else { "否" }, out["score"], out["min_score"], out["min_trust"], if out["force_quality"].as_bool() == Some(true) { "是" } else { "否" });
    let q = &out["self"];
    println!("指标      : 资历 {} 秒，会话 {} 秒，空闲存储 {:.1} GB / {:.1} GB，下载吞吐 {} kbps，缓存频道 {}，信任分 {}", q["uptime_s"], q["session_s"], q["free_bytes"].as_u64().unwrap_or(0) as f64 / 1e9, q["total_bytes"].as_u64().unwrap_or(0) as f64 / 1e9, q["bw_kbps"], q["channels_cached"], out["trust"]);
    if let Some(r) = out.get("latest_release").filter(|r| !r.is_null()) {
        println!("最新版本  : {} {}（{}，{}）", r["version"].as_str().unwrap_or("-"), r["platform"].as_str().unwrap_or("-"), r["tag"].as_str().unwrap_or("-"), r["sha256"].as_str().map(|s| format!("{}…", &s[..12.min(s.len())])).unwrap_or_default());
    }
    let routes: Vec<&str> = out["routing"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    println!("优质路由表: {} 个{}", routes.len(), if routes.is_empty() { String::new() } else { format!("（{}）", routes.iter().map(|r| r.chars().take(12).collect::<String>()).collect::<Vec<_>>().join(", ")) });
    if let Some(ps) = out["peers"].as_array() {
        println!("对等节点质量（{} 个）:", ps.len());
        for p in ps.iter().take(15) {
            println!("  - {} 分={} 优质={} rtt={}ms 版本={} 资历={}s 空闲={:.1}GB 吞吐={}kbps", p["node_id"].as_str().map(|s| s.chars().take(16).collect::<String>()).unwrap_or_default(), p["score"], if p["quality"].as_bool() == Some(true) { "是" } else { "否" }, p["rtt_ms"].as_u64().map(|v| v.to_string()).unwrap_or_else(|| "-".into()), p["version"].as_str().unwrap_or("-"), p["uptime_s"].as_u64().unwrap_or(0), p["free_bytes"].as_u64().unwrap_or(0) as f64 / 1e9, p["bw_kbps"].as_u64().unwrap_or(0));
        }
    }
    println!("目录缓存  : {} 条", out["directory_size"]);
}
