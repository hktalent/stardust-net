//! 星尘之网（Stardust Net）核心库。
//!
//! 模块划分：
//! - [`config`]：数据目录与节点配置
//! - [`identity`]：Ed25519 身份与公约同意记录
//! - [`covenant`]：社区公约（0、公约功能）
//! - [`policy`]：策略库（子程序白名单、资源限制、奖惩/信任分、封禁）
//! - [`state`]：共享状态、签名信封、宿主能力调用
//! - [`gossip_hub`]：gossip 主题订阅与消息收发
//! - [`effects`]：子程序 effect 执行（blob 传输、应用流、本地端口桥接）
//! - [`plugins`]：cdylib 子程序加载与宿主线程
//! - [`plugin_update`]：子程序按需更新（sdn / GitHub / P2P 并发检查最新版本；校验信息只信任 GitHub 发布版本）
//! - [`quality`]：优质节点评分、路由与活跃节点目录 / 最新版本信息缓存推送
//! - [`upgrade`]：独立升级与更新防伪（GitHub Release checksums.json，可选 Ed25519 签名）
//! - [`ipc`]：守护进程 IPC（CLI 客户端/服务端）
//! - [`runtime`]：守护进程装配
//! - [`util`]：时间、随机数等小工具

pub mod anonymity;
pub mod audit;
pub mod carrier;
pub mod carrier_bridge;
pub mod config;
pub mod covenant;
pub mod devsync;
pub mod discovery;
pub mod effects;
pub mod gossip_hub;
pub mod identity;
pub mod mailbox;
pub mod msgstore;
pub mod ipc;
pub mod lansync;
pub mod plugins;
pub mod plugin_update;
pub mod quality;
pub mod policy;
pub mod roles;
pub mod runtime;
pub mod transport;
pub mod state;
pub mod upgrade;
pub mod util;
pub mod web;

pub use runtime::log_line;

use config::Paths;
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Arc;

/// 离线（无守护进程）直接运行本地子程序的命令。目前用于 `dedup`（纯本地文件清理）。
pub fn run_local_plugin(paths: &Paths, plugin: &str, args: &[String]) -> anyhow::Result<Value> {
    paths.ensure()?;
    let policy = Arc::new(policy::PolicyEngine::open(paths));
    let d = policy.check(policy::Action::PluginLoad, plugin);
    if !d.allowed {
        anyhow::bail!("{}", d.reason);
    }
    let lib_path = plugins::find_plugin_lib(plugin, paths, None)
        .ok_or_else(|| anyhow::anyhow!("未找到子程序动态库 {}，请先运行 stardust plugin install 安装", plugins::lib_file_name(plugin)))?;
    // 清单校验
    let manifest = plugins::read_manifest(paths);
    if let Some(expected) = manifest.pointer(&format!("/plugins/{plugin}/blake3")).and_then(Value::as_str) {
        let data = std::fs::read(&lib_path)?;
        let actual = blake3::hash(&data).to_hex().to_string();
        if actual != expected {
            anyhow::bail!("子程序 {plugin} 动态库校验和不匹配（manifest 与实际不一致），拒绝加载");
        }
    }
    let init = identity::load_init_record(paths);
    let node_id = if init.node_id.is_empty() { "local".to_string() } else { init.node_id };
    let local = Arc::new(state::LocalEnv { paths: paths.clone(), policy, node_id, plugin: plugin.to_string() });
    let ctx = Box::into_raw(Box::new(state::HostCtx::local(local, plugin.to_string())));
    let api = Box::into_raw(Box::new(stardust_sdk::HostApi {
        abi_version: stardust_sdk::ABI_VERSION,
        ctx: ctx as *mut c_void,
        call: state::host_call_ffi,
        free: state::host_free_ffi,
    }));
    let cmd = args.first().ok_or_else(|| anyhow::anyhow!("缺少命令"))?;
    let req = json!({"op": "command", "cmd": cmd, "args": args[1..]}).to_string();
    unsafe {
        let lib = libloading::Library::new(&lib_path)?;
        let abi: unsafe extern "C" fn() -> u32 = *lib
            .get::<unsafe extern "C" fn() -> u32>(b"stardust_plugin_abi_version\0")
            .map_err(|e| anyhow::anyhow!("缺少 ABI 版本符号: {e}"))?;
        if abi() != stardust_sdk::ABI_VERSION {
            anyhow::bail!("子程序 ABI 版本不匹配");
        }
        let new_fn: unsafe extern "C" fn(*const stardust_sdk::HostApi) -> *mut c_void = *lib
            .get::<unsafe extern "C" fn(*const stardust_sdk::HostApi) -> *mut c_void>(b"stardust_plugin_new\0")
            .map_err(|e| anyhow::anyhow!("缺少 stardust_plugin_new: {e}"))?;
        let dispatch_fn: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char = *lib
            .get::<unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char>(b"stardust_plugin_dispatch\0")
            .map_err(|e| anyhow::anyhow!("缺少 stardust_plugin_dispatch: {e}"))?;
        let free_str: unsafe extern "C" fn(*mut c_char) = *lib
            .get::<unsafe extern "C" fn(*mut c_char)>(b"stardust_plugin_free_string\0")
            .map_err(|e| anyhow::anyhow!("缺少 stardust_plugin_free_string: {e}"))?;
        let free_inst: unsafe extern "C" fn(*mut c_void) = *lib
            .get::<unsafe extern "C" fn(*mut c_void)>(b"stardust_plugin_free\0")
            .map_err(|e| anyhow::anyhow!("缺少 stardust_plugin_free: {e}"))?;

        // 只做一次命令调用；插件实例在进程结束时随动态库一并释放
        let inst = new_fn(api as *const stardust_sdk::HostApi);
        if inst.is_null() {
            anyhow::bail!("子程序 {plugin} 初始化失败");
        }
        let c = CString::new(req)?;
        let out = dispatch_fn(inst, c.as_ptr());
        if out.is_null() {
            free_inst(inst);
            anyhow::bail!("子程序 {plugin} 返回空响应");
        }
        let s = CStr::from_ptr(out).to_string_lossy().into_owned();
        free_str(out);
        free_inst(inst);
        // 故意不 drop lib：部分子程序状态可能仍引用库内静态数据
        std::mem::forget(lib);
        let resp: Value = serde_json::from_str(&s).unwrap_or_else(|e| json!({"ok": false, "error": format!("非法响应 JSON: {e}")}));
        Ok(resp)
    }
}