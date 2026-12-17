"""Exercise Store CLI interchange on Linux ARM64, macOS and Windows."""
import argparse
import re
from pathlib import Path
import subprocess
import tempfile

from check_precompiled import LINKED_FUEL, native_diagnostic
from check_store_targets import FLAGS, INPUTS, STORE_TARGETS, version


def invoke(host, *args):
    p = subprocess.run([*host, *args], capture_output=True, timeout=60)
    return p.returncode, p.stdout, p.stderr


def build_probe(output, entry):
    import build
    goosew = build.find_goosew(None)
    prev = build.find_prev_wtime_aot(None)
    cache = build.ROOT / "build" / "goosew-cache"
    cache.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        wasm = Path(td).resolve() / "guard.wasm"
        build.build_host(goosew, ["--target", "wasm-direct", "--wasm-memory64",
                         "--wasm-max-pages", "262144", "-O2", "-o", str(wasm)],
                         entry, linux=False, arm_store=True)
        build.link_linux_host(goosew, prev, build.tool_digest(prev), cache,
                              "-O2", wasm, output.resolve(), "aarch64")


def check_guard(rust, guard, images, tmp):
    # The worker requires a native Linux kernel, including when emulated.
    name = "stack_guard_overflow_recovers_with_single_frame_fault_pc_backtrace"
    for stem in (name, name + "_large_frame"):
        compiled = tmp / f"{stem}.cwasm"
        subprocess.run([*rust, "compile", images / f"{stem}.wasm", "-o", compiled], check=True)
        for image in (compiled, images / f"{stem}.aarch64-linux.cwasm"):
            result = invoke([guard.resolve(), "--allow-files", "/", "--"], image.resolve())
            assert result[0] == 0 and b"ping returned 77" in result[1], (image, result)
    print("Both producers recovered on both ARM64 guard guests and reused the Store")


def check_managed(rust, goose, tmp):
    for name in ("exception-slabs", "exception-rethrow", "exception-moving"):
        source = INPUTS / f"{name}.wasm"
        producers = (rust, goose)
        for producer in producers:
            image = tmp / f"{name}.cwasm"
            image.unlink(missing_ok=True)
            result = invoke(producer, "compile", source, "-o", image)
            assert result == (0, b"", b""), (name, producer, result)
            for host in (rust, goose):
                result = invoke(host, "--allow-precompiled", image)
                assert result == (42, b"", b""), (name, producer, host, result)
        print(f"{name} returned 42 on both hosts with {len(producers)} producer(s)")

    for name, budget in LINKED_FUEL.items():
        if not name.startswith("gc"):
            continue
        for metered in (False, True):
            flags = ["--fuel"] if metered else []
            images = []
            for producer, label in ((rust, "rust"), (goose, "goose")):
                image = tmp / f"{name}-{metered}-{label}.cwasm"
                source = INPUTS / f"{name}.wasm"
                result = invoke(producer, "compile", *flags, source, "-o", image)
                assert result == (0, b"", b""), (name, label, result)
                images.append(image)
            # Rust accepts only its own compiler fingerprint. Compare
            # behavior against the same source through its own bundle.
            limits = ["--fuel", str(budget)] if metered else []
            rejected = invoke(rust, "--allow-precompiled", *limits, images[1])
            assert rejected[:2] == (1, b"") and b"fingerprint mismatch" in rejected[2], (name, rejected)
            for fuel in ([budget, budget - 1] if metered else [None]):
                args = ["--allow-precompiled"]
                if fuel is not None:
                    args.extend(["--fuel", str(fuel)])
                expected = invoke(rust, *args, images[0])
                if fuel == budget - 1:
                    assert expected[:2] == (1, b"") and b"out of fuel" in expected[2], expected
                else:
                    assert expected == (0, b"", b""), (name, fuel, expected)
                # Require the exact native PCs on the same input image.
                same = invoke(goose, *args, images[0])
                assert same == expected, (name, fuel, expected, same)
                actual = invoke(goose, *args, images[1])
                assert native_diagnostic(actual) == native_diagnostic(expected), (name, fuel, expected, actual)
        print(f"{name} matched both producers without fuel and at {budget} and {budget - 1}")


def check_continuations(rust, goose, folder, tmp):
    entries = (folder / "commands.tsv").read_text().splitlines()
    assert len(entries) == 21, len(entries)
    for line in entries:
        name, action, message = line.split("\t")
        for i, producer in enumerate((rust, goose)):
            image = tmp / f"{name}-{i}.cwasm"
            result = invoke(producer, "compile", folder / f"{name}.wasm", "-o", image)
            assert result == (0, b"", b""), (name, result)
            expected, actual = [invoke(host, "--allow-precompiled", image) for host in (rust, goose)]
            if action == "return":
                assert expected == (0, b"", b""), (name, expected)
            elif action == "exception":
                # The exception object has a different address in each process.
                for result in (expected, actual):
                    assert result[:2] == (1, b""), (name, result)
                    assert re.fullmatch(rb"wtime-run: WASI Preview 1 execution failed: uncaught wasm exception "
                                        rb"\(0x[0-9a-f]+\)\n", result[2]), (name, result)
                continue
            else:
                assert action in ("trap", "suspension")
                reason = message.encode() if action == "trap" else b"unhandled exception"
                assert expected[:2] == (1, b"") and reason + b"\nwasm backtrace:" in expected[2], (name, expected)
            assert actual == expected, (name, expected, actual)
    print("Both ARM64 hosts matched 21 continuation commands and 11 full trap backtraces per producer")


def main():
    import sys
    if sys.argv[1:2] == ["--build-guard"] and len(sys.argv) == 3:
        build_probe(Path(sys.argv[2]), "test_arm_guard.goose")
        return
    if sys.argv[1:2] == ["--build-poll"] and len(sys.argv) == 3:
        build_probe(Path(sys.argv[2]), "test_native_poll.goose")
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("goose", type=Path, help="wtime-run.host.elf on Linux ARM64 or a desktop wtime-run")
    parser.add_argument("images", type=Path, help="trusted companion job outputs")
    parser.add_argument("--continuations", type=Path, help="commands from arm_continuations.py")
    parser.add_argument("--poll", type=Path, help="exercise native fuel polling and recovery")
    parser.add_argument("--guard", type=Path, help="run the private ARM64 guard probe on native Linux")
    parser.add_argument("--desktop", choices=["x86_64-windows", "x86_64-macos", "aarch64-macos"])
    parser.add_argument("--qemu", type=Path)
    parser.add_argument("--sysroot", type=Path)
    args = parser.parse_args()
    rust = [args.reference.resolve()]
    goose = [args.goose.resolve()]
    if not args.desktop:
        goose += ["--allow-files", "/", "--"]
    elif args.guard or args.poll or args.qemu:
        parser.error("Linux probes require the Linux tool")
    if args.qemu:
        if not args.sysroot:
            parser.error("--qemu needs --sysroot for the Rust runner")
        rust = [args.qemu, "-L", args.sysroot, *rust]
        goose.insert(0, args.qemu)

    with tempfile.TemporaryDirectory() as td:
        if args.guard:
            if args.qemu:
                parser.error("--guard requires a full ARM64 Linux kernel")
            check_guard(rust, args.guard, args.images, Path(td))
        if args.poll:
            if args.qemu or not args.continuations:
                parser.error("--poll requires --continuations and a full ARM64 Linux kernel")
            for guest, producers, extra, message in (
                ("poll", (rust, goose), [], b"nested import cancellation"),
                ("spin", (rust, goose), ["--spin"], b"Loop refills"),
            ):
                for i, producer in enumerate(producers):
                    poll_image = Path(td) / f"{guest}-{i}.cwasm"
                    subprocess.run([*producer, "compile", "--fuel", args.continuations / f"{guest}.wasm",
                                    "-o", poll_image], check=True)
                    for flags in ([], ["--recover"]):
                        result = invoke([args.poll.resolve(), "--allow-files", "/", "--"], poll_image, *flags, *extra)
                        assert result[0] == 0 and message in result[1], (guest, producer, flags, result)
            print("ARM64 fuel polling, cancellation, stack and heap reuse passed with and without recovery")
        if args.continuations:
            check_continuations(rust, goose, args.continuations, Path(td))
        # A long deadline exercises timer setup. Also prove that a short
        # deadline interrupts a guest with no host calls.
        if args.desktop:
            spin = Path(td) / "spin.wasm"
            spin.write_bytes(bytes.fromhex(
                "0061736d0100000001040160000003020100070a01065f73746172740000"
                "0a0901070003400c000b0b"))
            # A cold Rust debug build can spend 5 ms instantiating the
            # module on a shared runner. Compare the same interrupt site.
            expected = invoke(rust, "--epoch-ms", "150", spin)
            assert expected[:2] == (1, b"") and b"execution interrupted" in expected[2], expected
            assert b"_start" in expected[2], expected
            actual = invoke(goose, "--epoch-ms", "150", spin)
            assert native_diagnostic(actual) == native_diagnostic(expected), (expected, actual)
        check_managed(rust, goose, Path(td))
        for name in ("p1", "p2", "p3"):
            src = INPUTS / f"{name}.wasm"
            for option, flags in FLAGS.items():
                build = [] if option == "default" else [f"--{option}"]
                if name != "p1" and option == "fuel":
                    flags = ["--fuel", "1000000"]
                expected = invoke(rust, *flags, src)
                if name == "p3":
                    # This fixture intentionally lacks the Preview 3 run export.
                    assert expected[:2] == (1, b"") and b"does not export" in expected[2], expected
                else:
                    assert expected == (7 if name == "p1" else 0, f"hello-cwasm-{name}\n".encode(), b""), expected
                assert invoke(goose, *flags, src) == expected, (name, option, "source")
                images = []
                for producer, label in ((rust, "rust"), (goose, "goose")):
                    image = Path(td) / f"{name}-{option}-{label}.cwasm"
                    result = invoke(producer, "compile", *build, src, "-o", image)
                    assert result == (0, b"", b""), (image, result)
                    images.append(image)
                    deny = invoke(goose, *flags, image)
                    assert deny[:2] == (1, b"") and b"--allow-precompiled" in deny[2], deny
                    trusted = ("--allow-precompiled", *flags, image)
                    actual = invoke(goose, *trusted)
                    assert actual == expected, (image, actual, expected)
                    other = invoke(rust, *trusted)
                    if producer is rust or name == "p1":
                        assert other == expected, (image, other)
                    else:
                        # Keep the stock receiver's compiler identity check.
                        assert other[:2] == (1, b"") and b"fingerprint mismatch" in other[2], other
                    if option == "default":
                        incompatible = invoke(goose, "--allow-precompiled", "--spectre", image)
                        assert incompatible[:2] == (1, b"") and b"mismatch" in incompatible[2], incompatible
                if name == "p1":
                    assert version(images[0]) == version(images[1]), option
                    for target in STORE_TARGETS:
                        image = args.images / f"{target}-{option}.cwasm"
                        result = invoke(goose, "--allow-precompiled", *flags, image)
                        if target == (args.desktop or "aarch64-linux"):
                            assert result == expected, result
                        else:
                            assert result[:2] == (1, b"") and b"version mismatch" in result[2], result
                    if option == "fuel":
                        for image in images:
                            result = invoke(goose, "--allow-precompiled", "--fuel", "13", image)
                            assert result[:2] == (1, b"") and b"out of fuel" in result[2], result
                print(f"{name} {option} matched on raw input and both producers in Goose")
    print("16 foreign images rejected. Stock Rust rejected 8 Goose bundles by compiler identity.")


if __name__ == "__main__":
    main()
