# syntax=docker/dockerfile:1.7
# Multi-stage production container image for `wtime-run` (native AOT Component Model + WASI P1/P2 + TLS).

FROM rust:1.99-bookworm AS builder

WORKDIR /src

COPY Cargo.toml Cargo.lock rust-toolchain.toml LICENSE-MIT LICENSE-APACHE README.md ./
COPY crates ./crates
COPY tools/wtime-aot ./tools/wtime-aot
COPY tools/wtime-wasi ./tools/wtime-wasi
COPY tools/wtime-wasi-host ./tools/wtime-wasi-host
COPY tools/wtime-component ./tools/wtime-component
COPY tools/wtime-bindgen ./tools/wtime-bindgen
COPY tools/wtime-component-host ./tools/wtime-component-host

RUN cargo build --release --locked --features tls \
      --manifest-path tools/wtime-component-host/Cargo.toml \
      --bin wtime-run \
    && strip /src/tools/wtime-component-host/target/release/wtime-run

FROM gcr.io/distroless/cc-debian12:nonroot

LABEL org.opencontainers.image.title="wtime-run" \
      org.opencontainers.image.description="Native AOT WebAssembly Component Model and WASI runtime" \
      org.opencontainers.image.source="https://github.com/mewhhaha/wtime" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=builder /src/tools/wtime-component-host/target/release/wtime-run /usr/local/bin/wtime-run

USER nonroot:nonroot

ENTRYPOINT ["/usr/local/bin/wtime-run"]
