#!/usr/bin/env bash
# Throwaway BuildKit builder for the publish jobs.
#
#   ephemeral-builder.sh create   creates and boots a builder with a unique
#                                 name, and points the rest of the job at it
#                                 (BUILDX_BUILDER in $GITHUB_ENV)
#   ephemeral-builder.sh rm       removes it with its state (run in an
#                                 `if: always()` step)
#
# Why: the runner's persistent builder keeps layer and cargo cache mounts
# (`sib-cargo-registry-*`, `sib-target-*`) that every build, including pull
# requests and Dependabot, can write to. Published images and release
# binaries are built from scratch here instead, so they never come from a
# cache a pull request could have poisoned. The BuildKit image is pinned by
# digest ($BUILDKIT_IMAGE).
set -euo pipefail
: "${GITHUB_RUN_ID:?}" "${GITHUB_RUN_ATTEMPT:?}" "${GITHUB_JOB:?}"
name="sib-$GITHUB_JOB-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
case "${1:-}" in
  create)
    : "${BUILDKIT_IMAGE:?set BUILDKIT_IMAGE}" "${GITHUB_ENV:?}"
    docker buildx create --name "$name" --driver docker-container \
      --driver-opt "image=$BUILDKIT_IMAGE" --bootstrap >/dev/null
    echo "BUILDX_BUILDER=$name" >> "$GITHUB_ENV"
    docker buildx inspect "$name" | sed -n '1,/^Platforms:/p'
    ;;
  rm)
    if docker buildx inspect "$name" >/dev/null 2>&1; then
      docker buildx rm --force "$name"
    fi
    ;;
  *)
    echo "usage: ephemeral-builder.sh create|rm" >&2
    exit 2
    ;;
esac
