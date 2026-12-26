# Node side of the comparison: KurwaDB (addon mounted at run time), LanceDB, sqlite-vec. Versions pinned.
FROM node:22-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends strace procps && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/cmp
RUN npm init -y >/dev/null && npm install --no-audit --no-fund \
      @lancedb/lancedb@0.42.1 apache-arrow@21.2.0 sqlite-vec@0.1.9 && npm ls --depth=0
ENV NODE_PATH=/opt/cmp/node_modules
