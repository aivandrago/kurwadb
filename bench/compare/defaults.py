# Side note: each engine with its OWN default embedding, text in, text queries (not the shared vectors).
#   python3 bench/compare/defaults.py <dataset dir> <work dir> chroma|qdrant
# Chroma: its default embedding function (all-MiniLM-L6-v2, ONNX, 384 dims). Qdrant: FastEmbed's default model
# (BAAI/bge-small-en-v1.5, 384 dims) in the client, the server over gRPC. Timed: ingest including the embedding,
# a text query including embedding the query. defaults.js does KurwaDB (its built-in potion-base-8M).
import json, os, shutil, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lib  # noqa: E402

ds_dir, w, eng = sys.argv[1:4]
ds = lib.Dataset(ds_dir)
shutil.rmtree(w, ignore_errors=True); os.makedirs(w)
texts = [x['text'] for x in ds.items]
Q = [q['q'] for q in ds.queries]
s0 = lib.proc()
out = {'engine': eng, 'n': len(texts)}
if eng == 'chroma':
    import chromadb
    from chromadb.utils import embedding_functions as ef
    t0 = time.perf_counter()
    f = ef.DefaultEmbeddingFunction(); f(['warm up'])
    out['modelLoadMs'] = (time.perf_counter() - t0) * 1000
    c = chromadb.PersistentClient(path=os.path.join(w, 'c'))
    col = c.create_collection('items', embedding_function=f)
    t0 = time.perf_counter()
    for i in range(0, len(texts), 1000):
        col.add(ids=[str(x['id']) for x in ds.items[i:i + 1000]], documents=texts[i:i + 1000])
    out['ingestMs'] = (time.perf_counter() - t0) * 1000
    out['query'] = lib.timeit(len(Q), lambda i: col.query(query_texts=[Q[i]], n_results=10, include=[]))
    out['model'] = 'all-MiniLM-L6-v2 (Chroma default, ONNX)'
elif eng == 'qdrant':
    from fastembed import TextEmbedding
    from qdrant_client import QdrantClient, models as m
    hp, gp = lib.free_port(), lib.free_port()
    env = dict(os.environ, QDRANT__STORAGE__STORAGE_PATH=os.path.join(w, 's'), QDRANT__SERVICE__HTTP_PORT=str(hp), QDRANT__SERVICE__GRPC_PORT=str(gp), QDRANT__TELEMETRY_DISABLED='true', QDRANT__LOG_LEVEL='WARN')
    p = subprocess.Popen(['qdrant'], env=env, cwd=w, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.5)
    t0 = time.perf_counter()
    e = TextEmbedding(); list(e.embed(['warm up']))
    out['modelLoadMs'] = (time.perf_counter() - t0) * 1000
    c = QdrantClient(host='127.0.0.1', port=hp, grpc_port=gp, prefer_grpc=True)
    c.create_collection('items', vectors_config=m.VectorParams(size=384, distance=m.Distance.COSINE))
    t0 = time.perf_counter()
    vs = list(e.embed(texts, batch_size=64))
    for i in range(0, len(texts), 256):
        c.upsert('items', points=[m.PointStruct(id=ds.items[j]['id'], vector=vs[j].tolist()) for j in range(i, min(len(texts), i + 256))], wait=True)
    out['ingestMs'] = (time.perf_counter() - t0) * 1000
    out['query'] = lib.timeit(len(Q), lambda i: c.query_points('items', query=next(iter(e.query_embed(Q[i]))).tolist(), limit=10, with_payload=False))
    out['model'] = 'BAAI/bge-small-en-v1.5 (FastEmbed default, ONNX)'
    p.terminate(); p.wait()
out['rssAddedMb'] = lib.proc()['rssMb'] - s0['rssMb']
out['modelDiskMb'] = lib.du('/models') / 1048576 if eng == 'qdrant' else lib.du(os.path.expanduser('~/.cache/chroma')) / 1048576
shutil.rmtree(w, ignore_errors=True)
print(json.dumps(out))
