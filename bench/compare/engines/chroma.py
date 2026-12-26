# Chroma: PersistentClient in the Python process (embedded), and the same storage served by `chroma run` with the
# HTTP client (server mode, one localhost hop).
#   default: Chroma's default HNSW settings (space l2 = cosine order on unit vectors)
#   tuned:   space cosine, ef_construction 400, ef_search 500, max_neighbors 32: the knobs Chroma documents for
#            recall, raised until recall@10 passed 0.99 on the x1 set (ef_search 200 / ef_construction 200 gave 0.90)
# Full text: Chroma's local `where_document` is a filter ($contains, $regex), not a ranked search, so there is no
# full-text or hybrid row for it (ranked sparse/hybrid search is documented for Chroma Cloud).
import os, subprocess, time
import lib

CONFIGS = {
    'persistent-default': {'server': False, 'hnsw': None},
    'persistent-tuned': {'server': False, 'hnsw': {'space': 'cosine', 'ef_construction': 400, 'ef_search': 500, 'max_neighbors': 32}},
    'server-default': {'server': True, 'hnsw': None},
}


def preload():
    import chromadb  # noqa: F401


def version(cfg):
    import chromadb
    return f'chromadb {chromadb.__version__} ({"chroma run server, HttpClient" if cfg["server"] else "PersistentClient"})'


class H:
    def __init__(self, w, cfg, reopen=False):
        import chromadb
        self.cfg, self.notes, self.server_pid, self.proc = cfg, [], None, None
        path = os.path.join(w, 'chroma')
        if cfg['server']:
            port = lib.free_port()
            t0 = time.perf_counter()
            self.proc = subprocess.Popen(['chroma', 'run', '--path', path, '--port', str(port), '--host', '127.0.0.1'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.server_pid = self.proc.pid
            while True:
                try:
                    self.client = chromadb.HttpClient(host='127.0.0.1', port=port); self.client.heartbeat(); break
                except Exception:
                    if self.proc.poll() is not None:
                        raise RuntimeError('chroma server exited')
                    time.sleep(0.02)
            self.server_start_ms = (time.perf_counter() - t0) * 1000
        else:
            self.client = chromadb.PersistentClient(path=path)
        kw = {'embedding_function': None}
        if cfg['hnsw']:
            kw['configuration'] = {'hnsw': cfg['hnsw']}
        self.col = self.client.get_collection('items', embedding_function=None) if reopen else self.client.get_or_create_collection('items', **kw)

    def ingest(self, ds):
        t0 = time.perf_counter()
        b = min(self.client.get_max_batch_size(), 4096)
        for i in range(0, len(ds.items), b):
            part = ds.items[i:i + b]
            self.col.add(ids=[str(x['id']) for x in part], embeddings=ds.V[i:i + len(part)], documents=[x['text'] for x in part],
                         metadatas=[{'node': x['node'], 'kind': x['kind']} for x in part])
        return {'ingestMs': (time.perf_counter() - t0) * 1000, 'indexMs': 0, 'batch': b}

    def _ids(self, r):
        return [int(x) for x in r['ids'][0]]

    def vector(self, qv, k):
        return self._ids(self.col.query(query_embeddings=[qv], n_results=k, include=[]))

    def filtered(self, qv, node, k):
        return self._ids(self.col.query(query_embeddings=[qv], n_results=k, where={'node': node}, include=[]))

    def durable_setup(self):
        self.budget = self.client.get_or_create_collection('budget', embedding_function=None)
        self.budget.upsert(ids=['t1'], embeddings=[[1.0]], metadatas=[{'v': 0}])

    def durable_write(self, i):
        self.budget.upsert(ids=['t1'], embeddings=[[1.0]], metadatas=[{'v': i}])

    def close(self):
        if self.proc:
            self.proc.terminate(); self.proc.wait()


def open(w, cfg, reopen=False):  # noqa: A001
    return H(w, cfg, reopen)
