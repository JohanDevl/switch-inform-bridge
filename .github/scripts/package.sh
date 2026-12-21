#!/usr/bin/env bash
# Packs the release binaries into
#   <out>/switch-inform-bridge-v<version>-<triple>.tar.gz  (+ .sha256)
# and writes <out>/SHA256SUMS. Each archive holds the binary, LICENSE,
# README.md, CHANGELOG.md and config.example.toml.
set -euo pipefail
dist=${1:?usage: package.sh <dist> <version> <out>}
version=${2:?usage: package.sh <dist> <version> <out>}
out=${3:?usage: package.sh <dist> <version> <out>}
root=$(cd "$(dirname "$0")/../.." && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)

for pair in amd64:x86_64-unknown-linux-musl arm64:aarch64-unknown-linux-musl; do
  arch=${pair%%:*}
  triple=${pair#*:}
  name="switch-inform-bridge-v$version-$triple"
  stage=$(mktemp -d)
  mkdir "$stage/$name"
  install -m 0755 "$dist/linux_$arch/switch-inform-bridge" "$stage/$name/switch-inform-bridge"
  install -m 0644 "$root/LICENSE" "$root/README.md" "$root/CHANGELOG.md" \
    "$root/config.example.toml" "$stage/$name/"
  # Reproducible archive metadata: fixed owner and mtime (the commit's).
  mtime=$(git -C "$root" log -1 --format=%ct)
  tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="@$mtime" -cf - "$name" | gzip -9 -n > "$out/$name.tar.gz"
  rm -rf "$stage"
  (cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
done
(cd "$out" && cat ./*.tar.gz.sha256 > SHA256SUMS && cat SHA256SUMS)
