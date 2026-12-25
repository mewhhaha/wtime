#!/usr/bin/env bash
# Produce one platform's tools on Linux. Keep the image layout expected by
# native clients, including the separate system TLS and reactor fixtures.
set -euo pipefail

export WTIME_AOT_BIN="${WTIME_AOT_BIN:-$HOME/.local/opt/prev-wtime/wtime-aot}"
case "$1" in
  x86_64-windows) flags=(--windows); platform=windows; tools=images; tls=tls-windows ;;
  x86_64-macos) flags=(--macos-objects); platform=macos; tools=images; tls=tls-macos ;;
  aarch64-macos) flags=(--macos-objects --backend aarch64); platform=macos_arm; tools=images/arm64; tls=tls-macos ;;
  *) echo "Unsupported desktop target: $1" >&2; exit 1 ;;
esac

mkdir -p "$tools/$tls"
python3 -B scripts/build.py "${flags[@]}"
python3 -B scripts/build.py "${flags[@]}" --target wtime-network-2 --target wtime-network-3 \
    --target wtime-reactor --target wtime-shutdown
python3 -B scripts/check_reactor_threads.py "$tools" --build "$platform"
python3 -B scripts/build.py "${flags[@]}" --system-tls --out-dir build/tls \
    --target wtime-run --target wtime-tls-policy --target wtime-tls-p2 --target wtime-tls-p3

if [[ $platform == macos_arm ]]; then
    # Inputs for the executables that the Mac compiler produces by itself.
    goosew tests/fixtures/aot/standalone_host.goose --target wasm-direct --wasm-memory64 --wasm-fixed-regions \
        --wasm-max-pages 4096 -O2 -o "$tools/standalone-host.wasm"
    goosew tests/fixtures/aot/macos_host.goose --library --target wasm-direct --wasm-memory64 --wasm-fixed-regions \
        --wasm-max-pages 32 -O2 -o "$tools/macos-host.wasm"
fi
# A module for scripts/check_aot_workers.py, among others.
python3 -B scripts/build.py --target wtime-aot
cp build/wtime-aot.wasm "$tools/"

if [[ $platform == windows ]]; then
    cp build/*.exe build/wtime-conformance.exe.json build/wtime_c_api.dll build/wtime_c_api*.lib "$tools/"
    cp build/tls/*.exe "$tools/$tls/"
else
    cp build/*.macos.o "$tools/"
    cp build/tls/*.macos.o "$tools/$tls/"
fi
cp build/tls/LICENSE.roots "$tools/$tls/"
