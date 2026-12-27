//! 子程序宿主：动态加载 cdylib 子程序、串行派发命令/事件、执行子程序返回的 effect。
//!
//! 线程模型：
//! - 所有插件调用都在**单独的宿主线程**（`stardust-plugins`）里串行执行，插件本身不需要（也不允许）
//!   自己起线程或运行时；
//! - 插件通过 `HostApi::call` 同步回调主程序能力（`state::host_call`），在宿主线程里可以通过
//!   `tokio::runtime::Handle::block_on` 安全地等待短小的异步操作（如绑定本地端口）；
//! - 插件返回的 effect 投递到异步执行器（`effects.rs`），执行结果再作为事件回到宿主线程。

use crate::config::{load_json, save_json, Paths};
use crate::policy::{Action, PolicyEngine};
use crate::state::{host_call_ffi, host_free_ffi, HostCtx, Shared};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

type AbiVersionFn = unsafe extern "C" fn() -> u32;
type NewFn = unsafe extern "C" fn(*const stardust_sdk::HostApi) -> *mut c_void;
type DispatchFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FreeStrFn = unsafe extern "C" fn(*mut c_char);
type FreeFn = unsafe extern "C" fn(*mut c_void);

pub enum ActorMsg {
    Call { plugin: String, req: Value, reply: oneshot::Sender<Value> },
    Load { name: String, reply: oneshot::Sender<Result<Value, String>> },
    Unload { name: String, reply: oneshot::Sender<Result<Value, String>> },
    List { reply: oneshot::Sender<Value> },
    Has { name: String, reply: oneshot::Sender<bool> },
}

#[derive(Clone)]
pub struct PluginHost {
    tx: mpsc::UnboundedSender<ActorMsg>,
}

impl PluginHost {
    /// 异步派发：发送请求到宿主线程并等待结果。
    pub async fn call(&self, plugin: &str, req: Value) -> Value {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(ActorMsg::Call { plugin: plugin.to_string(), req, reply: tx }).is_err() {
            return json!({"ok": false, "error": "插件宿主线程已停止"});
        }
        rx.await.unwrap_or_else(|_| json!({"ok": false, "error": "插件无响应"}))
    }

    pub async fn load(&self, name: &str) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(ActorMsg::Load { name: name.to_string(), reply: tx })
            .map_err(|_| "插件宿主线程已停止".to_string())?;
        rx.await.map_err(|_| "插件无响应".to_string())?
    }

    /// 卸载子程序：调用其 on_stop、释放动态库实例。返回 (name, 卸载前是否存在)。
    pub async fn unload(&self, name: &str) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(ActorMsg::Unload { name: name.to_string(), reply: tx })
            .map_err(|_| "插件宿主线程已停止".to_string())?;
        rx.await.map_err(|_| "插件无响应".to_string())?
    }

    pub async fn list(&self) -> Value {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(ActorMsg::List { reply: tx }).is_err() {
            return json!({});
        }
        rx.await.unwrap_or(Value::Null)
    }

    pub async fn has(&self, name: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(ActorMsg::Has { name: name.to_string(), reply: tx }).is_err() {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

pub struct PluginRuntimeCfg {
    pub paths: Paths,
    pub policy: Arc<PolicyEngine>,
    pub shared: Arc<Shared>,
    /// 优先从中加载动态库的目录（开发时的 target/debug 或 target/release）。
    pub lib_dir: Option<PathBuf>,
    /// 初始要加载的子程序名。
    pub initial: Vec<String>,
}

struct LoadedPlugin {
    name: String,
    _lib: libloading::Library,
    inst: *mut c_void,
    dispatch_fn: DispatchFn,
    free_str_fn: FreeStrFn,
    free_fn: FreeFn,
}

// 仅由宿主线程访问
unsafe impl Send for LoadedPlugin {}

impl LoadedPlugin {
    fn dispatch(&self, req: &Value) -> Value {
        let Ok(c) = CString::new(req.to_string()) else {
            return json!({"ok": false, "error": "request contains NUL"});
        };
        let out = unsafe { (self.dispatch_fn)(self.inst, c.as_ptr()) };
        if out.is_null() {
            return json!({"ok": false, "error": "plugin returned null"});
        }
        let s = unsafe { CStr::from_ptr(out) }.to_string_lossy().into_owned();
        unsafe { (self.free_str_fn)(out) };
        serde_json::from_str(&s).unwrap_or_else(|e| json!({"ok": false, "error": format!("插件返回非法 JSON: {e}")}))
    }
}

impl Drop for LoadedPlugin {
    fn drop(&mut self) {
        unsafe { (self.free_fn)(self.inst) };
    }
}

/// 启动插件宿主线程，返回句柄、(初始加载结果, 线程句柄)。
pub fn spawn_plugin_host(
    cfg: PluginRuntimeCfg,
    effect_tx: mpsc::UnboundedSender<(String, Value)>,
) -> (PluginHost, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel::<ActorMsg>();
    let handle = std::thread::Builder::new()
        .name("stardust-plugins".into())
        .spawn(move || actor_loop(rx, cfg, effect_tx))
        .expect("spawn plugin host thread");
    (PluginHost { tx }, handle)
}

fn actor_loop(
    mut rx: mpsc::UnboundedReceiver<ActorMsg>,
    cfg: PluginRuntimeCfg,
    effect_tx: mpsc::UnboundedSender<(String, Value)>,
) {
    let mut loaded: HashMap<String, LoadedPlugin> = HashMap::new();
    let push_effects = |plugin: &str, resp: &Value, effect_tx: &mpsc::UnboundedSender<(String, Value)>| {
        if let Some(arr) = resp.get("effects").and_then(Value::as_array) {
            for e in arr {
                let _ = effect_tx.send((plugin.to_string(), e.clone()));
            }
        }
    };

    // 初始加载
    for name in &cfg.initial {
        match load_plugin(name, &cfg) {
            Ok(p) => {
                let resp = p.dispatch(&json!({"op": "start"}));
                push_effects(name, &resp, &effect_tx);
                crate::log_line("info", &format!("子程序 {name} 已加载并启动"));
                loaded.insert(name.clone(), p);
            }
            Err(e) => crate::log_line("warn", &format!("子程序 {name} 加载失败: {e}")),
        }
    }

    while let Some(msg) = rx.blocking_recv() {
        match msg {
            ActorMsg::Call { plugin, req, reply } => {
                let resp = match loaded.get(&plugin) {
                    Some(p) => {
                        let r = p.dispatch(&req);
                        push_effects(&plugin, &r, &effect_tx);
                        r
                    }
                    None => json!({"ok": false, "error": format!("子程序 {plugin} 未加载")}),
                };
                let _ = reply.send(resp);
            }
            ActorMsg::Load { name, reply } => {
                if loaded.contains_key(&name) {
                    let _ = reply.send(Ok(json!({"name": name, "already_loaded": true})));
                    continue;
                }
                match load_plugin(&name, &cfg) {
                    Ok(p) => {
                        let resp = p.dispatch(&json!({"op": "start"}));
                        push_effects(&name, &resp, &effect_tx);
                        loaded.insert(name.clone(), p);
                        crate::log_line("info", &format!("子程序 {name} 已加载并启动"));
                        let _ = reply.send(Ok(json!({"name": name, "loaded": true})));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            ActorMsg::Unload { name, reply } => {
                match loaded.remove(&name) {
                    Some(p) => {
                        let resp = p.dispatch(&json!({"op": "stop"}));
                        push_effects(&name, &resp, &effect_tx);
                        drop(p); // 触发 LoadedPlugin::drop -> stardust_plugin_free
                        crate::log_line("info", &format!("子程序 {name} 已卸载"));
                        let _ = reply.send(Ok(json!({"name": name, "loaded": false})));
                    }
                    None => {
                        let _ = reply.send(Err(format!("子程序 {name} 未加载")));
                    }
                }
            }
            ActorMsg::List { reply } => {
                let list: Vec<Value> = loaded.values().map(|p| json!({"name": p.name, "loaded": true})).collect();
                let _ = reply.send(json!(list));
            }
            ActorMsg::Has { name, reply } => {
                let _ = reply.send(loaded.contains_key(&name));
            }
        }
    }

    // 退出前通知子程序
    for (name, p) in loaded.iter() {
        let resp = p.dispatch(&json!({"op": "stop"}));
        push_effects(name, &resp, &effect_tx);
    }
}

/// 动态库文件扩展名。
pub fn lib_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    }
}

pub fn lib_file_name(name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("stardust_plugin_{name}.dll")
    } else {
        format!("libstardust_plugin_{name}.{}", lib_ext())
    }
}

pub fn find_plugin_lib(name: &str, paths: &Paths, lib_dir: Option<&Path>) -> Option<PathBuf> {
    let file = lib_file_name(name);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_dir) = std::env::var("STARDUST_PLUGIN_DIR") {
        if !env_dir.is_empty() {
            candidates.push(PathBuf::from(env_dir).join(&file));
        }
    }
    if let Some(d) = lib_dir {
        candidates.push(d.join(&file));
    }
    candidates.push(paths.plugins_dir().join(&file));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&file));
            candidates.push(dir.join("plugins").join(&file));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn read_manifest(paths: &Paths) -> Value {
    let v: Value = load_json(&paths.plugin_manifest());
    if v.get("plugins").is_some() {
        v
    } else {
        json!({"plugins": {}})
    }
}

fn load_plugin(name: &str, cfg: &PluginRuntimeCfg) -> Result<LoadedPlugin, String> {
    let d = cfg.policy.check(Action::PluginLoad, name);
    if !d.allowed {
        return Err(d.reason);
    }
    let path = find_plugin_lib(name, &cfg.paths, cfg.lib_dir.as_deref())
        .ok_or_else(|| format!("未找到子程序动态库 {}（可用 stardust plugin install 安装）", lib_file_name(name)))?;
    // 清单校验：若 manifest.json 登记了该子程序，则动态库内容必须与登记的 BLAKE3 一致
    let manifest = read_manifest(&cfg.paths);
    if let Some(entry) = manifest.pointer(&format!("/plugins/{name}")) {
        if let Some(expected) = entry.get("blake3").and_then(Value::as_str) {
            let data = std::fs::read(&path).map_err(|e| format!("读取动态库失败: {e}"))?;
            let actual = blake3::hash(&data).to_hex().to_string();
            if actual != expected {
                return Err(format!(
                    "子程序 {name} 的动态库校验和不匹配（manifest: {expected}, 实际: {actual}），拒绝加载"
                ));
            }
        }
    }
    if path.parent() == Some(cfg.paths.plugins_dir().as_path()) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
    }
    let lib = unsafe { libloading::Library::new(&path) }.map_err(|e| format!("加载动态库 {} 失败: {e}", path.display()))?;

    unsafe {
        let abi: AbiVersionFn = *lib
            .get::<AbiVersionFn>(b"stardust_plugin_abi_version\0")
            .map_err(|e| format!("子程序 {name} 缺少 ABI 版本符号（不是星尘子程序？）: {e}"))?;
        let ver = abi();
        if ver != stardust_sdk::ABI_VERSION {
            return Err(format!("子程序 {name} ABI 版本 {ver} 与主程序 {} 不匹配", stardust_sdk::ABI_VERSION));
        }
        let new_fn: NewFn = *lib
            .get::<NewFn>(b"stardust_plugin_new\0")
            .map_err(|e| format!("缺少 stardust_plugin_new: {e}"))?;
        let dispatch_fn: DispatchFn = *lib
            .get::<DispatchFn>(b"stardust_plugin_dispatch\0")
            .map_err(|e| format!("缺少 stardust_plugin_dispatch: {e}"))?;
        let free_str_fn: FreeStrFn = *lib
            .get::<FreeStrFn>(b"stardust_plugin_free_string\0")
            .map_err(|e| format!("缺少 stardust_plugin_free_string: {e}"))?;
        let free_fn: FreeFn = *lib
            .get::<FreeFn>(b"stardust_plugin_free\0")
            .map_err(|e| format!("缺少 stardust_plugin_free: {e}"))?;

        let ctx = Box::into_raw(Box::new(HostCtx::runtime(cfg.shared.clone(), name.to_string())));
        let api = Box::into_raw(Box::new(stardust_sdk::HostApi {
            abi_version: stardust_sdk::ABI_VERSION,
            ctx: ctx as *mut c_void,
            call: host_call_ffi,
            free: host_free_ffi,
        }));
        let inst = new_fn(api as *const stardust_sdk::HostApi);
        if inst.is_null() {
            return Err(format!("子程序 {name} 初始化失败（new 返回空）"));
        }
        // HostCtx 与 HostApi 故意泄漏：生命周期 = 进程，子程序可能长期持有该指针
        Ok(LoadedPlugin { name: name.to_string(), _lib: lib, inst, dispatch_fn, free_str_fn, free_fn })
    }
}

/// 本地安装子程序：复制动态库到 `plugins/` 并登记到 manifest.json（含 BLAKE3 校验和）。
/// 版本号默认取主程序版本（`CARGO_PKG_VERSION`），需要登记分发版本时用 [`install_local_plugin_versioned`]。
pub fn install_local_plugin(paths: &Paths, src: &Path, name: Option<String>) -> Result<Value, String> {
    install_local_plugin_versioned(paths, src, name, None)
}

/// 与 [`install_local_plugin`] 相同，但可显式指定登记到 manifest 的版本号（按需更新下载到的新版本使用）。
pub fn install_local_plugin_versioned(paths: &Paths, src: &Path, name: Option<String>, version: Option<String>) -> Result<Value, String> {
    paths.ensure().map_err(|e| e.to_string())?;
    let file_name = src.file_name().and_then(|s| s.to_str()).ok_or("非法源文件路径")?.to_string();
    let name = name.unwrap_or_else(|| {
        file_name
            .trim_start_matches("lib")
            .trim_start_matches("stardust_plugin_")
            .trim_end_matches(&format!(".{}", lib_ext()))
            .to_string()
    });
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("非法子程序名: {name}"));
    }
    let version = match version.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        Some(v) => {
            if v.len() > 64 || !v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_')) {
                return Err(format!("非法版本号: {v}"));
            }
            v
        }
        None => env!("CARGO_PKG_VERSION").to_string(),
    };
    let data = std::fs::read(src).map_err(|e| format!("读取 {} 失败: {e}", src.display()))?;
    let hash = blake3::hash(&data).to_hex().to_string();
    let dest = paths.plugins_dir().join(lib_file_name(&name));
    // 先写临时文件再原子替换，避免半截动态库被并发加载
    let staging = paths.plugins_dir().join(format!(".install-{}-{}.tmp", name, crate::util::random_hex(6)));
    std::fs::write(&staging, &data).map_err(|e| format!("写入 {} 失败: {e}", staging.display()))?;
    std::fs::rename(&staging, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        format!("替换 {} 失败: {e}", dest.display())
    })?;
    let mut manifest = read_manifest(paths);
    manifest["plugins"][&name] = json!({
        "version": version,
        "file": lib_file_name(&name),
        "blake3": hash,
        "size": data.len(),
        "installed_ms": crate::util::now_ms(),
    });
    save_json(&paths.plugin_manifest(), &manifest).map_err(|e| e.to_string())?;
    Ok(json!({"name": name, "version": version, "file": dest.to_string_lossy(), "blake3": hash, "size": data.len()}))
}