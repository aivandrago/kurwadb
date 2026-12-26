# One run of one engine (Python side) on one dataset; the same steps and output as run.js.
#
#   python3 bench/compare/run.py <engine> <config> <dataset dir> <work dir> [--idle 60] [--passes 5] [--writes 500]
#
# engines: chroma, qdrant, sqlite-vec-py (engines/*.py)
import importlib, json, os, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lib  # noqa: E402

ENGINES = {'chroma': 'engines.chroma', 'qdrant': 'engines.qdrant', 'sqlite-vec-py': 'engines.sqlitevec_py'}
K = 10


def arg(name, d):
    return int(sys.argv[sys.argv.index(name) + 1]) if name in sys.argv else d


def recall(got, truth):
    s = n = 0
    for g, t in zip(got, truth):
        if not t:
            continue
        g = set(g); s += sum(1 for x in t if x in g) / len(t); n += 1
    return s / n if n else None


def ops(h, ds, passes):
    Q = len(ds.queries); N = Q * passes
    qv = [ds.QV[i] for i in range(Q)]
    fns = {
        'vector': lambda i: h.vector(qv[i], K),
        'filtered': lambda i: h.filtered(qv[i], ds.queries[i]['node'], K),
        'fts': (lambda i: h.fts(ds.queries[i]['q'], K)) if getattr(h, 'fts', None) else None,
        'hybrid': (lambda i: h.hybrid(ds.queries[i]['q'], qv[i], K)) if getattr(h, 'hybrid', None) else None,
    }
    out, got = {}, {}
    for name, fn in fns.items():
        if fn is None:
            out[name] = None; continue
        got[name] = [fn(i) for i in range(Q)]
        out[name] = lib.timeit(N, lambda i: fn(i % Q), 30, Q)
    rec = {'vector': recall(got['vector'], ds.truth['vector']), 'filtered': recall(got['filtered'], ds.truth['filtered']),
           'ftsAgreeFts5': recall(got['fts'], ds.truth['fts5']) if 'fts' in got else None}
    return out, rec


def main():
    a = sys.argv[1:]
    if a[0] == 'cold':
        return cold(*a[1:6])
    e_name, c_name, d, w = a[:4]
    E = importlib.import_module(ENGINES[e_name])
    cfg = E.CONFIGS[c_name]
    ds = lib.Dataset(d)
    shutil.rmtree(w, ignore_errors=True); os.makedirs(w)
    r = {'engine': e_name, 'config': c_name, 'runtime': f'python {sys.version.split()[0]}', 'version': E.version(cfg), 'dataset': ds.meta, 'n': len(ds.items)}
    s0 = lib.proc()
    h = E.open(w, cfg)
    try:
        r['ingest'] = h.ingest(ds)
        r['rssAfterIngestMb'] = lib.proc()['rssMb'] - s0['rssMb']
        if getattr(h, 'server_pid', None):
            r['serverRssAfterIngestMb'] = lib.proc(h.server_pid)['rssMb']
        r['ops'], r['recall'] = ops(h, ds, arg('--passes', 5))
        h.durable_setup()
        r['ops']['durableWrite'] = lib.timeit(arg('--writes', 500), h.durable_write, 20)
        pid = getattr(h, 'server_pid', None) or os.getpid()
        def hundred():
            for i in range(100):
                h.durable_write(i)
        sy = lib.count_syncs(pid, hundred)
        r['fsyncPerWrite'] = sy if 'error' in sy else {k: v / 100 for k, v in sy.items()}
        r['notes'] = getattr(h, 'notes', [])
    finally:
        h.close()
    r['diskMb'] = lib.du(w) / 1048576
    c = subprocess.run([sys.executable, __file__, 'cold', e_name, c_name, d, w, str(arg('--idle', 0))], capture_output=True, text=True)
    if c.returncode != 0:
        raise SystemExit(f'cold child: {c.stderr}')
    r['cold'] = json.loads(c.stdout.strip().split('\n')[-1])
    shutil.rmtree(w, ignore_errors=True)
    print(json.dumps(r))


def cold(e_name, c_name, d, w, idle):
    s0 = lib.proc()
    ds = lib.Queries(d)
    s1 = lib.proc()
    t0 = time.perf_counter()
    E = importlib.import_module(ENGINES[e_name])
    E.preload()
    t1 = time.perf_counter()
    s2 = lib.proc()
    h = E.open(w, E.CONFIGS[c_name], reopen=True)
    first = h.vector(ds.QV[0], K)
    t2 = time.perf_counter()
    s3 = lib.proc()
    for i, q in enumerate(ds.queries):
        h.vector(ds.QV[i], K); h.filtered(ds.QV[i], q['node'], K)
        if getattr(h, 'fts', None):
            h.fts(q['q'], K)
    s4 = lib.proc()
    out = {'importMs': (t1 - t0) * 1000, 'openFirstQueryMs': (t2 - t1) * 1000, 'rssImportMb': s2['rssMb'] - s1['rssMb'], 'rssOpenFirstMb': s3['rssMb'] - s2['rssMb'],
           'rssAfterQueriesMb': s4['rssMb'] - s2['rssMb'], 'baseRssMb': s0['rssMb'], 'threads': s4['threads'], 'firstHits': len(first)}
    sp = getattr(h, 'server_pid', None)
    if sp:
        out['serverRssMb'] = lib.proc(sp)['rssMb']
        out['serverStartMs'] = h.server_start_ms
    idle = int(idle or 0)
    if idle > 0:
        c0 = lib.proc()['cpuMs']; z0 = lib.proc(sp)['cpuMs'] if sp else 0
        time.sleep(idle)
        out['idleCpuMs'] = lib.proc()['cpuMs'] - c0
        if sp:
            out['serverIdleCpuMs'] = lib.proc(sp)['cpuMs'] - z0
        out['idleS'] = idle
    h.close()
    print(json.dumps(out))


if __name__ == '__main__':
    main()
