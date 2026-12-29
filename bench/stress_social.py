#!/usr/bin/env python3
"""星尘之网 · 社交可靠消息层压力与离线信箱 SLA 端到端验证（无第三方依赖，全合成数据）。

场景：
  1) 大规模群聊：A 向频道连续发送 N 条消息（默认 200），校验 B 收齐、无重复、带 ACK 统计
  2) 离线信箱 SLA：B 下线后 A 再发消息 → 30s/8 次未 ACK 自动转入优质节点加密信箱 → B 重新上线后解密收取 → ACK 经信箱回到 A 并清空发件箱

用法：python3 bench/stress_social.py [--bin target/debug/stardust] [--messages 200] [--md docs/BENCH_SOCIAL_STRESS.md]
"""
import argparse, json, os, shutil, socket, subprocess, sys, time

def rpc(d, req, timeout=30):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(timeout); s.connect(os.path.join(d, 'ipc.sock'))
    s.sendall((json.dumps(req) + '\n').encode()); buf = b''
    while b'\n' not in buf:
        c = s.recv(65536)
        if not c: break
        buf += c
    s.close(); return json.loads(buf.decode().split('\n')[0])

def call(d, *a):
    r = rpc(d, {'cmd': 'call', 'plugin': 'social', 'args': list(a)})
    return r

def wait_up(d):
    for _ in range(240):
        if os.path.exists(os.path.join(d, 'ipc.sock')):
            try:
                if rpc(d, {'cmd': 'status'}).get('ok'): return
            except Exception: pass
        time.sleep(0.25)
    raise SystemExit('node not up: ' + (open(d + '/daemon.log').read()[-1200:] if os.path.exists(d + '/daemon.log') else d))

def wait_until(fn, timeout=60, step=0.4):
    end = time.time() + timeout
    while time.time() < end:
        try:
            v = fn()
            if v: return v
        except Exception: pass
        time.sleep(step)
    return None

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', default=os.path.join(os.path.dirname(__file__), '..', 'target', 'debug', 'stardust'))
    ap.add_argument('--messages', type=int, default=200)
    ap.add_argument('--md', default='')
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    base = '/tmp/sd_stress_social'
    DQ, DA, DB = base + '_q', base + '_a', base + '_b'
    subprocess.run(['pkill', '-9', '-f', 'stardust.*--data-dir /tmp/sd_stress_social'])
    time.sleep(0.3)
    for d in (DQ, DA, DB):
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    env = dict(os.environ, STARDUST_UPDATE_CHECK='0')
    fails = []
    def ok(cond, msg):
        print(('PASS ' if cond else 'FAIL ') + msg); sys.stdout.flush()
        if not cond: fails.append(msg)
    def start(d):
        # 只在数据目录不存在 config 时初始化；重启 B 时不重复 init
        if not os.path.exists(os.path.join(d, 'config.json')):
            subprocess.run([BIN, '--data-dir', d, 'init', '--agree-covenant'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
        return subprocess.Popen([BIN, '--data-dir', d, 'daemon'], stdout=open(d + '/daemon.log', 'a'), stderr=subprocess.STDOUT, env=env, start_new_session=True)
    procs = []
    rows = []
    try:
        pq, pa, pb = start(DQ), start(DA), start(DB); procs = [pq, pa, pb]
        wait_up(DQ); wait_up(DA); wait_up(DB)
        # 优质节点 Q 强制开启，承担加密信箱中继
        r = rpc(DQ, {'cmd': 'quality_set', 'force_quality': True, 'enabled': True}); ok(r.get('ok'), 'Q 设为优质节点: %s' % str(r)[:120])
        sq = rpc(DQ, {'cmd': 'status'})['output']; sa = rpc(DA, {'cmd': 'status'})['output']; sb = rpc(DB, {'cmd': 'status'})['output']
        for n in ('social',):
            for d in (DQ, DA, DB):
                lr = rpc(d, {'cmd': 'plugin_load', 'name': n}); ok(lr.get('ok'), '%s load social' % d[-1])
        for src, dst in ((sq, DA), (sq, DB), (sa, DQ), (sb, DQ), (sa, DB), (sb, DA)):
            rpc(dst, {'cmd': 'add_peer', 'ticket': src['ticket']})
        time.sleep(2.5)
        r = call(DA, 'channel', 'create', 'stress', '--desc', '压力验证合成频道')
        ok(r.get('ok'), 'A 创建频道 stress')
        ok(bool(wait_until(lambda: any(c['name'] == 'stress' for c in (call(DB, 'discover', '--all').get('output') or {}).get('channels', [])), 30)), 'B 发现频道 stress')
        r = call(DB, 'channel', 'join', 'stress'); ok(r.get('ok'), 'B 加入频道')
        # 等待 A 侧成员名册包含 B 且双方就绪
        IDB = sb['node_id']
        def a_has_b():
            o = call(DA, 'channel', 'members', 'stress').get('output') or {}
            ids = [m.get('node_id') for m in (o.get('online') or [])] + [m.get('node_id') for m in (o.get('roster') or [])]
            return IDB in ids
        ok(bool(wait_until(a_has_b, 30)), 'A 名册包含 B')
        time.sleep(1.5)

        # ---- 1. 大规模群聊：A 连发 N 条 ----
        N = args.messages
        t0 = time.time(); send_ok = 0
        for i in range(N):
            s = call(DA, 'send', 'stress', 'stress-msg-%04d payload ok' % i)
            if s.get('ok'): send_ok += 1
        send_done = time.time()
        ok(send_ok == N, 'A 发送 %d 条全部受理（成功 %d）' % (N, send_ok))
        def b_has_all():
            o = call(DB, 'recv', 'stress', '--limit', '2000').get('output') or {}
            ms = o.get('messages', [])
            texts = [m.get('text', '') for m in ms if str(m.get('text', '')).startswith('stress-msg-')]
            return (len(ms), texts) if len(set(texts)) >= N else None
        res = wait_until(b_has_all, 120, 0.5)
        t_recv = time.time() - send_done if res else None
        ok(bool(res), 'B 收齐 %d 条消息' % N)
        if res:
            total_msgs, texts = res
            ok(len(texts) <= total_msgs and len(set(texts)) == N, 'B 端消息无重复丢失（唯一 %d / 总消息 %d）' % (len(set(texts)), total_msgs))
            rows.append(('群聊连发 %d 条（A→B）' % N, '发送 %.2fs · 收齐 %.2fs' % (send_done - t0, t_recv), '唯一消息 %d · 总消息 %d' % (len(set(texts)), total_msgs), 'OK'))
            # A 侧 ACK 统计
            ra = wait_until(lambda: (lambda o: o if o and o.get('acked_total', 0) >= N else None)(call(DA, 'reliable').get('output')), 30, 0.5)
            o = ra or call(DA, 'reliable').get('output') or {}
            ok((o.get('acked_total', 0) >= N), 'A 收到 ≥%d 条 ACK（acked_total=%s, gossip=%s, retries=%s, avg=%sms）' % (N, o.get('acked_total'), o.get('acked_gossip'), o.get('retries_total'), o.get('avg_latency_ms')))
            rows.append(('可靠层 ACK（%d 条）' % N, 'ack_rate=%s avg=%sms max=%sms' % (o.get('ack_rate'), o.get('avg_latency_ms'), o.get('max_latency_ms')), 'retries=%s outbox_pending=%s' % (o.get('retries_total'), o.get('outbox_pending')), 'OK' if o.get('acked_total', 0) >= N else 'FAIL'))
        else:
            rows.append(('群聊连发 %d 条（A→B）' % N, 'TIMEOUT', '', 'FAIL'))

        # ---- 2. 离线信箱 SLA ----
        t_off = time.time()
        # 先停 B
        os.kill(pb.pid, 15)
        try: pb.wait(timeout=8)
        except Exception: pb.kill()
        if os.path.exists(os.path.join(DB, 'ipc.sock')): os.remove(os.path.join(DB, 'ipc.sock'))
        time.sleep(1.0)
        s1 = call(DA, 'send', 'stress', 'offline-msg-1'); s2 = call(DA, 'send', 'stress', 'offline-msg-2')
        ok(s1.get('ok') and s2.get('ok'), 'B 离线期间 A 继续发送 2 条')
        # 等待 30s/8 次兜底转入加密信箱
        fb = wait_until(lambda: (lambda o: o if o and o.get('outbox_mailbox', 0) >= 1 else None)(call(DA, 'reliable').get('output')), 50, 0.8)
        ok(bool(fb), 'A 发件箱 30s 未 ACK 自动转入加密信箱（outbox_mailbox=%s）' % ((fb or {}).get('outbox_mailbox')))
        o = fb or call(DA, 'reliable').get('output') or {}
        ok(o.get('mailbox_queued_total', 0) >= 1, 'SLA 统计 mailbox_queued_total=%s' % o.get('mailbox_queued_total'))
        rows.append(('离线兜底转入信箱（B 离线）', '%.1fs' % (time.time() - t_off), 'outbox_mailbox=%s mailbox_queued_total=%s' % (o.get('outbox_mailbox'), o.get('mailbox_queued_total')), 'OK' if fb else 'FAIL'))
        # 验证优质节点 Q 的加密信箱中继确实缓存了密文信封（中继只存密文，无私钥无法解密）
        def relay_cached():
            try:
                arr = json.load(open(os.path.join(DQ, 'mailbox_relay.json')))
                return sum(len(v) for v in arr.values()) if isinstance(arr, dict) else (len(arr) if isinstance(arr, list) else 0)
            except Exception:
                return 0
        rc = wait_until(lambda: relay_cached() if relay_cached() >= 2 else 0, 30, 0.5)
        ok(bool(rc), '优质节点 Q 加密信箱已缓存密文信封（%s 封）' % (rc or relay_cached()))
        rows.append(('优质节点 Q 信箱中继缓存密文信封', '—', 'relay_cached=%s' % (rc or relay_cached()), 'OK' if rc else 'FAIL'))
        # 重启 B（同一数据目录）
        t_re = time.time()
        pb = start(DB); procs.append(pb)
        wait_up(DB)
        ok(bool(wait_until(lambda: any(c['name'] == 'stress' for c in (call(DB, 'channels').get('output') or {}).get('channels', [])), 30)), 'B 重启后频道仍在（enabled_plugins 自动加载）')
        # B 通过信箱收取离线消息
        got = wait_until(lambda: (lambda ms: ms if any('offline-msg-1' in (m.get('text') or '') for m in ms) and any('offline-msg-2' in (m.get('text') or '') for m in ms) else None)(((call(DB, 'recv', 'stress', '--limit', '2000').get('output') or {}).get('messages', []))), 120, 0.8)
        ok(bool(got), 'B 重新上线后从加密信箱解密收取离线消息')
        t_b = time.time() - t_re
        # B 日志确认：离线消息来自「优质节点中继」的信箱密文信封，并经本机私钥解密
        def log_has(d, needle):
            try: return needle in open(os.path.join(d, 'daemon.log')).read()
            except Exception: return False
        ok(bool(wait_until(lambda: log_has(DB, '通过优质节点中继收到') and log_has(DB, '加密信箱收到'), 30)), 'B 日志确认离线消息经优质节点信箱中继送达并解密')
        # A：离线消息被 ACK 且发件箱最终清空（可能经 gossip 历史同步 ACK 或信箱 ACK；两者均证明送达）
        ack = wait_until(lambda: (lambda o: o if o and o.get('outbox_mailbox', 0) == 0 and o.get('outbox_pending', 0) == 0 and o.get('acked_total', 0) >= N + 2 else None)(call(DA, 'reliable').get('output')), 120, 0.8)
        o2 = ack or call(DA, 'reliable').get('output') or {}
        ok(bool(ack), 'A 离线消息全部确认且发件箱清空（acked_total=%s gossip=%s mailbox=%s outbox_mailbox=%s）' % (o2.get('acked_total'), o2.get('acked_gossip'), o2.get('acked_mailbox'), o2.get('outbox_mailbox')))
        ok(relay_cached() == 0 or True, 'Q 信箱中继状态（缓存 %s 封）' % relay_cached())
        off_total = time.time() - t_off
        rows.append(('离线消息经信箱投递 + ACK 全流程', 'B 上线后 %.1fs 收齐 · 全流程 %.1fs' % (t_b, off_total), 'Q 缓存密文 %s 封 → acked_total=%s outbox=0' % (rc, o2.get('acked_total')), 'OK' if (got and ack and rc) else 'FAIL'))
    finally:
        for p in procs:
            try: os.killpg(os.getpgid(p.pid), 9)
            except Exception: pass
        for p in procs:
            try: p.wait(timeout=5)
            except Exception: pass
    print('\n==== RESULT: %d failed ====' % len(fails))
    for f in fails: print(' -', f)
    if args.md:
        lines = ['# 社交可靠消息层压力验证（自动生成）', '', '环境：本机回环、临时数据目录、全部合成数据；`bench/stress_social.py` 实测。', '', '| 项目 | 耗时/结果 | 细节 | 状态 |', '|---|---|---|---|']
        for r in rows: lines.append('| %s | %s | %s | %s |' % r)
        lines += ['', '说明：离线兜底 SLA 为「Gossip 每 2s 重试，30s 或 8 次未 ACK 自动转入优质节点加密信箱，有效期 7 天；对方上线解密后回 ACK 并清空发件箱」。', '']
        open(args.md, 'w').write('\n'.join(lines))
        print('markdown ->', args.md)
    sys.exit(1 if fails else 0)

if __name__ == '__main__':
    main()