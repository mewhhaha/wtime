"""Check Preview 2 and Preview 3 socket options against the original Rust host tests."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from check_run_original import dependencies

ROOT = Path(__file__).resolve().parents[1]


def check_options(tmp, host, libs):
    """Add option checks to temporary copies of the Rust network tests."""
    name = "wasi_p3_tcp_drop_preserves_derived_receive_and_listen_streams"
    src = (host / "tests/wasi_p3.rs").read_text()
    start = src.index(f"fn {name}()")
    end = src.index("\n#[test]", start)
    body = src[start:end]

    def insert(marker, extra):
        nonlocal body
        assert body.count(marker) == 1
        body = body.replace(marker, extra + "\n    " + marker)

    insert("let listen_res = inst", """
    let set = |store: &mut Store<_>, method: &str, value| inst.call_interface(store,
        WASI_P3_SOCKETS_TYPES, method, &[ComponentVal::Borrow(srv_h), value]).unwrap();
    let backlog = "[method]tcp-socket.set-listen-backlog-size";
    let count = "[method]tcp-socket.set-keep-alive-count";
    let ttl = "[method]tcp-socket.set-hop-limit";
    assert!(matches!(set(&mut store, ttl, ComponentVal::U8(42)), Some(ComponentVal::Result(Ok(None)))));
    assert!(matches!(set(&mut store, backlog, ComponentVal::U64(5)), Some(ComponentVal::Result(Ok(None)))));
    assert!(matches!(set(&mut store, count, ComponentVal::U32(3)), Some(ComponentVal::Result(Ok(None)))));
    """)
    insert("drop_res(&inst, &mut store, srv_h);", """
    match inst.call_interface(&mut store, WASI_P3_SOCKETS_TYPES,
        "[method]tcp-socket.get-hop-limit", &[ComponentVal::Borrow(srv_h)]).unwrap() {
        Some(ComponentVal::Result(Ok(Some(v)))) => assert!(matches!(*v, ComponentVal::U8(42))),
        other => panic!("listening hop limit: {other:?}"),
    }
    match set(&mut store, backlog, ComponentVal::U64(5)) {
        Some(ComponentVal::Result(Err(Some(e)))) => assert_eq!(unwrap_variant_name(&e), "not-supported"),
        other => panic!("listening backlog: {other:?}"),
    }
    assert!(matches!(set(&mut store, count, ComponentVal::U32(4)), Some(ComponentVal::Result(Ok(None)))));
    """)
    insert("drop_res(&inst, &mut store, acc_sock);", """
    match inst.call_interface(&mut store, WASI_P3_SOCKETS_TYPES,
        "[method]tcp-socket.get-keep-alive-count", &[ComponentVal::Borrow(acc_sock)]).unwrap() {
        Some(ComponentVal::Result(Ok(Some(v)))) => assert!(matches!(*v, ComponentVal::U32(3))),
        other => panic!("accepted options: {other:?}"),
    }
    """)
    template = (ROOT / "tests/fixtures/wasi/socket_options.rs.in").read_text()

    def options(handle, family, p3):
        interface = "WASI_P3_SOCKETS_TYPES" if p3 else f"WASI_SOCKETS_{family.upper()}"
        invalid = ('assert_eq!(unwrap_variant_name(&err), "invalid-argument");' if p3
                   else 'assert_eq!(variant_disc(&err), 3);')
        return (template.replace("SOCKET_HANDLE", handle).replace("SOCKET_TYPE", family)
                .replace("GET_PREFIX", '"get-"' if p3 else '""').replace("SOCKET_INTERFACE", interface)
                .replace("CHECK_INVALID", invalid).replace("IS_TCP", str(family == "tcp").lower()))

    def run(suite, source, names):
        path = tmp / f"{suite}.rs"
        path.write_text(source)
        exe = tmp / suite
        cmd = ["rustc", "--edition", "2024", "--test", path,
               "-L", f"dependency={libs['wtime_aot_host'].parent}", "-o", exe]
        for dep in ("wtime_aot_host", "wtime_component_host", "wtime_wasi_host"):
            cmd += ["--extern", f"{dep}={libs[dep]}"]
        subprocess.run(cmd, check=True, cwd=host)
        for test in names:
            result = subprocess.run([exe, "--exact", test], check=True, timeout=60, cwd=host,
                                    stdout=subprocess.PIPE)
            assert b"1 passed;" in result.stdout, result.stdout
            print(f"Rust socket options passed in {test}")

    insert("let set = |store: &mut Store<_>", options("srv_h", "tcp", True))
    src = src[:start] + body + src[end:]
    udp = "let udp_tx = unwrap_ok_own("
    assert src.count(udp) == 1
    src = src.replace(udp, options("udp_rx", "udp", True) + udp)
    run("p3_options", src, [name, "wasi_p3_tcp_state_machine_single_send_eof_fin_and_udp_loopback"])

    src = (host / "tests/remediation_regressions.rs").read_text()
    tcp = "let srv = create_tcp(&mut store);"
    udp = 'panic!("expected udp handle");\n    };'
    assert src.count(tcp) == src.count(udp) == 1
    src = src.replace(tcp, tcp + options("srv", "tcp", False))
    src = src.replace(udp, udp + options("udp_h", "udp", False))
    run("p2_options", src, ["finding_9_and_10_tcp_bind_listen_backlog_and_stream_quota_lifetime",
                            "finding_11_and_12_udp_reassociation_stale_streams_and_check_send_permits"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    args = parser.parse_args()
    host = args.reference.resolve() / "tools/wtime-component-host"
    with tempfile.TemporaryDirectory() as td:
        check_options(Path(td), host, dependencies(host))
