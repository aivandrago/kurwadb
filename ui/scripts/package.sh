#!/bin/sh
# One archive for a machine:  package.sh <kurwa binary> <platform-arch, e.g. darwin-arm64> <out dir>
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
d="$3/kurwa-$2"
rm -rf "$d"; mkdir -p "$d"
cp "$1" "$d/kurwa"; chmod 755 "$d/kurwa"
cp "$root/LICENSE" "$root/NOTICE" "$root/ui/README.md" "$d/"
tar -C "$3" -czf "$3/kurwa-$2.tar.gz" "kurwa-$2"
echo "$3/kurwa-$2.tar.gz"
