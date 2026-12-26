# syntax=docker/dockerfile:1
# kurwa-server image (linux/amd64, linux/arm64). Build from the repository root with BuildKit:
#   docker build -f deploy/kurwa-cluster/Dockerfile -t kurwa-server .
#   docker buildx build --platform linux/amd64,linux/arm64 -f deploy/kurwa-cluster/Dockerfile \
#     --build-arg VERSION=0.1.0 --build-arg REVISION=$(git rev-parse HEAD) -t <registry>/kurwa-server:0.1.0 .
# The binaries are compiled on the build machine's own architecture and cross-linked for the target one, so a
# multi-arch build needs no emulation. The runtime stage is distroless (glibc, CA roots, no shell), user 65532.

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS build
ARG TARGETARCH
WORKDIR /src
# the Rust target and, when it differs from the build machine, a cross linker
RUN set -eu; host=$(dpkg --print-architecture); arch=${TARGETARCH:-$host}; \
    case "$arch" in \
      amd64) t=x86_64-unknown-linux-gnu; g=x86-64-linux-gnu ;; \
      arm64) t=aarch64-unknown-linux-gnu; g=aarch64-linux-gnu ;; \
      *) echo "unsupported architecture $arch" >&2; exit 1 ;; \
    esac; \
    if [ "$arch" != "$host" ]; then \
      apt-get update; apt-get install -y --no-install-recommends "gcc-$g" "libc6-dev-$arch-cross"; \
      rm -rf /var/lib/apt/lists/*; rustup target add "$t"; \
      echo "$g-gcc" > /linker; \
    fi; \
    echo "$t" > /target
COPY . .
RUN --mount=type=cache,id=kurwa-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=kurwa-target-$TARGETARCH,target=/src/target \
    set -eu; t=$(cat /target); \
    if [ -f /linker ]; then \
      l=$(cat /linker); u=$(echo "$t" | tr 'a-z-' 'A-Z_'); \
      export "CARGO_TARGET_${u}_LINKER=$l" "CC_$(echo "$t" | tr '-' '_')=$l"; \
    fi; \
    cargo build --locked --release --target "$t" -p kurwa-cluster --bins; \
    mkdir -p /out/bin /out/data; \
    cp "target/$t/release/kurwa-server" "target/$t/release/kurwa-bench" /out/bin/; \
    cp LICENSE NOTICE /out/

FROM gcr.io/distroless/cc-debian12:nonroot
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="kurwa-server" \
      org.opencontainers.image.description="KurwaDB server: the embedded memory engine for AI agents as a single node or a Raft-replicated cluster" \
      org.opencontainers.image.source="https://github.com/aivandrago/kurwadb" \
      org.opencontainers.image.url="https://kurwadb.dev" \
      org.opencontainers.image.documentation="https://github.com/aivandrago/kurwadb#run-with-docker" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.revision="$REVISION"
COPY --from=build /out/bin/ /usr/local/bin/
COPY --from=build /out/LICENSE /out/NOTICE /usr/share/doc/kurwadb/
# an empty /data owned by the server's user: a new named volume mounted there starts writable
COPY --from=build --chown=65532:65532 /out/data /data
USER 65532:65532
ENV KURWA_DIR=/data
VOLUME ["/data"]
EXPOSE 7700 7701 7702
HEALTHCHECK --interval=10s --timeout=5s --start-period=20s --retries=3 CMD ["/usr/local/bin/kurwa-server", "ready"]
ENTRYPOINT ["/usr/local/bin/kurwa-server"]
# one node, a cluster of its own; a cluster member gives its own arguments (deploy/docker-compose.yml)
CMD ["serve", "--id", "0", "--advertise", "127.0.0.1:7701"]
