//! 星尘之网子程序：mplay（自托管媒体库 / 播放器）。
//!
//! 把 <https://github.com/hktalent/mplay> 封装为星尘之网的一个**按需加载**子模块：
//!
//! - mplay 本身是独立的 Go 单二进制媒体服务（默认 `http://127.0.0.1:8737`），本子模块不链接它，
//!   只保存 `endpoint`（宿主 KV）并在星尘之网控制台内以 iframe 嵌入 mplay 的 Web 界面；
//! - 命令：`meta` / `info` / `status` / `endpoint [url]` / `reset` / `ui`；
//! - 默认**不加载**：用户在控制台点击「加载」或执行 `stardust plugin load mplay` 时，才由主程序
//!   按需从 GitHub 发布校验清单 / sdn / P2P 获取并验真后加载。

use serde_json::{json, Value};
use stardust_sdk::{Ctx, Host, Plugin};

pub const PLUGIN_NAME: &str = "mplay";
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8737";

/// 子模块元数据（模块定义至少包含介绍/描述属性）：控制台、`stardust plugin list`、`stardust mplay meta` 共用。
pub fn meta() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "title": {"zh": "mplay 媒体库", "en": "mplay Media Library"},
        "description": {
            "zh": "自托管音视频媒体库与播放器：扫描本地曲库、歌词与字幕匹配、DLNA / OpenSubsonic、多用户、P2P 曲库共享。",
            "en": "Self-hosted audio/video media library and player: library scanning, lyrics/subtitles, DLNA / OpenSubsonic, multi-user, P2P library sharing."
        },
        "icon": "🎵",
        "category": "media",
        "version": env!("CARGO_PKG_VERSION"),
        "upstream": "https://github.com/hktalent/mplay",
        "homepage": "https://m.51pwn.com/",
        "license": "AGPL-3.0",
        "tags": ["media", "music", "video", "player", "dlna", "subsonic", "self-hosted"],
        "default_loaded": false,
        "needs_external_service": true,
        "default_endpoint": DEFAULT_ENDPOINT,
    })
}

/// 校验并规范化 mplay 地址：只允许 http/https，去掉末尾 `/`。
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

pub struct MplayPlugin {
    host: Host,
    endpoint: String,
}

impl MplayPlugin {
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
            "title": "mplay",
            "version": env!("CARGO_PKG_VERSION"),
            "endpoint": self.endpoint,
            "default_endpoint": DEFAULT_ENDPOINT,
            "upstream": "https://github.com/hktalent/mplay",
            "description": meta()["description"],
        })
    }
}

impl Plugin for MplayPlugin {
    fn new(host: Host) -> Self {
        let endpoint = Self::load_endpoint(&host);
        MplayPlugin { host, endpoint }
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
                    self.host.log("info", &format!("mplay endpoint 更新为 {ep}"));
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
            other => Err(format!("mplay 子模块未知命令: {other}（支持 meta / info / status / endpoint [url] / reset / ui）")),
        }
    }

    fn on_start(&mut self, _cx: &mut Ctx) {
        self.host.log("info", &format!("mplay 子模块已启动（endpoint={}）", self.endpoint));
    }

    fn on_stop(&mut self, _cx: &mut Ctx) {
        self.host.log("info", "mplay 子模块已停止");
    }
}

/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案），随子模块加载出现、卸载消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": PLUGIN_NAME,
        "order": 60,
        "icon": "🎵",
        "title": {"zh": "mplay 媒体库", "en": "mplay Media Library"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}

stardust_sdk::export_plugin!(MplayPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation() {
        assert_eq!(sanitize_endpoint(" http://127.0.0.1:8737/ ").unwrap(), "http://127.0.0.1:8737");
        assert_eq!(sanitize_endpoint("https://m.51pwn.com").unwrap(), "https://m.51pwn.com");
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
        assert_eq!(m["name"], "mplay");
        assert!(m["description"]["zh"].as_str().unwrap().contains("媒体库"));
        assert!(m["description"]["en"].as_str().unwrap().contains("media library"));
        assert_eq!(m["upstream"], "https://github.com/hktalent/mplay");
        assert_eq!(m["icon"], "🎵");
        assert_eq!(m["default_loaded"], false);
        for k in ["title", "category", "tags", "version", "license"] {
            assert!(!m[k].is_null(), "missing meta field {k}");
        }
    }

    #[test]
    fn ui_bundle_shape() {
        let u = ui_bundle();
        assert_eq!(u["id"], "mplay");
        assert!(u["html"].as_str().unwrap().contains("mplay-frame"));
        assert!(u["js"].as_str().unwrap().contains("mplayLoad"));
        assert!(u["i18n"]["zh"]["mplay.title"].is_string());
        assert!(u["i18n"]["en"]["mplay.title"].is_string());
    }
}
