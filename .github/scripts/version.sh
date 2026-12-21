#!/usr/bin/env bash
# Prints the workspace version ([workspace.package] version in Cargo.toml).
# Fails unless it is a plain SemVer X.Y.Z (pre-release suffixes allowed).
set -euo pipefail
cd "$(dirname "$0")/../.."
version=$(python3 -I -c '
import tomllib
with open("Cargo.toml", "rb") as f:
    print(tomllib.load(f)["workspace"]["package"]["version"])
')
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "::error::Cargo.toml [workspace.package] version is not SemVer: '$version'" >&2
  exit 1
fi
echo "$version"
