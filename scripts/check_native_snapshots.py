"""Native Store snapshot comparisons shared by the native continuation driver."""
from contextlib import ExitStack
import ctypes as c
from hashlib import sha256
import re
import struct
import subprocess

from check_native_scalars import Bytes, Val, bindings, message


def store_fixtures(root, tmp, conf, fixtures):
    tests = root / "tools/wtime-aot/host/tests"
    guest, = re.findall(r'r#"(.*?)"#', (tests / "prepared_snapshot.rs").read_text(), re.S)
    fixtures["prepared"] = tmp / "prepared.wat"
    fixtures["prepared"].write_text(guest)
    source = (tests / "store_suite.rs").read_text()
    for key, name, init in (
        ("closure", "store_snapshot_roundtrips_gc_heap_funcrefs_globals_memory_and_weak_state", "init_state"),
        ("portable", "store_snapshot_portable_bytes_roundtrip_across_engines_with_shifted_canon_ids", "seed"),
    ):
        test = source.split(f"fn {name}() {{", 1)[1].split("#[test]", 1)[0]
        modules = re.findall(r'r#"(.*?)"#', test, re.S)
        if key == "portable":
            decoy, wat = modules
            src = tmp / "decoy.wat"
            src.write_text(decoy)
            subprocess.run([conf, "encode", src, "-o", tmp / "decoy.wasm"], check=True)
        else:
            wat, = modules
        # The C call interface returns scalars. Keep the guest global root
        # and drop the duplicate EqRef that Rust retains in a host scope.
        src = tmp / f"{key}.wat"
        original = f'(func (export "{init}") (result eqref)'
        assert wat.count(original) == 1
        src.write_text(wat.replace(original, f'(func (export "{init}") (drop (call $init))) (func $init (result eqref)'))
        fixtures[key] = src


def prepared_snapshots(client, fixtures):
    guest = fixtures["prepared"].with_suffix(".cwasm")
    grown = fixtures["prepared-growth"].with_suffix(".cwasm")
    result = subprocess.run([client, "--allow-files", guest.parent, "--", "--allow-precompiled", guest, grown],
                            check=True, text=True, stdout=subprocess.PIPE)
    first = "restored 20 -> 21 result 41"
    second = "restored 30 -> 31 result 51"
    assert result.stdout.splitlines() == [first, second, "data dropped", first, "data dropped", second], result.stdout
    print("prepared snapshots passed callback rebinding, image and Store checks, growth, globals and data.drop")


def c_snapshots(libraries, image, case, decoy=None):
    """Exchange unmodified snapshots across independent Engines and C libraries."""
    counter = case == "restore"
    with ExitStack() as cleanup:
        clients, hooks = [], []
        for path in libraries:
            lib = bindings(path)
            ptr = c.c_void_p
            for name, result, *args in (
                ("store_capture_snapshot", ptr, ptr, c.POINTER(ptr)),
                ("snapshot_to_bytes", ptr, ptr, c.POINTER(Bytes)),
                ("snapshot_from_bytes", ptr, c.c_char_p, c.c_size_t, c.POINTER(ptr)),
                ("snapshot_delete", None, ptr),
                ("store_restore_snapshot", ptr, ptr, ptr),
            ):
                fn = getattr(lib, "wtime_" + name)
                fn.argtypes, fn.restype = args, result
            err = ptr()
            engine = lib.wtime_engine_new(None, c.byref(err))
            assert engine, message(lib, err)
            cleanup.callback(lib.wtime_engine_delete, engine)
            if case == "portable" and not clients:
                # Register unrelated types before loading the module in Rust.
                raw = decoy.read_bytes()
                other = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                assert other, message(lib, err)
                cleanup.callback(lib.wtime_module_delete, other)
            mod = lib.wtime_module_deserialize(engine, image, len(image), c.byref(err))
            assert mod, message(lib, err)
            cleanup.callback(lib.wtime_module_delete, mod)
            store = lib.wtime_store_new(engine, c.byref(err))
            assert store, message(lib, err)
            cleanup.callback(lib.wtime_store_delete, store)
            if case in ("closure", "portable", "host-start"):
                bias = (len(clients) + 1) * 1000
                kind = c.CFUNCTYPE(ptr, ptr, c.POINTER(Val), c.c_size_t, c.POINTER(Val), c.c_size_t)

                @kind
                def add(user, args, np, results, nr):
                    results[0] = Val(0, args[0].bits + user)

                hooks.append(add)
                linker = lib.wtime_linker_new(engine, c.byref(err))
                assert linker, message(lib, err)
                cleanup.callback(lib.wtime_linker_delete, linker)
                sig = (c.c_uint8 * 1)()
                name = b"bump" if case == "closure" else b"add_bias"
                status = lib.wtime_linker_define_func(linker, b"host", name, sig, 1, sig, 1, add, bias, None)
                assert not status, message(lib, status)
                instance = lib.wtime_linker_instantiate(linker, store, mod, c.byref(err))
            else:
                instance = lib.wtime_instance_new(store, mod, c.byref(err))
            assert instance, message(lib, err)
            cleanup.callback(lib.wtime_instance_delete, instance)
            clients.append((lib, store, instance))

        def capture(lib, store):
            snap = lib.wtime_store_capture_snapshot(store, c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            data = Bytes()
            status = lib.wtime_snapshot_to_bytes(snap, c.byref(data))
            assert not status, message(lib, status)
            raw = c.string_at(data.data, data.len)
            lib.wtime_bytes_delete(c.byref(data))
            assert sha256(raw[:-32]).digest() == raw[-32:]
            if case == "pool":
                assert len(raw) == 4065
            return raw

        def content(raw):
            # Empty heap. The producer's old-space base can vary between collections.
            assert raw[25:33] == bytes(8)
            return raw[:17] + raw[25:-32]

        def call(lib, store, instance, name, want=None, arg=None, results=None):
            value, out = Val(0, arg or 0), Val()
            status = lib.wtime_instance_call(store, instance, name, c.byref(value), int(arg is not None),
                                             c.byref(out), int(want is not None) if results is None else results)
            if isinstance(want, str):
                problem = message(lib, status)
                assert problem == want, (name, problem, want)
                return
            assert not status, message(lib, status)
            if want is not None:
                assert (out.kind, out.bits) == (0, want), (name, out.bits, want)

        def restore(client, raw):
            lib, store, _ = client
            snap = lib.wtime_snapshot_from_bytes(raw, len(raw), c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            return message(lib, lib.wtime_store_restore_snapshot(store, snap))

        if case == "segment":
            local = []
            for lib, store, _ in clients:
                snap = lib.wtime_store_capture_snapshot(store, c.byref(err))
                assert snap, message(lib, err)
                cleanup.callback(lib.wtime_snapshot_delete, snap)
                local.append(snap)
            active = [capture(*client[:2]) for client in clients]
            dropped = []
            for client, wire, direct in zip(clients, reversed(active), local):
                lib, store, _ = client
                call(*client, b"reset")
                call(*client, b"add", 7, 2)
                reason = restore(client, wire)
                assert reason == "StoreSnapshot cannot verify serialized passive GC element types", reason
                call(*client, b"add", 11, 4)
                dropped.append(capture(lib, store))
                status = lib.wtime_store_restore_snapshot(store, direct)
                assert not status, message(lib, status)
                call(*client, b"reset")
                call(*client, b"add", 6, 1)
            for client, wire in zip(clients, reversed(dropped)):
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"add", 12, 1)
                call(*client, b"reset", "out of bounds table access", results=0)
                assert struct.unpack_from("<I", wire, 25)[0] == 24
                call(*client, b"clear")
                assert struct.unpack_from("<I", capture(*client[:2]), 25)[0] == 0
            print("Both hosts restored live passive segments locally and exchanged dropped segments")
            return

        if case in ("mixed", "private"):
            empty = [capture(*client[:2]) for client in clients]
            assert content(empty[0]) == content(empty[1])
            call(*clients[0], b"grow_and_write", arg=10)
            grown = capture(*clients[0][:2])
            assert restore(clients[1], grown) is None
            peer = capture(*clients[1][:2])
            assert content(grown) == content(peer)
            for client, before, after in zip(clients, reversed(empty), (peer, grown)):
                call(*client, b"read", 42, 9)
                problem = restore(client, before)
                if case == "mixed":
                    assert problem == ("StoreSnapshot shared memory is smaller than destination SharedMemory "
                                       "(shared memory cannot shrink)")
                    assert content(capture(*client[:2])) == content(after)
                    call(*client, b"read", 42, 9)
                else:
                    # The old pages remain accessible but were cleared.
                    assert problem is None, problem
                    call(*client, b"read", 9, 9)
                assert restore(client, after) is None
                call(*client, b"read", 42, 9)
            print(f"{case}: both hosts matched growth, sparse pages and restore over larger memories")
            return

        if case == "host-start":
            for client in clients:
                call(*client, b"bind")
            wires = [capture(*client[:2]) for client in clients]
            for i, (client, peer) in enumerate(zip(clients, reversed(wires))):
                expected = 2000 * (i + 1) + 7
                call(*client, b"finish", expected, 7)
                problem = restore(client, peer)
                assert problem is None, problem
                call(*client, b"finish", expected, 7)
                call(*client, b"finish", "continuation already consumed", 7)
            print("Both hosts rebound the continuation entry and its bound callback")
            return

        if case in ("closure", "portable"):
            for i, client in enumerate(clients):
                call(*client, b"init_state" if case == "closure" else b"seed")
                bias = 1000 * (i+1)
                if case == "closure":
                    call(*client, b"invoke_snapshot_state", 0x12345678 + 42 + 115 + bias * 2, 5)
                else:
                    call(*client, b"check", 2*5 + bias + 777 + 90 + 16, 5)
            wires = [capture(*client[:2]) for client in clients]
            if case == "portable":
                # The leading heap object has a different canonical ID in each Engine.
                assert wires[0][29:33] != wires[1][29:33]
            for i, (client, wire) in enumerate(zip(clients, reversed(wires))):
                bias = 1000 * (i+1)
                if case == "closure":
                    call(*client, b"mutate_and_churn", 37, 37)
                problem = restore(client, wire)
                assert problem is None, problem
                if case == "closure":
                    call(*client, b"invoke_snapshot_state", 0x12345678 + 42 + 115 + bias * 2, 5)
                    call(*client, b"mutate_and_churn", 42, 42)
                else:
                    call(*client, b"check", 2*5 + bias + 777 + 90 + 16, 5)
            print(f"{case}: reloaded nested function references and rebound the destination callback")
            return

        if case == "graph":
            empty = [capture(*client[:2]) for client in clients]
            for client in clients:
                call(*client, b"build", arg=30)
            wires = [capture(*client[:2]) for client in clients]
            for client, before, wire in zip(clients, reversed(empty), reversed(wires)):
                size = struct.unpack_from("<I", wire, 25)[0]
                assert size == 2104, size
                call(*client, b"build", arg=100)
                # Recompute the digest so both readers check the card index.
                payload = bytearray(wire[:-32])
                payload[33 + size] ^= 8
                reason = restore(client, bytes(payload) + sha256(payload).digest())
                assert "card index" in reason, reason
                call(*client, b"bump", 108, 1)
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump", 42, 5)
                assert restore(client, before) is None
                assert content(capture(*client[:2])) == content(before)
                assert restore(client, wire) is None
                call(*client, b"bump", 38, 1)
            print("Both hosts restored a cyclic graph with 520 aliases and rejected a mismatched card index")
            return

        if case == "gc-growth":
            # Restore a live object larger than the recipient's initial
            # heap, then force another collection on the restored Store.
            left, right = clients
            for source, target in ((left, right), (right, left)):
                call(*source, b"grow", 42, 10 << 20)
                wire = capture(*source[:2])
                assert struct.unpack_from("<I", wire, 25)[0] >= 10 << 20
                problem = restore(target, wire)
                assert problem is None, problem
                call(*target, b"check", 5)
                call(*target, b"grow", 42, 12 << 20)
                call(*target, b"check", 5)
            print("Both Stores restored a 10 MiB live array and grew again")
            return

        if case == "managed":
            for client in clients:
                call(*client, b"setup")
            wires = [capture(*client[:2]) for client in clients]
            for client, wire in zip(clients, reversed(wires)):
                assert struct.unpack_from("<I", wire, 25)[0] == 112
                call(*client, b"bump_box", 101, 100)
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump_box", 2, 1)
                # Allocate more than the Goose native heap before resuming.
                call(*client, b"churn", arg=600000)
                call(*client, b"run_all", 1598, 10)
                call(*client, b"resume_consumed", "continuation already consumed")
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump_box", 3, 2)
                call(*client, b"run_all", 1638, 20)
            print("Both hosts restored bound heap objects, nested handles and four independent roots")
            return

        if case == "functions":
            initial = [capture(*client[:2]) for client in clients]
            for client in clients:
                call(*client, b"extend", 1)
                call(*client, b"indirect", 42)
            grown = [capture(*client[:2]) for client in clients]
            assert content(initial[0]) == content(initial[1])
            assert content(grown[0]) == content(grown[1])
            for client, before, after in zip(clients, reversed(initial), reversed(grown)):
                assert restore(client, before) is None
                assert content(capture(*client[:2])) == content(before)
                assert restore(client, after) is None
                call(*client, b"indirect", 42)
            print("Both hosts exchanged a grown function table and restored its original length")
            return

        if case in ("bound", "nested", "tables"):
            for client in clients:
                call(*client, b"bind", arg=10)
            bound = [capture(lib, store) for lib, store, _ in clients]
            assert content(bound[0]) == content(bound[1]), case
            consumed = []
            for client, wire in zip(clients, reversed(bound)):
                call(*client, b"bind", arg=99)
                assert restore(client, wire) is None
                assert restore(client, wire) is None
                call(*client, b"finish", 42, 9)
                consumed.append(capture(*client[:2]))
            assert content(consumed[0]) == content(consumed[1]), case
            for client, before, after in zip(clients, reversed(bound), reversed(consumed)):
                assert restore(client, before) is None
                assert restore(client, after) is None
                call(*client, b"finish", "continuation already consumed", 9)
                assert restore(client, before) is None
                call(*client, b"finish", 43, 10)
            print(f"{case}: both hosts restored bound and consumed handles, including repeated restore")
            return

        if case == "typed":
            for client in clients:
                call(*client, b"init")
            wires = [capture(lib, store) for lib, store, _ in clients]
            assert content(wires[0]) == content(wires[1])
            for client, peer in zip(clients, reversed(wires)):
                assert restore(client, peer) is None
                # Replay the two type and generation checks from stack_switching.rs.
                pos = peer.index(struct.pack("<Q", (1 << 32) | 1))
                for key, reason in (((1 << 32) | 2, "mismatch"), ((2 << 32) | 1, "outside arena")):
                    payload = bytearray(peer[:-32])
                    struct.pack_into("<Q", payload, pos, key)
                    assert reason in restore(client, bytes(payload) + sha256(payload).digest())
                    assert content(capture(*client[:2])) == content(peer)
            print("Both hosts rejected mismatched and future-generation handles before mutation")
            return

        # The C ABI exposes scalar globals but cannot publish the Rust
        # test's separate Rooted<EqRef>. Check the counter before and after.
        if counter:
            for client in clients:
                call(*client, b"set_counter", arg=999)
        wires = [capture(lib, store) for lib, store, _ in clients]
        assert content(wires[0]) == content(wires[1])
        for client, peer in zip(clients, reversed(wires)):
            lib, store, instance = client
            if counter:
                call(*client, b"set_counter", arg=10)
            snap = lib.wtime_snapshot_from_bytes(peer, len(peer), c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            call(*client, b"park_cont" if counter else b"park_two_fibers", 1)
            suffix = " StoreSnapshot while live suspended stack-switching continuation fibers exist"
            assert not lib.wtime_store_capture_snapshot(store, c.byref(err))
            assert message(lib, err) == "cannot capture" + suffix
            assert message(lib, lib.wtime_store_restore_snapshot(store, snap)) == "cannot restore" + suffix
            if counter:
                call(*client, b"get_counter", 10)
            call(*client, b"resume_cont" if counter else b"finish_parked", 42)
            status = lib.wtime_store_restore_snapshot(store, snap)
            assert not status, message(lib, status)
            if counter:
                call(*client, b"get_counter", 999)
            assert content(capture(lib, store)) == content(peer)
        print("Both C hosts rejected live suspended snapshots and restored each other's idle snapshots")
