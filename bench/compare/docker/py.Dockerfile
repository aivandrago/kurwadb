# Python side of the comparison: Chroma (persistent + its server), Qdrant (server binary from its image + the
# client's local mode), sqlite-vec in Python's SQLite (a cross-runtime check). Versions pinned.
FROM qdrant/qdrant:v1.21.0 AS qdrant
FROM python:3.12-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends strace procps libunwind8 ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=qdrant /qdrant/qdrant /usr/local/bin/qdrant
RUN pip install --no-cache-dir chromadb==1.5.9 qdrant-client==1.21.0 fastembed==0.10.0 sqlite-vec==0.1.9 \
 && pip freeze | grep -iE '^(chromadb|qdrant-client|fastembed|sqlite-vec|numpy|grpcio|onnxruntime)=='
