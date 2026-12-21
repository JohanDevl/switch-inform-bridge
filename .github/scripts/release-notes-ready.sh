#!/usr/bin/env bash
# Fails unless CHANGELOG.md is ready to release <version>: a section headed
# exactly `## [<version>] - YYYY-MM-DD` (a real date, not "Unreleased"), with
# a non-empty body. The released tarballs and the GitHub Release notes carry
# this section, so it must be final before anything is published.
set -euo pipefail
version=${1:?usage: release-notes-ready.sh <version>}
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../.."
heading=$(awk -v h="## [$version]" 'index($0, h) == 1 { print; exit }' CHANGELOG.md)
if [ -z "$heading" ]; then
  echo "::error::CHANGELOG.md has no '## [$version]' section." >&2
  exit 1
fi
if ! [[ "$heading" =~ ^"## [$version] - "([0-9]{4}-[0-9]{2}-[0-9]{2})$ ]] \
  || ! date -u -d "${BASH_REMATCH[1]}" +%F >/dev/null 2>&1 \
  || [ "$(date -u -d "${BASH_REMATCH[1]}" +%F)" != "${BASH_REMATCH[1]}" ]; then
  echo "::error::CHANGELOG.md heading '$heading' is not dated: expected '## [$version] - YYYY-MM-DD' (date it on develop, through a pull request, before the release PR)." >&2
  exit 1
fi
"$here/changelog-section.sh" "$version" >/dev/null
echo "CHANGELOG.md: '$heading', section not empty."
