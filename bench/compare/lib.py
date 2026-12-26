# Shared by the Python engines: dataset, timing, memory, CPU, disk, fsync counting (lib.js does the same for Node).
import json, os, re, signal, subprocess, time
import numpy as np


class Queries:
    """Only the queries: a cold process must not hold the items (their memory would hide or inflate the engine's)."""
    def __init__(self, d):
        self.meta = json.load(open(os.path.join(d, 'meta.json')))
        self.dim = self.meta['dim']
        self.queries = [json.loads(l) for l in open(os.path.join(d, 'queries.jsonl')) if l.strip()]
        self.QV = np.fromfile(os.path.join(d, 'qvectors.f32'), dtype='<f4').reshape(-1, self.dim)


class Dataset:
    def __init__(self, d):
        self.meta = json.load(open(os.path.join(d, 'meta.json')))
        self.dim = self.meta['dim']
        rd = lambda f: [json.loads(l) for l in open(os.path.join(d, f)) if l.strip()]
        self.items, self.queries = rd('items.jsonl'), rd('queries.jsonl')
        self.V = np.fromfile(os.path.join(d, 'vectors.f32'), dtype='<f4').reshape(-1, self.dim)
        self.QV = np.fromfile(os.path.join(d, 'qvectors.f32'), dtype='<f4').reshape(-1, self.dim)
        self.truth = json.load(open(os.path.join(d, 'truth.json')))


def summary(t):
    s = sorted(t)
    pc = lambda p: s[min(len(s) - 1, int(len(s) * p))]
    return {'n': len(s), 'p50': pc(0.5), 'p99': pc(0.99), 'mean': sum(s) / len(s)}


def timeit(n, fn, warm=30, min_n=None):
    """fn(i) for i in 0..n after min(n, warm) untimed calls; µs. Stops after CAP_S seconds (default 30) once min_n
    calls are timed (lib.js does the same)."""
    for i in range(min(n, warm)):
        fn(i)
    t = []
    pc = time.perf_counter_ns
    cap, start, min_n = float(os.environ.get('CAP_S', 30)) * 1e9, pc(), n if min_n is None else min_n
    for i in range(n):
        a = pc(); fn(i); t.append((pc() - a) / 1000)
        if i + 1 >= min_n and pc() - start > cap:
            break
    return summary(t)


def proc(pid='self'):
    s = open(f'/proc/{pid}/status').read()
    kb = lambda k: int((re.search(rf'^{k}:\s+(\d+)', s, re.M) or [0, 0])[1])
    st = open(f'/proc/{pid}/stat').read().split(') ')[1].split(' ')
    return {'rssMb': kb('VmRSS') / 1024, 'anonMb': kb('RssAnon') / 1024, 'threads': kb('Threads'), 'cpuMs': (int(st[11]) + int(st[12])) * 10}


def du(p):
    if not os.path.exists(p):
        return 0
    if not os.path.isdir(p):
        return os.stat(p).st_blocks * 512
    return sum(du(os.path.join(p, f)) for f in os.listdir(p))


def count_syncs(pid, fn):
    """fsync-family calls of a process (all threads) while fn runs; strace attached from outside."""
    out = f'/tmp/strace-{pid}-{time.time_ns()}.txt'
    st = subprocess.Popen(['strace', '-f', '-qq', '-c', '-o', out, '-e', 'trace=fsync,fdatasync,sync_file_range,msync,sync,syncfs', '-p', str(pid)],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.7)
    if st.poll() is not None:
        return {'error': 'strace failed to attach'}
    fn()
    time.sleep(0.3)
    st.send_signal(signal.SIGINT); st.wait()
    txt = open(out).read() if os.path.exists(out) else ''
    calls = {}
    for m in re.finditer(r'^\s*[\d.]+\s+[\d.]+\s+\d+\s+(\d+)\s+(?:\d+\s+)?(\w+)\s*$', txt, re.M):
        if m[2] != 'total':
            calls[m[2]] = int(m[1])
    return calls


def free_port():
    import socket
    s = socket.socket(); s.bind(('127.0.0.1', 0)); p = s.getsockname()[1]; s.close(); return p


def rrf(lists, k):
    m = {}
    for l in lists:
        for r, i in enumerate(l):
            m[i] = m.get(i, 0) + 1 / (61 + r)
    return [i for i, _ in sorted(m.items(), key=lambda x: (-x[1], x[0]))[:k]]
