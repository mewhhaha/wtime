#!/usr/bin/env bash
# Compare one precompiled game and one input script, without editing its checkout.
set -euo pipefail

if [[ $# != 5 ]]; then
    echo "usage: $0 PEN GAME.wasm ASSETS STEPS FRAMES" >&2
    exit 2
fi
: "${PEN_WTIME_AOT_TIER_LIB:?set the trusted libwtime_tier.so path}"
: "${PEN_WTIME_AOT_BIN:?set the regular wtime-aot compiler path}"
pen=$(realpath "$1")
assets=$(realpath "$3")
steps=$(cat "$4")
frames=$5
tier=$(realpath "$PEN_WTIME_AOT_TIER_LIB")
export PEN_WTIME_AOT_BIN="$(realpath "$PEN_WTIME_AOT_BIN")"
export PEN_WTIME_AOT=1 PEN_WTIME_AOT_BACKEND=x64 PEN_WTIME_AOT_TARGET_CPU=native
export PEN_REPORTS=off PEN_STARTUP=1
unset PEN_WTIME_AOT_TIER_LIB PEN_WTIME_AOT_BASELINE PEN_WTIME_AOT_SO
work=$(mktemp -d "${TMPDIR:-/var/tmp}/wtime-pen.XXXXXXXX")
echo "Run artifacts in $work"
mkdir "$work/game"
cp "$2" "$work/game/game.wasm"
cd "$work"
sha256sum game/game.wasm "$pen" "$PEN_WTIME_AOT_BIN" "$tier"

for mode in full tier; do
    mkdir "$mode"
    export PEN_WTIME_AOT_CACHE="$work/$mode/cache"
    if [[ $mode == tier ]]; then
        export PEN_WTIME_AOT_TIER_LIB="$tier" PEN_WTIME_AOT_TIER_TRACE=1
    fi
    "$pen" --game "$work/game" --assets "$assets" --headless --mute \
        --frames "$frames" --fps 60 --size 1920x1080 --script "$steps" \
        --data "$work/$mode/data" --shots "$work/$mode/shots" \
        --trace "$work/$mode/frames.trace" --screenshot "$work/$mode/frame.png" \
        >"$mode/log" 2>&1 || { tail -n 20 "$mode/log" >&2; exit 1; }
    grep 'game module ready .*wtime-aot' "$mode/log"
    test "$(wc -l <"$mode/frames.trace")" -eq "$frames"
done
grep 'wtime tier tick=.*promoted=' tier/log
if grep -E 'wtime tier (stopped|promotion stopped)' tier/log; then exit 1; fi
cmp full/frames.trace tier/frames.trace
sha256sum full/frames.trace tier/frames.trace
