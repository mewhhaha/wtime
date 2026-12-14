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
# Only a C build needs an external compiler. The Goose compiler
# generates the sources and chooses the cache key and optimization level.
unset WTIME_C_STAGE WTIME_C_TOOLCHAIN
if [ "${1-}" = build ]; then
    prev=
    for item do
        if [ "$prev" = --backend ] && [ "$item" = c ]; then
            cc_path=$(command -v cc)
            WTIME_C_TOOLCHAIN=$(sha256sum < "$cc_path"; sha256sum < "$DIR/wtime-aot.elf"; cc --version; cc -dumpmachine
                cc -march=native -dM -E -x c /dev/null | LC_ALL=C sort
                ld --version | head -1)
            WTIME_C_STAGE=$(mktemp -d)
            trap 'rm -rf -- "$WTIME_C_STAGE"' EXIT
            export WTIME_C_STAGE WTIME_C_TOOLCHAIN
            break
        fi
        prev=$item
    done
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
