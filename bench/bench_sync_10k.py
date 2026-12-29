#!/usr/bin/env python3
"""星尘之网 · 工作成果同步 万级文件压测 + CDC 块级增量 + 跨平台文件语义验证（无第三方依赖，全合成数据）。

测量项：
  1) 万级文件首轮同步：N 个小文件（默认 10000，1KB~3KB）从 A 同步到 B 的耗时、文件/秒、成功数
  2) CDC 块级增量：2MB 伪随机文件中段改写 256 字节后重传耗时与发送块数增量
  3) 跨平台语义：软链接、可执行权限、mtime、属主（uid/gid）、xattr（macOS/Linux 均尽力验证）

用法：python3 bench/bench_sync_10k.py [--bin target/debug/stardust] [--files 10000] [--timeout 600] [--md docs/BENCH_SYNC_STRESS.md]
"""
import argparse, json, os, random, shutil, socket, stat, subprocess, sys, time

def rpc(d, req, timeout=180):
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

def wait_until(fn, timeout=180, step=0.25):
    end = time.time() + timeout
    while time.time() < end:
        try:
            v = fn()
            if v: return v
        except Exception: pass
        time.sleep(step)
    return None

def count_files(root):
    n = 0
    for _r, _ds, fs in os.walk(root):
        n += len(fs)
    return n

def set_xattr(path, value):
    if hasattr(os, 'setxattr'):
        try: os.setxattr(path, 'user.sdext', value.encode()); return True
        except OSError: return False
    r = subprocess.run(['xattr', '-w', 'user.sdext', value, path], capture_output=True)
    return r.returncode == 0

def get_xattr(path):
    if hasattr(os, 'getxattr'):
        try: return os.getxattr(path, 'user.sdext').decode()
        except OSError: return None
    r = subprocess.run(['xattr', '-p', 'user.sdext', path], capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', default=os.path.join(os.path.dirname(__file__), '..', 'target', 'debug', 'stardust'))
    ap.add_argument('--files', type=int, default=10000)
    ap.add_argument('--timeout', type=int, default=600)
    ap.add_argument('--md', default='')
    args = ap.parse_args()
    BIN = os.path.abspath(args.bin)
    base = '/tmp/sd_bench_sync10k'
    DA, DB, WA, WB = base + '_da', base + '_db', base + '_wa', base + '_wb'
    subprocess.run(['pkill', '-9', '-f', 'stardust.*--data-dir /tmp/sd_bench_sync10k'])
    time.sleep(0.3)
    for d in (DA, DB, WA, WB):
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d, exist_ok=True)
    env = dict(os.environ, STARDUST_UPDATE_CHECK='0')
    rows = []; fails = []
    def ok(cond, msg):
        print(('PASS ' if cond else 'FAIL ') + msg); sys.stdout.flush()
        if not cond: fails.append(msg)
    for d in (DA, DB):
        subprocess.run([BIN, '--data-dir', d, 'init', '--agree-covenant'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    pa = subprocess.Popen([BIN, '--data-dir', DA, 'daemon'], stdout=open(DA + '/daemon.log', 'w'), stderr=subprocess.STDOUT, env=env, start_new_session=True)
    pb = subprocess.Popen([BIN, '--data-dir', DB, 'daemon'], stdout=open(DB + '/daemon.log', 'w'), stderr=subprocess.STDOUT, env=env, start_new_session=True)
    try:
        wait_up(DA); wait_up(DB)
        sa = rpc(DA, {'cmd': 'status'})['output']; sb = rpc(DB, {'cmd': 'status'})['output']
        ok(rpc(DA, {'cmd': 'plugin_load', 'name': 'sync'}).get('ok') and rpc(DB, {'cmd': 'plugin_load', 'name': 'sync'}).get('ok'), 'A/B 加载 sync')
        rpc(DB, {'cmd': 'add_peer', 'ticket': sa['ticket']}); rpc(DA, {'cmd': 'add_peer', 'ticket': sb['ticket']})
        time.sleep(1.5)
        ok(call(DA, 'add', WA, '--id', 'stress', '--secret', 'bench-secret-123').get('ok') and call(DB, 'add', WB, '--id', 'stress', '--secret', 'bench-secret-123').get('ok'), 'A/B 添加同步目录')

        # ---- 1. 万级文件首轮同步 ----
        N = args.files
        t_gen = time.time()
        rnd = random.Random(20261229)
        for i in range(N):
            sub = os.path.join(WA, 'd%02d' % (i % 40), 's%d' % (i % 5))
            os.makedirs(sub, exist_ok=True)
            payload = ('synthetic file %d\n' % i) + ''.join(rnd.choice('abcdefghijklmnopqrstuvwxyz0123456789') for _ in range(rnd.randint(700, 2200)))
            open(os.path.join(sub, 'f%05d.txt' % i), 'w').write(payload)
        total_bytes = sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(WA) for f in fs)
        print('generated %d files, %.1f KB in %.1fs' % (N, total_bytes / 1024, time.time() - t_gen)); sys.stdout.flush()
        t0 = time.time()
        r = call(DA, 'now', 'stress'); ok(r.get('ok'), 'A 扫描并发布索引')
        def synced_cnt():
            return count_files(WB)
        got = wait_until(lambda: count_files(WB) >= N, args.timeout, 0.5)
        elapsed = time.time() - t0
        cnt = count_files(WB)
        ok(bool(got), 'B 收齐 %d/%d 个文件（%.2fs，%.1f 文件/秒，%.1f KB/s）' % (cnt, N, elapsed, cnt / max(elapsed, 1e-3), (total_bytes / 1024) / max(elapsed, 1e-3)))
        # 抽检 5 个内容一致
        same = 0
        for i in range(0, N, max(1, N // 5)):
            rel = os.path.join('d%02d' % (i % 40), 's%d' % (i % 5), 'f%05d.txt' % i)
            a = os.path.join(WA, rel); b = os.path.join(WB, rel)
            if os.path.exists(b) and open(a, 'rb').read() == open(b, 'rb').read(): same += 1
        ok(same >= 5, '抽检 5 个文件内容一致（%d/5）' % same)
        rows.append(('首轮同步 %d 个小文件（%.1f MB）' % (N, total_bytes / 1024 / 1024), '%.2f s' % elapsed, '%.1f 文件/秒 · %.1f KB/s' % (cnt / max(elapsed, 1e-3), (total_bytes / 1024) / max(elapsed, 1e-3)), 'OK' if got else 'TIMEOUT'))

        # ---- 2. CDC 块级增量 ----
        big = os.urandom(1024 * 1024 * 2)
        bp = os.path.join(WA, 'cdc', 'big.bin'); os.makedirs(os.path.dirname(bp), exist_ok=True)
        def atomic_write(path, data):
            tmp = path + '.tmp'
            open(tmp, 'wb').write(data)
            os.replace(tmp, path)
        atomic_write(bp, big)
        t0 = time.time(); call(DA, 'now', 'stress')
        ok(bool(wait_until(lambda: os.path.exists(os.path.join(WB, 'cdc', 'big.bin')) and open(os.path.join(WB, 'cdc', 'big.bin'), 'rb').read() == big, 120, 0.3)), 'B 首轮收到 2MB 随机文件且内容一致（%.2fs）' % (time.time() - t0))
        time.sleep(3)  # 等待首轮块请求/重试尾部消息处理完毕，再取基线
        def stats_sum(d, field):
            o = call(d, 'stats').get('output') or {}
            return sum(int(x.get(field, 0) or 0) for x in (o.get('folders') or []))
        b0 = stats_sum(DA, 'blocks_sent'); y0 = stats_sum(DA, 'bytes_uploaded')
        time.sleep(0.5)
        # 改写中段 256 字节（不改变长度，避免整文件重传；CDC 下仅影响所在块）
        pos = len(big) // 2
        mod = bytearray(big); mod[pos:pos + 256] = bytes((b ^ 0xFF) for b in big[pos:pos + 256]); mod = bytes(mod)
        atomic_write(bp, mod)
        t0 = time.time(); call(DA, 'now', 'stress')
        ok(bool(wait_until(lambda: os.path.exists(os.path.join(WB, 'cdc', 'big.bin')) and open(os.path.join(WB, 'cdc', 'big.bin'), 'rb').read() == mod, 60, 0.2)), 'B 收到改写后的 2MB 文件且内容一致')
        delta_t = time.time() - t0
        time.sleep(1)  # 等待尾部重复请求处理完再取统计，避免把上一轮重试计入本次增量
        dblocks = stats_sum(DA, 'blocks_sent') - b0
        # 直接核对 B 端日志：改写后本次下载只缺 1 块（跨位置 CDC 块复用命中其余块）
        b_log = open(os.path.join(DB, 'daemon.log')).read()
        reuse_ok = '本地缺 1 块' in b_log or '本地缺 2 块' in b_log
        ok(reuse_ok and 1 <= dblocks <= 4, 'CDC 增量只请求/发送变化块（blocks_sent 增量 %d，B 日志复用旧块=%s）' % (dblocks, reuse_ok))
        rows.append(('CDC 增量：2MB 随机文件中段改写 256B', '%.2f s' % delta_t, '发送块增量 %d（整文件 10 块 / 2048 KB）' % dblocks, 'OK' if reuse_ok and 1 <= dblocks <= 4 else 'FAIL'))

        # ---- 3. 跨平台文件语义 ----
        mt = 1700000000
        sp = os.path.join(WA, 'meta', 'run.sh'); os.makedirs(os.path.dirname(sp), exist_ok=True)
        open(sp, 'w').write('#!/bin/sh\necho synthetic\n'); os.chmod(sp, 0o750); os.utime(sp, (mt + 123, mt + 123))
        lp = os.path.join(WA, 'meta', 'latest.sh')
        if os.path.lexists(lp): os.remove(lp)
        os.symlink('run.sh', lp)
        xa_ok = set_xattr(sp, 'hello-xattr')
        call(DA, 'now', 'stress')
        ok(bool(wait_until(lambda: os.path.exists(os.path.join(WB, 'meta', 'run.sh')) and os.path.lexists(os.path.join(WB, 'meta', 'latest.sh')), 60, 0.3)), 'B 收到 meta/run.sh 与软链 latest.sh')
        ok(bool(wait_until(lambda: os.path.exists(os.path.join(WB, 'meta', 'run.sh')) and stat.S_IMODE(os.stat(os.path.join(WB, 'meta', 'run.sh')).st_mode) == 0o750 and abs(os.stat(os.path.join(WB, 'meta', 'run.sh')).st_mtime - (mt + 123)) < 2, 10, 0.2)), 'B 完成元数据回写（mode/mtime）')
        s1 = os.stat(sp); s2 = os.stat(os.path.join(WB, 'meta', 'run.sh'))
        ok(stat.S_IMODE(s2.st_mode) == 0o750, '保留权限位 0750（B 实际 %o）' % stat.S_IMODE(s2.st_mode))
        ok(abs(s2.st_mtime - (mt + 123)) < 2, '保留修改时间（B 实际 %s 期望 %s）' % (s2.st_mtime, mt + 123))
        ok(s2.st_uid == s1.st_uid and s2.st_gid == s1.st_gid, '保留属主 uid/gid（%s:%s）' % (s2.st_uid, s2.st_gid))
        b_lp = os.path.join(WB, 'meta', 'latest.sh')
        ok(os.path.islink(b_lp) and os.readlink(b_lp) == 'run.sh', '软链接按链接重建且目标一致（%s）' % (os.readlink(b_lp) if os.path.islink(b_lp) else 'not-a-link'))
        if xa_ok:
            ok(bool(wait_until(lambda: get_xattr(os.path.join(WB, 'meta', 'run.sh')) == 'hello-xattr', 20, 0.3)), 'xattr user.sdext 同步一致')
        else:
            print('SKIP 当前文件系统不支持 user xattr，跳过 xattr 断言'); rows.append(('xattr 同步', 'SKIP', '文件系统不支持', 'SKIP'))
        rows.append(('跨平台语义（软链/mode/mtime/uid:gid/xattr）', '见上', '0750 · mtime 保留 · uid=%s gid=%s' % (s2.st_uid, s2.st_gid), 'OK'))
    finally:
        for p in (pa, pb):
            try: os.killpg(os.getpgid(p.pid), 9)
            except Exception: pass
        for p in (pa, pb):
            try: p.wait(timeout=5)
            except Exception: pass
    print('\n==== RESULT: %d failed ====' % len(fails))
    for f in fails: print(' -', f)
    if args.md:
        lines = ['# 工作成果同步压力与语义验证（自动生成）', '', '环境：本机回环、临时数据目录、全部合成数据；`bench/bench_sync_10k.py` 实测。', '', '| 项目 | 耗时 | 吞吐/细节 | 状态 |', '|---|---|---|---|']
        for r in rows: lines.append('| %s | %s | %s | %s |' % r)
        lines.append('')
        open(args.md, 'w').write('\n'.join(lines)); print('markdown ->', args.md)
    sys.exit(1 if fails else 0)

if __name__ == '__main__':
    main()