#!/usr/bin/env python3
"""Check program images, forked workers and file identities in Linux x64 standalone executables."""
import argparse
import ctypes
import os
from pathlib import Path
import subprocess
import tempfile
import time

# _start fills memory and globals and writes an image. wt_resume starts from it: it prints what it finds, changes it,
# reports a file's identity and exchanges bytes with a child.
WAT = r"""(module
  (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
  (import "env" "wt_stat" (func $stat (param i64 i64 i64) (result i32)))
  (import "env" "wt_fork" (func $fork (result i64)))
  (import "env" "wt_fork_send" (func $send (param i64 i64 i64) (result i32)))
  (import "env" "wt_fork_receive" (func $receive (param i64 i64 i64) (result i32)))
  (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
  (import "goose" "print_i64" (func $digits (param i64)))
  (import "goose" "write" (func $write (param i64 i64)))
  (import "goose" "exit" (func $exit (param i32)))
  (memory i64 1 200)
  (data (i64.const 16) "imageinput\n")
  (global $count (mut i64) (i64.const 0))
  (func $print (param i64) local.get 0 call $digits i64.const 26 i64.const 1 call $write)
  (func $sum (result i64) (local $at i64) (local $total i64)
    loop $next
      local.get $total local.get $at i64.load i64.add local.set $total
      local.get $at i64.const 8 i64.add local.tee $at
      memory.size i64.const 16 i64.shl i64.lt_u br_if $next
    end
    local.get $total)
  (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
  (func (export "_start")
    i64.const 99 memory.grow drop
    i64.const 41 global.set $count
    i64.const 70000 i64.const 5 i64.store        ;; a page of its own
    i64.const 1000000 i32.const 1 i64.const 400000 memory.fill
    i64.const 16 i64.const 5 call $snapshot i64.extend_i32_u call $print)
  (func (export "wt_resume") (local $child i64) (local $i i64)
    global.get $count i64.const 1 i64.add global.set $count
    global.get $count call $print
    memory.size call $print
    call $sum call $print
    i64.const 70000 i64.const 6 i64.store
    i64.const 1000000 i64.const 0 i64.store
    i64.const 8 memory.grow call $print
    call $sum call $print
    i64.const 21 i64.const 5 i64.const 256 call $stat i64.extend_i32_u call $print
    loop $field
      i64.const 256 local.get $i i64.add i64.load call $print
      local.get $i i64.const 8 i64.add local.tee $i
      i64.const 48 i64.lt_u br_if $field
    end
    call $fork local.set $child
    local.get $child i64.const 0 i64.lt_s if i64.const -1 call $print return end
    local.get $child i64.eqz if
      i64.const 0 i64.const 0 i64.const 8 call $receive drop
      i64.const 512 i64.const 512 i64.load i64.const 2 i64.mul i64.store
      i64.const 0 i64.const 512 i64.const 8 call $send call $exit
    end
    i64.const 600 i64.const 21 i64.store
    local.get $child i64.const 600 i64.const 8 call $send i64.extend_i32_u call $print
    local.get $child i64.const 0 i64.const 8 call $receive i64.extend_i32_u call $print
    i64.const 512 i64.load call $print
    ;; The child has ended: a read reports it, and its exit code is what $send returned.
    local.get $child i64.const 0 i64.const 8 call $receive i64.extend_i32_u call $print
    local.get $child call $wait call $print))"""


def check(found, expected):
    if found != expected:
        raise AssertionError(f"found {found}, expected {expected}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--wat2wasm", default="wat2wasm")
    args = parser.parse_args()
    aot = args.aot.resolve()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        wat, wasm, program, image = tmp / "a.wat", tmp / "a.wasm", tmp / "program", tmp / "image"
        wat.write_text(WAT)
        (tmp / "input").write_bytes(b"x" * 1234)
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)

        def run(exe, *flags, code=0):
            out = subprocess.run([exe, *flags], cwd=tmp, capture_output=True, text=True, timeout=30)
            assert out.returncode == code and not out.stderr, (exe.name, flags, out)
            return out.stdout.split()

        assert run(program) == ["0"] and not image.exists(), "an image was written without a grant"
        assert run(program, "--allow-files", tmp) == ["1"]
        assert os.access(image, os.X_OK)

        info = (tmp / "input").stat()
        fields = [str(v) for v in (info.st_mode, 1234, info.st_mtime_ns, info.st_ctime_ns, info.st_ino, info.st_dev)]
        word = int.from_bytes(b"\1" * 8, "little")
        data = int.from_bytes(b"imageinp", "little") + int.from_bytes(b"ut\n", "little")
        total = data + 5 + 50000 * word
        signed = lambda n: str((n + 2**63) % 2**64 - 2**63)
        memory = ["42", "100", signed(total), "100", signed(total + 1 - word)]
        forked = ["1", "1", "42", "0", "1"]
        # The second round shows that a run does not change the image.
        for _ in range(2):
            check(run(image), memory + ["0", *["0"] * 6, "-1"])
            check(run(image, "--allow-files", tmp), memory + ["1", *fields, "-1"])
            check(run(image, "--allow-files", tmp, "--allow-fork"), memory + ["1", *fields, *forked])

        # A light image, and many files at once: the input, nothing and a directory in turn. Without all files granted there
        # is no answer, nor for a name that is not absolute or a list without an end.
        names = [str(tmp / "input"), str(tmp / "nothing"), str(tmp)]
        for count in 0, 3, 3000:
            listed = b"".join(names[i % 3].encode() + b"\0" for i in range(count)) or b"\0"
            starts, at = [], 1
            for i in range(count):
                starts.append(at)
                at += len(names[i % 3]) + 1
            escape = lambda data: "".join(f"\\{byte:02x}" for byte in data)
            table = escape(b"".join(start.to_bytes(8, "little") for start in starts))
            wat.write_text(f"""(module
              (import "env" "wt_snapshot_light" (func $snapshot (param i64 i64) (result i32)))
              (import "env" "wt_stat_all" (func $stat (param i64 i64 i64 i64 i64) (result i32)))
              (import "goose" "print_i64" (func $digits (param i64)))
              (import "goose" "write" (func $write (param i64 i64)))
              (memory i64 100)
              (data (i64.const 16) "image\\0a")
              (data (i64.const 65536) "{escape(listed)}")
              (data (i64.const 3000000) "{table}")
              (func $print (param i64) local.get 0 call $digits i64.const 21 i64.const 1 call $write)
              (func (export "_start") i64.const 16 i64.const 5 call $snapshot i64.extend_i32_u call $print)
              (func (export "wt_resume") (local $i i64) (local $same i64)
                i64.const 65536 i64.const {len(listed)} i64.const 3000000 i64.const {count} i64.const 4000000 call $stat i64.extend_i32_u call $print
                loop $field
                  local.get $i i64.const {min(count, 3) * 6} i64.lt_u if
                    i64.const 4000000 local.get $i i64.const 8 i64.mul i64.add i64.load call $print
                    local.get $i i64.const 1 i64.add local.set $i br $field
                  end
                end
                i64.const 0 local.set $i
                loop $word
                  local.get $i i64.const {max(count - 3, 0) * 6} i64.lt_u if
                    i64.const 4000000 local.get $i i64.const 8 i64.mul i64.add i64.load
                    i64.const 4000144 local.get $i i64.const 8 i64.mul i64.add i64.load i64.eq i64.extend_i32_u
                    local.get $same i64.add local.set $same
                    local.get $i i64.const 1 i64.add local.set $i br $word
                  end
                end
                local.get $same call $print
                i64.const 65537 i64.const {len(listed)} i64.const 3000000 i64.const 1 i64.const 4000000 call $stat i64.extend_i32_u call $print
                i64.const 65536 i64.const {max(len(listed) - 1, 0)} i64.const 3000000 i64.const 1 i64.const 4000000 call $stat i64.extend_i32_u call $print))""")
            subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
            for option in [], ["--huge-pages"]:
                subprocess.run([aot, wasm, "--backend", "x64", "-o", program, *option], check=True)
                assert run(program, "--allow-files", tmp) == ["1"]
                expected = []
                for name in names[:count]:
                    if name.endswith("nothing"):
                        expected += ["0"] * 6
                    else:
                        info = os.stat(name)
                        expected += [str(v) for v in (info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns, info.st_ino, info.st_dev)]
                check(run(image, "--allow-files", "/"), ["1", *expected, str(max(count - 3, 0) * 6), "0", "0"])
                assert run(image, "--allow-files", tmp)[0] == run(image)[0] == "0"

        # The names in a directory with their kinds, in more than one part, and files of the sizes around such parts.
        listing = tmp / "listing"
        listing.mkdir()
        expected = []
        for i in range(700):
            name = f"{i}-" + "n" * (i % 200) + "é" * (i % 3)
            kind = "fd?"[i % 3]
            entry = listing / name
            if kind == "f":
                entry.write_bytes(b"")
            elif kind == "d":
                entry.mkdir()
            else:
                entry.symlink_to("nothing")
            expected.append(kind + name)
        (listing / "two\nlines").write_bytes(b"")
        (listing / ".hidden").write_bytes(b"")
        expected.append("f.hidden")
        (tmp / "empty").mkdir()
        size = sum(len(line.encode()) + 1 for line in expected)
        for name, room, result in ("listing", size, size), ("listing", size - 1, -1), ("empty", 0, 0), ("nothing", size, -1), ("input", size, -1):
            wat.write_text(f"""(module
              (import "env" "wt_list_kinds" (func $list (param i64 i64 i64 i64) (result i64)))
              (import "goose" "print_i64" (func $digits (param i64)))
              (import "goose" "write" (func $write (param i64 i64)))
              (memory i64 10)
              (data (i64.const 16) "{name}\\0a")
              (func (export "_start") (local $n i64)
                i64.const 16 i64.const {len(name)} i64.const 65536 i64.const {room} call $list local.tee $n call $digits
                i64.const {16 + len(name)} i64.const 1 call $write
                local.get $n i64.const 0 i64.gt_s if i64.const 65536 local.get $n call $write end))""")
            subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
            subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
            for flags, answer in (["--allow-files", tmp], result), ([], -1):
                out = subprocess.run([program, *flags], cwd=tmp, capture_output=True, timeout=30)
                assert out.returncode == 0 and not out.stderr, (name, flags, out)
                first, *lines = out.stdout.decode().split("\n")
                check([first, *sorted(lines[:-1])], [str(answer), *(sorted(expected) if answer > 0 else [])])

        # Recursion that takes about 150 MiB, also from an image.
        wat.write_text("""(module
          (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
          (memory i64 1)
          (data (i64.const 0) "image")
          (func $down (param i64) (result i64)
            local.get 0 i64.eqz if (result i64) i64.const 0 else
              local.get 0 i64.const 1 i64.sub call $down local.get 0 i64.add i64.const 3 i64.rotl end)
          (func (export "wt_resume") i64.const 5000000 call $down drop)
          (func (export "_start") i64.const 0 i64.const 5 call $snapshot drop
            i64.const 5000000 call $down drop))""")
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program, "--native-stack-mib", "2000"], check=True)
        assert run(program, "--allow-files", tmp) == run(image) == []

        # Past the end of that stack is a guard, not the next mapping.
        wat.write_text(wat.read_text().replace("5000000", "50000000"))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program, "--native-stack-mib", "16"], check=True)
        assert subprocess.run([program, "--allow-files", tmp], capture_output=True, timeout=30).returncode < 0

        # A library has a stack of 8 MiB, unless it asks for another. Its end is a trap that the caller gets.
        wat.write_text("""(module
          (func $down (export "down") (param i64) (result i64)
            local.get 0 i64.eqz if (result i64) i64.const 0 else
              local.get 0 i64.const 1 i64.sub call $down i64.const 1 i64.add end))""")
        subprocess.run([args.wat2wasm, wat, "-o", wasm], check=True)
        for flags, returns, traps in ([], 100000, 5000000), (["--native-stack-mib", "500"], 5000000, 100000000):
            library = tmp / f"stack{returns}.so"
            subprocess.run([aot, wasm, "--backend", "x64", "--cdylib", *flags, "-o", library], check=True)
            api = ctypes.CDLL(str(library))
            api.wtime_aot_new.restype = ctypes.c_void_p
            context = ctypes.c_void_p(api.wtime_aot_new(None, None, ctypes.c_uint64(0), ctypes.byref(ctypes.c_uint8())))
            for depth in returns, traps, returns:
                result, trap = ctypes.c_uint64(), ctypes.c_uint8()
                failed = api.wtime_aot_call_export(context, b"down", ctypes.c_size_t(4), ctypes.c_uint64(depth),
                                                   ctypes.byref(result), ctypes.byref(trap))
                assert (failed, trap.value) == (1, 8) if depth == traps else result.value == depth and not failed
            api.wtime_aot_drop(context)
        refused = subprocess.run([aot, wasm, "--backend", "x64", "--cdylib", "--native-stack-mib", "1025", "-o", library],
                                 capture_output=True, text=True)
        assert refused.returncode == 2 and "at most 1024 with --cdylib" in refused.stderr

        # The first of two children ends when its connection closes, although the second one began later. A send to a
        # child that has ended fails. Only handles that wt_fork returned reach a descriptor.
        wat.write_text("""(module
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_send" (func $send (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_receive" (func $receive (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (import "goose" "exit" (func $exit (param i32)))
          (memory i64 1)
          (data (i64.const 16) "\\n")
          (func $print (param i64) local.get 0 call $digits i64.const 16 i64.const 1 call $write)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
          (func $child (param $code i32) (result i64) (local $h i64)
            call $fork local.tee $h i64.eqz if
              i64.const 0 i64.const 0 i64.const 8 call $receive drop local.get $code call $exit end
            local.get $h)
          (func (export "_start") (local $a i64) (local $b i64) (local $n i64)
            i64.const 0 i64.const 16 i64.const 1 call $send i64.extend_i32_u call $print
            i64.const 1 i64.const 16 i64.const 1 call $send i64.extend_i32_u call $print
            i64.const 3 call $wait call $print
            i32.const 7 call $child local.set $a
            i32.const 8 call $child local.set $b
            local.get $a call $wait call $print
            local.get $a call $wait call $print
            local.get $b i64.const 16 i64.const 8 call $send i64.extend_i32_u call $print
            local.get $b i64.const 0 i64.const 8 call $receive drop
            local.get $b i64.const 16 i64.const 8 call $send i64.extend_i32_u call $print
            local.get $b call $wait call $print
            loop $more
              i32.const 9 call $child i64.const 0 i64.gt_s if
                local.get $n i64.const 1 i64.add local.set $n br $more end
            end
            local.get $n call $print))""")
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        check(run(program, "--allow-fork"), ["0", "0", "-1", "7", "-1", "1", "0", "8", "64"])

        # The processors that the program may use. A control group can allow less time than that.
        wat.write_text("""(module
          (import "env" "wt_processors" (func $processors (result i64)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (memory i64 1)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
          (func (export "_start") call $processors call $digits))""")
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        allowed = os.sched_getaffinity(0)
        for count in {1, len(allowed)}:
            found = subprocess.run([program], capture_output=True, text=True, check=True,
                                   preexec_fn=lambda: os.sched_setaffinity(0, sorted(allowed)[:count])).stdout
            limit = count
            try:
                quota, period = Path("/sys/fs/cgroup/cpu.max").read_text().split()
                limit = count if quota == "max" else max(1, min(count, -(-int(quota) // int(period))))
            except OSError:
                pass
            assert int(found) == limit, (found, count)

        # A child that detached goes on without its parent and does not hold the parent's output open. Outside a child, the
        # call fails. The child sends one byte when it is ready.
        wat.write_text("""(module
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_detach" (func $detach (result i32)))
          (import "env" "wt_fork_send" (func $send (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_receive" (func $receive (param i64 i64 i64) (result i32)))
          (import "env" "gs_os_write_file" (func $file (param i64 i64 i64 i64) (result i32)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 1)
          (data (i64.const 16) "\\n")
          (data (i64.const 32) "DONE")
          (func $print (param i64) local.get 0 call $digits i64.const 16 i64.const 1 call $write)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
          (func (export "_start") (local $h i64) (local $n i64)
            call $detach i64.extend_i32_u call $print
            call $fork local.tee $h i64.eqz if
              call $detach i64.extend_i32_u call $print
              i64.const 0 i64.const 16 i64.const 1 call $send drop
              loop $more local.get $n i64.const 1 i64.add local.tee $n i64.const 1000000000 i64.lt_u br_if $more end
              i64.const 32 i64.const 4 i64.const 16 i64.const 1 call $file drop
              return end
            local.get $h i64.const 0 i64.const 1 call $receive i64.extend_i32_u call $print))"""
            .replace("DONE", str(tmp / "done")).replace("i64.const 32 i64.const 4", f"i64.const 32 i64.const {len(str(tmp / 'done'))}"))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        check(run(program, "--allow-fork", "--allow-files", tmp), ["0", "1"])
        assert not (tmp / "done").exists(), "the parent waited"
        deadline = time.monotonic() + 30
        while not (tmp / "done").exists():
            assert time.monotonic() < deadline, "the detached child did not finish"
            time.sleep(0.01)

        # Children append to an array in lanes of their own, and the parent reads that in place, during and after the
        # sharing and from an image. The memory looks like goosew's: two arrays whose headers are at 1024 and whose
        # regions the table at 4096 describes. The children save often, and enough for huge pages. Neither the parent nor a child sees where the other writes otherwise.
        size = 1 << 28
        regions = b"".join(n.to_bytes(8, "little") for i in (1, 2) for n in (i * size, (i + 1) * size, i * size, 0))
        headers = b"".join(n.to_bytes(8, "little") for i in (0, 1) for n in ((i + 1) * size, 0, 4096 + i * 32))
        text = lambda data: "".join(f"\\{byte:02x}" for byte in data)
        wat.write_text("""(module
          (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_send" (func $send (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_receive" (func $receive (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_poll" (func $poll (param i64) (result i64)))
          (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
          (import "env" "wt_lanes_open" (func $open (param i64) (result i32)))
          (import "env" "wt_lanes_enter" (func $enter (param i64) (result i32)))
          (import "env" "wt_lanes_save" (func $save (param i64) (result i32)))
          (import "env" "wt_lanes_close" (func $close (result i32)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 12289)
          (data (i64.const 16) "image\\n")
          (data (i64.const 1024) "HEADERS")
          (data (i64.const 4096) "REGIONS")
          (global (export "goose.region_meta") i64 (i64.const 4096))
          (global (export "goose.region_count") i64 (i64.const 2))
          (func $print (param i64) local.get 0 call $digits i64.const 21 i64.const 1 call $write)
          (func $flag (param i32) local.get 0 i64.extend_i32_u call $print)
          (func $push (param $array i64) (param $value i64)
            (local $header i64) (local $entry i64)
            i64.const 1024 local.get $array i64.const 24 i64.mul i64.add local.set $header
            local.get $header i64.load offset=16 local.set $entry
            local.get $entry i64.load local.get $value i64.store
            local.get $entry local.get $entry i64.load i64.const 8 i64.add i64.store
            local.get $entry local.get $entry i64.load i64.store offset=24
            local.get $header local.get $header i64.load offset=8 i64.const 1 i64.add i64.store offset=8)
          (func $element (param $array i64) (param $index i64) (result i64)
            i64.const 1024 local.get $array i64.const 24 i64.mul i64.add i64.load
            local.get $index i64.const 8 i64.mul i64.add)
          (func $child (param $lane i64) (result i64) (local $handle i64) (local $i i64)
            call $fork local.tee $handle i64.eqz if
              local.get $lane call $enter drop
              i64.const 600 i64.const 1056 i64.load i64.store ;; the length of the second array
              i64.const 800 i64.const 77 i64.store            ;; not in an array: only this process sees it
              loop $more
                i64.const 1 local.get $lane i64.const 1000000 i64.mul local.get $i i64.add call $push
                local.get $i i64.const 4095 i64.and i64.eqz if local.get $lane call $save drop end
                local.get $i i64.const 1 i64.add local.tee $i i64.const 400000 i64.lt_u br_if $more
              end
              local.get $lane call $save drop
              i64.const 0 i64.const 600 i64.const 8 call $send drop
              i64.const 0 i64.const 0 i64.const 1 call $receive drop
            end
            local.get $handle)
          (func $show (param $at i64)
            i64.const 1 local.get $at i64.load call $element i64.load call $print
            i64.const 1 local.get $at i64.load i64.const 399999 i64.add call $element i64.load call $print)
          (func $all
            i64.const 700 call $show i64.const 708 call $show
            i64.const 1 i64.const 1 call $element i64.load call $print
            i64.const 1056 i64.load call $print i64.const 800 i64.load call $print)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
          (func (export "wt_resume") call $all i64.const 2 call $open call $flag)
          (func (export "_start") (local $a i64) (local $b i64)
            i64.const 0 i64.const 3 call $push i64.const 1 i64.const 4 call $push
            i64.const 0 call $poll call $print
            i64.const 2 call $open call $flag
            i64.const 2 call $enter call $flag ;; there is no such lane
            i64.const 0 call $child local.tee $a i64.eqz if return end
            i64.const 1 call $child local.tee $b i64.eqz if return end
            i64.const 1 i64.const 5 call $push
            local.get $b i64.const 0 i64.const 8 call $receive call $flag i64.const 708 i64.const 512 i64.load i64.store
            i64.const -1 call $poll local.get $a i64.eq call $flag
            local.get $a i64.const 0 i64.const 8 call $receive call $flag i64.const 700 i64.const 512 i64.load i64.store
            call $all
            local.get $a i64.const 16 i64.const 1 call $send drop local.get $a call $wait call $print
            local.get $b i64.const 16 i64.const 1 call $send drop local.get $b call $wait call $print
            call $close call $flag
            i64.const 1 i64.const 700 i64.load call $element i64.const 9 i64.store
            call $all
            i64.const 16 i64.const 5 call $snapshot call $flag))""".replace("HEADERS", text(headers)).replace("REGIONS", text(regions)))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        shared = ["399999", "1000000", "1399999", "5", "2", "0"]
        check(run(program, "--allow-fork", "--allow-files", tmp),
              ["0", "1", "0", "1", "1", "1", "0", *shared, "0", "0", "1", "9", *shared, "1"])
        assert image.stat().st_size < program.stat().st_size + 2 * 400_000 * 8 + 300_000, "the image has memory that nothing used"
        for flags in [], ["--allow-fork"]:
            check(run(image, *flags), ["9", *shared, "0"])

        # The parent can take a lane as well. Both processes add to an element in it, and lose nothing.
        # Memory that it shares there again is cleared, and a child's store in it reaches the parent.
        wat.write_text("""(module
          (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
          (import "env" "wt_lanes_open" (func $open (param i64) (result i32)))
          (import "env" "wt_lanes_enter" (func $enter (param i64) (result i32)))
          (import "env" "wt_lanes_save" (func $save (param i64) (result i32)))
          (import "env" "wt_memory_share" (func $share (param i64 i64 i64) (result i32)))
          (import "env" "wt_word_cas" (func $cas (param i64 i64 i64 i64) (result i64)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 12289)
          (data (i64.const 16) "image\\n")
          (data (i64.const 1024) "HEADERS")
          (data (i64.const 4096) "REGIONS")
          (global (export "goose.region_meta") i64 (i64.const 4096))
          (global (export "goose.region_count") i64 (i64.const 2))
          (func $print (param i64) local.get 0 call $digits i64.const 21 i64.const 1 call $write)
          (func $push (param $value i64) (result i64) (local $at i64)
            i64.const 4128 i64.load local.tee $at local.get $value i64.store
            i64.const 4128 local.get $at i64.const 8 i64.add i64.store
            i64.const 4152 local.get $at i64.const 8 i64.add i64.store
            i64.const 1056 i64.const 1056 i64.load i64.const 1 i64.add i64.store
            local.get $at)
          (func $add (param $at i64) (local $i i64) (local $old i64)
            loop $more
              local.get $at i64.load32_u local.set $old
              loop $again
                local.get $at i64.const 1 local.get $old local.get $old i64.const 1 i64.add call $cas
                local.get $old i64.ne if local.get $at i64.load32_u local.set $old br $again end
              end
              local.get $i i64.const 1 i64.add local.tee $i i64.const 100000 i64.lt_u br_if $more
            end)
          (func $all
            i64.const 700 i64.load i64.load call $print
            i64.const 708 i64.load i64.load i64.load call $print)
          (func (export "wt_resume") call $all)
          (func $page (result i64) ;; a place in whole pages of the lane
            i64.const 700 i64.load i64.const 20480 i64.add)
          (func (export "_start") (local $child i64)
            i64.const 4 call $push drop ;; an empty array has no lanes
            i64.const 2 call $open i64.extend_i32_u call $print
            i64.const 0 call $enter i64.extend_i32_u call $print
            i64.const 700 i64.const -4294967291 call $push i64.store ;; 5, and a neighbour that stays
            i64.const 708 i64.const 0 call $push i64.store
            i64.const 700 i64.load i64.const 1 i64.const -4294967290 i64.const 9 call $cas call $print
            i64.const 700 i64.load i64.const 1 i64.const -1 i64.const 9 call $cas call $print
            call $page i64.const 3 i64.store
            i64.const 700 i64.load i64.const 8192 i64.add i64.const 4096 i64.const 8 call $share i64.extend_i32_u call $print
            call $page i64.load call $print
            call $fork local.tee $child i64.eqz if
              call $page i64.const 12 i64.store
              i64.const 1 call $enter drop
              i64.const 708 i64.load i64.const 7 call $push i64.store
              i64.const 1 call $save drop
              i64.const 700 i64.load call $add return end
            i64.const 700 i64.load call $add
            local.get $child call $wait call $print
            call $page i64.load call $print
            i64.const 0 call $save i64.extend_i32_u call $print
            call $all
            i64.const 16 i64.const 5 call $snapshot drop))""".replace("HEADERS", text(headers)).replace("REGIONS", text(regions)))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        for flags in [], ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]:
            subprocess.run([aot, wasm, "--backend", "x64", *flags, "-o", program], check=True)
            total = str(200_005 - (1 << 32))
            check(run(program, "--allow-fork", "--allow-files", tmp), ["1", "1", "5", "5", "1", "0", "0", "12", "1", total, "7"])
            check(run(image), [total, "7"])

        # Lanes that are settled become private to every process, and the others stay shared. A child can write an image
        # while another process goes on. The image has only the settled lanes.
        wat.write_text("""(module
          (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_send" (func $send (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_receive" (func $receive (param i64 i64 i64) (result i32)))
          (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
          (import "env" "wt_lanes_open" (func $open (param i64) (result i32)))
          (import "env" "wt_lanes_settle" (func $settle (param i64) (result i32)))
          (import "env" "wt_lanes_renew" (func $renew (param i64) (result i32)))
          (import "env" "wt_lanes_fill" (func $fill (param i64 i64 i64) (result i32)))
          (import "env" "wt_lanes_warm" (func $warm (param i64 i64 i64 i64) (result i32)))
          (import "env" "wt_lanes_enter" (func $enter (param i64) (result i32)))
          (import "env" "wt_lanes_save" (func $save (param i64) (result i32)))
          (import "env" "wt_lanes_close" (func $close (result i32)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 12289)
          (data (i64.const 16) "image\\n")
          (data (i64.const 1024) "HEADERS")
          (data (i64.const 4096) "REGIONS")
          (global (export "goose.region_meta") i64 (i64.const 4096))
          (global (export "goose.region_count") i64 (i64.const 2))
          (func $print (param i64) local.get 0 call $digits i64.const 21 i64.const 1 call $write)
          (func $flag (param i32) local.get 0 i64.extend_i32_u call $print)
          (func $push (param $value i64) (result i64) (local $at i64)
            i64.const 4128 i64.load local.tee $at local.get $value i64.store
            i64.const 4128 local.get $at i64.const 8 i64.add i64.store
            i64.const 4152 local.get $at i64.const 8 i64.add i64.store
            i64.const 1056 i64.const 1056 i64.load i64.const 1 i64.add i64.store
            local.get $at)
          (func $append (param $lane i64) (param $value i64) ;; and sends where
            local.get $lane call $enter drop
            i64.const 600 local.get $value call $push i64.store
            local.get $lane call $save drop
            i64.const 0 i64.const 600 i64.const 8 call $send drop)
          (func $all
            i64.const 700 i64.load i64.load call $print
            i64.const 708 i64.load i64.eqz if else i64.const 708 i64.load i64.load call $print end)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 512)
          (func (export "wt_resume") (local $child i64)
            call $all
            i64.const 3 call $renew call $flag ;; there is no such lane
            i64.const 1 call $renew call $flag
            call $fork local.tee $child i64.eqz if
              i64.const 700 i64.load i64.const 98 i64.store
              i64.const 1 i64.const 9 call $append return end
            local.get $child i64.const 0 i64.const 8 call $receive drop i64.const 708 i64.const 512 i64.load i64.store
            local.get $child call $wait call $print
            call $all)
          (func (export "_start") (local $a i64) (local $b i64) (local $c i64)
            i64.const 4 call $push drop
            i64.const 3 call $open call $flag
            i64.const 3 call $settle call $flag ;; that would be all of them
            call $fork local.tee $a i64.eqz if i64.const 0 i64.const 11 call $append return end
            local.get $a i64.const 0 i64.const 8 call $receive drop i64.const 700 i64.const 512 i64.load i64.store
            i64.const 700 i64.load i64.const 1048576 i64.const 8 call $fill drop ;; the elements stay as they are
            i64.const 700 i64.load i64.const 8 i64.const 0 i64.const 0 call $warm drop ;; here too
            i64.const 700 i64.load i64.const 8 i64.const 2 i64.const 1 call $warm drop
            i64.const 700 i64.load i64.const 8 i64.const 3 i64.const 0 call $warm call $flag ;; there is no such lane
            i64.const 700 i64.load i64.const 8 i64.const 0 i64.const 4096 call $warm call $flag ;; nor such a page
            local.get $a call $wait call $print
            i64.const 1 call $renew call $flag ;; they are still shared
            i64.const 1 call $settle call $flag
            i64.const 1 call $settle call $flag
            call $close call $flag
            call $fork local.tee $b i64.eqz if
              i64.const 0 i64.const 0 i64.const 8 call $receive drop i64.const 708 i64.const 512 i64.load i64.store
              i64.const 16 i64.const 5 call $snapshot call $flag return end
            call $fork local.tee $c i64.eqz if
              i64.const 700 i64.load i64.const 99 i64.store
              i64.const 2 i64.const 8 call $append return end
            local.get $c i64.const 0 i64.const 8 call $receive drop i64.const 708 i64.const 512 i64.load i64.store
            local.get $c call $wait call $print
            local.get $b i64.const 708 i64.const 8 call $send drop
            local.get $b call $wait call $print
            call $all))""".replace("HEADERS", text(headers)).replace("REGIONS", text(regions)))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        check(run(program, "--allow-fork", "--allow-files", tmp), ["1", "0", "0", "0", "0", "0", "1", "0", "0", "0", "1", "0", "11", "8"])
        check(run(image, "--allow-fork"), ["11", "0", "0", "1", "0", "11", "9"])

        # Whole pages of a shared part of memory are cleared and then the same in all processes. The rest stays private.
        wat.write_text("""(module
          (import "env" "wt_snapshot" (func $snapshot (param i64 i64) (result i32)))
          (import "env" "wt_fork" (func $fork (result i64)))
          (import "env" "wt_fork_wait" (func $wait (param i64) (result i64)))
          (import "env" "wt_memory_share" (func $share (param i64 i64 i64) (result i32)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 2)
          (data (i64.const 16) "image\\n")
          (func $print (param i64) local.get 0 call $digits i64.const 21 i64.const 1 call $write)
          (func $all i64.const 8184 i64.load call $print i64.const 8192 i64.load call $print
            i64.const 16376 i64.load call $print i64.const 16384 i64.load call $print)
          (func (export "wt_resume") call $all)
          (func (export "_start") (local $child i64)
            i64.const 8184 i64.const 1 i64.store i64.const 8192 i64.const 2 i64.store i64.const 16384 i64.const 3 i64.store
            i64.const 8184 i64.const 511 i64.const 8 call $share i64.extend_i32_u call $print
            i64.const 8184 i64.const 1026 i64.const 8 call $share i64.extend_i32_u call $print
            call $fork local.tee $child i64.eqz if
              i64.const 8184 i64.const 4 i64.store i64.const 8192 i64.const 5 i64.store
              i64.const 16376 i64.const 6 i64.store i64.const 16384 i64.const 7 i64.store return end
            local.get $child call $wait call $print
            call $all
            i64.const 16 i64.const 5 call $snapshot drop))""")
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        check(run(program, "--allow-fork", "--allow-files", tmp), ["0", "1", "0", "1", "5", "6", "3"])
        check(run(image), ["1", "5", "6", "3"])

        # A grant for the root directory reaches everything through links, and asks the kernel about a path at once. Any
        # other grant ends at its directory.
        (tmp / "inside").mkdir()
        (tmp / "inside/link").symlink_to(tmp / "input")
        (tmp / "inside/gone").symlink_to(tmp / "nothing")
        link, gone = str(tmp / "inside/link"), str(tmp / "inside/gone")
        wat.write_text(f"""(module
          (import "env" "gs_os_file_exists" (func $exists (param i64 i64) (result i32)))
          (import "env" "gs_os_read_file" (func $read (param i64 i64 i64) (result i32)))
          (import "goose" "print_i64" (func $digits (param i64)))
          (import "goose" "write" (func $write (param i64 i64)))
          (memory i64 1)
          (data (i64.const 0) "\\n")
          (data (i64.const 1024) "{link}")
          (data (i64.const 2048) "{gone}")
          (func $flag (param i32) local.get 0 i64.extend_i32_u call $digits i64.const 0 i64.const 1 call $write)
          (func (export "goose.reserve") (param i64 i64) (result i64) i64.const 4096)
          (func (export "_start")
            i64.const 1024 i64.const {len(link)} call $exists call $flag
            i64.const 1024 i64.const {len(link)} i64.const 0 call $read call $flag
            i64.const 4096 i32.load8_u call $flag
            i64.const 2048 i64.const {len(gone)} call $exists call $flag))""")
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        check(run(program, "--allow-files", "/"), ["1", "1", "120", "0"])
        check(run(program, "--allow-files", tmp / "inside"), ["0", "0", "0", "0"])

        # A program that forked leaves its memory to a process that ends soon after it, and nothing else stays.
        def running():
            found = []
            for entry in Path("/proc").iterdir():
                try:
                    if entry.name.isdigit() and Path(os.readlink(entry / "exe")).parent == tmp: found.append(entry.name)
                except OSError:
                    pass
            return found
        for _ in range(100):
            if not running(): break
            time.sleep(0.05)
        assert not running(), "processes stay after the program"

        # An image that is too large, or that cannot replace the old one, leaves that one alone.
        wat.write_text(WAT)
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        subprocess.run([aot, wasm, "--backend", "x64", "-o", program], check=True)
        image.write_bytes(b"old")
        assert run(program, "--allow-files", tmp, "--output-limit", "1000") == ["0"]
        assert image.read_bytes() == b"old"
        assert not list(tmp.glob(".goose-tmp-*"))
        out = subprocess.run([aot, wasm, "--backend", "x64", "-o", program, "--pgo-gen", tmp / "profile"],
                             capture_output=True, text=True)
        assert out.returncode and "wt_snapshot" in out.stdout + out.stderr, out

        wat.write_text(WAT.replace('"wt_resume"', '"other"'))
        subprocess.run([args.wat2wasm, "--enable-memory64", wat, "-o", wasm], check=True)
        for backend, message in ("x64", "wt_resume"), ("aarch64", "wt_snapshot"):
            out = subprocess.run([aot, wasm, "--backend", backend, "-o", tmp / "none"], capture_output=True, text=True)
            assert out.returncode and message in out.stdout + out.stderr, (backend, out)
    print("Matched images, copy-on-write restarts, forked workers, shared lanes and file identities")


if __name__ == "__main__":
    main()
