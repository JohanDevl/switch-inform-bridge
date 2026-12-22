#!/usr/bin/env bash
# Throwaway BuildKit builder for the image builds.
#
#   ephemeral-builder.sh create   creates and boots a builder with a unique
#                                 name, and points the rest of the job at it
#                                 (BUILDX_BUILDER and BUILDX_CONFIG in
#                                 $GITHUB_ENV)
#   ephemeral-builder.sh rm       removes it with its state (run in an
#                                 `if: always()` step)
#
# Why: the runner's default builder cannot export multi-platform images, and
# published images and release binaries must be built from scratch, never from
# a cache a pull request could have written to. The BuildKit image is pinned
# by digest ($BUILDKIT_IMAGE).
set -euo pipefail
: "${GITHUB_RUN_ID:?}" "${GITHUB_RUN_ATTEMPT:?}" "${GITHUB_JOB:?}"
name="sib-$GITHUB_JOB-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
case "${1:-}" in
  create)
    : "${BUILDKIT_IMAGE:?set BUILDKIT_IMAGE}" "${GITHUB_ENV:?}"
    docker buildx create --name "$name" --driver docker-container \
      --driver-opt "image=$BUILDKIT_IMAGE" --bootstrap >/dev/null
    # buildx keeps its builders under $DOCKER_CONFIG by default: pin that
    # directory, or a later step that changes DOCKER_CONFIG (the job-local
    # GHCR login) no longer finds the builder.
    {
      echo "BUILDX_BUILDER=$name"
      echo "BUILDX_CONFIG=${BUILDX_CONFIG:-${DOCKER_CONFIG:-$HOME/.docker}/buildx}"
    } >> "$GITHUB_ENV"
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
