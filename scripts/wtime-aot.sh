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
# Preserve trailing newlines in filenames through command substitution.
reply=$("$DIR/wtime-aot.elf" --allow-files / --allow-env '*' -- --host-publish "$@" && printf .)
reply=${reply%.}
case "$reply" in
    "hit "*) printf '%s\n' "${reply#hit }"; exit 0 ;;
    "cache "*|"native "*) ;;
    *) printf '%s' "$reply"; exit 0 ;;
esac
kind=${reply%% *}
rest=${reply#* }
token=${rest%% *}
dest=${rest#* }
stage=$dest.stage-$token
trap 'rm -f -- "$stage" "$stage.sha256"' EXIT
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
