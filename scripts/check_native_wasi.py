"""Run identical Preview 1 guests on the native Rust host and Goose interpreter."""
import argparse
import os
from pathlib import Path
import struct
import subprocess
import time

from check_cli import cli_command


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime-wasi-run executable")
    parser.add_argument("host", type=Path, help="Goose wtime-wasi executable")
    parser.add_argument("images", type=Path, help="directory with the three compiled wasi-*.wasm files")
    parser.add_argument("--wine", action="store_true")
    args = parser.parse_args()
    windows = args.wine or os.name == "nt"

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
    result = run(args.host, "clock", flags=("--dir", "."))
    assert result == (1, b"", b"wtime-wasi: directory mounts are unavailable in this build\n"), result
    print("Both hosts passed four clocks, random_get, arguments, binary stdio, EOF and exit status")
    print("Goose rejected unavailable directory mounts")


if __name__ == "__main__":
    main()
