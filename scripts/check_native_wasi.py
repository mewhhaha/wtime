"""Run identical Preview 1 guests on the native Rust host and Goose interpreter."""
import argparse
import os
from pathlib import Path
import struct
import subprocess
import sys
import time
import tempfile

from check_cli import cli_command


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime-wasi-run executable")
    parser.add_argument("host", type=Path, help="Goose wtime-wasi executable")
    parser.add_argument("images", type=Path, help="directory with the compiled wasi-*.wasm files")
    parser.add_argument("--wine", action="store_true")
    args = parser.parse_args()
    windows = args.wine or os.name == "nt"
    linux = sys.platform.startswith("linux") and not windows

    def run(host, name, *argv, data=b"", flags=()):
        guest = args.images.resolve() / f"wasi-{name}.wasm"
        cmd = cli_command(host.resolve(), [*flags, guest, *argv], args.wine)
        result = subprocess.run(cmd, input=data, capture_output=True, timeout=60)
        return result.returncode, result.stdout, result.stderr

    resolutions = []
    for host in (args.reference, args.host):
        before = time.time_ns()
        status, out, err = run(host, "clock")
        after = time.time_ns()
        assert (status, len(out), err) == (0, 64, b""), (host, status, out, err)
        wall, monotonic, process, thread, *res = struct.unpack("<8Q", out)
        # Allow coarse system time and scheduler jitter. An uptime value
        # supplied for CLOCK_REALTIME is still many years out of range.
        assert before - 1_000_000_000 <= wall <= after + 1_000_000_000, (host, wall)
        assert 0 < monotonic < wall and all(res), (host, monotonic, res)
        if windows:
            assert res[0] == res[2] == res[3] == 100, res
            assert process % 100 == thread % 100 == 0, (process, thread)
            assert max(process, thread) < monotonic, (process, thread, monotonic)
        else:
            assert res == [1000, 1, 1, 1], res
        resolutions.append(res)
        status, out, err = run(host, "random")
        assert (status, len(out), err) == (0, 64, b"") and any(out), (host, status, len(out), err)
        argument = "gő 🪿"
        for data in (b"", b"binary\0input\r\n\xff"):
            result = run(host, "io", "--", argument, data=data)
            assert result == (7, data, argument.encode()), (host, result)
    assert resolutions[0] == resolutions[1], resolutions
    print("Both hosts passed four clocks, random_get, arguments, binary stdio, EOF and exit status")
    for case in ("files", "links", "flags"):
        outputs = []
        for host in (args.reference, args.host):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp).resolve() / "granted"
                root.mkdir()
                outside = root.parent / "outside"
                outside.write_bytes(b"sentinel")
                if case == "links":
                    (root / "sub").mkdir()
                    (root / "seed").write_bytes(b"local")
                base = cli_command(host, [root], args.wine)[-1]
                status, output, err = run(host, case, flags=("--dir", f"{base}::data", "--ro-dir", f"{base}::read"))
                assert (status, err) == (0, b""), (host, status, err)
                assert outside.read_bytes() == b"sentinel"
                if case == "flags":
                    # set/get errno and the retained descriptor flags.
                    values = struct.unpack("<32I", output)
                    assert values[:10] == (0, 0, 0, 1, 0, 0, 16, 0, 0, 3), (host, values)
                    rsync = (0, 0, 8) if linux else (58, 0, 3)
                    assert values[10:21] == (*rsync, 0, 0, 0, 0, 0, 0, 0, 3), (host, values)
                    if windows:
                        current = (58, 0, 3, 58, 0, 3, 58, 0, 3)
                    else:
                        both = (0, 0, 24) if linux else (58, 0, 1)
                        current = (0, 0, 0, 0, 0, 1, *both)
                    assert values[21:] == (*current, 0, 0 if linux else 58), (host, values)
                    files = {"file", "rsync"} if linux else {"file"}
                    assert {path.name for path in root.iterdir()} == files
                elif case == "files":
                    values = struct.unpack("<29I", output)
                    assert values[0:4] == (0, int.from_bytes(b"data", "little"), 0, 20), (host, values)
                    assert values[4:14] == (0, 0, 12, 0, 0, 0, 0, 4, 5, 1700000000), (host, values)
                    assert values[14:17] == (0, 4, int.from_bytes(b"ello", "little")), (host, values)
                    assert values[17:24] == (0, 0, 0, 0, 0, 0, 29), (host, values)
                    assert values[24:] == (int.from_bytes(b"fina", "little"), 76, 44, 54, 76), (host, values)
                    assert list(root.iterdir()) == [root / "final"]
                    assert (root / "final").read_bytes() == b"hello"
                else:
                    values = struct.unpack("<14I", output)
                    assert values[:3] == (0, 0, 7), (host, values)
                    assert values[4:] == (0, 76, 0, 0, 76, 32, 0, 0, 0, 0), (host, values)
                    link = root / "link"
                    assert not link.is_symlink() and link.samefile(root / "seed"), (host, values)
                    assert link.read_bytes() == b"local"
                    assert not list((root / "sub").iterdir()) and not (root / "loop").is_symlink()
                outputs.append(values)
        assert outputs[0] == outputs[1], (case, outputs)
        print(f"Preview 1 {case} matched {len(outputs[0])} results and on-disk effects")


if __name__ == "__main__":
    main()
