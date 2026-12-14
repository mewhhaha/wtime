#!/bin/sh
# The bootstrap exposes atomic writes but no chmod. Set modes on the
# compiler's private staging files before renaming them into place.
set -eu
case "$0" in */*) DIR=${0%/*} ;; *) DIR=. ;; esac
# The bootstrap reads files by stat size, which is zero for procfs.
if [ "${1-}" = build ] && [ -r /proc/cpuinfo ]; then
    WTIME_HOST_FLAGS=
    while IFS= read -r line; do
        case "$line" in flags*) WTIME_HOST_FLAGS=$line; break ;; esac
    done < /proc/cpuinfo
    export WTIME_HOST_FLAGS
fi
# Only source backends need a host compiler. Run Cargo away from the
# caller's project, with explicit flags and the same environment for
# toolchain identification and compilation.
rust_tool() (
    cd /
    env -i PATH="$PATH" HOME="$HOME" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
        CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_TOOLCHAIN="$toolchain" \
        TMPDIR="$WTIME_RUST_STAGE" RUST_MIN_STACK=268435456 \
        CARGO_ENCODED_RUSTFLAGS="-Ctarget-cpu=$cpu" "$@"
)
unset WTIME_C_STAGE WTIME_C_TOOLCHAIN WTIME_RUST_STAGE WTIME_RUST_TOOLCHAIN
if [ "${1-}" = build ]; then
    prev= backend= rt= jobs= lib= toolchain=1.99.0 cpu=native limit=3600
    for item do
        if [ -n "$prev" ]; then
            case "$prev" in
                --backend) backend=$item ;;
                --toolchain) toolchain=$item ;;
                --target-cpu) cpu=$item ;;
                --time-limit) limit=$item ;;
                --rt) rt=$item ;;
                --jobs) jobs=$item ;;
            esac
            prev=
        else
            case "$item" in
                --cdylib) lib=1 ;;
                --backend|--cache|--rt|--toolchain|--target-cpu|--time-limit|--jobs|--module-path|--name|--c-opt|--init-export|--pgo-gen|--pgo-use|-o) prev=$item ;;
            esac
        fi
    done
    if [ "$backend" = c ]; then
        cc_path=$(command -v cc)
        WTIME_C_TOOLCHAIN=$(sha256sum < "$cc_path"; sha256sum < "$DIR/wtime-aot.elf"; cc --version; cc -dumpmachine
            cc -march=native -dM -E -x c /dev/null | LC_ALL=C sort
            ld --version | head -1)
        WTIME_C_STAGE=$(mktemp -d)
        trap 'rm -rf -- "$WTIME_C_STAGE"' EXIT
        export WTIME_C_STAGE WTIME_C_TOOLCHAIN
    elif [ "$backend" = rust ]; then
        case "$cpu" in ''|-*|*[!0-9A-Za-z._-]*) echo 'wtime-aot build: --target-cpu takes a CPU name' >&2; exit 2 ;; esac
        case "$limit" in ''|*[!0-9.]*) echo 'wtime-aot build: --time-limit takes a positive number of seconds' >&2; exit 2 ;; esac
        case "$jobs" in *[!0-9]*) echo 'wtime-aot build: --jobs takes a number' >&2; exit 2 ;; esac
        WTIME_RUST_STAGE=$(realpath -- "$(mktemp -d)")
        trap 'rm -rf -- "$WTIME_RUST_STAGE"' EXIT
        WTIME_RUST_TOOLCHAIN=$(
            sha256sum < "$DIR/wtime-aot.elf"
            rust_tool rustc -Vv
            rust_tool cargo -V
            rust_tool rustc --print cfg -Ctarget-cpu="$cpu"
            for config in "${CARGO_HOME:-$HOME/.cargo}"/config "${CARGO_HOME:-$HOME/.cargo}"/config.toml; do
                if [ -f "$config" ]; then sha256sum -- "$config"; fi
            done
            if [ -z "$lib" ] && [ -n "$rt" ]; then
                (cd -- "$rt" && sha256sum Cargo.toml && find src -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum)
            fi
        )
        export WTIME_RUST_STAGE WTIME_RUST_TOOLCHAIN
    fi
fi
# Store immutable C objects by the preprocessed unit, compiler and flags.
# The same Goose digest routine verifies small and large cache entries.
digest() {
    "$DIR/wtime-aot.elf" --allow-files / -- --host-digest "$1"
}

compile_unit() {
    unit=$1
    shift
    pp=$WTIME_C_STAGE/$unit.i
    cc "$@" -E -P "$WTIME_C_STAGE/$unit.c" -o "$pp"
    key=$( { printf '%s\0' "$WTIME_C_TOOLCHAIN" "$unit" "$@"; cat "$pp"; } | sha256sum)
    obj=$objects/${key%% *}.o
    if [ -f "$obj" ] && [ -f "$obj.sha256" ] && digest "$obj" | cmp -s - "$obj.sha256"; then
        return
    fi
    tmp=$(mktemp -- "$obj.stage-XXXXXXXXXXXX")
    cc "$@" -c "$pp" -o "$tmp"
    digest "$tmp" > "$tmp.sha256"
    chmod 444 -- "$tmp" "$tmp.sha256"
    mv -fT -- "$tmp" "$obj"
    mv -fT -- "$tmp.sha256" "$obj.sha256"
    tmp=
}

cleanup_c() {
    rm -rf -- "$WTIME_C_STAGE"
    rm -f -- "$stage" "$stage.sha256"
    if [ -n "$tmp" ]; then rm -f -- "$tmp" "$tmp.sha256"; fi
}

# Preserve trailing newlines in filenames through command substitution.
reply=$("$DIR/wtime-aot.elf" --allow-files / --allow-env '*' -- --host-publish "$@" && printf .)
reply=${reply%.}
case "$reply" in
    "hit "*) printf '%s\n' "${reply#hit }"; exit 0 ;;
    "rust "*)
        dest=${reply#rust }
        set -- build --release --quiet --offline --manifest-path "$WTIME_RUST_STAGE/Cargo.toml" --target-dir "$WTIME_RUST_STAGE/target"
        if [ -n "$jobs" ] && [ "$jobs" != 0 ]; then set -- "$@" --jobs "$jobs"; fi
        rust_tool timeout --kill-after=5 "$limit" cargo "$@" </dev/null
        case "$dest" in
            */library.so) file=libaot_guest.so ;;
            */program) file=aot-guest ;;
            *) exit 1 ;;
        esac
        stage=$(mktemp -- "$dest.stage-XXXXXXXXXXXX")
        trap 'rm -rf -- "$WTIME_RUST_STAGE"; rm -f -- "$stage" "$stage.sha256"' EXIT
        cp -- "$WTIME_RUST_STAGE/target/release/$file" "$stage"
        digest "$stage" > "$stage.sha256"
        kind=cache
        ;;
    "cc "[012]" "*)
        rest=${reply#cc }
        opt=${rest%% *}
        rest=${rest#* }
        cpu=${rest%% *}
        dest=${rest#* }
        parent=${dest%/*}
        objects=${parent%/*}/c-obj
        mkdir -p -- "$objects"
        stage=$(mktemp -- "$dest.stage-XXXXXXXXXXXX")
        tmp=
        trap cleanup_c EXIT
        set -- -std=c99 -fPIC -pthread -ffp-contract=off "-O$opt"
        if [ "$cpu" != generic ]; then set -- "$@" "-march=$cpu"; fi
        cet=
        case "$(cc -dumpmachine)" in
            x86_64*)
                if cc -fcf-protection=return -Werror -x c -c /dev/null -o /dev/null 2>/dev/null; then
                    set -- "$@" -fcf-protection=return
                    cet=-Wl,-z,shstk
                fi ;;
        esac
        compile_unit rt_exports "$@"
        rt=$obj
        compile_unit sc0 "$@"
        code=$obj
        compile_unit sh0 "$@"
        cc -shared -pthread $cet "$rt" "$code" "$obj" -lm -o "$stage"
        digest "$stage" > "$stage.sha256"
        kind=cache
        ;;
    "cache "*|"native "*)
        kind=${reply%% *}
        rest=${reply#* }
        token=${rest%% *}
        dest=${rest#* }
        stage=$dest.stage-$token
        trap 'rm -f -- "$stage" "$stage.sha256"' EXIT
        ;;
    *) printf '%s' "$reply"; exit 0 ;;
esac
if [ "$kind" = cache ]; then
    chmod 555 -- "$stage"
    chmod 444 -- "$stage.sha256"
    mv -fT -- "$stage" "$dest"
    mv -fT -- "$stage.sha256" "$dest.sha256"
    printf '%s\n' "$dest"
else
    chmod 755 -- "$stage"
    mv -fT -- "$stage" "$dest"
fi
