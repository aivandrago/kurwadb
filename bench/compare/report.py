# Markdown tables from results/<set>/*.jsonl: the median over runs, and the spread (lowest–highest median of a run).
#   python3 bench/compare/report.py bench/compare/results/<set> [...]
import json, os, statistics as S, sys

ORDER = ['kurwadb-default', 'lancedb-default', 'lancedb-tuned', 'sqlite-vec-default', 'sqlite-vec-tuned', 'sqlite-vec-py-default',
         'chroma-persistent-default', 'chroma-persistent-tuned', 'chroma-server-default',
         'qdrant-grpc-default', 'qdrant-grpc-tuned', 'qdrant-http-default', 'qdrant-local-default']
NAME = {'kurwadb-default': 'KurwaDB (Node, embedded)', 'lancedb-default': 'LanceDB (Node, embedded)', 'lancedb-tuned': 'LanceDB tuned',
        'sqlite-vec-default': 'sqlite-vec + FTS5 (Node)', 'sqlite-vec-tuned': 'sqlite-vec tuned', 'sqlite-vec-py-default': 'sqlite-vec + FTS5 (Python)',
        'chroma-persistent-default': 'Chroma persistent (Python)', 'chroma-persistent-tuned': 'Chroma persistent tuned', 'chroma-server-default': 'Chroma server (HTTP)',
        'qdrant-grpc-default': 'Qdrant server (gRPC)', 'qdrant-grpc-tuned': 'Qdrant server tuned (gRPC)', 'qdrant-http-default': 'Qdrant server (HTTP)',
        'qdrant-local-default': 'Qdrant local mode (Python)'}


def get(r, path):
    for p in path.split('.'):
        if r is None:
            return None
        r = r.get(p) if isinstance(r, dict) else None
    return r


def agg(runs, path):
    v = [x for x in (get(r, path) for r in runs) if isinstance(x, (int, float))]
    return (S.median(v), min(v), max(v), len(v)) if v else None


def fmt(a, unit='', spread=True, nd=None):
    if a is None:
        return '—'
    m, lo, hi, n = a
    def f(x):
        if nd is not None:
            return f'{x:.{nd}f}'
        return f'{x:.0f}' if abs(x) >= 100 else f'{x:.1f}' if abs(x) >= 10 else f'{x:.2f}'
    s = f'{f(m)}{unit}'
    if spread and n > 1 and hi > lo and (hi - lo) / max(abs(m), 1e-9) > 0.05:
        s += f' ({f(lo)}–{f(hi)})'
    return s


def us(a):
    """µs below 1 ms, ms above"""
    if a is None:
        return '—'
    if a[0] >= 1000:
        return fmt(tuple(x / 1000 if i < 3 else x for i, x in enumerate(a)), ' ms')
    return fmt(a, ' µs')


def load(d):
    out = {}
    for f in sorted(os.listdir(d)):
        if f.endswith('.jsonl'):
            rows = [json.loads(l) for l in open(os.path.join(d, f)) if l.strip()]
            if rows:
                out[f[:-6]] = rows
    return out


def table(head, rows):
    print('| ' + ' | '.join(head) + ' |')
    print('|' + '|'.join(['---'] + ['---:'] * (len(head) - 1)) + '|')
    for r in rows:
        print('| ' + ' | '.join(r) + ' |')
    print()


def report(d):
    R = load(d)
    bare = {k: R.pop(k) for k in list(R) if k.endswith('-bare--')}
    keys = [k for k in ORDER if k in R] + [k for k in R if k not in ORDER]
    any_r = next(iter(R.values()))[0]
    m = any_r['dataset']
    print(f"#### {os.path.basename(d)}: {m['items']} items ({m['facts']['n']} facts, {m['chunks']['n']} chunks), {m['queries']} queries, {m['dim']} dims, {m['nodes']} nodes; runs: {max(len(v) for v in R.values())}\n")
    print(f"Machine: {any_r.get('machine') or '?'}. Versions: " + '; '.join(sorted({R[k][0]['version'] for k in keys})) + '.\n')
    for k, rs in bare.items():
        idle = [r['idleCpuMs'] for r in rs if r.get('idleS')]
        print(f"Baseline {rs[0]['runtime']} alone: RSS {S.median(r['rssMb'] for r in rs):.1f} MB" + (f", idle CPU {idle[0]} ms in 60 s" if idle else '') + '.  ')
    print()
    rows = []
    for k in keys:
        rs = R[k]
        rows.append([NAME.get(k, k), us(agg(rs, 'ops.vector.p50')), us(agg(rs, 'ops.vector.p99')), fmt(agg(rs, 'recall.vector'), nd=3, spread=False),
                     us(agg(rs, 'ops.filtered.p50')), us(agg(rs, 'ops.filtered.p99')), fmt(agg(rs, 'recall.filtered'), nd=3, spread=False),
                     us(agg(rs, 'ops.fts.p50')), us(agg(rs, 'ops.fts.p99')), fmt(agg(rs, 'recall.ftsAgreeFts5'), nd=2, spread=False),
                     us(agg(rs, 'ops.hybrid.p50')), us(agg(rs, 'ops.hybrid.p99'))])
    table(['engine', 'vector p50', 'vector p99', 'recall@10', 'filtered p50', 'filtered p99', 'filtered recall@10', 'full text p50', 'full text p99', 'same top-10 as FTS5', 'hybrid p50', 'hybrid p99'], rows)
    rows = []
    for k in keys:
        rs = R[k]
        srv = agg(rs, 'cold.serverRssMb')
        sidle = agg(rs, 'cold.serverIdleCpuMs')
        idle = agg(rs, 'cold.idleCpuMs')
        fs = [get(r, 'fsyncPerWrite') for r in rs]
        fs = fs[0] if fs and isinstance(fs[0], dict) else {}
        fsn = '—' if 'error' in fs else (', '.join(f'{v:.2g} {n}' for n, v in sorted(fs.items()) if v) or '0')
        rows.append([NAME.get(k, k), fmt(agg(rs, 'ingest.ingestMs'), ' ms'), fmt(agg(rs, 'ingest.indexMs'), ' ms') if (agg(rs, 'ingest.indexMs') or (0,))[0] > 0.5 else '—',
                     fmt(agg(rs, 'cold.importMs'), ' ms'), fmt(agg(rs, 'cold.openFirstQueryMs'), ' ms'),
                     fmt(agg(rs, 'cold.rssImportMb'), ' MB'), fmt(agg(rs, 'cold.rssAfterQueriesMb'), ' MB') + (f' + server {fmt(srv, " MB")}' if srv else ''),
                     fmt(agg(rs, 'diskMb'), ' MB'), us(agg(rs, 'ops.durableWrite.p50')), us(agg(rs, 'ops.durableWrite.p99')), fsn,
                     (fmt(idle, ' ms', spread=False) if idle else '—') + (f' + server {fmt(sidle, " ms", spread=False)}' if sidle else '')])
    table(['engine', 'ingest', 'index build after', 'import', 'open + first query', 'RSS: import', 'RSS: open + queries', 'disk', 'durable write p50', 'durable write p99', 'fsync-family calls a write', 'idle CPU, 60 s'], rows)


for d in sys.argv[1:]:
    report(d)
