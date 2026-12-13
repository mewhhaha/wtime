FROM debian:bookworm-slim AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl python3 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

# Expect goosew and the previous wtime-aot binary to be mounted or provided in /usr/local/bin
ARG GOOSEW=/usr/local/bin/goosew
ARG WTIME_AOT_BIN=/usr/local/bin/wtime-aot
RUN python3 -B scripts/build.py --goosew "${GOOSEW}" --wtime-aot "${WTIME_AOT_BIN}"

FROM scratch AS runtime
COPY --from=builder /src/build/wtime-cli.elf /wtime-cli
ENTRYPOINT ["/wtime-cli"]
CMD ["--help"]
