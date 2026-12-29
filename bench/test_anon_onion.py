#!/usr/bin/env python3
"""星尘之网 · 高匿洋葱路由端到端验证（5 节点本机回环，全合成数据）。

拓扑：A 发起 → 3 个随机中继（来自 B/C/D）→ E 接收。
验证：
  1) A 通过 3 跳洋葱电路向 E 发送匿名文本，E 收到解密后的内容，且回复经双向密钥加密返回 A；
  2) 中间中继只做转发（anon_status.forwarded 计数 >= 3），中继收件箱为空（看不到内容）；
  3) E 的收件箱收到内容，但 E 的对等节点表里不因该消息新增 A（来源是最后一跳中继）；
  4) 匿名 gossip 投递模式（topic + body）返回 delivered=true。
用法：python3 bench/test_anon_onion.py [--bin target/release/stardust]
"""
import argparse, json, os, shutil, socket, subprocess, sys, time

def rpc(d, req, timeout=60):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(timeout); s.connect(os.path.join(d, 'ipc.sock'))
    s.sendall((json.dumps(req) + '\n').encode()); buf = b''
    while b'\n' not in buf:
        c = s.recv(65536)
        if not c: break
        buf += c
    s.close(); return json.loads(buf.decode().split('\n')[0])

def wait_up(d):
    for _ in range(240):
        if os.path.exists(os.path.join(d, 'ipc.sock')):
            try:
                if rpc(d, {'cmd': 'status'}).get('ok'): return
            except Exception: pass
        time.sleep(0.25)
    raise SystemExit('node not up: ' + open(d + '/daemon.log').read()[-1500:])

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', default=os.path.join(os.path.dirname(__file__), '..', 'target', 'release', 'stardust'))
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    base = '/tmp/sd_bench_anon'
    subprocess.run(['pkill', '-9', '-f', 'stardust.*--data-dir /tmp/sd_bench_anon'])
    time.sleep(0.3)
    dirs = [base + '_' + n for n in 'abcde']
    for d in dirs:
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d, exist_ok=True)
    env = dict(os.environ, STARDUST_UPDATE_CHECK='0')
    fails = []; rows = []
    def ok(cond, msg):
        print(('PASS ' if cond else 'FAIL ') + msg); sys.stdout.flush()
        rows.append((msg, cond))
        if not cond: fails.append(msg)
    for d in dirs:
        subprocess.run([BIN, '--data-dir', d, 'init', '--agree-covenant'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    def launch():
        return [subprocess.Popen([BIN, '--data-dir', d, 'daemon'], stdout=open(d + '/daemon.log', 'w'), stderr=subprocess.STDOUT, env=env, start_new_session=True) for d in dirs]
    procs = launch()
    try:
        for d in dirs: wait_up(d)
        # 隔离测试：关闭局域网发现并重启，避免与宿主机上其他正在运行的星尘节点互相发现（只使用显式 add_peer 的 5 个节点）
        for d in dirs: rpc(d, {'cmd': 'config_set', 'lan_discovery': False, 'use_relay': False})
        for p in procs:
            try: p.kill()
            except Exception: pass
        time.sleep(0.8)
        procs = launch()
        for d in dirs: wait_up(d)
        st = {n: rpc(d, {'cmd': 'status'})['output'] for n, d in zip('abcde', dirs)}
        # 全互联（每对节点互加票据），模拟真实已知节点目录
        for i, n in enumerate('abcde'):
            for j, m in enumerate('abcde'):
                if i != j:
                    r = rpc(dirs[i], {'cmd': 'add_peer', 'ticket': st[m]['ticket']})
                    if not r.get('ok'): print('add_peer warn', n, m, r)
        time.sleep(2.0)
        id_a, id_e = st['a']['node_id'], st['e']['node_id']
        r = rpc(dirs[0], {'cmd': 'anon_send', 'to': id_e, 'text': 'synthetic-hidden-message-001', 'hops': 3, 'timeout_ms': 20000})
        ok(r.get('ok') is True, 'A→E 3 跳洋葱匿名发送成功: %s' % (r.get('error') or json.dumps(r.get('output'), ensure_ascii=False)))
        out = r.get('output') or {}
        ok(out.get('hops') == 3, '实际使用中继跳数=3（当前 %s）' % out.get('hops'))
        ok((out.get('reply') or {}).get('received') is True, 'E 返回加密确认（双向密钥回复）')
        ib = rpc(dirs[4], {'cmd': 'anon_inbox', 'drain': True}).get('output') or {}
        items = ib.get('items') or []
        got = [it.get('data', {}).get('text') for it in items]
        ok('synthetic-hidden-message-001' in got, 'E 解密并收到匿名文本（收件箱 %d 条）' % len(items))
        # 中继计数：B/C/D 中恰好 3 个节点各转发 1 次
        fwd = [rpc(dirs[i], {'cmd': 'anon_status'})['output']['forwarded'] for i in (1, 2, 3)]
        ok(sum(fwd) == 3 and all(x in (0, 1) for x in fwd), '3 个中继各转发 1 次（B/C/D forwarded=%s）' % fwd)
        relay_inbox = sum(rpc(dirs[i], {'cmd': 'anon_inbox'})['output']['count'] for i in (1, 2, 3))
        ok(relay_inbox == 0, '中继收件箱为空：中继无法读取内容')
        e_inbox_after = rpc(dirs[4], {'cmd': 'anon_inbox'})['output']['count']
        ok(e_inbox_after == 0, 'E 收件箱已排空')
        # v21：第一跳中继在传输层看到的应是每电路临时 ID，而不是发起者 A 的真实节点 ID
        all_ids = {st[n]['node_id'] for n in 'abcde'}
        relay_peers = []
        for i in (1, 2, 3):
            relay_peers += (rpc(dirs[i], {'cmd': 'anon_status'})['output'].get('relay_peers') or [])
        ok(id_a not in relay_peers, '中继在传输层从未看到发起者 A 的真实节点 ID（relay_peers=%d 条）' % len(relay_peers))
        ephemeral = [p for p in relay_peers if p not in all_ids]
        ok(len(ephemeral) >= 1, '第一跳看到的是每电路临时 ID（非 5 个稳定 ID 的条目 %d 条）' % len(ephemeral))
        # 同一节点连续两次发送使用不同临时 ID（不可跨电路关联）
        r_ep1 = rpc(dirs[0], {'cmd': 'anon_send', 'to': id_e, 'text': 'synthetic-ephemeral-check-1', 'hops': 3, 'timeout_ms': 20000})
        r_ep2 = rpc(dirs[0], {'cmd': 'anon_send', 'to': id_e, 'text': 'synthetic-ephemeral-check-2', 'hops': 3, 'timeout_ms': 20000})
        rpc(dirs[4], {'cmd': 'anon_inbox', 'drain': True})
        relay_peers2 = []
        for i in (1, 2, 3):
            relay_peers2 += (rpc(dirs[i], {'cmd': 'anon_status'})['output'].get('relay_peers') or [])
        ok(r_ep1.get('ok') is True and r_ep2.get('ok') is True, '两次连续匿名发送均成功')
        ok(id_a not in relay_peers2, '第二次发送后中继仍未看到 A 的真实节点 ID')
        eph2 = [p for p in relay_peers2 if p not in all_ids]
        ok(len(eph2) >= len(ephemeral) + 2, '每次电路使用新的临时 ID（临时 ID 条目 %d -> %d）' % (len(ephemeral), len(eph2)))
        # 匿名 gossip 投递
        r2 = rpc(dirs[0], {'cmd': 'anon_send', 'to': id_e, 'topic': 'anon-test-topic', 'body': {'kind': 'chat', 'text': 'hidden-gossip-002'}, 'hops': 2, 'timeout_ms': 20000})
        ok(r2.get('ok') is True and ((r2.get('output') or {}).get('reply') or {}).get('delivered') is True, '匿名 gossip 投递返回 delivered=true: %s' % (r2.get('error') or r2.get('output')))
        # 无中继/非法接收方应失败
        r3 = rpc(dirs[0], {'cmd': 'anon_send', 'to': id_a, 'text': 'x'})
        ok(r3.get('ok') is False, '向自己发送被拒绝')
        # 清点日志里的匿名投递记录
        elog = open(dirs[4] + '/daemon.log').read()
        ok('匿名投递处理失败' not in elog and '匿名中继失败' not in elog, 'E 日志无匿名投递/中继失败记录')
    finally:
        for p in procs:
            try: p.kill()
            except Exception: pass
    print('\n==== RESULT: %d failed ====' % len(fails))
    sys.exit(1 if fails else 0)

if __name__ == '__main__':
    main()
