"""Replay Rust's h2c server fixtures with each client over real TCP sockets."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from test import build_linux_test

CASES = {
    "h2c_16_concurrent_multiplexed_streams_out_of_order_on_single_connection": "multiplex",
    "h2c_large_bidirectional_body_exceeding_64k_window_flow_control": "upload",
    "h2c_live_streaming_sse_and_bidirectional_trailers_plus_head": "streaming",
    "client_preserves_early_response_after_rst_no_error_and_full_duplex_no_deadlock": "duplex",
    "dropped_response_future_reclaims_stream_slot_and_goaway_preserves_refused_stream": "reclaim",
    "h2c_mid_stream_rst_stream_cancellation_preserves_sibling_streams": "cancellation",
}


def with_goose_client(source):
    # Keep every listener, handler, delay, request assertion and join.
    # Replace only the client half of each selected integration test.
    def invoke(address, mode):
        return f"""
    let mut command = std::process::Command::new(std::env::var_os("GOOSE_CLIENT").unwrap());
    if let Some(guest) = std::env::var_os("P3_GUEST") {{
        command.arg("--allow-files").arg(std::path::Path::new(&guest).parent().unwrap())
            .arg("--").arg({address}.port().to_string()).arg("{mode}").arg(guest);
    }} else {{
        command.arg("--").arg({address}.port().to_string()).arg("{mode}");
    }}
    let status = command.status().unwrap();
    assert!(status.success(), "Goose client failed: {{status}}");
"""

    for name, mode in CASES.items():
        start = source.index(f"fn {name}() {{")
        end = source.index("\n}", start)
        server = source.index("    let server_thread = thread::spawn(move || {", start, end)
        client = source.index("\n    let rt = AsyncComponentRuntime::new();", server, end)
        join = source.index("    server_thread.join().unwrap();", client, end)
        if mode == "reclaim":
            second = source.index("\n    rt.block_on(async {", join, end)
            second_join = source.index("    raw_srv.join().unwrap();", second, end)
            source = source[:second] + invoke("addr2", "refused") + source[second_join:]
        source = source[:client] + invoke("addr", mode) + source[join:]
    return source


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    args = parser.parse_args()
    host = args.reference.resolve() / "tools/wtime-component-host"
    debug = host / "target/debug"
    source = (host / "tests/http2_protocol.rs").read_text()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        client = build_linux_test(tmp, "h2_client", args.goosew, args.wtime_aot)
        p3 = build_linux_test(tmp, "p3_h2_client", args.goosew, args.wtime_aot)
        api = Path(__file__).resolve().parents[1] / "tests/fixtures/wasi/p3-http-api.wasm"
        adapted = with_goose_client(source)
        for label, src in (("original", source), ("goose", adapted), ("preview3", adapted)):
            env = dict(os.environ, GOOSE_CLIENT=str(client))
            env.pop("P3_GUEST", None)
            cases = list(CASES)
            if label == "preview3":
                env.update(GOOSE_CLIENT=str(p3), P3_GUEST=str(api))
                cases = [k for k, v in CASES.items() if v in ("multiplex", "cancellation")]
            exe = tmp / label
            subprocess.run(["rustc", "--edition=2024", "--test", "-Aunused", "-L",
                            f"dependency={debug / 'deps'}", "--extern",
                            f"wtime_component_host={debug / 'libwtime_component_host.rlib'}",
                            "-", "-o", exe], input=src, text=True, check=True)
            result = subprocess.run([exe, "--test-threads=1", "--exact", *cases],
                                    env=env,
                                    stdout=subprocess.PIPE, text=True, timeout=60)
            print(label, result.stdout)
            result.check_returncode()
            for name in cases:
                if f"test {name} ... ok" not in result.stdout.splitlines():
                    raise RuntimeError(f"Missing {label} result for {name}")


if __name__ == "__main__":
    main()
