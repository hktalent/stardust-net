//! 星尘之网子程序：Remote Connect Manager（RCM）。
//!
//! 把 <https://github.com/hktalent/remote-connect-manager> 的连接管理台（SSH / VNC / RDP / Telnet
//! 卡片、历史截图幻灯、Web Netcat、JWT/CyberChef 等工具集）封装为星尘之网的一个**按需加载**子模块：
//!
//! - 子模块本身是 cdylib 状态机，只依赖 `stardust-sdk`；不链接 Go 运行时，也不自带服务端；
//! - 配置只有一项：`endpoint`（RCM 服务地址，默认 `http://127.0.0.1:8088`），保存在宿主 kv（`config`）中；
//! - 界面内嵌 RCM 控制台（iframe），并提供「在新窗口打开 / 保存地址 / 重置」；
//! - RCM 服务端可以是本机进程、`hktalent/remote-connect-manager` Docker 容器，或经 `tunnel`
//!   子程序暴露出来的远端实例。
//!
//! 默认**不加载**：用户在控制台点击「加载」或执行 `stardust plugin load rcm` 时，才由主程序按需
//! 从 GitHub 发布校验清单 / sdn / P2P 获取并验证后加载。

use serde_json::{json, Value};
use stardust_sdk::{Ctx, Host, Plugin};

pub const PLUGIN_NAME: &str = "rcm";
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8088";

/// 子模块元数据（模块定义至少包含介绍/描述属性）：控制台、`stardust plugin list`、`stardust rcm meta` 共用。
pub fn meta() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "title": {"zh": "远程连接管理（RCM）", "en": "Remote Connect Manager"},
        "description": {
            "zh": "Remote Connect Manager 连接管理台：SSH / VNC / RDP / Telnet 连接卡片、历史截图幻灯、Web Netcat 与在线工具集，在控制台内嵌并可配置 RCM 地址。",
            "en": "Remote Connect Manager console: SSH / VNC / RDP / Telnet connection cards, screenshot history slideshow, Web Netcat and online tools, embedded in the console with a configurable RCM endpoint."
        },
        "icon": "🖥️",
        "category": "remote-access",
        "version": env!("CARGO_PKG_VERSION"),
        "upstream": "https://github.com/hktalent/remote-connect-manager",
        "license": "AGPL-3.0",
        "tags": ["ssh", "vnc", "rdp", "telnet", "remote", "console"],
        "default_loaded": false,
        "needs_external_service": true,
        "default_endpoint": DEFAULT_ENDPOINT,
    })
}

/// 校验并规范化 RCM 地址：只允许 http/https，去掉末尾 `/`。
pub fn sanitize_endpoint(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_end_matches('/').to_string();
    if s.is_empty() {
        return Err("地址不能为空".into());
    }
    if s.len() > 300 {
        return Err("地址过长（最多 300 字符）".into());
    }
    let lower = s.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("只支持 http:// 或 https:// 地址".into());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\'' || c == '<' || c == '>') {
        return Err("地址包含非法字符".into());
    }
    let rest = s.split_once("://").map(|(_, r)| r).unwrap_or("");
    if rest.is_empty() || rest.starts_with('/') {
        return Err("地址缺少主机名".into());
    }
    Ok(s)
}

pub struct RcmPlugin {
    host: Host,
    endpoint: String,
}

impl RcmPlugin {
    fn load_endpoint(host: &Host) -> String {
        let v = host.kv_get("config");
        v.get("endpoint")
            .and_then(Value::as_str)
            .and_then(|s| sanitize_endpoint(s).ok())
            .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string())
    }

    fn save_endpoint(&self, ep: &str) {
        self.host.kv_set("config", &json!({"endpoint": ep}));
    }

    fn info(&self) -> Value {
        json!({
            "name": PLUGIN_NAME,
            "title": "Remote Connect Manager",
            "version": env!("CARGO_PKG_VERSION"),
            "endpoint": self.endpoint,
            "default_endpoint": DEFAULT_ENDPOINT,
            "upstream": "https://github.com/hktalent/remote-connect-manager",
        })
    }
}

impl Plugin for RcmPlugin {
    fn new(host: Host) -> Self {
        let endpoint = Self::load_endpoint(&host);
        RcmPlugin { host, endpoint }
    }

    fn command(&mut self, cmd: &str, args: &[String], _cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "ui" => Ok(ui_bundle()),
            "meta" => Ok(meta()),
            "info" => Ok(self.info()),
            "status" => Ok(json!({
                "endpoint": self.endpoint,
                "default_endpoint": DEFAULT_ENDPOINT,
            })),
            "endpoint" => {
                if let Some(raw) = args.first() {
                    let ep = sanitize_endpoint(raw)?;
                    self.endpoint = ep.clone();
                    self.save_endpoint(&ep);
                    self.host.log("info", &format!("RCM endpoint 更新为 {ep}"));
                    Ok(json!({"endpoint": ep, "saved": true}))
                } else {
                    Ok(json!({"endpoint": self.endpoint}))
                }
            }
            "reset" => {
                self.endpoint = DEFAULT_ENDPOINT.to_string();
                self.save_endpoint(&self.endpoint);
                Ok(json!({"endpoint": self.endpoint, "saved": true}))
            }
            other => Err(format!("RCM 子模块未知命令: {other}（支持 meta / info / status / endpoint [url] / reset / ui）")),
        }
    }

    fn on_start(&mut self, _cx: &mut Ctx) {
        self.host.log("info", &format!("RCM 子模块已启动（endpoint={}）", self.endpoint));
    }

    fn on_stop(&mut self, _cx: &mut Ctx) {
        self.host.log("info", "RCM 子模块已停止");
    }
}

/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案），随子模块加载出现、卸载消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": PLUGIN_NAME,
        "order": 50,
        "icon": "🖥️",
        "title": {"zh": "远程连接管理", "en": "Remote Connect Manager"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}

stardust_sdk::export_plugin!(RcmPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation() {
        assert_eq!(sanitize_endpoint(" http://127.0.0.1:8088/ ").unwrap(), "http://127.0.0.1:8088");
        assert_eq!(sanitize_endpoint("https://rcm.example.com").unwrap(), "https://rcm.example.com");
        assert!(sanitize_endpoint("").is_err());
        assert!(sanitize_endpoint("javascript:alert(1)").is_err());
        assert!(sanitize_endpoint("file:///etc/passwd").is_err());
        assert!(sanitize_endpoint("http://").is_err());
        assert!(sanitize_endpoint("http://a b/c").is_err());
        assert!(sanitize_endpoint("http://x\"><script>").is_err());
        assert!(sanitize_endpoint(&format!("http://h/{}", "a".repeat(400))).is_err());
    }

    #[test]
    fn meta_has_description() {
        let m = meta();
        assert_eq!(m["name"], "rcm");
        assert!(m["description"]["zh"].as_str().unwrap().contains("Remote Connect Manager"));
        assert!(m["description"]["en"].as_str().unwrap().contains("Remote Connect Manager"));
        assert_eq!(m["upstream"], "https://github.com/hktalent/remote-connect-manager");
        assert_eq!(m["default_loaded"], false);
        for k in ["title", "icon", "category", "tags", "version", "license"] {
            assert!(!m[k].is_null(), "missing meta field {k}");
        }
    }

    #[test]
    fn ui_bundle_shape() {
        let u = ui_bundle();
        assert_eq!(u["id"], "rcm");
        assert!(u["html"].as_str().unwrap().contains("rcm-frame"));
        assert!(u["js"].as_str().unwrap().contains("rcmLoad"));
        assert!(u["i18n"]["zh"]["rcm.title"].is_string());
        assert!(u["i18n"]["en"]["rcm.title"].is_string());
    }
}
