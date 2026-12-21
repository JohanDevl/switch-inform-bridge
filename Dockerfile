# syntax=docker/dockerfile:1
# Multi-stage build. Final image: distroless (glibc + CA certs, no shell), non-root.
# Target: linux/amd64 (e.g. Synology DS920+). For arm64, build with --platform.

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p switch-inform-bridge \
 && cp target/release/switch-inform-bridge /switch-inform-bridge

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /switch-inform-bridge /usr/local/bin/switch-inform-bridge
# /config/config.toml (read-only) and /data (adoption state, writable).
VOLUME ["/data"]
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/switch-inform-bridge"]
CMD ["--config", "/config/config.toml", "run"]
