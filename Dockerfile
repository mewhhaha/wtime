# syntax=docker/dockerfile:1.7
# The bootstrap compiler runs on Linux x64 and cross-compiles the ARM64 host.
# Release automation supplies the already verified runner as a named build
# context called "builder", with the same /out layout as this stage.
FROM --platform=linux/amd64 docker.io/library/debian:trixie-slim AS builder
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl python3 libgcc-s1 && rm -rf /var/lib/apt/lists/*
RUN set -eu; mkdir -p /opt/goose; \
    curl -fsSL --retry 4 -o goose.tar.gz https://github.com/mewhhaha/goose-to-wasm/releases/download/v2026.6-27/goose-to-wasm-v2026.6-27-linux-x64.tar.gz; \
    curl -fsSL --retry 4 -o aot.tar.gz https://github.com/mewhhaha/wtime/releases/download/v0.18.54/wtime-aot-v0.18.54-x86_64-unknown-linux-gnu.tar.gz; \
    echo '12d86008caa5f8c1c936a0f1a5feab4066ccffeb419be3ceca2b97ef97dad640  goose.tar.gz' | sha256sum -c -; \
    echo '83ec860dcf3d21191ff5d3b8a54e6e4682e5834cb92b8c4c1d2d05ec159b62c8  aot.tar.gz' | sha256sum -c -; \
    tar -xf goose.tar.gz --strip-components=1 -C /opt/goose; \
    tar -xf aot.tar.gz -C /usr/local/bin wtime-aot; \
    chmod +x /opt/goose/bin/goosew /usr/local/bin/wtime-aot
COPY scripts ./scripts
COPY src ./src
ARG TARGETARCH
RUN set -eu; case "$TARGETARCH" in amd64) arch=x64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac; \
    python3 -B scripts/build.py --goosew /opt/goose/bin/goosew --backend "$arch" \
      --target wtime-aot --target wtime-run --system-tls; \
    python3 -B scripts/package_aot.py --tool build/wtime-run.host.elf /out/wtime-run; \
    cp build/LICENSE.roots /out/

FROM docker.io/library/debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.title="wtime-run" \
      org.opencontainers.image.description="Native AOT WebAssembly Component Model and WASI runtime" \
      org.opencontainers.image.source="https://github.com/mewhhaha/wtime" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
RUN apt-get update && apt-get install -y --no-install-recommends libssl3 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder --chmod=0755 /out/wtime-run /usr/local/bin/wtime-run
COPY --from=builder --chmod=0644 /out/LICENSE.roots /usr/share/doc/wtime-run/LICENSE.roots
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/wtime-run"]
