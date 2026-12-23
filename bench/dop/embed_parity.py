"""Compare the embedded tokenizer + mean pooling with the reference model2vec library.

    node bench/dop/embed_dump.js <model dir> > /tmp/ours.json
    pip install model2vec && python3 bench/dop/embed_parity.py <model dir> /tmp/ours.json
Prints the cosine between our vector and the reference one for every sentence, and the worst.
"""
import json, sys
import numpy as np
from model2vec import StaticModel

model = StaticModel.from_pretrained(sys.argv[1])
ours = json.load(open(sys.argv[2]))
ref = model.encode([x["text"] for x in ours])
worst = 1.0
for x, r in zip(ours, ref):
    a = np.array(x["vector"], dtype=np.float32)
    na, nr = np.linalg.norm(a), np.linalg.norm(r)
    if na == 0 and nr == 0:
        print(f"both zero  {x['text'][:70]!r}")
        continue
    c = float(np.dot(a, r) / (na * nr + 1e-12))
    worst = min(worst, c)
    print(f"{c:.6f}  {x['text'][:70]!r}")
print(f"worst cosine {worst:.6f} over {len(ours)} texts (texts with no known word piece are zero in both and skipped)")
