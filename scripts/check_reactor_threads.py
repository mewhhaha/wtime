"""Call the private Goose reactor fixture on two native host threads."""
import argparse
import ctypes
from pathlib import Path
import shutil
import sys
import tempfile
import threading
import time


def build_fixture(images, tool_os, compiler):
    import build

    # Keep the private fixture separate from the public embedding library.
    directory = images / "reactor-threads"
    directory.mkdir(parents=True, exist_ok=True)
    source = build.ROOT / "tests/fixtures/c-api/reactor.goose"
    with tempfile.TemporaryDirectory() as temp:
        build.build_c_library(build.find_goosew(None), build.find_prev_wtime_aot(compiler),
                              "-O2", Path(temp) / "cache", directory / "library.so",
                              entrypoint=str(source), tool_os=tool_os)


def exercise(images):
    name = "wtime_c_api.dll" if sys.platform == "win32" else "libwtime_c_api.dylib"
    # The embedding library serializes entry into each Goose instance.
    # Load a second instance so a blocked poll cannot serialize the waker.
    # Only the host-allocated registry and its OS handles are shared.
    image = (images / "reactor-threads" / name).resolve()
    peer = image.with_name("worker" + image.suffix)
    shutil.copyfile(image, peer)
    lib = ctypes.CDLL(str(image))
    worker = ctypes.CDLL(str(peer))
    word = ctypes.c_int64
    for func, argc in [(lib.test_open, 0), (lib.test_armed, 1), (lib.test_wake, 1),
                       (worker.test_poll, 2), (lib.test_close, 1), (lib.test_release, 1)]:
        func.argtypes = [word] * argc
        func.restype = None if func in (lib.test_close, lib.test_release) else word
    p = lib.test_open()
    assert p > 0, p
    for ns, delay in [(5_000_000_000, 0.020), (-1, 0.015)]:
        result = []

        def poll():
            rc = worker.test_poll(p, ns)
            result.append((rc, time.perf_counter()))

        thread = threading.Thread(target=poll, daemon=True)
        thread.start()
        deadline = time.perf_counter() + 5
        while not lib.test_armed(p):
            assert thread.is_alive() and time.perf_counter() < deadline, result
            time.sleep(0.001)
        time.sleep(delay)
        assert thread.is_alive() and lib.test_armed(p)
        sent = time.perf_counter()
        assert lib.test_wake(p) == 0
        thread.join(timeout=5)
        assert not thread.is_alive() and len(result) == 1, result
        rc, received = result[0]
        assert rc == 0 and 0 <= received - sent < 0.050, (rc, received - sent)
    lib.test_close(p)
    assert lib.test_wake(p) == 0
    lib.test_release(p)
    print("ok waker_interrupts_blocked_poll_across_threads")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("images", type=Path)
    parser.add_argument("--build", choices=["macos", "macos_arm", "windows"])
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    if args.build:
        build_fixture(args.images, args.build, args.wtime_aot)
    else:
        exercise(args.images)
