#!/usr/bin/env python3
"""Feature-catalog coverage gate + UI/behavior contract checks.

Validates:
  1. docs/catalog/*.md each list >= 200 unique feature items with valid IDs,
     coverage tags ([A]/[M]/[G]) and required quality dimensions.
  2. Structural/regression contracts for features recently fixed/added:
     - creator-owned channels are exempt from auto-delete (social)
     - per-message TTL rendered as countdown clock ring with number inside (social UI)
     - TTL popover uses fixed positioning (not clipped by overflow:hidden)
     - topbar manual refresh replaced by auto-refresh countdown clock (core UI)
     - attach hint is a tooltip on the + button, not a separate line
     - demo auto-update watcher + launchd installer exist
Run: python3 bench/test_feature_catalog.py
"""
import json, re, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MODULES = {
    "core": ("C", "主程序"),
    "social": ("S", "加密聊天"),
    "sync": ("Y", "文件同步"),
    "tunnel": ("T", "内网穿透"),
    "assist": ("A", "远程协助"),
    "dedup": ("D", "重复文件清理"),
    "mplay": ("P", "音频组合播放器"),
    "rcm": ("R", "远程连接管理"),
}
DIMENSIONS = ["正确性", "性能", "安全", "脆弱", "易用性", "扩展性", "创新"]

def check_catalog():
    errors = []
    summary = []
    for mod, (prefix, label) in MODULES.items():
        p = ROOT / "docs" / "catalog" / f"{mod}.md"
        if not p.exists():
            errors.append(f"{mod}: missing {p}"); continue
        text = p.read_text(encoding="utf-8")
        items = re.findall(r"^- ([A-Z]\d{3})\s+(.+?)\s+\[([AMG])\]\s*$", text, re.M)
        ids = [i[0] for i in items]
        if len(items) < 200:
            errors.append(f"{mod}: only {len(items)} items (<200)")
        bad = [i for i in ids if not i.startswith(prefix)]
        if bad:
            errors.append(f"{mod}: wrong ID prefix {bad[:5]}")
        dup = sorted({i for i in ids if ids.count(i) > 1})
        if dup:
            errors.append(f"{mod}: duplicate IDs {dup[:5]}")
        expected = [f"{prefix}{n:03d}" for n in range(1, len(items) + 1)]
        if sorted(ids) != sorted(expected):
            errors.append(f"{mod}: non-contiguous IDs")
        counts = {k: sum(1 for i in items if i[2] == k) for k in "AMG"}
        for dim in DIMENSIONS:
            if dim not in text:
                errors.append(f"{mod}: missing dimension '{dim}'")
        summary.append((mod, label, len(items), counts["A"], counts["M"], counts["G"]))
    return errors, summary

def check_contracts():
    errors = []
    social = (ROOT / "plugins/social/src/lib.rs").read_text(encoding="utf-8")
    if "i_am_owner" not in social or "c.creator ||" not in social:
        errors.append("social: creator-owned channel auto-delete exemption missing")
    js = (ROOT / "plugins/social/ui/ui.js").read_text(encoding="utf-8")
    if "ttl-ring" not in js or "ttl-num" not in js:
        errors.append("social ui: per-message TTL clock ring markup missing")
    if "String(left)" not in js or "left >= 60 ?" in js:
        errors.append("social ui: TTL number should be raw seconds inside ring (no suffix)")
    css = (ROOT / "plugins/social/ui/ui.css").read_text(encoding="utf-8")
    if "position:fixed" not in css.replace(" ", ""):
        errors.append("social ui: TTL popover must use fixed positioning")
    html = (ROOT / "plugins/social/ui/ui.html").read_text(encoding="utf-8")
    if 'id="chat-tools"' in html or 'class="chat-tools"' in html:
        errors.append("social ui: chat-tools second row should be removed")
    if 'id="btn-attach"' not in html or 'social.attachHint' not in html.split('id="btn-attach"')[1][:400]:
        errors.append("social ui: attach hint must be tooltip on + button")
    if 'data-i="social.attachHint"' in html:
        errors.append("social ui: standalone attach hint line still present")
    web = (ROOT / "crates/core/src/web_ui.html").read_text(encoding="utf-8")
    if 'id="btn-refresh"' in web:
        errors.append("core ui: manual topbar refresh button still present")
    if 'id="auto-refresh-top"' not in web:
        errors.append("core ui: topbar auto-refresh clock missing")
    for rel in ["scripts/demo-autoupdate.sh", "scripts/demo-autoupdate-install.sh", "docs/DEMO_AUTOUPDATE.zh-CN.md"]:
        if not (ROOT / rel).exists():
            errors.append(f"missing {rel}")
    i18n = json.loads((ROOT / "plugins/social/ui/ui.i18n.json").read_text(encoding="utf-8"))
    for lang in ("zh", "en"):
        for key in ("social.autoRefreshTip", "social.clearMsgsTip", "social.soundTip", "social.msgTtlTip"):
            if key not in i18n.get(lang, {}):
                errors.append(f"i18n[{lang}] missing {key}")
    return errors

def main():
    errors, summary = check_catalog()
    print("== feature catalog coverage ==")
    print(f"{'module':<8}{'items':>7}{'[A]':>6}{'[M]':>6}{'[G]':>6}  dimensions-ok")
    total = [0, 0, 0, 0]
    for mod, label, n, a, m, g in summary:
        total[0] += n; total[1] += a; total[2] += m; total[3] += g
        print(f"{mod:<8}{n:>7}{a:>6}{m:>6}{g:>6}  {'ok' if not any(mod in e for e in errors) else 'FAIL'}")
    print(f"{'TOTAL':<8}{total[0]:>7}{total[1]:>6}{total[2]:>6}{total[3]:>6}")
    errors += check_contracts()
    if errors:
        print("\nFAILURES:")
        for e in errors:
            print(" -", e)
        sys.exit(1)
    print("\nall catalog + contract checks passed")

if __name__ == "__main__":
    main()
