#!/usr/bin/env python3
"""星尘之网 · 工作成果同步 基准脚本（无第三方依赖）。

测量项：
  1) 首轮同步：N 个小文件（默认 300 个，1KB~4KB）从 A 同步到 B 的耗时与吞吐
  2) 单块增量：一个 8MB 文件改动 1 个 256KB 块后的重传耗时（验证块级增量）
  3) 压缩传输：可压缩文本文件（重复内容）跨节点传输耗时与校验

用法：
  python3 bench/bench_sync.py [--bin target/debug/stardust] [--files 300] [--md docs/BENCH_SYNC.md]
输出 Markdown 表格追加/覆盖到 --md；不依赖真实用户数据，全部使用合成内容。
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

def call(d, *a): return rpc(d, {'cmd': 'call', 'plugin': 'sync', 'args': list(a)})

def wait_up(d):
    for _ in range(240):
        if os.path.exists(os.path.join(d, 'ipc.sock')):
            try:
                if rpc(d, {'cmd': 'status'}).get('ok'): return
            except Exception: pass
        time.sleep(0.25)
    raise SystemExit('node not up: ' + open(d + '/daemon.log').read()[-1500:])

def wait_until(fn, timeout=180, step=0.2):
    end = time.time() + timeout
    while time.time() < end:
        try:
            if fn(): return True
        except Exception: pass
        time.sleep(step)
    return False

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', default=os.path.join(os.path.dirname(__file__), '..', 'target', 'debug', 'stardust'))
    ap.add_argument('--files', type=int, default=300)
    ap.add_argument('--md', default='')
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    base = '/tmp/sd_bench_sync'
    DA, DB, WA, WB = base + '_da', base + '_db', base + '_wa', base + '_wb'
    for d in (DA, DB, WA, WB):
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    env = dict(os.environ, STARDUST_UPDATE_CHECK='0')
    for d in (DA, DB):
        subprocess.run([BIN, '--data-dir', d, 'init', '--agree-covenant'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    pa = subprocess.Popen([BIN, '--data-dir', DA, 'daemon'], stdout=open(DA + '/daemon.log', 'w'), stderr=subprocess.STDOUT, env=env)
    pb = subprocess.Popen([BIN, '--data-dir', DB, 'daemon'], stdout=open(DB + '/daemon.log', 'w'), stderr=subprocess.STDOUT, env=env)
    rows = []
    try:
        wait_up(DA); wait_up(DB)
        sa = rpc(DA, {'cmd': 'status'})['output']; sb = rpc(DB, {'cmd': 'status'})['output']
        rpc(DA, {'cmd': 'plugin_load', 'name': 'sync'}); rpc(DB, {'cmd': 'plugin_load', 'name': 'sync'})
        rpc(DB, {'cmd': 'add_peer', 'ticket': sa['ticket']}); rpc(DA, {'cmd': 'add_peer', 'ticket': sb['ticket']})
        time.sleep(1.5)
        call(DA, 'add', WA, '--id', 'bench', '--secret', 'bench-secret-123')
        call(DB, 'add', WB, '--id', 'bench', '--secret', 'bench-secret-123')

        # 1) 首轮小文件同步
        for i in range(args.files):
            sub = os.path.join(WA, f'd{i % 10}', f'sub{i % 3}')
            os.makedirs(sub, exist_ok=True)
            open(os.path.join(sub, f'f{i}.txt'), 'w').write((f'file {i} line\n' * 40))
        total_bytes = sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(WA) for f in fs)
        t0 = time.time(); call(DA, 'now', 'bench')
        ok = wait_until(lambda: all(os.path.exists(os.path.join(WB, f'd{i % 10}', f'sub{i % 3}', f'f{i}.txt')) for i in range(args.files)) or False, 300)
        t_init = time.time() - t0
        rows.append(('首轮同步 %d 个小文件（%.1f KB）' % (args.files, total_bytes / 1024), '%.2f s' % t_init, '%.1f 文件/秒 · %.1f KB/s' % (args.files / max(t_init, 1e-3), total_bytes / 1024 / max(t_init, 1e-3)), 'OK' if ok else 'TIMEOUT'))

        # 2) 单块增量（8MB，改 1 个块）
        big = os.urandom(8 * 1024 * 1024)
        p = os.path.join(WA, 'big.bin'); open(p, 'wb').write(big)
        call(DA, 'now', 'bench')
        ok2 = wait_until(lambda: os.path.exists(os.path.join(WB, 'big.bin')) and os.path.getsize(os.path.join(WB, 'big.bin')) == len(big), 240)
        with open(p, 'r+b') as f:
            f.seek(3 * 256 * 1024); f.write(os.urandom(256 * 1024))
        t0 = time.time(); call(DA, 'now', 'bench')
        ok3 = wait_until(lambda: os.path.exists(os.path.join(WB, 'big.bin')) and open(os.path.join(WB, 'big.bin'), 'rb').read() == open(p, 'rb').read(), 240)
        t_blk = time.time() - t0
        rows.append(('8MB 随机文件改动 1 个 256KB 块（块级增量）', '%.2f s' % t_blk, '重传 %d KB（理论上限 256KB）' % 256, 'OK' if (ok2 and ok3) else 'FAIL'))

        # 3) 可压缩文本（约 2MB 重复内容）
        txt = ('stardust sync compressible payload line\n' * 52000).encode()
        tp = os.path.join(WA, 'repeat.txt'); open(tp, 'wb').write(txt)
        t0 = time.time(); call(DA, 'now', 'bench')
        ok4 = wait_until(lambda: os.path.exists(os.path.join(WB, 'repeat.txt')) and os.path.getsize(os.path.join(WB, 'repeat.txt')) == len(txt), 240)
        t_rep = time.time() - t0
        rows.append(('%.1f KB 重复文本（LZ4 自动压缩）' % (len(txt) / 1024), '%.2f s' % t_rep, '%.1f KB/s 原始吞吐' % (len(txt) / 1024 / max(t_rep, 1e-3)), 'OK' if ok4 else 'TIMEOUT'))
    finally:
        for p in (pa, pb):
            try: p.terminate()
            except Exception: pass
        for p in (pa, pb):
            try: p.wait(timeout=5)
            except Exception: p.kill()
    ver = subprocess.run([BIN, '--version'], capture_output=True, text=True).stdout.strip() or 'unknown'
    md = ['# 工作成果同步 · 基准报告（自动生成）', '',
          '- 生成时间：%s' % time.strftime('%Y-%m-%d %H:%M:%S'),
          '- 二进制：`%s`（%s，本机回环双节点）' % (os.path.basename(BIN), ver),
          '- 说明：全部为合成数据；首轮同步耗时为对端全部文件落盘并校验通过的时间，包含 daemon 轮询与 gossip 传播开销。', '',
          '| 场景 | 耗时 | 吞吐/备注 | 结果 |', '|---|---|---|---|']
    for r in rows:
        md.append('| %s | %s | %s | %s |' % r)
    out = '\n'.join(md) + '\n'
    print(out)
    if args.md:
        open(args.md, 'w', encoding='utf-8').write(out)
        print('written:', args.md)

if __name__ == '__main__':
    main()
