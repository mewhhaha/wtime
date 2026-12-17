#!/bin/sh
# The bootstrap exposes atomic writes but no chmod. Set modes on the
# compiler's private staging files before renaming them into place.
set -eu
case "$0" in */*) DIR=${0%/*} ;; *) DIR=. ;; esac
AOT_ELF="$DIR/wtime-aot.host.elf"
[ -x "$AOT_ELF" ] || AOT_ELF="$DIR/wtime-aot.elf"
host_entry=--allow-files
# End launcher configuration
# The bootstrap reads files by stat size, which is zero for procfs.
unset WTIME_HOST_FLAGS WTIME_INPUT_FD
if [ -r /proc/cpuinfo ]; then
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
        CARGO_ENCODED_RUSTFLAGS="$rust_flags" "$@"
)
unset WTIME_C_STAGE WTIME_C_TOOLCHAIN WTIME_RUST_STAGE WTIME_RUST_TOOLCHAIN
# The compiler validates build options before any cache or toolchain
# work. Its plan holds only flags and indices into the original argv.
# Preserve trailing newlines in filenames through command substitution.
direct_limit=
direct_dest=
compile() {
    if [ -n "${WTIME_INPUT_FD-}" ]; then
        # Reopen at byte zero, even when the producer left its offset at EOF.
        # Limit the redirect to the compiler, including retries on cache hits.
        invoke_compiler "$@" < "$input"
    else
        invoke_compiler "$@"
    fi
}
invoke_compiler() {
    if [ -n "$direct_limit" ]; then
        # Supervise validation, worker joins and all writes to the private
        # staging directory. A killed worker can't leave a partial project.
        status=0
        reply=$(timeout --kill-after=5 "$direct_limit" "$AOT_ELF" "$host_entry" / --allow-env '*' -- "$@" && printf .) || status=$?
        if [ "$status" = 124 ]; then
            case "$backend" in
                c) phase='cgen function emission: exceeded build time limit' ;;
                rust) phase='rust codegen function emission: exceeded build time limit' ;;
                *) phase='x64: compilation time limit exceeded' ;;
            esac
            printf 'wtime-aot: %s\n' "$phase" >&2
            exit 1
        fi
        if [ "$status" != 0 ]; then exit "$status"; fi
        reply=${reply%.}
        return
    fi
    reply=$("$AOT_ELF" "$host_entry" / --allow-env '*' -- "$@" && printf .)
    reply=${reply%.}
}
input= cache= rt= jobs= toolchain=1.99.0 cpu=native limit=3600
unset WTIME_PGO_SIZE
plan=false
case "${1-}" in build|-*|'') plan=true ;; esac
for item do
    case "$item" in --pgo-use|--time-limit) plan=true; break ;; esac
done
if "$plan"; then
    compile --host-plan "$@"
    # Ask Goose which path the option parser selected (including
    # repeated flags). Reject special or oversized files before read_file.
    case "$reply" in
        "profile "*)
            profile=${reply#profile }
            if [ -f "$profile" ]; then
                WTIME_PGO_SIZE=$(stat -Lc %s -- "$profile")
            elif [ -e "$profile" ]; then WTIME_PGO_SIZE=nonregular
            else WTIME_PGO_SIZE=missing
            fi
            export WTIME_PGO_SIZE
            compile --host-plan "$@"
            ;;
    esac
    case "$reply" in
        "plan "*) ;;
        *) printf '%s' "$reply"; exit 0 ;;
    esac
    read -r backend lib module_arg cache_arg rt_arg cpu_arg jobs_arg limit_arg toolchain_arg train_arg output_arg duration <<EOF
${reply#plan }
EOF
    i=0
    for item do
        i=$((i+1))
        case "$i" in
            "$module_arg") input=$item ;;
            "$cache_arg") cache=$item ;;
            "$rt_arg") rt=$item ;;
            "$cpu_arg") cpu=$item ;;
            "$jobs_arg") jobs=${item#+} ;;
            "$limit_arg") limit=$item ;;
            "$output_arg") direct_dest=$item ;;
            "$toolchain_arg") toolchain=$item ;;
        esac
    done
else
    input=$1
fi
# Bound the whole cached build as a group. This includes the external
# compiler probes, every object and the final link. The child reparses
# argv itself, and handles TERM via its normal staging cleanup traps.
if [ "${1-}" = build ] && { [ "$limit_arg" -gt 0 ] || [ "$train_arg" -gt 0 ]; } && [ -f "$input" ]; then
    if [ "${WTIME_AOT_TIMER-}" != "$PPID" ]; then
        status=0
        timeout --kill-after=5 "$limit" sh -c 'WTIME_AOT_TIMER=$PPID; export WTIME_AOT_TIMER; exec "$0" "$@"' "$0" "$@" || status=$?
        if [ "$status" = 124 ]; then
            printf 'wtime-aot build: the build exceeded its time limit of %s\n' "$duration" >&2
            exit 1
        fi
        exit "$status"
    fi
    trap 'exit 124' TERM
fi
unset WTIME_AOT_TIMER
if [ "${1-}" != build ] && [ "${limit_arg:-0}" -gt 0 ] && [ -f "$input" ] && [ -n "$direct_dest" ]; then
    # Sub-millisecond limits can expire while reading the input. Preserve
    # the compiler's phase-specific diagnostic for those checks.
    case "$backend:$duration" in
        *:*ns|*:*µs) ;;
        *) direct_limit=$limit ;;
    esac
fi
# goosew's file API cannot inspect size before reading. Preserve the
# spelling of the module name separately from its resolved input file.
unset WTIME_INPUT_SIZE WTIME_INPUT_REAL WTIME_CACHE_ROOT WTIME_CACHE_REFRESH
if [ -n "$input" ]; then
    if [ -f "$input" ]; then
        WTIME_INPUT_SIZE=$(stat -Lc %s -- "$input")
        # Scriptw passes a regular anonymous file through an inherited fd.
        # A memfd has no canonical filesystem name for realpath to return.
        case "${input%/*}" in
            /proc/self/fd|/dev/fd)
                case "${input##*/}" in
                    ''|*[!0-9]*) ;;
                    *) export WTIME_INPUT_FD=1 ;;
                esac ;;
        esac
        if [ -z "${WTIME_INPUT_FD-}" ] && [ -L "$input" ]; then
            resolved=$(realpath -e -- "$input" && printf .)
            WTIME_INPUT_REAL=${resolved%??}
            export WTIME_INPUT_REAL
        fi
    elif [ -e "$input" ]; then WTIME_INPUT_SIZE=nonregular
    else WTIME_INPUT_SIZE=missing
    fi
    export WTIME_INPUT_SIZE
fi
c_toolchain() {
    printf 'large-unit-cgp=%s\n' "$skip_cgp"
    sha256sum < "$cc_path"
    sha256sum < "$AOT_ELF"
    "$cc_path" --version
    "$cc_path" -dumpmachine
    "$cc_path" -march=native -dM -E -x c /dev/null | LC_ALL=C sort
    ld --version | head -1
}

if [ "${1-}" = build ] && [ -f "$input" ]; then
    umask 077
    uid=$(id -u)
    if [ -n "$cache" ]; then
        root=$(realpath -m -- "$cache" && printf .)
        lexical=$(realpath -ms -- "$cache" && printf .)
        if [ "$root" != "$lexical" ]; then
            printf 'wtime-aot build: %s: cache hierarchy traverses non-root symlink %s\n' "$cache" "${lexical%??}" >&2
            exit 1
        fi
        WTIME_CACHE_ROOT=${root%??}
        if [ "$WTIME_CACHE_ROOT" = / ]; then
            printf 'wtime-aot build: %s: refusing to use filesystem root as cache directory\n' "$cache" >&2
            exit 1
        fi
        if [ ! -e "$WTIME_CACHE_ROOT" ]; then mkdir -p -- "$WTIME_CACHE_ROOT"; fi
        if [ ! -d "$WTIME_CACHE_ROOT" ] || [ -L "$WTIME_CACHE_ROOT" ]; then
            printf 'wtime-aot build: %s: cache path must be a real directory (not a symlink)\n' "$cache" >&2
            exit 1
        fi
        info=$(stat -c '%u %a' -- "$WTIME_CACHE_ROOT")
        owner=${info% *}
        mode=${info#* }
        if [ "$owner" != "$uid" ]; then
            printf 'wtime-aot build: %s: cache directory owner uid %s does not match effective uid %s\n' "$cache" "$owner" "$uid" >&2
            exit 1
        fi
        if [ "$((0$mode & 022))" != 0 ]; then
            printf 'wtime-aot build: %s: refusing pre-existing group/world-writable cache directory (mode %s)\n' "$cache" "$mode" >&2
            exit 1
        fi
        export WTIME_CACHE_ROOT
    fi
    # read_module rejects C and Rust inputs over 256 MiB before codegen.
    # Let Goose report that error without invoking external tools whose
    # CPU probe warnings could change the diagnostic.
    if [ "$WTIME_INPUT_SIZE" -gt 268435456 ]; then
        :
    elif [ "$backend" = c ]; then
        # On large guests GCC can spend minutes optimizing individual
        # functions. Use Clang when available, as in the Rust driver.
        skip_cgp=0
        if [ "$WTIME_INPUT_SIZE" -ge 131072 ] && command -v clang >/dev/null 2>&1; then
            cc_path=$(command -v clang)
            # This LLVM switch is optional and varies between Clang releases.
            if "$cc_path" -Werror -O1 -mllvm -disable-cgp -x c -c /dev/null -o /dev/null 2>/dev/null; then
                skip_cgp=1
            fi
        else
            cc_path=$(command -v cc)
        fi
        WTIME_C_TOOLCHAIN=$(c_toolchain)
        # New objects and their digests must stay on the cache filesystem
        # for atomic renames after a successful link.
        WTIME_C_STAGE=$(mktemp -d -- "$WTIME_CACHE_ROOT/.c.stage-XXXXXXXXXXXX")
        trap 'rm -rf -- "$WTIME_C_STAGE"' EXIT
        export WTIME_C_STAGE WTIME_C_TOOLCHAIN
    elif [ "$backend" = rust ]; then
        rust_flags="-Ctarget-cpu=$cpu"
        WTIME_RUST_STAGE=$(realpath -- "$(mktemp -d)")
        trap 'rm -rf -- "$WTIME_RUST_STAGE"' EXIT
        WTIME_RUST_TOOLCHAIN=$(
            sha256sum < "$AOT_ELF"
            rust_tool rustc -Vv
            rust_tool cargo -V
            rust_tool rustc --print cfg -Ctarget-cpu="$cpu"
            for config in "${CARGO_HOME:-$HOME/.cargo}"/config "${CARGO_HOME:-$HOME/.cargo}"/config.toml; do
                if [ -f "$config" ]; then sha256sum -- "$config"; fi
            done
            if [ "$lib" = 0 ] && [ -n "$rt" ]; then
                (cd -- "$rt" && sha256sum Cargo.toml && find src -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum)
            fi
        )
        export WTIME_RUST_STAGE WTIME_RUST_TOOLCHAIN
    fi
fi
# Store immutable C objects by the preprocessed unit, compiler and flags.
# The same Goose digest routine verifies small and large cache entries.
digest() {
    "$AOT_ELF" "$host_entry" / -- --host-digest "$1"
}

# Check both files before reusing a digest match. A mode change alone
# must invalidate the entry even when the file contents are unchanged.
immutable() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ -f "$1.sha256" ] && [ ! -L "$1.sha256" ] || return 1
    meta=$(stat -c '%u %a' -- "$1" "$1.sha256") || return 1
    [ "$meta" = "$uid $2
$uid 444" ]
}

compile_unit() {
    unit=$1
    shift
    pp=$WTIME_C_STAGE/$unit.i
    "$cc_path" "$@" -E -P "$WTIME_C_STAGE/$unit.c" -o "$pp"
    # CodeGenPrepare dominates compilation on very large stack-based
    # functions. Retain the requested optimizer and skip only that pass.
    # Only automatic mode emits sc_big units.
    case "$unit:$skip_cgp" in sc_big*:1) set -- "$@" -mllvm -disable-cgp ;; esac
    key=$( { printf '%s\0' "$WTIME_C_TOOLCHAIN" "$unit" "$@"; cat "$pp"; } | sha256sum)
    obj=$objects/${key%% *}.o
    local_obj=$WTIME_C_STAGE/$unit.o
    if immutable "$obj" 444 && cp -- "$obj" "$local_obj" && digest "$local_obj" | cmp -s - "$obj.sha256"; then
        return
    fi
    rm -f -- "$local_obj"
    "$cc_path" "$@" -c "$pp" -o "$local_obj"
    digest "$local_obj" > "$local_obj.sha256"
    chmod 444 -- "$local_obj" "$local_obj.sha256"
    printf '%s\n' "${key%% *}" > "$local_obj.key"
}

compile_lane() {
    slot=$1
    shift
    # Start with a distinct job per process. After the first wave, a
    # worker can claim any remaining unit. The staging directory is
    # private to this build, so claims disappear on failure or retry.
    index=0
    for name in $schedule; do
        index=$((index + 1))
        if [ "$index" -le "$lanes" ]; then
            if [ "$index" -ne "$((slot + 1))" ]; then continue; fi
        elif [ "$lanes" -gt 1 ]; then
            ticket=$WTIME_C_STAGE/$name.claim
            if [ -f "$ticket" ]; then continue; fi
            if ! (set -C; : > "$ticket") 2>/dev/null; then
                [ -f "$ticket" ] || return 1
                continue
            fi
        fi
        compile_unit "$name" "$@"
    done
}

compile_units() {
    # Only generated basenames, never the user-supplied cache path, are
    # split into words. Keep source and object order independent of --jobs.
    units=rt_exports
    total=1
    for source in "$WTIME_C_STAGE"/sc*.c "$WTIME_C_STAGE"/sh*.c; do
        base=${source##*/}
        units="$units ${base%.c}"
        total=$((total + 1))
    done
    lanes=${jobs:-0}
    # Normalize leading zeroes before using a job count in shell arithmetic.
    while [ "${lanes#0}" != "$lanes" ]; do lanes=${lanes#0}; done
    if [ -z "$lanes" ]; then lanes=$(nproc); fi
    if [ "${#lanes}" -gt 9 ] || [ "$lanes" -gt "$total" ]; then lanes=$total; fi
    schedule=$units
    if [ "$lanes" -gt 1 ] && [ "$total" -gt "$lanes" ]; then
        # The isolated functions and outlined helpers dominate compile
        # time. Start the largest of these first, preserving link order.
        sizes=$(cd -- "$WTIME_C_STAGE" && stat -c '%s %n' -- sc*.c sh*.c)
        ordered=$(printf '%s\n' "$sizes" | LC_ALL=C sort -rn)
        priority=
        regular=rt_exports
        while read -r bytes file; do
            case "$file" in
                sc_big*|sh*) priority="$priority ${file%.c}" ;;
                *) regular="$regular ${file%.c}" ;;
            esac
        done <<EOF
$ordered
EOF
        schedule="$priority $regular"
    fi
    children=
    lane=0
    while [ "$lane" -lt "$lanes" ]; do
        compile_lane "$lane" "$@" &
        children="$children $!"
        lane=$((lane + 1))
    done
    # Join all workers before cleanup, even if an earlier compiler failed.
    status=0
    for pid in $children; do wait "$pid" || status=$?; done
    return "$status"
}

publish_units() {
    for name in $units; do
        local_obj=$WTIME_C_STAGE/$name.o
        if [ -f "$local_obj.key" ]; then
            read -r key < "$local_obj.key"
            mv -fT -- "$local_obj" "$objects/$key.o"
            mv -fT -- "$local_obj.sha256" "$objects/$key.o.sha256"
        fi
    done
}

cleanup_c() {
    rm -rf -- "$WTIME_C_STAGE"
    rm -f -- "$stage" "$stage.sha256"
}

# Reuse content and mode checks on the instrumented and final artifacts.
prepare_artifact() {
    unset WTIME_CACHE_REFRESH
    compile --host-publish "$@"
    case "$reply" in
        "hit "*)
            if ! immutable "${reply#hit }" 555; then
                export WTIME_CACHE_REFRESH=1
                compile --host-publish "$@"
            fi
            ;;
    esac
}

publish_cache() {
    chmod 555 -- "$stage"
    chmod 444 -- "$stage.sha256"
    mv -fT -- "$stage" "$dest"
    mv -fT -- "$stage.sha256" "$dest.sha256"
}

build_rust() {
    dest=${reply#rust }
    set -- build --release --quiet --offline --manifest-path "$WTIME_RUST_STAGE/Cargo.toml" --target-dir "$WTIME_RUST_STAGE/target"
    if [ -n "$jobs" ] && [ "$jobs" != 0 ]; then set -- "$@" --jobs "$jobs"; fi
    if [ "$limit_arg" -le 0 ] && [ "$train_arg" -le 0 ]; then
        rust_tool timeout --kill-after=5 "$limit" cargo "$@" </dev/null
    else
        rust_tool cargo "$@" </dev/null
    fi
    case "$dest" in
        */library.so) file=libaot_guest.so ;;
        */program) file=aot-guest ;;
        *) exit 1 ;;
    esac
    stage=$(mktemp -- "$dest.stage-XXXXXXXXXXXX")
    trap 'rm -rf -- "$WTIME_RUST_STAGE"; rm -f -- "$stage" "$stage.sha256"' EXIT
    cp -- "$WTIME_RUST_STAGE/target/release/$file" "$stage"
    digest "$stage" > "$stage.sha256"
    publish_cache
}

# The training command receives only the explicitly supplied arguments
# and LLVM's private output pattern. Nonzero guest exits can be normal.
train_rust() {
    shift "$((train_arg-1))"
    raw=$WTIME_RUST_STAGE/profiles
    mkdir -- "$raw"
    env -i LLVM_PROFILE_FILE="$raw/%m-%p.profraw" "$dest" "$@" </dev/null >/dev/null 2>&1 || :
    set -- "$raw"/*.profraw
    if [ ! -f "$1" ]; then
        echo 'wtime-aot build: the training run wrote no profile' >&2
        exit 1
    fi
    sysroot=$(rust_tool rustc --print sysroot)
    host=$(rust_tool rustc -vV | sed -n 's/^host: //p')
    merge=$sysroot/lib/rustlib/$host/bin/llvm-profdata
    if [ ! -f "$merge" ]; then
        printf 'wtime-aot build: %s is missing: install it with `rustup component add llvm-tools --toolchain %s`\n' "$merge" "$toolchain" >&2
        exit 1
    fi
    merged=$WTIME_RUST_STAGE/merged.profdata
    env -i PATH="$PATH" HOME="$HOME" TMPDIR="$WTIME_RUST_STAGE" \
        "$merge" merge -o "$merged" "$@" </dev/null >/dev/null
    hash=$(sha256sum < "$merged")
    WTIME_RUST_TOOLCHAIN="$identity/profile-use/${hash%% *}"
    rust_flags="$target_flags$separator-Cprofile-use=$merged"
}

if [ "${train_arg:-0}" -gt 0 ] && [ -n "${WTIME_RUST_STAGE-}" ]; then
    identity=$WTIME_RUST_TOOLCHAIN
    WTIME_RUST_TOOLCHAIN="$identity/profile-generate"
    target_flags=$rust_flags
    separator=$(printf '\037')
    rust_flags="$target_flags$separator-Cprofile-generate"
    prepare_artifact "$@"
    case "$reply" in
        "hit "*) dest=${reply#hit } ;;
        "rust "*) build_rust ;;
        *) exit 1 ;;
    esac
    train_rust "$@"
fi

# Keep unrelated files (including Cargo's target directory) on regeneration.
# A new project can be published with one rename. In an existing tree replace
# individual files atomically, without writing through directory symlinks.
publish_project() (
    if [ -L "$2" ]; then
        printf 'wtime-aot: cannot replace project symlink %s\n' "$2" >&2
        exit 1
    fi
    if [ ! -d "$2" ]; then
        mv -fT -- "$1" "$2"
        exit
    fi
    for generated in "$1"/*; do
        if [ -d "$generated" ]; then
            publish_project "$generated" "$2/${generated##*/}"
        else
            mv -fT -- "$generated" "$2/${generated##*/}"
        fi
    done
)

if [ -n "$direct_limit" ]; then
    case "$backend" in
        c|rust)
            while [ "${direct_dest%/}" != "$direct_dest" ] && [ "$direct_dest" != / ]; do
                direct_dest=${direct_dest%/}
            done ;;
    esac
    parent=${direct_dest%/*}
    if [ "$parent" = "$direct_dest" ]; then parent=.; fi
    case "$backend" in
        c|rust) if [ -d "$direct_dest" ]; then parent=$direct_dest; fi ;;
    esac
    work=$(mktemp -d -- "$parent/.wtime-aot.stage-XXXXXXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    # Replace only the final -o value selected by the Goose parser. Paths
    # can contain spaces and newlines, or look like other command options.
    i=0
    for item do
        i=$((i+1))
        shift
        if [ "$i" = "$output_arg" ]; then item=$work/out; fi
        set -- "$@" "$item"
    done
fi
prepare_artifact "$@"
case "$direct_limit:${backend-}" in
    ?*:c|?*:rust) publish_project "$work/out" "$direct_dest"; exit 0 ;;
esac
case "$reply" in
    "hit "*) printf '%s\n' "${reply#hit }"; exit 0 ;;
    "rust "*) build_rust; printf '%s\n' "$dest"; exit 0 ;;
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
        trap cleanup_c EXIT
        set -- -std=c99 -fPIC -pthread -ffp-contract=off "-O$opt"
        if [ "$cpu" != generic ]; then set -- "$@" "-march=$cpu"; fi
        cet=
        case "$("$cc_path" -dumpmachine)" in
            x86_64*)
                if "$cc_path" -fcf-protection=return -Werror -x c -c /dev/null -o /dev/null 2>/dev/null; then
                    set -- "$@" -fcf-protection=return
                    cet=-Wl,-z,shstk
                fi ;;
        esac
        compile_units "$@"
        "$cc_path" -shared -pthread $cet "$WTIME_C_STAGE/rt_exports.o" "$WTIME_C_STAGE"/sc*.o "$WTIME_C_STAGE"/sh*.o -lm -o "$stage"
        current=$(c_toolchain)
        if [ "$current" != "$WTIME_C_TOOLCHAIN" ]; then
            echo 'wtime-aot build: C toolchain changed during build' >&2
            exit 1
        fi
        digest "$stage" > "$stage.sha256"
        publish_units
        kind=cache
        ;;
    "cache "*|"native "*)
        kind=${reply%% *}
        rest=${reply#* }
        token=${rest%% *}
        dest=${rest#* }
        stage=$dest.stage-$token
        if [ -n "$direct_limit" ]; then
            dest=$direct_dest
        else
            trap 'rm -f -- "$stage" "$stage.sha256"' EXIT
        fi
        ;;
    *) printf '%s' "$reply"; exit 0 ;;
esac
if [ "$kind" = cache ]; then
    publish_cache
    printf '%s\n' "$dest"
else
    chmod 755 -- "$stage"
    mv -fT -- "$stage" "$dest"
fi
