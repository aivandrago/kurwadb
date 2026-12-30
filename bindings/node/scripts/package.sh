#!/bin/sh
# The Node package with its native addon, one tarball per platform (no Rust, no npm install on the user's side):
#   kurwa-node-<version>-<os>-<arch>.tar.gz   (linux-x64, linux-arm64, darwin-arm64, darwin-x64)
# each a folder kurwa-node/ with index.js, cluster.js, shape.js, index.d.ts, package.json, the addon, LICENSE, NOTICE and
# KURWADB_SHA (the commit it was built from); beside them SHA256SUMS.
#   bindings/node/scripts/package.sh <out dir> [<platform>...]
# All four are built on one Linux machine with cargo-zigbuild (needs cargo, rustup, cargo-zigbuild, zig). The Linux
# addons ask for glibc 2.28 at the most, as Node.js itself does.
set -eu
out=${1:?usage: package.sh <out dir> [<platform>...]}; shift
[ $# -gt 0 ] || set -- linux-x64 linux-arm64 darwin-arm64 darwin-x64
root=$(cd "$(dirname "$0")/../../.." && pwd)
mkdir -p "$out"; out=$(cd "$out" && pwd)
cd "$root"
version=$(sed -n 's/^  "version": "\(.*\)",$/\1/p' bindings/node/package.json)
sha=${KURWADB_SHA:-$(git rev-parse HEAD)}
epoch=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}
target=${CARGO_TARGET_DIR:-$root/target}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
for p in "$@"; do
  case $p in
    linux-x64) t=x86_64-unknown-linux-gnu; z=$t.2.28; lib=libkurwa_node.so ;;
    linux-arm64) t=aarch64-unknown-linux-gnu; z=$t.2.28; lib=libkurwa_node.so ;;
    darwin-arm64) t=aarch64-apple-darwin; z=$t; lib=libkurwa_node.dylib ;;
    darwin-x64) t=x86_64-apple-darwin; z=$t; lib=libkurwa_node.dylib ;;
    *) echo "unknown platform $p" >&2; exit 2 ;;
  esac
  rustup target add "$t" >/dev/null 2>&1
  cargo zigbuild --release --locked --target "$z" -p kurwa-node
  d=$work/$p/kurwa-node; mkdir -p "$d"
  for f in index.js cluster.js shape.js index.d.ts package.json; do cp "bindings/node/$f" "$d/"; done
  cp LICENSE NOTICE "$d/"
  cp "$target/$t/release/$lib" "$d/kurwa.$p.node"
  printf '%s\n' "$sha" > "$d/KURWADB_SHA"
  chmod 644 "$d"/*
  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$epoch" -C "$work/$p" -cf - kurwa-node | gzip -n -9 > "$out/kurwa-node-$version-$p.tar.gz"
  echo "kurwa-node-$version-$p.tar.gz $(du -h "$out/kurwa-node-$version-$p.tar.gz" | cut -f1)"
done
cd "$out" && sha256sum kurwa-node-"$version"-*.tar.gz > SHA256SUMS && cat SHA256SUMS
