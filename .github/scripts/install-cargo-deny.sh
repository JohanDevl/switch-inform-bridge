#!/usr/bin/env bash
# Installs the official cargo-deny release binary, pinned by version and
# SHA-256 (GitHub release asset digest), into $RUNNER_TEMP and adds it to
# $GITHUB_PATH. Used by ci.yml (gates the publish jobs) and audit.yml
# (weekly run for new advisories).
set -euo pipefail
version=0.22.3
sha256=f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c
: "${RUNNER_TEMP:?}" "${GITHUB_PATH:?}"
name="cargo-deny-$version-x86_64-unknown-linux-musl"
cd "$RUNNER_TEMP"
curl -fsSL -o "$name.tar.gz" \
  "https://github.com/EmbarkStudios/cargo-deny/releases/download/$version/$name.tar.gz"
echo "$sha256  $name.tar.gz" | sha256sum -c -
tar -xzf "$name.tar.gz"
echo "$RUNNER_TEMP/$name" >> "$GITHUB_PATH"
