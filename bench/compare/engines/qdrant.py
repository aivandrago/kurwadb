# Qdrant: the server (binary of the official image, started by this process on localhost) with the gRPC or the
# HTTP client, and the Python client's local mode (no server; the client keeps the points itself).
#   default: one named dense vector (256, cosine), Qdrant's defaults (HNSW m 16 / ef_construct 100, built only past
#            the indexing threshold of 10 000 KB of vectors; below it a full scan), no payload index
#   tuned:   + keyword payload index on `node` (Qdrant's advice for filtered search) and scalar int8 quantization
#            kept in RAM with rescoring (Qdrant's documented memory/speed setting; the store quantizes to 8 bits too)
# Full text: BM25 as a sparse vector with the IDF modifier, the sparse vectors made in the client by FastEmbed's
# Qdrant/bm25 (Qdrant's advice for self-hosted); hybrid: server-side prefetch of dense and sparse top-40, RRF.
import os, subprocess, time, urllib.request
import lib

CONFIGS = {
    'grpc-default': {'mode': 'server', 'grpc': True, 'tuned': False},
    'grpc-tuned': {'mode': 'server', 'grpc': True, 'tuned': True},
    'http-default': {'mode': 'server', 'grpc': False, 'tuned': False},
    'local-default': {'mode': 'local', 'grpc': False, 'tuned': False},
}
PRE = 40
_bm25 = None


def bm25():
    global _bm25
    if _bm25 is None:
        from fastembed import SparseTextEmbedding
        _bm25 = SparseTextEmbedding('Qdrant/bm25')
    return _bm25


def preload():
    import qdrant_client  # noqa: F401
    bm25()


def version(cfg):
    import importlib.metadata as md
    sv = subprocess.run(['qdrant', '--version'], capture_output=True, text=True).stdout.strip() if cfg['mode'] == 'server' else 'local mode (no server)'
    return f'qdrant-client {md.version("qdrant-client")}, {sv}, fastembed {md.version("fastembed")} (Qdrant/bm25){", gRPC" if cfg["grpc"] else ""}'


class H:
    def __init__(self, w, cfg, reopen=False):
        from qdrant_client import QdrantClient
        self.cfg, self.notes, self.server_pid, self.proc = cfg, [], None, None
        if cfg['mode'] == 'server':
            hp, gp = lib.free_port(), lib.free_port()
            env = dict(os.environ, QDRANT__STORAGE__STORAGE_PATH=os.path.join(w, 'storage'), QDRANT__STORAGE__SNAPSHOTS_PATH=os.path.join(w, 'snapshots'),
                       QDRANT__SERVICE__HTTP_PORT=str(hp), QDRANT__SERVICE__GRPC_PORT=str(gp), QDRANT__SERVICE__HOST='127.0.0.1',
                       QDRANT__TELEMETRY_DISABLED='true', QDRANT__LOG_LEVEL='WARN')
            t0 = time.perf_counter()
            self.proc = subprocess.Popen(['qdrant'], env=env, cwd=w, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.server_pid = self.proc.pid
            while True:
                try:
                    urllib.request.urlopen(f'http://127.0.0.1:{hp}/readyz', timeout=1).read(); break
                except Exception:
                    if self.proc.poll() is not None:
                        raise RuntimeError('qdrant exited')
                    time.sleep(0.01)
            self.server_start_ms = (time.perf_counter() - t0) * 1000
            self.c = QdrantClient(host='127.0.0.1', port=hp, grpc_port=gp, prefer_grpc=cfg['grpc'], timeout=300)
        else:
            self.c = QdrantClient(path=os.path.join(w, 'local'))
        self.reopen = reopen

    def ingest(self, ds):
        from qdrant_client import models as m
        t0 = time.perf_counter()
        sparse = list(bm25().embed([x['text'] for x in ds.items], batch_size=256))
        encode_ms = (time.perf_counter() - t0) * 1000
        kw = {}
        if self.cfg['tuned']:
            kw['quantization_config'] = m.ScalarQuantization(scalar=m.ScalarQuantizationConfig(type=m.ScalarType.INT8, always_ram=True))
        self.c.create_collection('items', vectors_config={'dense': m.VectorParams(size=ds.dim, distance=m.Distance.COSINE)},
                                 sparse_vectors_config={'bm25': m.SparseVectorParams(modifier=m.Modifier.IDF)}, **kw)
        if self.cfg['tuned']:
            self.c.create_payload_index('items', 'node', field_schema=m.PayloadSchemaType.KEYWORD, wait=True)
        B = 256
        for i in range(0, len(ds.items), B):
            pts = [m.PointStruct(id=x['id'], vector={'dense': ds.V[i + j].tolist(), 'bm25': m.SparseVector(indices=sparse[i + j].indices.tolist(), values=sparse[i + j].values.tolist())},
                                 payload={'node': x['node'], 'kind': x['kind'], 'text': x['text']}) for j, x in enumerate(ds.items[i:i + B])]
            self.c.upsert('items', points=pts, wait=True)
        acked = (time.perf_counter() - t0) * 1000
        t1 = time.perf_counter()
        if self.cfg['mode'] == 'server':
            while self.c.get_collection('items').status != m.CollectionStatus.GREEN:
                time.sleep(0.05)
        info = self.c.get_collection('items')
        return {'ingestMs': acked, 'indexMs': (time.perf_counter() - t1) * 1000, 'bm25EncodeMs': encode_ms, 'indexedVectors': getattr(info, 'indexed_vectors_count', None)}

    def _ids(self, r):
        return [int(p.id) for p in r.points]

    def _sp(self):
        from qdrant_client import models as m
        return m.SearchParams(quantization=m.QuantizationSearchParams(rescore=True)) if self.cfg['tuned'] else None

    def vector(self, qv, k):
        return self._ids(self.c.query_points('items', query=qv.tolist(), using='dense', limit=k, search_params=self._sp(), with_payload=False))

    def filtered(self, qv, node, k):
        from qdrant_client import models as m
        f = m.Filter(must=[m.FieldCondition(key='node', match=m.MatchValue(value=node))])
        return self._ids(self.c.query_points('items', query=qv.tolist(), using='dense', query_filter=f, limit=k, search_params=self._sp(), with_payload=False))

    def _sq(self, q):
        from qdrant_client import models as m
        s = next(iter(bm25().query_embed(q)))
        return m.SparseVector(indices=s.indices.tolist(), values=s.values.tolist())

    def fts(self, q, k):
        return self._ids(self.c.query_points('items', query=self._sq(q), using='bm25', limit=k, with_payload=False))

    def hybrid(self, q, qv, k):
        from qdrant_client import models as m
        pre = [m.Prefetch(query=qv.tolist(), using='dense', limit=PRE, params=self._sp()), m.Prefetch(query=self._sq(q), using='bm25', limit=PRE)]
        return self._ids(self.c.query_points('items', prefetch=pre, query=m.FusionQuery(fusion=m.Fusion.RRF), limit=k, with_payload=False))

    def durable_setup(self):
        from qdrant_client import models as m
        if not self.c.collection_exists('budget'):
            self.c.create_collection('budget', vectors_config=m.VectorParams(size=1, distance=m.Distance.DOT))
        self.c.upsert('budget', points=[m.PointStruct(id=1, vector=[1.0], payload={'v': 0})], wait=True)

    def durable_write(self, i):
        self.c.set_payload('budget', payload={'v': i}, points=[1], wait=True)

    def close(self):
        try:
            self.c.close()
        except Exception:
            pass
        if self.proc:
            self.proc.terminate(); self.proc.wait()


def open(w, cfg, reopen=False):  # noqa: A001
    return H(w, cfg, reopen)
