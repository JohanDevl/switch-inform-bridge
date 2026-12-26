# syntax=docker/dockerfile:1
#
# Multi-arch image (linux/amd64, linux/arm64), cross-compiled: the build stage
# always runs on the build machine's own platform ($BUILDPLATFORM) and
# compiles for the requested one ($TARGETPLATFORM). No emulation is needed,
# so `docker buildx build --platform linux/amd64,linux/arm64 .` works on a
# builder without QEMU/binfmt.
#
# The binary is a static musl executable (`<arch>-unknown-linux-musl`), the
# same file the GitHub Release ships. Final image: distroless static (no libc,
# no shell), non-root.
#
# Release binaries only: `docker buildx build --target artifacts \
#   --platform linux/amd64,linux/arm64 --output type=local,dest=dist .`

# Base images pinned by digest (Dependabot keeps the digests current).
FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS build
ARG BUILDARCH
# C toolchains for `ring` (the only C/assembly dependency) and the linker:
# musl-gcc for the build machine's own architecture, the Debian GNU cross gcc
# for the other one (enough for a static musl link: Rust ships the musl CRT
# and libc for these targets).
RUN set -eux; \
    case "$BUILDARCH" in \
      amd64) cross="gcc-aarch64-linux-gnu libc6-dev-arm64-cross" ;; \
      arm64) cross="gcc-x86-64-linux-gnu libc6-dev-amd64-cross" ;; \
      *) echo "unsupported build architecture: $BUILDARCH" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends musl-tools $cross; \
    rm -rf /var/lib/apt/lists/*; \
    rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

ARG TARGETARCH
# Optional cap on parallel rustc jobs (shared CI hosts); empty = all CPUs.
ARG CARGO_BUILD_JOBS=
# Caches per target architecture, locked: both platforms build in parallel,
# and cargo's own package lock lives outside the registry mount, so a shared
# registry cache races on unpacking.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=sib-cargo-registry-${TARGETARCH},sharing=locked \
    --mount=type=cache,target=/src/target,id=sib-target-${TARGETARCH},sharing=locked \
    set -eux; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl; gnu=x86_64-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-musl; gnu=aarch64-linux-gnu ;; \
      *) echo "unsupported target architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    # Native target: musl-gcc compiles ring, but must not link (its specs
    # turn Rust's static-pie into a binary needing /lib/ld-musl-*.so.1); the
    # system gcc links with Rust's self-contained musl CRT instead.
    if [ "$TARGETARCH" = "$BUILDARCH" ]; then cc=musl-gcc; ld=gcc; else cc="$gnu-gcc"; ld="$gnu-gcc"; fi; \
    upper=$(echo "$target" | tr 'a-z-' 'A-Z_'); \
    lower=$(echo "$target" | tr '-' '_'); \
    export "CC_${lower}=$cc" "CARGO_TARGET_${upper}_LINKER=$ld"; \
    if [ -z "$CARGO_BUILD_JOBS" ]; then unset CARGO_BUILD_JOBS; fi; \
    cargo build --release --locked -p switch-inform-bridge --target "$target"; \
    mkdir -p /out /data; \
    cp "target/$target/release/switch-inform-bridge" /out/switch-inform-bridge

# Release binaries (`--target artifacts --output type=local,...`).
FROM scratch AS artifacts
COPY --from=build /out/switch-inform-bridge /switch-inform-bridge

# Default (last) stage: the runtime image.
FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab AS runtime
ARG VERSION=dev
ARG REVISION=unknown
ARG SOURCE=https://github.com/JohanDevl/switch-inform-bridge
LABEL org.opencontainers.image.title="switch-inform-bridge" \
      org.opencontainers.image.description="Shows a non-UniFi managed switch in a UniFi Network controller by speaking the inform protocol on its behalf (read-only by default)." \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="${SOURCE}" \
      org.opencontainers.image.url="${SOURCE}" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=build /out/switch-inform-bridge /usr/local/bin/switch-inform-bridge
# /config/config.toml (read-only) and /data (adoption state, writable).
# /data must exist in the image and belong to nonroot (65532:65532): Docker
# initialises a new named volume from it, so the volume is writable by the
# bridge. Bind mounts are not initialised: chown the host directory to
# 65532:65532 yourself. The bridge refuses to start if /data is not writable.
COPY --from=build --chown=nonroot:nonroot /data /data
VOLUME ["/data"]
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/switch-inform-bridge"]
CMD ["--config", "/config/config.toml", "run"]
