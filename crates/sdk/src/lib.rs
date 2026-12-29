//! 星尘之网（Stardust Net）子程序 SDK。
//!
//! 设计约束：
//! - 子程序（插件）以动态库（`cdylib`）形式分发，**不能独立运行**，必须由主程序加载并获得 [`HostApi`]；
//! - 子程序不链接 tokio / iroh / quinn 等重型依赖，所有网络、加密、存储、策略能力都通过 [`Host`] 回调向主程序申请；
//! - 跨 FFI 边界只传递 C 字符串形式的 JSON，避免跨 crate 的 ABI 布局问题；
//! - 子程序是同步的"状态机"：收到命令/事件后返回一组 **effect**（效果指令），由主程序异步执行。
//!
//! ABI 版本：1
//!
//! 子程序需要导出的符号（由 [`export_plugin!`] 宏自动生成）：
//! - `stardust_plugin_abi_version() -> u32`
//! - `stardust_plugin_new(api: *const HostApi) -> *mut c_void`
//! - `stardust_plugin_dispatch(inst, req_json) -> *mut c_char`
//! - `stardust_plugin_free_string(ptr: *mut c_char)`
//! - `stardust_plugin_free(inst: *mut c_void)`

use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};

/// 当前 SDK/宿主 ABI 版本。主程序与子程序必须一致。
pub const ABI_VERSION: u32 = 1;

/// 宿主调用入口：传入 JSON 请求，返回 JSON 响应（字符串由宿主分配，须用 `free` 释放）。
pub type HostCallFn = extern "C" fn(ctx: *mut c_void, req: *const c_char) -> *mut c_char;
/// 释放宿主分配的字符串。
pub type HostFreeFn = extern "C" fn(ptr: *mut c_char);

/// 主程序传给子程序的能力表。子程序只持有其指针。
#[repr(C)]
pub struct HostApi {
    pub abi_version: u32,
    pub ctx: *mut c_void,
    pub call: HostCallFn,
    pub free: HostFreeFn,
}

/// 子程序视角的宿主句柄（Copy，可在线程间传递；但子程序不应自建线程）。
#[derive(Clone, Copy)]
pub struct Host {
    api: *const HostApi,
}

unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    /// # Safety
    /// `api` 必须指向主程序在整个进程生命周期内保持有效的 [`HostApi`]。
    pub unsafe fn from_raw(api: *const HostApi) -> Self {
        Host { api }
    }

    /// 向宿主发起同步能力调用。
    pub fn call(&self, req: Value) -> Value {
        let req = match CString::new(req.to_string()) {
            Ok(c) => c,
            Err(_) => return json!({"ok": false, "error": "request contains NUL"}),
        };
        unsafe {
            let api = &*self.api;
            let out = (api.call)(api.ctx, req.as_ptr());
            if out.is_null() {
                return json!({"ok": false, "error": "host returned null"});
            }
            let s = CStr::from_ptr(out).to_string_lossy().into_owned();
            (api.free)(out);
            serde_json::from_str(&s).unwrap_or_else(|e| json!({"ok": false, "error": format!("bad host json: {e}")}))
        }
    }

    fn data(&self, req: Value) -> Value {
        let resp = self.call(req);
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            resp.get("data").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    }

    pub fn log(&self, level: &str, msg: &str) {
        let _ = self.call(json!({"op": "log", "level": level, "msg": msg}));
    }

    /// 节点信息：`{node_id, nickname, data_dir, plugin_dir}`。
    pub fn node_info(&self) -> Value {
        self.data(json!({"op": "node_info"}))
    }

    /// 当前 Unix 毫秒时间戳。
    pub fn now_ms(&self) -> u64 {
        self.data(json!({"op": "now"})).as_u64().unwrap_or(0)
    }

    /// 从域分离的 BLAKE3 派生 32 字节标识（hex），用于 gossip topic、频道 ID 等。
    pub fn topic(&self, domain: &str, parts: &[&str]) -> String {
        self.data(json!({"op": "topic", "domain": domain, "parts": parts}))
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    pub fn kv_get(&self, key: &str) -> Value {
        self.data(json!({"op": "kv_get", "key": key}))
    }

    pub fn kv_set(&self, key: &str, value: &Value) {
        let _ = self.call(json!({"op": "kv_set", "key": key, "value": value}));
    }

    /// 子程序专属数据目录（已创建）。
    pub fn storage_dir(&self) -> String {
        self.data(json!({"op": "storage_dir"}))
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// 已知对等节点列表：`[{node_id, last_seen_ms, trust, online}]`。
    pub fn peers(&self) -> Vec<Value> {
        self.data(json!({"op": "peers"}))
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// 向策略库申请动作许可：`{allowed, reason}`。
    pub fn policy_check(&self, action: &str, peer: &str) -> (bool, String) {
        let d = self.data(json!({"op": "policy_check", "action": action, "peer": peer}));
        (
            d.get("allowed").and_then(Value::as_bool).unwrap_or(false),
            d.get("reason").and_then(Value::as_str).unwrap_or("").to_string(),
        )
    }

    /// 奖惩：调整某对等节点的信任分（正数奖励，负数惩罚）。
    pub fn trust_report(&self, peer: &str, delta: i32, reason: &str) {
        let _ = self.call(json!({"op": "trust_report", "peer": peer, "delta": delta, "reason": reason}));
    }

    /// 本节点优质节点状态：`{enabled, is_quality, score, min_score}`。
    /// 优质节点负责缓存并向新上线节点推送公开频道缓存（高匿社交）等信息。
    pub fn quality_self(&self) -> Value {
        self.data(json!({"op": "quality_self"}))
    }

    /// 当前活跃的优质节点目录：`[{node_id, ticket, score, quality, version, ...}]`。
    pub fn quality_peers(&self) -> Vec<Value> {
        self.data(json!({"op": "quality_peers"})).as_array().cloned().unwrap_or_default()
    }

    /// 密码学安全随机字节（hex）。
    pub fn random_hex(&self, n: usize) -> String {
        self.data(json!({"op": "random_hex", "n": n}))
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// 插件执行上下文：宿主句柄 + 效果指令收集器。
pub struct Ctx<'a> {
    pub host: &'a Host,
    effects: Vec<Value>,
}

impl<'a> Ctx<'a> {
    pub fn new(host: &'a Host) -> Self {
        Ctx { host, effects: Vec::new() }
    }
    pub fn effect(&mut self, effect: Value) {
        self.effects.push(effect);
    }
    pub fn effects(&self) -> &[Value] {
        &self.effects
    }
}

// ---------------------------------------------------------------------------
// Effect 构造助手
// ---------------------------------------------------------------------------

pub fn eff_gossip_join(topic: &str) -> Value {
    json!({"effect": "gossip_join", "topic": topic})
}
pub fn eff_gossip_leave(topic: &str) -> Value {
    json!({"effect": "gossip_leave", "topic": topic})
}
pub fn eff_gossip_send(topic: &str, data: Value) -> Value {
    json!({"effect": "gossip_send", "topic": topic, "data": data})
}

/// 经洋葱电路向某个节点匿名投递一条事件（接收方只看到 `from: "anonymous"` / `anon: true`；不暴露发送者节点 ID）。
pub fn eff_anon_send(to: &str, topic: &str, body: Value, req_id: &str, hops: usize) -> Value {
    json!({"effect": "anon_send", "to": to, "topic": topic, "body": body, "req_id": req_id, "hops": hops, "timeout_ms": 20000})
}
pub fn eff_blob_add(req_id: &str, path: &str) -> Value {
    json!({"effect": "blob_add", "req_id": req_id, "path": path})
}
pub fn eff_blob_download(req_id: &str, hash: &str, dest: &str) -> Value {
    json!({"effect": "blob_download", "req_id": req_id, "hash": hash, "dest": dest})
}
pub fn eff_blob_export(req_id: &str, hash: &str, dest: &str) -> Value {
    json!({"effect": "blob_export", "req_id": req_id, "hash": hash, "dest": dest})
}
pub fn eff_stream_open(req_id: &str, peer: &str, plugin: &str, proto: &str, meta: Value) -> Value {
    json!({"effect": "stream_open", "req_id": req_id, "peer": peer, "plugin": plugin, "proto": proto, "meta": meta})
}
pub fn eff_stream_write(handle: u64, data_b64: &str) -> Value {
    json!({"effect": "stream_write", "handle": handle, "data_b64": data_b64})
}
pub fn eff_stream_eof(handle: u64) -> Value {
    json!({"effect": "stream_eof", "handle": handle})
}
pub fn eff_stream_close(handle: u64) -> Value {
    json!({"effect": "stream_close", "handle": handle})
}
pub fn eff_notify(topic: &str, payload: Value) -> Value {
    json!({"effect": "notify", "topic": topic, "payload": payload})
}
pub fn eff_trust(peer: &str, delta: i32, reason: &str) -> Value {
    json!({"effect": "trust", "peer": peer, "delta": delta, "reason": reason})
}

/// 极简 base64 编码（标准字母表，带 `=` 填充），供子程序在流效果中传输二进制块。
pub fn b64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// 极简 base64 解码。
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | d as u32;
        out.push((n >> 16) as u8);
        if chunk[2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if chunk[3] != b'=' {
            out.push(n as u8);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Plugin trait
// ---------------------------------------------------------------------------

/// 子程序实现。所有方法同步执行，禁止阻塞等待网络（网络动作通过 effect 交给宿主）。
pub trait Plugin: Sized + Send + 'static {
    /// 实例化（宿主传入能力句柄；可在此读取 `kv_get("config")`）。
    fn new(host: Host) -> Self;

    /// 执行一条 CLI 命令。成功时返回要展示给用户的 JSON（字符串 / 对象 / 数组均可）。
    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String>;

    /// 宿主收到定向事件时调用（gossip 消息、blob 完成、流入站、tick 等）。
    fn on_event(&mut self, _ev: &Value, _cx: &mut Ctx) {}

    /// 守护进程启动时调用（例如加入常驻 gossip topic、恢复广播）。
    fn on_start(&mut self, _cx: &mut Ctx) {}

    /// 守护进程退出前调用。
    fn on_stop(&mut self, _cx: &mut Ctx) {}
}

pub fn dispatch<P: Plugin>(inst: *mut c_void, req: *const c_char) -> *mut c_char {
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Value {
        let req_str = unsafe { CStr::from_ptr(req) }.to_string_lossy();
        let req: Value = match serde_json::from_str(&req_str) {
            Ok(v) => v,
            Err(e) => return json!({"ok": false, "error": format!("bad request json: {e}")}),
        };
        let plugin: &mut P = unsafe { &mut *(inst as *mut P) };
        let api = __private::host_api_ptr();
        let host = unsafe { Host::from_raw(api) };
        let mut cx = Ctx::new(&host);
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        let res: Result<Value, String> = match op {
            "start" => {
                plugin.on_start(&mut cx);
                Ok(json!("started"))
            }
            "stop" => {
                plugin.on_stop(&mut cx);
                Ok(json!("stopped"))
            }
            "event" => {
                plugin.on_event(req.get("event").unwrap_or(&Value::Null), &mut cx);
                Ok(Value::Null)
            }
            "command" => {
                let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("").to_string();
                let args: Vec<String> = req
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string())).collect())
                    .unwrap_or_default();
                plugin.command(&cmd, &args, &mut cx)
            }
            other => Err(format!("unknown op: {other}")),
        };
        match res {
            Ok(output) => json!({"ok": true, "output": output, "effects": cx.effects}),
            Err(e) => json!({"ok": false, "error": e, "effects": cx.effects}),
        }
    }));
    let reply = match reply {
        Ok(v) => v,
        Err(_) => json!({"ok": false, "error": "plugin panicked"}),
    };
    CString::new(reply.to_string()).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// 导出插件 ABI 符号。用法：`stardust_sdk::export_plugin!(MyPlugin);`
#[macro_export]
macro_rules! export_plugin {
    ($ty:ty) => {
        #[no_mangle]
        pub extern "C" fn stardust_plugin_abi_version() -> u32 {
            $crate::ABI_VERSION
        }

        #[no_mangle]
        pub unsafe extern "C" fn stardust_plugin_new(api: *const $crate::HostApi) -> *mut std::ffi::c_void {
            $crate::__private::set_host_api(api);
            let host = unsafe { $crate::Host::from_raw(api) };
            let p: Box<$ty> = Box::new(<$ty as $crate::Plugin>::new(host));
            Box::into_raw(p) as *mut std::ffi::c_void
        }

        #[no_mangle]
        pub unsafe extern "C" fn stardust_plugin_dispatch(
            inst: *mut std::ffi::c_void,
            req: *const std::ffi::c_char,
        ) -> *mut std::ffi::c_char {
            $crate::__private::dispatch::<$ty>(inst, req)
        }

        #[no_mangle]
        pub unsafe extern "C" fn stardust_plugin_free_string(ptr: *mut std::ffi::c_char) {
            if !ptr.is_null() {
                drop(std::ffi::CString::from_raw(ptr));
            }
        }

        #[no_mangle]
        pub unsafe extern "C" fn stardust_plugin_free(inst: *mut std::ffi::c_void) {
            if !inst.is_null() {
                drop(Box::from_raw(inst as *mut $ty));
            }
        }
    };
}

/// 供导出宏使用的内部实现（不属于公共 API）。
#[doc(hidden)]
pub mod __private {
    pub use super::dispatch;
    use super::HostApi;
    use std::sync::atomic::{AtomicPtr, Ordering};

    static HOST_API_PTR: AtomicPtr<HostApi> = AtomicPtr::new(std::ptr::null_mut());

    pub fn set_host_api(api: *const HostApi) {
        HOST_API_PTR.store(api as *mut HostApi, Ordering::SeqCst);
    }

    pub fn host_api_ptr() -> *const HostApi {
        HOST_API_PTR.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"hello world", &[0u8, 255, 128, 1, 2]] {
            let e = b64_encode(data);
            assert_eq!(b64_decode(&e).unwrap(), data, "encoded {e}");
        }
        assert_eq!(b64_encode(b"abc"), "YWJj");
        assert_eq!(b64_decode("YWJj").unwrap(), b"abc");
        assert!(b64_decode("!!").is_none());
    }
}