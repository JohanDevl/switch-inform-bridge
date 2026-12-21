# syntax=docker/dockerfile:1
# Multi-stage build. Final image: distroless (glibc + CA certs, no shell), non-root.
# Target: linux/amd64 (e.g. Synology DS920+). For arm64, build with --platform.

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p switch-inform-bridge \
 && cp target/release/switch-inform-bridge /switch-inform-bridge \
 && mkdir /data

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /switch-inform-bridge /usr/local/bin/switch-inform-bridge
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
