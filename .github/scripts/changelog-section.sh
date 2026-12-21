#!/usr/bin/env bash
# Prints the body of the `## [<version>]` section of CHANGELOG.md (Keep a
# Changelog format), without its heading. Fails if the section is missing or
# empty: a release must have notes.
set -euo pipefail
version=${1:?usage: changelog-section.sh <version>}
cd "$(dirname "$0")/../.."
body=$(awk -v v="$version" '
  /^## \[/ { if (found) exit; if (index($0, "## [" v "]") == 1) { found = 1; next } }
  found && /^\[[^]]+\]: / { exit }
  found { print }
' CHANGELOG.md | sed -e '/./,$!d')
if [ -z "${body//[[:space:]]/}" ]; then
  echo "::error::CHANGELOG.md has no '## [$version]' section (or it is empty)" >&2
  exit 1
fi
printf '%s\n' "$body"
