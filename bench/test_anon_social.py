#!/usr/bin/env python3
"""星尘之网 · 匿名频道洋葱投递端到端验证（3 节点本机回环 + 1 孤立节点，全合成数据）。

验证 v20：
  1) 匿名频道消息不经签名 gossip，而是经洋葱电路逐一投递给在线成员；
  2) 接收方看到的消息来源固定为 "anonymous"，消息里不出现发送方真实节点 ID；
  3) 匿名频道不会产生签名 ACK / 进入可靠重试 outbox（不会以真实身份回包）；
  4) 匿名频道没有任何在线成员时拒绝发送（不降级为签名广播）；
  5) 非匿名频道保持原有可靠消息路径不受影响。
用法：python3 bench/test_anon_social.py [--bin target/release/stardust]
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
    return rpc(d, {'cmd': 'call', 'plugin': 'social', 'args': list(a)})

def wait_up(d):
    for _ in range(240):
        if os.path.exists(os.path.join(d, 'ipc.sock')):
            try:
                if rpc(d, {'cmd': 'status'}).get('ok'): return
            except Exception: pass
        time.sleep(0.25)
    raise SystemExit('node not up: ' + (open(d + '/daemon.log').read()[-1500:] if os.path.exists(d + '/daemon.log') else d))

def wait_until(fn, timeout=40, step=0.4):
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
    ap.add_argument('--bin', default=os.path.join(os.path.dirname(__file__), '..', 'target', 'release', 'stardust'))
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    base = '/tmp/sd_bench_anon_social'
    subprocess.run(['pkill', '-9', '-f', 'stardust.*--data-dir /tmp/sd_bench_anon_social'])
    time.sleep(0.3)
    dirs = [base + '_' + n for n in 'abcd']
    for d in dirs:
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    env = dict(os.environ, STARDUST_UPDATE_CHECK='0')
    fails = []
    def ok(cond, msg):
        print(('PASS ' if cond else 'FAIL ') + msg); sys.stdout.flush()
        if not cond: fails.append(msg)
    for d in dirs:
        subprocess.run([BIN, '--data-dir', d, 'init', '--agree-covenant'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    def launch():
        return [subprocess.Popen([BIN, '--data-dir', d, 'daemon'], stdout=open(d + '/daemon.log', 'a'), stderr=subprocess.STDOUT, env=env, start_new_session=True) for d in dirs]
    procs = launch()
    try:
        for d in dirs: wait_up(d)
        for d in dirs: rpc(d, {'cmd': 'config_set', 'lan_discovery': False, 'use_relay': False})
        for p in procs:
            try: p.kill()
            except Exception: pass
        time.sleep(0.8)
        procs = launch()
        for d in dirs: wait_up(d)
        for d in dirs:
            lr = rpc(d, {'cmd': 'plugin_load', 'name': 'social'})
            if not lr.get('ok'): print('plugin_load social warn:', lr)
        st = {n: rpc(d, {'cmd': 'status'})['output'] for n, d in zip('abcd', dirs)}
        for n in 'abc':
            for m in 'abc':
                if n != m:
                    rpc(dirs['abcd'.index(n)], {'cmd': 'add_peer', 'ticket': st[m]['ticket']})
        time.sleep(2.0)
        id_a = st['a']['node_id']

        # 4) 孤立节点 D：匿名频道无在线成员 → 拒绝发送
        rd = call(dirs[3], 'channel', 'create', '--anon')
        ok(rd.get('ok') is True, 'D 创建匿名频道: %s' % (rd.get('error') or ''))
        od = rd.get('output') or {}
        r = call(dirs[3], 'send', od.get('channel', ''), 'synthetic-alone-001')
        ok(r.get('ok') is False and '在线成员' in (r.get('error') or ''), '孤立匿名频道无在线成员时拒绝发送且不降级: %s' % (r.get('error') or ''))

        # A 创建匿名频道，B/C 凭令牌加入
        ra = call(dirs[0], 'channel', 'create', '--anon')
        oa = ra.get('output') or {}
        label, token = oa.get('channel', ''), oa.get('token', '')
        ok(ra.get('ok') is True and bool(label) and bool(token), 'A 创建匿名频道 label=%s' % label)
        rb = call(dirs[1], 'channel', 'join', '--token', token, '--name', label)
        rc = call(dirs[2], 'channel', 'join', '--token', token, '--name', label)
        ok(rb.get('ok') is True and rc.get('ok') is True, 'B/C 凭令牌加入匿名频道')
        def members_of(i):
            o = call(dirs[i], 'channel', 'members', label).get('output') or {}
            return [m.get('node_id') for m in (o.get('online') or [])]
        ok(bool(wait_until(lambda: len([x for x in members_of(0) if x != id_a]) >= 2, 60)), 'A 侧发现在线成员 B/C（online=%d）' % len(members_of(0)))

        # 1) A 经洋葱电路发送匿名消息
        rs = call(dirs[0], 'send', label, 'synthetic-anon-001')
        so = rs.get('output') or {}
        ok(rs.get('ok') is True and so.get('onion') is True and (so.get('recipients') or 0) >= 2, 'A 匿名频道发送走洋葱电路 (recipients=%s): %s' % (so.get('recipients'), rs.get('error') or ''))

        def recv(i):
            return ((call(dirs[i], 'recv', label, '--limit', '200').get('output') or {}).get('messages') or [])
        mb = wait_until(lambda: (lambda ms: ms if any('synthetic-anon-001' in (m.get('text') or '') for m in ms) else None)(recv(1)), 30)
        mc = wait_until(lambda: (lambda ms: ms if any('synthetic-anon-001' in (m.get('text') or '') for m in ms) else None)(recv(2)), 30)
        ok(bool(mb), 'B 收到匿名消息')
        ok(bool(mc), 'C 收到匿名消息')

        # 2) 来源固定为 anonymous，且不泄露 A 的真实节点 ID
        if mb:
            m = [x for x in mb if 'synthetic-anon-001' in (x.get('text') or '')][0]
            ok(m.get('from') == 'anonymous', 'B 侧消息来源 = anonymous（实际 %s）' % m.get('from'))
            ok(id_a not in json.dumps(m), 'B 侧消息 JSON 不含 A 的节点 ID')
        if mc:
            m = [x for x in mc if 'synthetic-anon-001' in (x.get('text') or '')][0]
            ok(m.get('from') == 'anonymous' and id_a not in json.dumps(m), 'C 侧消息来源 = anonymous 且不含 A 的真实节点 ID')

        # 3) B/C 不应为匿名消息发出签名 ACK / 进入可靠 outbox
        time.sleep(2.5)
        for n, i in (('B', 1), ('C', 2)):
            o = call(dirs[i], 'reliable').get('output') or {}
            ok(o.get('outbox_pending', 0) == 0 and o.get('outbox_mailbox', 0) == 0, '%s 无匿名消息的签名 outbox/ACK 记录 (%s)' % (n, {k: o.get(k) for k in ('outbox_pending', 'outbox_mailbox')}))
        oa2 = call(dirs[0], 'reliable').get('output') or {}
        ok(oa2.get('outbox_pending', 0) == 0 and oa2.get('outbox_mailbox', 0) == 0, 'A 匿名发送不进入签名重试 outbox')

        # 5) 非匿名频道保持原可靠路径
        rp = call(dirs[0], 'channel', 'create', 'plainroom')
        ok(rp.get('ok') is True, 'A 创建普通频道 plainroom')
        ok(bool(wait_until(lambda: any(c.get('name') == 'plainroom' for c in ((call(dirs[1], 'discover', '--all').get('output') or {}).get('channels') or [])), 30)), 'B 发现普通频道 plainroom')
        call(dirs[1], 'channel', 'join', 'plainroom')
        ok(bool(wait_until(lambda: len([x for x in ((call(dirs[0], 'channel', 'members', 'plainroom').get('output') or {}).get('online') or []) if x.get('node_id') != id_a]) >= 1, 60)), '普通频道成员发现正常')
        rs2 = call(dirs[0], 'send', 'plainroom', 'synthetic-plain-001')
        ok((rs2.get('output') or {}).get('reliable') is True, '普通频道发送仍走可靠路径 (reliable=true)')
        mp = wait_until(lambda: (lambda ms: ms if any('synthetic-plain-001' in (x.get('text') or '') for x in ms) else None)(((call(dirs[1], 'recv', 'plainroom', '--limit', '50').get('output') or {}).get('messages') or [])), 30)
        ok(bool(mp), 'B 收到普通频道消息')
    finally:
        for p in procs:
            try: p.kill()
            except Exception: pass
    print('\n==== RESULT: %d failed ====' % len(fails))
    if fails:
        for f in fails: print('FAILED:', f)
        sys.exit(1)

if __name__ == '__main__':
    main()
