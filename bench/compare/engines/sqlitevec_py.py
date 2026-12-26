# sqlite-vec in Python's sqlite3: the same schema and queries as engines/sqlitevec.js (default config), to show what
# the runtime and its binding add — the Python engines are measured through Python, the Node ones through Node.
import os, time
import lib

CONFIGS = {'default': {}}
STOP = {'an', 'to', 'of', 'in', 'on', 'is', 'it', 'be', 'by', 'at', 'as', 'or', 'if', 'do', 'we', 'me', 'my', 'no', 'so', 'up', 'the', 'and', 'for', 'with', 'this', 'that', 'from', 'are', 'was', 'not', 'but', 'you', 'all', 'can', 'has', 'have', 'its', 'our', 'into', 'out', 'when', 'what', 'which', 'will', 'one', 'there', 'their', 'then', 'than', 'also', 'only', 'how', 'who', 'why', 'where', 'step', 'ticket', 'please'}


def fts_match(t):
    import re
    seen, out = set(), []
    for w in re.findall(r'[^\W_]{2,}', t.lower()):
        if w not in STOP and w not in seen:
            seen.add(w); out.append(w)
    return ' OR '.join(f'"{w}"' for w in out[:32])


def preload():
    import sqlite3, sqlite_vec  # noqa: F401


def version(cfg):
    import sqlite3, sqlite_vec
    db = sqlite3.connect(':memory:'); db.enable_load_extension(True); sqlite_vec.load(db)
    return f'sqlite-vec {db.execute("select vec_version()").fetchone()[0]} in SQLite {sqlite3.sqlite_version} (Python sqlite3)'


class H:
    def __init__(self, w, cfg, reopen=False):
        import sqlite3, sqlite_vec
        self.notes, self.server_pid = [], None
        self.db = sqlite3.connect(os.path.join(w, 'db.sqlite'), isolation_level=None)
        self.db.enable_load_extension(True); sqlite_vec.load(self.db)
        self.db.execute('PRAGMA synchronous = FULL')

    def ingest(self, ds):
        t0 = time.perf_counter()
        d = self.db
        d.executescript(f"""CREATE TABLE items (id INTEGER PRIMARY KEY, kind TEXT, node TEXT, text TEXT); CREATE INDEX items_node ON items (node);
          CREATE VIRTUAL TABLE items_fts USING fts5(text, content = 'items', content_rowid = 'id', tokenize = 'porter unicode61 remove_diacritics 2');
          CREATE VIRTUAL TABLE vec USING vec0(embedding float[{ds.dim}])""")
        for i in range(0, len(ds.items), 500):
            d.execute('BEGIN')
            for j in range(i, min(len(ds.items), i + 500)):
                it = ds.items[j]
                d.execute('INSERT INTO items VALUES (?, ?, ?, ?)', (it['id'], it['kind'], it['node'], it['text']))
                d.execute('INSERT INTO items_fts (rowid, text) VALUES (?, ?)', (it['id'], it['text']))
                d.execute('INSERT INTO vec (rowid, embedding) VALUES (?, ?)', (it['id'], ds.V[j].tobytes()))
            d.execute('COMMIT')
        return {'ingestMs': (time.perf_counter() - t0) * 1000, 'indexMs': 0}

    def vector(self, qv, k):
        return [r[0] for r in self.db.execute('SELECT rowid FROM vec WHERE embedding MATCH ? AND k = ? ORDER BY distance', (qv.tobytes(), k))]

    def filtered(self, qv, node, k):
        return [r[0] for r in self.db.execute('SELECT rowid FROM vec WHERE embedding MATCH ? AND k = ? AND rowid IN (SELECT id FROM items WHERE node = ?) ORDER BY distance', (qv.tobytes(), k, node))]

    def fts(self, q, k):
        m = fts_match(q)
        return [r[0] for r in self.db.execute('SELECT rowid FROM items_fts WHERE items_fts MATCH ? ORDER BY bm25(items_fts), rowid LIMIT ?', (m, k))] if m else []

    def hybrid(self, q, qv, k):
        return lib.rrf([self.fts(q, 40), self.vector(qv, 40)], k)

    def durable_setup(self):
        self.db.executescript("CREATE TABLE IF NOT EXISTS budget (k TEXT PRIMARY KEY, v INTEGER NOT NULL); INSERT OR IGNORE INTO budget VALUES ('t1', 0)")

    def durable_write(self, i):
        self.db.execute("UPDATE budget SET v = v + ? WHERE k = 't1'", (1 + i % 7,))

    def close(self):
        self.db.close()


def open(w, cfg, reopen=False):  # noqa: A001
    return H(w, cfg, reopen)
