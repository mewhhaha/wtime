#!/usr/bin/env bash
# Builds build/onepass, compiled by itself. Needs goosew and, for the first
# step only, wtime-aot. A changed runtime (host.goose) also renews host.bin.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p build
[[ -s host.bin ]] || printf x > host.bin
wasm() {
    goosew main.goose --target wasm-direct --wasm-bundled-host --wasm-memory64 --wasm-sparse-stacks \
        --wasm-max-pages 1048576 -O2 -o build/onepass.wasm
}
wasm
wtime-aot build/onepass.wasm -o build/first
goosew host.goose --library --target wasm-direct --wasm-memory64 --wasm-fixed-regions --wasm-max-pages 65536 \
    -O2 -o build/host.wasm
build/first --allow-files / --runtime build/host.wasm -o build/host.bin
if ! cmp -s build/host.bin host.bin; then
    cp build/host.bin host.bin
    wasm
    wtime-aot build/onepass.wasm -o build/first
fi
build/first --allow-files / --allow-fork --trust build/onepass.wasm -o build/second
chmod +x build/second
if [[ -n "${FIRST:-}" ]]; then exit; fi
build/second --trust build/onepass.wasm -o build/onepass
cmp build/second build/onepass
