"""Cross-check Goose HPACK with the built Rust component host at 2fe6f48."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from test import build_test

# This test-only Rust driver records the public library's actual output.
# No Rust code is linked into the Goose test or the distributed binaries.
ORACLE = r"""
use std::io::Write;
use wtime_component_host::http2::hpack::{HpackEncoder, STATIC_TABLE};
fn num(dst: &mut Vec<u8>, n: usize) {
    dst.extend_from_slice(&(n as u32).to_le_bytes());
}
fn main() {
    let mut enc = HpackEncoder::default();
    let mut out = vec![];
    for i in 0..2048 {
        let changes = match i % 127 {
            0 => vec![0, 256],
            13 => vec![4096],
            98 => vec![256, 512],
            _ => vec![],
        };
        num(&mut out, changes.len());
        for size in changes {
            num(&mut out, size);
            enc.set_max_table_size(size);
        }
        let (k,v) = STATIC_TABLE[i % STATIC_TABLE.len()];
        let name = format!("x-{}", i % 7);
        let value = format!("a repeated string with a short suffix {}", i % 13);
        let octets: Vec<u8> = (0..i%281).map(|j| (j*17+i) as u8).collect();
        let fields = [(k.as_bytes(),v.as_bytes()), (name.as_bytes(),value.as_bytes()),
                      (b"x-octets".as_slice(),octets.as_slice()), (name.as_bytes(),value.as_bytes()),
                      (b"proxy-authorization".as_slice(),b"opaque".as_slice())];
        let wire = enc.encode(&fields);
        num(&mut out, wire.len());
        out.extend_from_slice(&wire);
        num(&mut out, enc.dynamic_table_size());
        num(&mut out, fields.len());
        for (k,v) in fields {
            num(&mut out, k.len());
            num(&mut out, v.len());
            out.extend_from_slice(k);
            out.extend_from_slice(v);
        }
    }
    std::io::stdout().write_all(&out).unwrap();
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    args = parser.parse_args()
    debug = args.rust_checkout.resolve() / "tools/wtime-component-host/target/debug"
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        ref = tmp / "oracle"
        data = tmp / "headers.bin"
        subprocess.run(["rustc", "--edition=2024", "-L", f"dependency={debug / 'deps'}",
                        "--extern", f"wtime_component_host={debug / 'libwtime_component_host.rlib'}",
                        "-", "-o", ref], input=ORACLE, text=True, check=True)
        with data.open("wb") as stream:
            subprocess.run([ref], stdout=stream, check=True)
        elf = build_test(tmp, "http2", args.goosew, args.wtime_aot)
        subprocess.run([elf, "--allow-files", tmp, "--", data], check=True)
    print("Matched 2048 HPACK blocks, decoded fields, wire bytes and dynamic table sizes")


if __name__ == "__main__":
    main()
