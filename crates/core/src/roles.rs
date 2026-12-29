//! 岗位场景模板：把已有能力打包成非技术用户一眼能懂、一键启用的“岗位工作台”。
//! 每个模板只声明所需子模块与最短上手路径，不引入新的权限或网络行为。

use serde_json::{json, Value};

/// 内置岗位模板（zh/en 双语），按“高频刚需 → 越用越离不開”的顺序排列。
pub fn catalog() -> Value {
    json!([
        {
            "id": "it-support",
            "icon": "🛠",
            "name": {"zh": "IT 运维 / 远程支持", "en": "IT & Remote Support"},
            "desc": {"zh": "无需公网 IP、无需端口映射，跨城远程协助同事/客户电脑，顺手管理内网设备。", "en": "Help colleagues or customers across cities without public IPs or port forwarding."},
            "plugins": ["assist", "rcm", "tunnel"],
            "first": {"zh": "启用后点左侧「远程协助」把邀请链接发给对方，或打开「连接管理」保存常用设备。", "en": "Enable, open Remote Assist and send the invite link, or save frequently used devices in Connections."},
            "why": {"zh": "一次配置永久复用，故障时 30 秒连上；设备越攒越多，替换成本越来越高。", "en": "Configure once and reconnect in seconds; saved devices make switching costly."}
        },
        {
            "id": "cross-city-team",
            "icon": "🌉",
            "name": {"zh": "跨城研发 / 项目团队", "en": "Distributed Engineering Teams"},
            "desc": {"zh": "多个城市同时开发：代码/设计稿自动同步、内网测试环境互通、加密群聊存档。", "en": "Sync code and design assets, share internal test services, and keep encrypted team chat across cities."},
            "plugins": ["sync", "tunnel", "social"],
            "first": {"zh": "启用后在同步里添加项目目录，在聊天里建团队频道，在穿透里发布测试服务。", "en": "Add project folders in Sync, create a team channel in Chat, and publish test services in Tunnel."},
            "why": {"zh": "同步、审批入群、历史消息补发和版本回滚形成团队资产，迁移等于重建全部协作流程。", "en": "Versioned sync, approved membership and backfilled history become team assets that are painful to rebuild elsewhere."}
        },
        {
            "id": "creative-media",
            "icon": "🎬",
            "name": {"zh": "设计 / 影视 / 新媒体", "en": "Design, Video & Media"},
            "desc": {"zh": "大文件素材跨设备/跨城市同步，自动压缩与块级增量，多路音频组合播放与试听。", "en": "Large media sync with compression and block-level deltas, plus multi-track audio playback."},
            "plugins": ["sync", "mplay", "dedup"],
            "first": {"zh": "启用后在同步里添加素材目录；在音频播放器里拖入多个音轨组合播放。", "en": "Add asset folders to Sync; drop several audio tracks into the player to combine them."},
            "why": {"zh": "素材版本历史 + 去重节省磁盘 + 高速直连，素材越多越省时间与空间。", "en": "Version history, dedup savings and fast direct transfers compound as the library grows."}
        },
        {
            "id": "admin-hr",
            "icon": "📋",
            "name": {"zh": "行政 / 人事 / 财务", "en": "Admin, HR & Finance"},
            "desc": {"zh": "把制度文件、模板、报表安全发给员工或候选人，频道入群需审批，历史消息新人可补齐。", "en": "Distribute policies, templates and reports securely; channel joins need approval and newcomers receive history."},
            "plugins": ["social", "sync", "tunnel"],
            "first": {"zh": "启用后在聊天里创建部门频道（开启入群审批），用同步发布共享文件夹。", "en": "Create a department channel with join approval, and publish shared folders with Sync."},
            "why": {"zh": "成员审批、只读公告、撤回、审计日志满足合规；文件与沟通留痕不可轻易替代。", "en": "Approval, read-only notices, recall and audit logs meet compliance needs and keep records in one place."}
        },
        {
            "id": "sales-consulting",
            "icon": "🤝",
            "name": {"zh": "销售 / 咨询 / 客户交付", "en": "Sales, Consulting & Delivery"},
            "desc": {"zh": "给客户发一个链接就能演示内网系统或远程协助，无需改防火墙；资料加密传输。", "en": "Share a link to demo an internal system or assist a client without firewall changes; files stay encrypted."},
            "plugins": ["tunnel", "assist", "social"],
            "first": {"zh": "启用后在穿透里把本地演示服务生成访问地址发给客户，也可发起远程协助。", "en": "Expose a local demo service in Tunnel and send the address, or start Remote Assist."},
            "why": {"zh": "客户零安装、每次交付沉淀联系人/服务模板，形成可复用的交付资产。", "en": "Zero install for clients; contacts and service templates accumulate into reusable delivery assets."}
        },
        {
            "id": "field-engineer",
            "icon": "📡",
            "name": {"zh": "驻场 / 制造 / 外勤工程师", "en": "Field & Manufacturing Engineers"},
            "desc": {"zh": "在无公网、受限网络场所也能互相发现并直连，传日志/图纸、远程看现场屏幕。", "en": "Discover and connect even on restricted or offline networks to exchange logs/drawings and view screens remotely."},
            "plugins": ["sync", "assist", "tunnel"],
            "first": {"zh": "启用后同一局域网自动发现设备；跨网时通过公共中继建立连接。", "en": "Devices on the same LAN are discovered automatically; across networks a relay is used."},
            "why": {"zh": "弱网/内网环境多协议自动择优保持可用，现场越偏远越显价值。", "en": "Automatic protocol selection keeps it usable on poor or private networks where other tools fail."}
        },
        {
            "id": "freelancer",
            "icon": "🧑‍💻",
            "name": {"zh": "自由职业 / 个人工作室", "en": "Freelancers & solo studios"},
            "desc": {"zh": "家里和工作室电脑自动同步，重复素材一键清理，音频/视频随手传输。", "en": "Keep home and studio machines in sync, clean duplicates in one click, and move media effortlessly."},
            "plugins": ["sync", "dedup", "mplay"],
            "first": {"zh": "启用后在同步里添加工作目录，在重复清理里选择磁盘执行扫描。", "en": "Add work folders in Sync and run Duplicate Cleanup on your disks."},
            "why": {"zh": "个人数据完全自持、无订阅费，用越久沉淀的资料越多。", "en": "You own your data with no subscription; value grows with everything you store."}
        }
    ])
}

/// 模板引用的子模块名单（用于测试与前端提示）。
pub fn template_plugins() -> Vec<&'static str> {
    vec!["assist", "rcm", "tunnel", "sync", "social", "mplay", "dedup"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_unique_ids_and_known_plugins() {
        let c = catalog();
        let arr = c.as_array().expect("catalog array");
        assert!(arr.len() >= 6, "need at least 6 role templates");
        let known = template_plugins();
        let mut ids = std::collections::HashSet::new();
        for t in arr {
            let id = t["id"].as_str().unwrap();
            assert!(ids.insert(id.to_string()), "duplicate id {id}");
            for k in ["name", "desc", "first", "why"] {
                assert!(t[k]["zh"].as_str().map(|s| !s.is_empty()).unwrap_or(false), "{id} missing zh {k}");
                assert!(t[k]["en"].as_str().map(|s| !s.is_empty()).unwrap_or(false), "{id} missing en {k}");
            }
            let ps = t["plugins"].as_array().unwrap();
            assert!(!ps.is_empty(), "{id} needs plugins");
            for p in ps {
                assert!(known.contains(&p.as_str().unwrap()), "{id} references unknown plugin {p}");
            }
        }
    }
}
