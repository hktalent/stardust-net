# Stardust Net — Feature Breakdown & Verification Report

Version under test: 0.8.0 (workspace release build, macOS x86_64; also built/tested for the iroh P2P stack shared by Windows/Linux)
Date: 2026-12-27
Result: **101 / 101 verification items PASS** (core 25, social 21, tunnel 13, sync 17, dedup 11, web console UI 14); `cargo test --workspace --release` **42 / 42 pass**.

## Method

- Every check drives the real release binary (`stardust`) and the real plugin dylibs, not mocks.
- The P2P modules use two fresh nodes (N1/N2, `use_relay=false`, mutually added by ticket) on loopback, with no relay server: all traffic is direct encrypted iroh QUIC; `sdn.51pwn.com` (HTTP 526 before the public demo was deployed) and GitHub raw (404/timeout) were unreachable from the test network, so the P2P update source and the graceful fallback were exercised against the real network conditions.
- The web console is verified by driving headless Chrome over CDP against a fresh node (`stardust web --listen 127.0.0.1:<port>`), asserting DOM state and screenshots.
- A verification case is PASS only when the observable result (JSON output, peer state, file hash/inode, DOM state, exit code) matches the expected behaviour; each case records the command used and the observed evidence.

## Architecture recap (what is verified)

- **Core (main program)**: covenant gate, node identity & tickets, iroh endpoint (P2P gossip + blobs + streams), encrypted transport, peer room state, policy engine (allow-list, resource limits, trust ledger with rewards/penalties, blocklist, distribution switch), plugin host (install/verify/load/unload/update over sdn + GitHub + P2P), local IPC + CLI, embedded web console, shared SDK (the only networking/crypto/storage provider for submodules).
- **Submodules** (dynamic libraries, cannot run standalone, must be loaded by the core): `social`, `tunnel`, `sync`, `dedup`; each ships its own UI bundle, loaded and removed together with the module.

## Defects found and fixed during verification

| # | Defect | Location | Fix | Cases |
|---|---|---|---|---|
| 1 | CLI lacked `plugin unload` (IPC `plugin_unload` already existed) | `crates/core/src/main.rs` | Added `PluginCmd::Unload{name}` and dispatch | c12 |
| 2 | Negative delta in `stardust policy trust <peer> -50` was parsed by clap as a flag | `crates/core/src/main.rs` | `allow_hyphen_values = true` on `Trust.delta` | c08 |
| 3 | `policy.json` failed to deserialize if any Limits field was missing and silently fell back to permissive defaults | `crates/core/src/policy.rs` | `#[serde(default)]` on the six Limits fields; warn on stderr before fallback | c07 / c13 |
| 4 | `peers.json` stored `EndpointAddr` JSON strings, which failed to parse after restart ("ignoring invalid peer ticket"), so saved peers did not reconnect and `peer list` tickets could not be fed to `peer add` | `crates/core/src/runtime.rs`, `crates/core/src/state.rs` | Added `addr_to_ticket()` storing canonical `EndpointTicket` strings; parser accepts legacy JSON and prefers the ticket | c06 / s21 / y17 |
| 5 | sync changes made on a peer while it was `pause`d never converged after `resume` | `plugins/sync/src/lib.rs` | `INDEX_REBROADCAST_MS = 20s` anti-entropy rebroadcast; `resume` sends `hi` with `"resume": true` and rebroadcasts index; `handle_gossip` answers `hi` when `is_new || resume` | y11 |
| 6 | After dedup `--apply`, a rescan still planned `Link` for copies already hard-linked to the keeper (not idempotent) | `plugins/dedup/src/lib.rs` | `same_inode()` (Unix dev+ino) check in `plan()` skips already linked copies | d01 / d10 |

## Verification matrix

### Core (main program) — 25 / 25 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| c01 | Covenant: view full text, summary and consent status | stardust covenant | rc=0 len=729 | ✅ PASS |
| c02 | Daemon refuses to start before the covenant is accepted | stardust daemon on a fresh data dir | rc=1 msg=错误: 尚未同意当前版本《星尘之网社区公约》，请先运行: stardust init | ✅ PASS |
| c03 | init: accept covenant, generate random identity (64-hex node_id), idempotent re-run | stardust init --agree-covenant x2 | node_id=6e94b3135cee9906… len=64 same=True key=True | ✅ PASS |
| c04 | Daemon auto-start + status --json (node id, ticket, relay off, loaded submodules) | plugin load (auto-start) -> status --json | auto_start=True keys=['addr', 'bridges', 'data_dir', 'node_id', 'open_streams', 'peers_online', 'peers_total', 'plugins'] | ✅ PASS |
| c05 | stop: shuts the daemon down | stardust stop | rc=0 still_alive=False | ✅ PASS |
| c06 | Peer management: peer add <ticket>, peer list, discovered peer goes online | N2 peer add N1 ticket -> wait discovery -> peer list | add=True online=True 等待=1.0s list_has_N1=True | ✅ PASS |
| c07 | Policy view: allow-list / limits / distribution toggle / blocklist / trust ledger | stardust policy show | keys=['policy', 'trust'] allowed=['social', 'tunnel', 'sync', 'dedup'] | ✅ PASS |
| c08 | Policy reward & penalty: policy trust +30 / -50 recorded in the trust ledger | policy trust x2 -> policy show | score=-20 ledger_type=dict | ✅ PASS |
| c09 | Policy block / unblock a peer | policy block -> show -> unblock -> show | blocked=True unblocked_after=True | ✅ PASS |
| c10 | P2P plugin distribution switch (policy allow-dist --enable / off by default) | policy allow-dist --enable -> show -> allow-dist -> show | on=True off=True | ✅ PASS |
| c11 | plugin install: copy dylib into plugins/ and register manifest (version/blake3/size) | plugin install x4 -> plugin list | social v0.1.0 size=604072 blake3=2c4695b9d786… | ✅ PASS |
| c12 | Plugin load / unload / reload (plugin load / unload / list) | plugin load social -> list -> unload -> list -> load | load=True list_loaded=True unloaded=True reloaded=True | ✅ PASS |
| c13 | Policy allow-list: a plugin outside allowed_plugins is refused | policy allowed_plugins=[social] -> plugin load sync | rc=1 msg=插件 'sync' 不在策略白名单 allowed_plugins 中 | ✅ PASS |
| c14 | Manifest checksum: tampered dylib is refused | append 1 byte to social dylib -> plugin load social | rc=1 msg=子程序 social 的动态库校验和不匹配（manifest: 2c4695b9d7863136531b8a6086f9855320d24e5684832a793625e97c9891dc5a, 实际: 506e284d4f626f7104 | ✅ PASS |
| c15 | Update from the P2P source at load time: fetch newest version from a peer, verify BLAKE3, install and load | N1 publishes social 0.8.0 -> N2 plugin load social (HTTP sources unreachable) | before=0.1.0 updated_to=0.8.0 from=p2p 0.79s | ✅ PASS |
| c16 | After update the manifest version and checksum are refreshed | read N2 manifest.json | v=0.8.0 blake3=2c4695b9d786… | ✅ PASS |
| c17 | plugin fetch: obtain a submodule over P2P distribution (needs allow_plugin_distribution + peer trust threshold) | N6 policy allow-dist / trust 60 -> plugin fetch <N2> <blake3> social | rc=0 out={
  "blake3": "2c4695b9d7863136531b8a6086f9855320d24e5684832a793625e97c9891dc5a",
  "file": "/tmp/sdv/n6/plugins/libstardust_plugin_social.d | ✅ PASS |
| c18 | Successful distribution rewards the provider trust score (+2) | policy show after plugin fetch | N2 trust=62 | ✅ PASS |
| c19 | plugin fetch is refused when distribution policy is off | N6b default policy (allow_plugin_distribution=false) plugin fetch | rc=1 msg=策略禁止通过 P2P 分发子程序 (allow_plugin_distribution=false) | ✅ PASS |
| c20 | Load-time concurrent multi-source update check: highest version wins (0.5.0/0.6.0 -> 0.6.0), verified and installed | N3 two HTTP source descriptors -> plugin load social | v=0.6.0 from=http sources=[('http', True, '0.5.0'), ('http', True, '0.6.0'), ('p2p', True, None)] 2.72s | ✅ PASS |
| c21 | Already up to date: no re-install when blake3 matches | plugin load social again | checked=True updated=False latest=0.6.0 | ✅ PASS |
| c22 | plugin check-update: check only, do not load | stardust plugin check-update social | checked=True updated=False | ✅ PASS |
| c23 | Default three sources (sdn / GitHub / P2P): graceful fallback to local load when none reachable | N3b default config (real network) -> plugin load social | 3.82s sources=[('sdn', False, 'HTTP 526'), ('github', False, '请求失败: error sending request '), ('p2p', True, '')] | ✅ PASS |
| c24 | Size: submodules are minimal dylibs sharing dependencies provided by the core | stat core binary and 4 plugin dylibs | main=9.20MB social=604KB tunnel=437KB sync=506KB dedup=391KB | ✅ PASS |
| c25 | Submodules do not link network/runtime libraries (networking, crypto, storage all come from the core) | otool -L libstardust_plugin_social.dylib | /Users/51pwn/MyWork/stardust-net/target/release/build/stardust-plugin-social/19f8a63558f13d3a/out/libstardust_plugin_social.dylib / /usr/lib/libSystem.B.dylib | ✅ PASS |

### Anonymous social (social) — 21 / 21 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| s01 | whoami: no registration (node identity is identity), random nickname/gender, 60s auto-delete default, default download dir | social whoami x2 | N1=星尘旅人2963/n N2=星尘旅人1138/n ttl=60 dl=/tmp/sdv/n1/data/social/received | ✅ PASS |
| s02 | Profile: nickname / gender / avatar (uploaded as blob) / discovery rules / download dir / auto-delete seconds | social profile set ... -> show | nick=夜航员 gender=f rules=['星尘', '回声'] ttl=120 avatar_hash=031e4baf983b… dl=/tmp/sdv/dl1 | ✅ PASS |
| s03 | profile --clear-rules clears rules; --auto-delete off disables auto-delete and can be re-enabled | profile set --clear-rules --auto-delete off -> show -> set again | off=True on=True ttl=60 rules=['星尘'] | ✅ PASS |
| s04 | Create a public channel (name + description + accepted attachment kinds) | social channel create ... --receive image,video,audio,file | channel=星尘测试室 public=True topic=54cf91c3d9e7… | ✅ PASS |
| s05 | Public channel discovery: visible via social discover --all on other nodes (name/desc/member count/owner nickname) | N2 social discover --all | found=True desc=暗号：回声验证 owner=夜航员 | ✅ PASS |
| s06 | Discovery rule filter: keyword matches channel name/description/nickname; non-matching channels stay hidden | discover --rule ... / profile rule = ... | hit=['星尘测试室'] miss=[] by_profile=['星尘测试室'] | ✅ PASS |
| s07 | Join a public channel: members visible to each other | N2 channel join -> hi handshake -> channels members | joined=True N1 见到 N2=True N2 见到 N1=True N2 成员=[('fc5c35b3', '夜航员', False), ('fd94ed1a', '(我)', True)] | ✅ PASS |
| s08 | Text message: encrypted P2P channel transport, peer receives (source node/nickname/ts), local flag mine | N1 social send -> N2 social recv | N2 收到=True from=fc5c35b3b397 nick=夜航员 mine=False ts=1798379200530 | ✅ PASS |
| s09 | Send image: detected as image, chunked over P2P, saved on peer with identical sha256 | N1 social send-file photo.png -> N2 recv | send返回=0.02s uploading=True kind=image size=4166 sha256一致=True path=fc5c35-photo.png | ✅ PASS |
| s10 | Send video: detected as video, saved on peer with identical sha256 | N1 send-file clip.mp4 -> N2 recv | send返回=0.04s uploading=True kind=video size=30012 sha256一致=True path=fc5c35-clip.mp4 | ✅ PASS |
| s11 | Send voice/audio: detected as audio, saved on peer with identical sha256 | N1 send-file voice.m4a -> N2 recv | send返回=0.02s uploading=True kind=audio size=12003 sha256一致=True path=fc5c35-voice.m4a | ✅ PASS |
| s12 | Send generic file: detected as file, saved on peer with identical sha256 | N1 send-file report.pdf -> N2 recv | send返回=0.02s uploading=True kind=file size=20009 sha256一致=True path=fc5c35-report.pdf | ✅ PASS |
| s13 | Large file (6MB): send-file returns immediately (async upload), concurrent chunked transfer, peer receives complete file | N1 send-file big.bin(6MB) -> timing -> N2 recv sha256 | 返回耗时=0.02s send返回=0.02s uploading=True kind=file size=6291456 sha256一致=True path=fc5c35-big.bin | ✅ PASS |
| s14 | Channel receive filter: --receive none drops all attachments (text still delivered) | N2 channel create --receive none -> N1 text+image -> N2 recv | 文字到达=True 图片附件被接收=0 | ✅ PASS |
| s15 | Anonymous channel: created with random token, joined by token, hidden from public discovery, nicknames shown as pseudonyms | N1 channel create --anon -> N2 channel join --token ... --name ... | label=anon-7882a674 token=7882a674… joined=True recv_nick=匿·8c5607c4 未进入发现=True | ✅ PASS |
| s16 | Auto-delete messages: countdown from receipt (set to 6s for the test), removed locally when expired | N1 profile set --auto-delete 6 -> send -> recv -> wait for removal | 发送后可见=True 到期消失=True | ✅ PASS |
| s17 | One-click clear messages: clear one channel / clear --all clears every channel | social clear <ch>；send to two channels -> social clear --all | 指定频道 cleared=2 剩余=0；全部 cleared=2 剩余=0 | ✅ PASS |
| s18 | Leave a channel: removed locally at once; peers drop the member count on bye | N2 channel leave -> N2/N1 channels | left=True N1_members_online=0 | ✅ PASS |
| s19 | Event subscription: stardust subscribe social/ --raw streams social/message JSON lines live | N2 subscribe social/ --raw -> N2 sends -> read event stream | {"payload":{"channel":"静默文件室","from":"fd94ed1af2aa469b87702429b620f33d21c8d3312ad5ad990090ac08d7b04617","mine":true,"nickname":"星尘旅人1138","text":"订阅测试消息","ts_ms":17983792 | ✅ PASS |
| s20 | When every other member goes offline (45s member TTL) the channel is auto-deleted after a 60s grace period and stops broadcasting | N1+N2 channel -> stop N2 daemon -> poll N1 channels until gone | seen=True 自动删除=True 耗时=104s | ✅ PASS |
| s21 | After daemon restart saved tickets reconnect peers automatically (channel handshake / messaging resumes) | stop & restart N2 daemon -> peer list online -> N1 creates channel -> N2 joins | 自动重连=True 成员互见=True | ✅ PASS |

### Local service tunnel (tunnel) — 13 / 13 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| t01 | expose public service: name = custom string + 6-digit unique number, txxx:// address, broadcast by default | tunnel expose 127.0.0.1:52061 --name xnxbbhsf --kind web | name=xnxbbhsf.456406 kind=web public_url=txxx://xnxbbhsf.456406 broadcast=True | ✅ PASS |
| t02 | expose defaults: prefix svc + inferred kind from port (22 ssh/3389 rdp/3306 db/9999 tcp), default title "name (target)" | tunnel expose 127.0.0.1:{22,3389,3306,9999} | 22→ssh(svc.534624); 3389→rdp(svc.537237); 3306→db(svc.609746); 9999→tcp(svc.669883) | ✅ PASS |
| t03 | expose argument validation: invalid custom string, over-long name, missing port all rejected | tunnel expose ... --name <bad> | 中文:1 超长:1 无端口:1 | ✅ PASS |
| t04 | expose --private: private services are not broadcast (only holder of name+node id can reach them) | tunnel expose ... --name secret --private | name=secret.517442 broadcast=False private=True | ✅ PASS |
| t05 | Service discovery: any node sees public services in tunnel services; private ones are hidden | N2 tunnel services | found=True title=内网Web演示 node=fc5c35b3b397 私有未泄漏=True | ✅ PASS |
| t06 | Forward proxy: tunnel open txxx://<name> creates a local listener; HTTP requests are relayed over encrypted P2P to the LAN web service | N2 tunnel open txxx://<name> --listen 127.0.0.1:0 -> GET http://... -> 200 | listen=127.0.0.1:52131 req_id=br-xnxbbhsf.456406-1798379417784 响应含令牌=True body=<html><body>tunnel-ok de3191cf8d39 path=/hello?x=1</body></h | ✅ PASS |
| t07 | Private service access: not discoverable, tunnel open <name> --peer <node> connects directly | N2 tunnel open secret.xxx --peer <N1> -> GET 200 | listen=127.0.0.1:52134 响应含令牌=True body=<html><body>tunnel-ok de3191cf8d39 path=/p</body>< | ✅ PASS |
| t08 | open on an undiscovered service is refused with a message | tunnel open nosuch.123456 | rc=1 msg=未发现公开服务 nosuch.123456（可能已下线/过期；私有服务请用 --peer <节点ID>） | ✅ PASS |
| t09 | Arbitrary TCP forwarding: local listener relayed over encrypted P2P to the peer TCP service, bytes identical both ways | N1 expose ... --kind tcp -> N2 open -> socket ping | listen=127.0.0.1:52149 收到=b'ECHO:ping-de3191cf8d39' | ✅ PASS |
| t10 | Database service mapping (kind=db): connecting to the local listener reaches the LAN database port | N1 expose ... --name pgsql --kind db -> N2 open -> read greeting | listen=127.0.0.1:52160 问候=b'DB-HELLO de3191cf8d39\n' | ✅ PASS |
| t11 | Bridge management: services.bridges lists forwarders; tunnel close <req_id> closes the local listener | N2 tunnel services -> close <req_id> -> services + connect test | bridges含监听=True close_rc=0 端口已关闭=True bridges剩余=3 | ✅ PASS |
| t12 | Bidirectional peering: N2 exposes, N1 discovers and opens (no central server) | N2 expose --name fromn2 -> N1 discover -> N1 open -> GET 200 | N1_remote含N2服务=True listen=127.0.0.1:52173 body=<html><body>tunnel-ok de3191cf8d39 path=/r</body></html> | ✅ PASS |
| t13 | unexpose: remove locally and broadcast offline (svc_off) to peers | N1 tunnel unexpose <name> -> N2 services | removed=xnxbbhsf.456406 N2 远端列表已移除=True | ✅ PASS |

### Work sync (sync) — 17 / 17 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| y01 | sync add validation: missing secret / secret shorter than 6 / nonexistent dir all rejected | sync add missing/--secret 123/nonexistent | 无密码:1 短密码:1 无目录:1 | ✅ PASS |
| y02 | sync add: register a sync folder (id + password-derived topic, password never stored; --ignore rules) | sync add <dir> --id proj --secret <pw> --ignore *.log,cache/ | id=proj topic=97563cc753dc18fc… enabled=True password_source=命令行 --secret | ✅ PASS |
| y03 | First scan: index files and skip default ignores (.git/node_modules/.DS_Store/.tmp) and custom ignores (*.log, cache/) | sync status / sync list | files=4 bytes=307233 ignore=['*.log', 'cache/'] (期望 4 个文件) | ✅ PASS |
| y04 | Two devices with the same id+password derive the same topic and discover each other online (peers_online) | sync add <B> --id proj --secret <pw> -> status peers_online | topic相同=True N1见N2=True N2见N1=True | ✅ PASS |
| y05 | Initial sync (N1->N2): files/subdirs/binary/0-byte file arrive intact with matching sha256; ignored files not sent | N1 presets files -> N2 add -> wait and verify | 全部一致=True 忽略文件泄漏=[] N2 files=4 bytes=307233 | ✅ PASS |
| y06 | Reverse sync (N2->N1): new files flow back automatically | create from-b.txt in syncB -> wait for syncA/from-b.txt | 到达且一致=True | ✅ PASS |
| y07 | Modification sync: one side updates a file -> peer is overwritten with the newer version | N1 rewrites hello.txt -> wait for N2 update | N2 内容已更新=True | ✅ PASS |
| y08 | Deletion sync: delete on one side -> tombstone broadcast -> peer deletes local file (tombstones counter) | N1 deletes file -> wait -> status | N2已删除=True N1 tombstones=1 N2 tombstones=1 | ✅ PASS |
| y09 | Conflict handling: both sides edit the same file -> local copy kept as name.conflict-<ts>.ext, main file takes newer version and keeps syncing | concurrent edits on both nodes -> wait for conflict copy | N2冲突副本=conflict.conflict-1798379664.txt 主文件=from-n1-newer | ✅ PASS |
| y10 | Large file sync (3MB binary) over iroh blobs in chunks, saved with identical sha256 | N1 writes big3m.bin -> wait -> verify sha256 | 一致=True 耗时=5.0s | ✅ PASS |
| y11 | Pause/resume sync: pause stops send+receive (enabled=false), resume catches up automatically | N2 sync pause proj -> N1 new file -> resume -> wait arrival | 暂停时enabled=False 暂停期间未同步=True resume后补齐=True | ✅ PASS |
| y12 | sync now [dir id]: force a scan and broadcast | sync now proj | results=[{'id': 'proj', 'uploaded': 0}] | ✅ PASS |
| y13 | Status query: files/tombstones/bytes/peers_online/waiting_downloads/last_scan_ms, scan interval 4s | sync status | keys=['bytes', 'enabled', 'files', 'id', 'last_scan_ms', 'path', 'peers_online', 'tombstones', 'waiting_downloads'] scan_interval_s=4 | ✅ PASS |
| y14 | Sync event subscription: stardust subscribe sync/ streams sync/event (peer_online/downloaded/deleted) | N2 subscribe sync/ --raw -> N1 creates file -> read stream | {"payload":{"action":"downloaded","folder":"proj","path":"event.txt","size":12},"topic":"sync/event"} | ✅ PASS |
| y15 | Password isolation: same folder id with a different password -> different topic, peer never discovered, no files received | N8 sync add --id proj --secret wrong-pass-999 -> wait 10s -> status | topic不同=True peers_online=[] 目录文件=[] | ✅ PASS |
| y16 | Remove a sync folder: sync remove stops syncing and keeps local files | N2 sync remove proj -> list + check local files | removed=proj 剩余目录=0 本地文件保留=True | ✅ PASS |
| y17 | Restart persistence: sync folders, index and enabled state survive a daemon restart and keep working | restart N1 daemon -> sync list / status proj | folders=['proj'] files=10 enabled=True | ✅ PASS |

### Duplicate cleanup (dedup) — 11 / 11 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| d01 | Default dry-run: print the cleanup plan (planned / items with reasons) without touching any file | dedup scan <work> (no --apply) | mode=dry-run planned=10 applied=0 原文件inode未变=True 条目含空文件/临时/失效链接/硬链接原因=True | ✅ PASS |
| d02 | On-demand hashing: only normal files whose size appears more than once are content-hashed (3 duplicates + 2 same-size different-content = 5) | dedup scan <work> | scanned_files=14 hashed_files=5 planned=10 | ✅ PASS |
| d03 | --apply dedup: keep one real copy (default keep oldest), replace others with hard links to it (same inode) | dedup scan <work> --apply | planned=10 applied=10 failed=0 硬链接数=2 同inode=True 保留真身=a/doc.txt freed_bytes=24 | ✅ PASS |
| d04 | Delete = move to trash: 0-byte files, temp/backup files and broken symlinks go to trash; valid symlinks, unique files and .git stay | inspect <work> and trash dir after scan | 回收站含=['.DS_Store', 'Thumbs.db', 'backup.bak', 'draft.tmp', 'empty.txt', 'link-broken', 'script.pyc', '~$report.docx'] 有效符号链接保留=True 真身保留=True | ✅ PASS |
| d05 | Keep policy --keep: newest keeps the latest mtime, path keeps the lexicographically first path, invalid value is an error | dedup scan <dir> --apply --keep newest|path|bogus | newest保留=z-new.txt(True) path保留=a.txt(True) 非法策略rc=1 | ✅ PASS |
| d06 | Config persistence: dedup config --trash sets a custom trash dir and saves it; later scans use it by default | dedup config --trash <T2> -> config -> scan --apply | 配置=True 结果trash_dir=/tmp/sdv/dd/trash2 文件入回收站=True | ✅ PASS |
| d07 | Scan skips the trash dir itself and the plugin data dir (never cleans inside the trash) | dedup scan <D5> --trash <D5>/inner-trash | planned=1 命中=['real-empty.txt'] | ✅ PASS |
| d08 | Multi-root scan: one scan accepts several directories; a nonexistent directory is an error | dedup scan <A> <B>; dedup scan <missing> | planned=2 不存在目录rc=1 | ✅ PASS |
| d09 | Complete result fields: mode/scanned_files/hashed_files/planned/applied/failed/freed_bytes/trash_dir/items | dedup scan JSON field check | keys=['applied', 'failed', 'freed_bytes', 'hashed_files', 'items', 'mode', 'planned', 'scanned_files', 'trash_dir'] | ✅ PASS |
| d10 | Idempotent re-run: after --apply a rescan no longer plans already hard-linked copies | dedup scan <work> after --apply | 再次扫描 planned=0 仍计划硬链接=False | ✅ PASS |
| d11 | Submodule ships its own UI bundle: dedup ui returns html/css/js/i18n (loaded/unloaded with the module) | stardust dedup ui | id=dedup html_len=1630 keys=['css', 'html', 'i18n', 'icon', 'id', 'js', 'order', 'title'] | ✅ PASS |

### Web console UI — 14 / 14 PASS

| ID | Capability | How it was verified | Observed result | Result |
|---|---|---|---|---|
| u01 | Console home renders daemon running status and navigation (Dashboard/Policy/Settings) | headless Chrome opens fresh console 1440x900 (ui-dash.png) | {"view":"dash","title":"Stardust Net · Console","navs":["dash","tunnel","sync","dedup","policy","config"],"h1":"Dashboard"} | ✅ PASS |
| u02 | Shared site-links footer is fixed at the bottom, always visible and floats above content | check footer computed style fixed / bottom / link count, re-check after scroll | {"o":{"pos":"fixed","bottom":0,"h":40,"links":9,"text":"选股策略\n高匿聊天\n智见股市\nAI Tags\n见到你\n音乐\n噪声采集\n关于\nGitHub"},"o2":{"pos":"fixed","visible":true}} | ✅ PASS |
| u03 | Bilingual UI: defaults to browser/system language, one click switches all copy | toggleLang() twice, compare <html lang> and page title | {"L0":{"lang":"en","t":"Dashboard","appLang":"en"},"L1":{"lang":"zh-CN","t":"仪表盘"},"L2":{"lang":"en","t":"Dashboard"}} | ✅ PASS |
| u04 | Dashboard shows 4 submodule cards (name/version/loaded state/action button) | read .pcard cards and state.plugins | {"cards":[{"name":"social","btn":"Load","loaded":false},{"name":"tunnel","btn":"Unload","loaded":true},{"name":"sync","btn":"Unload","loaded":true},{"name":"dedup","btn":"Unload","loaded":true}],"plugins":[{"n":"social","l":false},{"n":"tunnel","l":true},{"n":"sync","l":true},{"n":"dedup","l":true}]} | ✅ PASS |
| u05 | Clicking Load on a card: button enters checking state, checks sdn/GitHub/P2P then loads and adds the module nav entry | click social Load, poll disabled state / state.pluginUi / toast (ui-loaded.png) | {"before":{"loaded":false,"nav":false},"during":{"btn":"⏳ Checking…","disabled":true},"after":{"loaded":true,"ui":true,"nav":true,"toasts":["social loaded (checked sdn / GitHub / P2P, already up to date)"]}} | ✅ PASS |
| u06 | Social UI is supplied by the submodule: 4 icon buttons + 4 floating panels (all collapsed by default), chat fills the area | enter social view, count #sd-rail .rail-btn, .sd-modal open, chat width (ui-social.png) | {"rail":4,"mods":4,"open":0,"chatW":1076,"inputBottom":null,"view":true} | ✅ PASS |
| u07 | After unloading a submodule its UI, nav and view are removed and unreachable (falls back to dashboard) | click social Unload, check state/nav/view DOM, nav('social') falls back | {"afterUnload":{"loaded":false,"ui":false,"view":false,"nav":false},"navAfterUnload":{"view":"dash","cur":"view-dash"}} | ✅ PASS |
| u08 | Loading tunnel renders its own view (expose form / list) from the submodule UI bundle | load tunnel, enter view (ui-tunnel.png) | {"ui":true,"view":true,"active":"view-tunnel","text":"Expose a local service\nMap a LAN service to name.number (txxx://…)\nTarget host:port (LAN IP/port, e.g. 172.26.90.66:8879)\nCustom label (lowercase letters/digits","inputs":11} | ✅ PASS |
| u09 | Loading sync renders its own view (sync folders / password / status) | load sync, enter view (ui-sync.png) | {"ui":true,"view":true,"active":"view-sync","text":"Add a sync folder\nDevices with the same folder ID + password sync with each other (password is never stored; it only derives the encrypted topic)\nLocal folder p","inputs":6} | ✅ PASS |
| u10 | Loading dedup renders its own view (scan dirs / dry-run / apply) | load dedup, enter view (ui-dedup.png) | {"ui":true,"view":true,"active":"view-dedup","text":"Duplicate / empty / temp file cleanup\nIdentical files keep one real copy and the rest become hard links; empty and temp files go to trash\nFolders to clean (one ","inputs":4} | ✅ PASS |
| u11 | Policy page can view and edit trust scores / allow-list / limits / network switches | enter policy page, count inputs and copy (ui-policy.png) | {"active":"view-policy","text":"Basic policy\nApplied immediately (policy.json)\nSubmodules allowed to load (others are rejected)\nsocial\ntunnel\nsync\ndedup\nAllow P2P submodule distribution\nAccept inbound application streams (service tunnel)\nMin trust for distribution\nBan threshold (below is denied)\nInitial trust\nSave basic policy\nResource limits\nUnits: bytes / count\nMax blob size (default 8 GiB = 8589934592)\nMax gossip message (default 1 MiB = 1048576)\nMax attachment (default 2 GiB)\nMax sync file (default 8 GiB)\nConcurrent streams per peer (default 64)\nStream opens per peer pe | ✅ PASS |
| u12 | Settings page can view and save runtime settings (listen, relay, update sources...) | enter settings page, count inputs (ui-config.png) | {"active":"view-config","inputs":5,"text":"Node settings\nconfig.json\nUse public relay and address discovery (N0); when off, direct connections only and tickets must be added manually\nALPN prefix\nBootstra"} | ✅ PASS |
| u13 | Switching language updates both core and loaded submodule navigation/UI copy | compare core + plugin nav labels before/after toggleLang() | {"n1":["◈仪表盘","⇄本地服务转发","⟳工作成果同步","✦重复文件清理","🛡策略库","⚙节点参数"],"n2":["◈Dashboard","⇄Service Tunnel","⟳Work Sync","✦Duplicate Cleanup","🛡Policy","⚙Node Settings"]} | ✅ PASS |
| u14 | No uncaught JS exception in the browser console during the whole flow | count Runtime.exceptionThrown in the CDP session | errors=[] | ✅ PASS |

## Reproduce

```bash
cargo build --release -p stardust-net -p stardust-plugin-social -p stardust-plugin-tunnel -p stardust-plugin-sync -p stardust-plugin-dedup
cargo test --workspace --release
# fresh node, offline dedup checks (no daemon needed)
stardust --data-dir /tmp/sd-demo init --agree-covenant
stardust --data-dir /tmp/sd-demo plugin install target/release/libstardust_plugin_dedup.dylib
stardust --data-dir /tmp/sd-demo dedup scan /path/to/dir            # dry-run
stardust --data-dir /tmp/sd-demo dedup scan /path/to/dir --apply    # keep one, hard-link the rest, trash empty/temp/broken links
# web console
stardust --data-dir /tmp/sd-demo web --listen 127.0.0.1:9471 --no-open --token <token>
```

## Notes

- Sizes in this build: core binary ≈ 9.2 MB; submodule dylibs social ≈ 604 KB, tunnel ≈ 437 KB, sync ≈ 506 KB, dedup ≈ 391 KB; no submodule links iroh/tokio/rustls/reqwest.
- All names, tickets, passwords and paths in this report are synthetic test values.
- Platform scope: stage 1 is Windows/macOS/Linux on the shared Rust + iroh codebase (verified on macOS x86_64 here); mobile targets are stage 2.
- Post-verification: `https://sdn.51pwn.com` now serves the live demo (landing page, console, and the `/stardust/plugins/{name}/{platform}.json` distribution index). A fresh node configured with only that source downloaded, verified (BLAKE3) and loaded `social`; the demo stack is `deploy/demo/docker-compose.yml`.

## Quality nodes, directory push, channel cache, upgrade anti-forgery (this round)

| ID | Check | How | Result |
| --- | --- | --- | --- |
| q01 | Scoring, quality threshold, weighted routing, directory/release cache, ping/pong | `cargo test --release -p stardust-net` (quality.rs unit tests) | ✅ PASS |
| q02 | GitHub `checksums.json` parsing, Ed25519 signature check, tag/version match, refusal when manifest missing, executable replacement | `cargo test --release -p stardust-net` (upgrade.rs tests against a loopback fake GitHub API) | ✅ PASS |
| q03 | Submodule updates require the GitHub manifest (sdn / P2P descriptors are only download hints) | `plugin_update.rs` rewrite + full `cargo test --release --workspace` | ✅ PASS (52 tests) |
| q04 | Quality node A caches the active-node directory; newly online B receives quality announcement + directory | `scripts/e2e_smoke.sh` step 7 | ✅ PASS |
| q05 | B obtains and persists the public channel cache via `cache_req` / `cache` / `cache_diff` (`kv/social.json → chan_cache`) | same + `stardust quality --json` → `channels_cached` | ✅ PASS |
| q06 | Missing `checksums.json` or mismatching hashes refuse the upgrade (anti-forgery) | `scripts/e2e_smoke.sh` step 8 (local fake GitHub API) | ✅ PASS |
| q07 | `scripts/release.sh` writes `checksums.json` and signs it with Ed25519 (`checksums.json.sig`) | run with `--sign` and a throwaway synthetic seed | ✅ PASS |
| q08 | Re-entrant quality mutex in `status_view` froze IPC (regression) | compute routing before locking; `peers` / `status` / `quality_status` IPC verified | ✅ Fixed & verified |

Reproduce: `STARDUST_UPDATE_CHECK=0 bash scripts/e2e_smoke.sh target/release/stardust`

## Design-review follow-up (round 2)

| ID | Gap found | Fix | Verification |
| --- | --- | --- | --- |
| d01 | A fresh node counted its own RTT as 0 ms (240 free points), so any new node cleared the 600 threshold | Self score now uses the "unknown RTT" baseline; added `min_uptime_s` (default 3600 s) seniority gate | `quality::tests::trust_floor_blocks_negative_trust_quality_claims` ✅ |
| d02 | A node with negative trust could still claim quality status | Added `min_trust` (default 0); single `is_quality_with_trust(score, trust, uptime_s, cfg)`; adjustable via `--min-trust` CLI and `quality_set` | same ✅ |
| d03 | `quality.json` directory grew without bound and kept stale entries | `prune_directory`: 10-minute TTL, keeps quality → score → recency, hard cap 128 / `max_dir×4`, run on insert and before save | `quality::tests::prune_directory_drops_stale_and_bounds_size` ✅ |
| d04 | Any node could send a `dir` message and poison the directory | `dir` accepted only from a known quality peer or matching a local `dir_req` nonce (60 s); entries normalized (score/version/platform) | e2e step 7 directory push still passes ✅ |
| d05 | A submodule update that fails to load left the submodule bricked | `plugin_load` backs up the library and manifest before updating and restores + reloads on failure (`rolled_back: true`) | `cargo check` + code-path review ✅ |
| d06 | Console had no UI for quality node / directory / core upgrade | New "Quality & Upgrade" view (thresholds, directory table, peer quality table, release info, check/apply buttons), bilingual | Temp node: `/` HTML contains `view-net`; `quality_status`/`directory`/`release_info`/`quality_set(min_trust)` RPC all answered ✅ |

## Release automation & LAN multi-user instance (round 3)

| ID | Requirement / gap | Implementation | Verification |
| --- | --- | --- | --- |
| i01 | Pushing a `v*` tag must build and publish Windows / macOS / Linux desktop + CLI editions and Docker automatically | `.github/workflows/release.yml`: `resolve` → `build` matrix (ubuntu-22.04, ubuntu-24.04-arm, macos-15-intel, macos-15, windows-latest) → `docker` (QEMU + Buildx, linux/amd64 + linux/arm64 → GHCR, optional Docker Hub) → `release` (aggregates artifacts, writes 25-entry `checksums.json`, optional Ed25519 `.sig`, creates GitHub Release); per-platform packaging in `scripts/ci-package.sh` | YAML parses (`ruby -ryaml`); `ci-package.sh` dry-run with the real x86_64 macOS release binaries produced `stardust-x86_64-apple-darwin` + 4 canonical plugin dylibs + CLI `.tar.gz` + `星尘之网.app.zip`; simulated Linux/Windows staging produced all archives with expected layout; the manifest generator extracted from the workflow emitted schema-1 `checksums.json` with 5 core platforms × (core + 4 plugins), accepted by `upgrade.rs::TrustManifest` field-for-field ✅ |
| i02 | Docker edition must let many LAN users share one instance | `stardust web --lan` (+ `STARDUST_WEB_ALLOW_LAN`), token registry `web_users.json` via `stardust web-user add|list|remove`, ephemeral `STARDUST_WEB_USERS`, role check on `/api/rpc` (`ADMIN_RPC_CMDS` → 403), constant-time token comparison, 150 ms delay on bad tokens; `deploy/demo/entrypoint.sh` honours `STARDUST_WEB_TOKEN`/`STARDUST_WEB_LISTEN`/`STARDUST_WEB_ALLOW_LAN`; `deploy/docker/docker-compose.yml` publishes 9787 with healthcheck | Real binary, 127.0.0.1:18961/18963 and LAN IP :18964/:18965: `/api/health` no token 200; `status` as alice 200; `config_set` and `plugin_load` as alice 403 (`权限不足：用户 alice 无权执行 …`); `config_set` as admin-role bob and as startup admin token 200; SSE `/api/events?token=` 200; wrong token 401; removed alice token 401 immediately; env users carol 403 / dave 200; listener on 0.0.0.0 **without** `--lan`: loopback 200, LAN IP connection reset; **with** `--lan`: LAN IP + valid token 200, wrong token 401 ✅ |
| i03 | macOS desktop release must be a self-contained app | `scripts/make-macos-app.sh` embeds `stardust` and all `libstardust_plugin_*.dylib` into `Contents/MacOS`; launcher resolves paths relative to itself; `APP_DIR` / `APP_NAME` / `STARDUST_VERSION` overridable | `ci-package.sh` built `星尘之网.app.zip` with `ditto`; `unzip -l` lists `Contents/MacOS/stardust`, the 4 plugin dylibs and `launch-stardust-web` ✅ |
| i04 | LAN compose healthcheck must work in the slim image | Runtime image installs `curl`; compose healthcheck uses `curl -fsS http://127.0.0.1:9787/api/health` (the slim image has no `wget`) | Dockerfile/compose reviewed; `/api/health` returns 200 without a token ✅ |

## On-demand modules, rcm submodule, installers, design review (round 4)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| j01 | No submodule may be loaded by default; loading must fetch on demand via P2P / GitHub / quality nodes and verify against the GitHub release | `config.rs::default_plugins()` → empty; `plugin_list` exposes the built-in catalog (`social,tunnel,sync,dedup,rcm`) with `available:true`; web console enables **Load** for catalog modules and shows "not installed · fetched on Load"; CLI routes every plugin through the daemon and lists catalog + loaded/installed/available/whitelist | Fresh node (`init --agree-covenant`): `plugin load rcm` with `--plugin-dir` loads it, `plugin list` shows all five `loaded=false` before and only `rcm` loaded after. **On-demand test:** fresh node with **no** local plugin and a mock GitHub Release (`STARDUST_UPDATE_GITHUB_API`): `plugin load rcm` returned `updated:true, from:"github-release", verified_by:"github-release:v0.1.0"`, installed `libstardust_plugin_rcm.dylib` (328872 bytes) into `<data>/plugins` and `rcm info` answered. Tampered manifest (version 0.1.1 vs tag v0.1.0) → `updated:false, verified:false`, nothing installed ✅ |
| j02 | Wrap `hktalent/remote-connect-manager` as an on-demand submodule | New crate `plugins/rcm` (`stardust-plugin-rcm`, cdylib): `info`/`status`/`endpoint [url]`/`reset`/`ui`; `endpoint` validated (http/https only, ≤300 chars, no whitespace/control/`<>'"`), persisted in host KV; embedded UI (`ui.html/css/js/i18n.json`) renders the RCM console in an iframe with save/reload/reset/new-window; wired into workspace, policy whitelist, CLI catalog, `build_plugins.sh`, `release.sh`, `ci-package.sh`, `release.yml` (5 plugins × 5 platforms = 30 entries), `Dockerfile` | `cargo test -p stardust-plugin-rcm`: 2 unit tests pass (endpoint validation incl. `javascript:`/`file:`/whitespace/overlong; UI bundle shape). Real binary: `rcm info` → `endpoint http://127.0.0.1:8088`, `rcm endpoint ftp://evil` rejected, `rcm endpoint http://127.0.0.1:8088/` saved, value persists across unload/reload, `rcm ui` returns bundle containing `rcm-frame`/`rcmLoad`, after `plugin unload rcm` calling `rcm info` returns `子程序 rcm 未加载` ✅ |
| j03 | `sdn.51pwn.com` quick one-line install commands for Windows / macOS / Linux with click-to-copy | `deploy/demo/site/install.sh` (POSIX sh: detects OS/arch, resolves latest GitHub release, downloads CLI or `--desktop` archive, verifies core binary size + SHA-256 + BLAKE3 against `checksums.json`, installs to `~/.local/share/stardust-net` + `~/.local/bin/stardust`, optional macOS `.app`), `install.ps1` (Windows: same verification, `%LOCALAPPDATA%\StardustNet`, adds user PATH); landing page new "Install in one command" section with macOS/Linux, Windows and Docker cards + copy buttons (Clipboard API + execCommand fallback, bilingual); nginx serves `/install.sh` and `/install.ps1` statically | Live: `https://sdn.51pwn.com/` 200 (contains `cmd-unix`, `cmd-win`, `cmd-docker`), `/install.sh` 200 text/plain (7734 bytes), `/install.ps1` 200 (4141 bytes); `nginx -t` ok and container reloaded. Local fake-release test: CLI install verified + installed `stardust` (5 plugin libs alongside) and `stardust --version`; `--desktop` installed `星尘之网.app` with embedded binary; tampered `checksums.json` → `校验失败：主程序 SHA-256 不符` ✅ |
| j04 | Deep design review (architecture/design/security/performance/caching/per-module upgrades/usability; core & submodule gaps; desktop × Docker LAN × web linkage, sync update & delivery) | `docs/DESIGN_REVIEW.md` + `docs/DESIGN_REVIEW.zh-CN.md`: gap tables A1–A6, security S1–S8, performance/caching P1–P7 + cache-layer table, per-module upgrade status, usability, five delivery channels table + linkage recommendations, per-module next steps, prioritized roadmap | Document reviewed against the code; statuses reflect what was actually implemented this round (A1, A2, S5 basic, P4 effect, §6 usability, §7 delivery) vs backlog ✅ |
| j05 | Bilingual submodule developer guide for external contributors | `docs/PLUGIN_DEV_GUIDE.md` + `docs/PLUGIN_DEV_GUIDE.zh-CN.md`: architecture/ABI v1, crate manifest, registration checklists, `Plugin` trait + commands, host capabilities, effect helpers/events, lifecycle, UI bundle contract, security checklist, testing/e2e, packaging/mirror descriptors + GitHub manifest trust, PR checklist; README (en/zh) links added | Guide cross-checked against `crates/sdk/src/lib.rs` (`Plugin`, `Host`, `eff_*`), `plugins/rcm` used as reference implementation ✅ |

## mplay submodule and submodule descriptor metadata (round 5)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| k01 | Wrap `hktalent/mplay` as an on-demand submodule, not loaded by default | New crate `plugins/mplay` (`stardust-plugin-mplay`, cdylib; depends only on `stardust-sdk` + `serde_json`): commands `meta / info / status / endpoint [url] / reset / ui`; `endpoint` stored in host KV (default `http://127.0.0.1:8737`, http/https only, ≤300 chars, rejects whitespace/control/`<>'"` and host-less URLs); UI bundle (`ui.html/css/js/i18n.json`) embeds mplay in a 76vh iframe with connection hints (`mplay -addr 127.0.0.1:8737 -media ~/Music` / `docker run -p 8737:8737 -v ~/Music:/media hktalent/mplay`), save/reload/reset, open-in-new-window and zh/en i18n | `cargo test -p stardust-plugin-mplay` (3 tests: `endpoint_validation`, `meta_has_description`, `ui_bundle_shape`); real daemon in a temp data dir: `plugin list` shows mplay `loaded=false`; `stardust mplay meta` before load → `子程序 mplay 未加载`; `plugin load mplay` → `loaded:true` (honest `update.error` because no GitHub release exists yet); `meta` returns zh/en description + upstream + `default_endpoint`; `status` → default; `endpoint http://127.0.0.1:19999` persisted; `endpoint javascript:alert(1)` → `只支持 http:// 或 https:// 地址`; `reset` → default; `ui` → id `mplay`, order 60, iframe + zh i18n present; unload → purged |
| k02 | `rcm` submodule also carries descriptor metadata | `plugins/rcm/src/lib.rs`: new `meta()` (name/title zh+en/description zh+en/icon/category/version/upstream `hktalent/remote-connect-manager`/license/tags/default_loaded=false/needs_external_service/default_endpoint `http://127.0.0.1:8088`) + `meta` command; unknown-command hint updated | `cargo test -p stardust-plugin-rcm` → 3 tests incl. `meta_has_description`; real daemon: `plugin load rcm` then `stardust rcm meta` prints name/icon/upstream/default_endpoint/description |
| k03 | Every submodule definition must contain at least an introduction/description attribute | `crates/core/src/runtime.rs`: `BUILTIN_PLUGINS = ["social","tunnel","sync","dedup","rcm","mplay"]`, `builtin_meta(name)` supplies `name/title{zh,en}/description{zh,en}/icon/category/version/upstream/tags[]/default_loaded` (+ `local_only` / `needs_external_service` / `default_endpoint`), `plugin_list` returns it as `plugins[].meta` (unknown third-party names get a generic descriptor); every builtin plugin (`social/tunnel/sync/dedup/rcm/mplay`) answers `stardust <name> meta` with the same fields; `plugin list` CLI catalog uses `BUILTIN_PLUGINS`; console cards now prefer `p.meta.description[lang]` (fallback to i18n) | `cargo test -p stardust-net meta_tests` → `every_builtin_plugin_has_descriptive_meta` (all 6 have non-empty zh/en title + description, icon, category, version, GitHub upstream, non-empty tags, `default_loaded=false`; unknown → `None`) and `default_plugins_empty_but_catalog_whitelisted` (`NodeConfig::default().enabled_plugins` empty; policy whitelist contains all 6) |
| k04 | Default-not-loaded and on-demand behavior preserved for all six modules | `config.rs::default_plugins()` stays empty; `policy.rs::default_allowed_plugins()` adds `mplay` (whitelist only allows loading, does not load); web console `PLUGINS_ALL` now `social,tunnel,sync,dedup,rcm,mplay`; `pluginMeta` adds `mplay` (🎵) and zh/en `plugin.mplay.desc` | Real daemon `plugin list`: 6 catalog entries, all `loaded=false`; after loading mplay + rcm, `loaded: ['mplay','rcm']`; both unload back to `loaded=false` with `purged` |
| k05 | Packaging, CI, Docker, site and docs include mplay | `Cargo.toml` members + `Cargo.lock`; `scripts/build_plugins.sh`, `scripts/ci-package.sh`, `scripts/release.sh` (`PLUGINS` + `-p stardust-plugin-mplay`), `scripts/build-demo.sh`; `Dockerfile` builds and copies `libstardust_plugin_mplay.so`; `.github/workflows/release.yml` completeness check expects `dedup, mplay, rcm, social, sync, tunnel`; `deploy/demo/site/index.html` adds the mplay card + `m6t/m6d` and says six submodules; `README.md` / `README.zh-CN.md` add §`mplay`, the `meta` descriptor convention and updated whitelist; `docs/PLUGIN_DEV_GUIDE(.zh-CN).md` makes `meta` a required command with JSON schema, fixes the CLI form to `stardust <name> <cmd>`, and names `plugins/mplay` + `plugins/rcm` as references; `docs/DESIGN_REVIEW(.zh-CN).md` adds mplay | `cargo build --release --workspace` produces `target/release/libstardust_plugin_mplay.dylib`; `grep` shows no stale 4/5-module lists; site/nginx reload reloads the updated landing page |
| k06 | Full regression after the changes | — | `cargo test --release --workspace`: 62 passed, 0 failed (core 33, social 7, sync 6, dedup 5, tunnel 4, mplay 3, rcm 3, sdk 1) |

## Ed25519 release signing key (round 6)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| l01 | Configure release signing: `STARDUST_RELEASE_KEY` repository secret (32-byte Ed25519 seed hex) and pin the matching public key in `RELEASE_PUBKEY_HEX` | Seed generated with `openssl rand -hex 32` into a 0600 local backup outside the repo (never committed/printed); uploaded with `gh secret set STARDUST_RELEASE_KEY -R hktalent/stardust-net`; public key derived via `stardust upgrade sign --key env:STARDUST_RELEASE_KEY --pubkey` and pinned in `crates/core/src/upgrade.rs::RELEASE_PUBKEY_HEX` (64 hex chars, empty→pinned) | `gh secret list` shows `STARDUST_RELEASE_KEY`; `stardust upgrade info` reports `pubkey_pinned: true`; mock GitHub Release (signed with the stored seed using `stardust upgrade sign`): `upgrade check` accepts the signed manifest (`available:true`, `latest:9.9.9`); tampered `.sig` → `checksums.json 的发布签名校验失败（疑似被伪造/篡改）` rejected; `cargo test --release -p stardust-net` 33 passed |

## One-shot release key rotation script (round 7)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| m01 | A single script that regenerates `~/.stardust-release.key` and completes secret update, pubkey pinning, commit/push and version release | `scripts/rotate-release-key.sh`: backs up old seed, `openssl rand -hex 32` → 0600 `~/.stardust-release.key`, `gh secret set STARDUST_RELEASE_KEY`, derives pubkey with `stardust upgrade sign --pubkey` and pins `RELEASE_PUBKEY_HEX`, runs `cargo test --release -p stardust-net --lib upgrade::`, commits/pushes, bumps `[workspace.package].version` (patch/minor/major or `--version`), pushes `v<version>` tag, waits for the Release workflow (`gh run watch`), checks `checksums.json` + `checksums.json.sig` assets, then runs a fresh local binary `upgrade check` against the real release to confirm signature acceptance; guards: clean tree, `main` branch, `--dry-run`, confirmation (`--yes`), refuses when releases already exist unless `--force`; flags `--no-release`, `--no-watch`, `--skip-tests`, `--key-file`, `--repo`; `upgrade.rs` gains `pinned_pubkey_format` test | `bash -n` clean; `--help` prints full header; `--dry-run` on the clean repo prints the plan (repo `hktalent/stardust-net`, key file, secret, pubkey pin, tests, version bump, tag, watch) and exits without touching the key, secret or git; `cargo test --release -p stardust-net --lib upgrade::` passes including `pinned_pubkey_format` |

## Default core-only boot, TTL removal fix, standalone module windows (round 8)

| ID | Requirement / bug | Implementation | Verification |
| --- | --- | --- | --- |
| n01 | A node must load only the host by default — an upgraded node still auto-loaded 4 submodules | `config.rs`: new `config_version` (default 0 for legacy files) + `CONFIG_VERSION = 1`; `NodeConfig::load` one-time migrates legacy configs: clears `enabled_plugins`, sets `config_version = 1`, saves; modules explicitly loaded later are still persisted | `cargo test --release -p stardust-net config::tests` (3 new tests: default empty, legacy `["social","tunnel","sync","dedup"]` → empty + saved version, explicit list survives after v1). Real daemon with legacy `config.json`: after boot `config.json` shows `"config_version": 1, "enabled_plugins": []` and `/api/rpc plugin_list` reports **0 loaded** ✅ |
| n02 | Social message countdown ends but the bubble stays at “deleting…” forever | Social UI (`plugins/social/ui/ui.js`): `tickCountdowns` immediately drops expired messages from `state.social.messages`, re-renders, then reconciles `social recv` after 250 ms; `loadMessages` also locally filters messages past their expiry; `social/expired` reloads regardless of active view. Social plugin (`plugins/social/src/lib.rs`): `cmd_recv` filters expired messages by `auto_delete_secs` at reply time (defense in depth, even before the 1 s tick) | Headless Chromium E2E (temp daemon + `stardust web`), TTL=3 s, message sent in a standalone window: DOM `⏳ 3s → ⏳ 2s → ⏳ 1s → 0 msgs` (removed at ~2.8–3.2 s, `recv` total 0), no “deleting…” residue; demo container console (TTL=2 s) same result; 3 s TTL verified via both CLI and UI |
| n03 | Each submodule must be able to run simultaneously and also in its own window, independent of the main console and other modules | `web_ui.html`: `?standalone=<plugin>` / `/standalone` route (also aliased in `web.rs`) adds `body.standalone`, hides the sidebar, loads only that plugin's `ui_list` entry, mounts only its view, subscribes SSE only to its topic prefix, polls `ui_list` to show a notice when unloaded and auto-recover when loaded again; **⧉ Standalone** button on loaded module cards and a ⧉ icon in sidebar entries open `/standalone?standalone=<id>&token=…` with a fixed per-module window name (re-click focuses the same window); `runtime.rs` tick now spawns each plugin tick concurrently with a 3 s timeout and skip-if-in-flight guard so a slow plugin cannot stall the host or other plugins | Headless Chromium E2E with social + tunnel loaded: main console shows 2 standalone buttons; social window → `view=social`, `pluginUi=["social"]`, `side=display:none`, title “Anonymous Social”; tunnel window → `view=tunnel`, `pluginUi=["tunnel"]`; social chat send/TTL works while tunnel window is open; unloading tunnel → tunnel window shows the recover notice (`pluginUi=[]`) while main console (`loaded=["social"]`, `pluginUi=["social"]`) and social window keep working; re-loading tunnel → tunnel window recovers automatically (`view=tunnel`, `pluginUi=["tunnel"]`) ✅ |
| n04 | Docs and regression | README (en/zh) updated for default core-only boot, standalone windows, TTL removal; this verification matrix | `cargo test --release --workspace`: 66 passed, 0 failed (core 37, social 7, sync 6, dedup 5, tunnel 4, mplay 3, rcm 3, sdk 1); `cargo build --release --workspace` clean |

## Social duplicate-message fix (round 9)

| ID | Bug | Root cause | Fix | Verification |
| --- | --- | --- | --- | --- |
| o01 | A sent message appeared several times in the chat | (1) `handle_channel_gossip` did not ignore messages whose `from` equals the local node id and had no idempotency check, so an echoed/retransmitted gossip copy (or multi-path delivery) was appended as a new message; (2) `sendText` cleared the input only after `social send` resolved, so a fast double-Enter or double-click sent the same text twice | `plugins/social/src/lib.rs`: ignore `from == self.node_id()` on the gossip `msg` path; `is_duplicate_message(from, ts_ms, text)` checked before attachment downloads / `push_message`; `push_message` is idempotent; `dedup_messages` normalizes persisted history on load. `plugins/social/ui/ui.js`: `_sending` / `_sendingFiles` in-flight guard + input cleared immediately (restored on error); `loadMessages` and `renderMessages` dedupe by `from|ts_ms|text|attachment hashes` as a last line of defense | `cargo test --release -p stardust-plugin-social`: 8 passed incl. new `dedups_duplicate_messages`. Headless Chromium E2E (temp node, TTL off): double Enter on one text + three rapid `sendText()` calls on another → `social recv` total **2** with exactly one of each text, DOM exactly **2** bubbles. Legacy duplicates injected into `kv/social.json` (3 copies) → after daemon restart `social recv` total **1** ✅ |

## Peer / node-ticket input guidance (round 10)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| p01 | Inputs around “Peers / Add peer” need detailed explanations: which submodule, which menu, and how to obtain the ticket | `web_ui.html` (zh/en i18n): Node ticket card now explains what the ticket is, where to get it (this card's Copy button, `stardust status` / `stardust status --json` `ticket`) and that it is a core feature requiring no submodule. Peers card adds step-by-step help: peer's Dashboard → Node ticket → Copy (or `stardust status`), paste + Add peer, mutual add advice, CLI equivalents (`stardust peer add`, `stardust peer list`), bare node ID only with relay, and that social/tunnel/sync/dedup/rcm/mplay/upgrades all reuse this connection. Node settings: helper text for bootstrap peers list and auto-loaded submodules; placeholder and empty-state text clarified | Headless Chromium with `locale=zh-CN`: Node ticket card renders 3 help lines, Peers card renders 4 help lines with updated placeholder, Config page shows `cfg.peersHelp` / `cfg.enabledHelp`; switching to English via `toggleLang()` shows the English help text; no page errors ✅ |

## WeChat-style left/right chat bubbles (round 11)

| ID | Requirement | Implementation | Verification |
| --- | --- | --- | --- |
| q01 | Social chat should follow WeChat: own messages on the right, other people's messages on the left | `plugins/social/ui/ui.js` + `ui.css`: each message is wrapped in `.msg-row.mine` / `.msg-row.other` (`align-self:flex-end` + `flex-direction:row-reverse` for own, `flex-start` + `row` for others), with a 36 px avatar on the outer side (own = purple gradient, others = stable hue from node id / nickname), bubble tail corners (top-right for own, top-left for others), own meta right-aligned, distinct bubble colors. All existing features (inline images/audio/video, links, attachments, TTL countdown, dedup) preserved | Headless Chromium E2E (temp node, injected own + other message): own `.msg-row.mine` left offset 669 px / right margin 16 px with avatar right of bubble; other `.msg-row.other` left offset 16 px with avatar left of bubble; screenshot reviewed — own purple bubble at right, other dark bubble at left; no page errors ✅ |
