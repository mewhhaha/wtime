#!/bin/sh
# Exercise the exact packaged host on a native Linux runner. Accept Podman too.
set -eu
engine=${CONTAINER_ENGINE:-docker}
archive=$1
guest=$2
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/out"
tar -xf "$archive" -C "$stage/out"
image=wtime-run:check-$$
"$engine" build --build-context "builder=$stage" -t "$image" .
trap '"$engine" image rm "$image" >/dev/null; rm -rf "$stage"' EXIT
expected=$(sha256sum "$stage/out/wtime-run")
actual=$("$engine" run --rm --entrypoint sha256sum "$image" /usr/local/bin/wtime-run)
test "${expected%% *}" = "${actual%% *}"

# tests/fixtures/native-wasi/io.wat checks argv and echoes binary stdin.
cp "$guest" "$stage/io.wasm"
chmod 644 "$stage/io.wasm"
printf 'hello\000pass\n' > "$stage/in"
printf 'eight123' > "$stage/arg"
result=0
"$engine" run --rm --read-only --network=none -i \
    -v "$stage/io.wasm:/io.wasm:ro" "$image" /io.wasm -- eight123 \
    < "$stage/in" > "$stage/stdout" 2> "$stage/stderr" || result=$?
test "$result" = 7
cmp "$stage/in" "$stage/stdout"
cmp "$stage/arg" "$stage/stderr"
