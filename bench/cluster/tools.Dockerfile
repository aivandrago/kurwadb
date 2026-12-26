# The driver's tools: docker CLI, k3d, kubectl, helm (arm64 or amd64 by the build host).
FROM alpine:3.21
ARG TARGETARCH=arm64
RUN apk add --no-cache bash curl jq coreutils docker-cli python3 \
 && curl -fsSL -o /usr/local/bin/kubectl https://dl.k8s.io/release/v1.31.4/bin/linux/${TARGETARCH}/kubectl \
 && curl -fsSL -o /usr/local/bin/k3d https://github.com/k3d-io/k3d/releases/download/v5.7.5/k3d-linux-${TARGETARCH} \
 && curl -fsSL https://get.helm.sh/helm-v3.16.4-linux-${TARGETARCH}.tar.gz | tar -xz -C /tmp && mv /tmp/linux-${TARGETARCH}/helm /usr/local/bin/helm \
 && chmod +x /usr/local/bin/kubectl /usr/local/bin/k3d
