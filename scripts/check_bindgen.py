#!/usr/bin/env python3
"""Compare bindgen command results and complete generated Rust source with v0.15.0."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from release_versions import generated_source, version_line


def execute_variant(tmp, source):
    """Call an export which forwards four joined payloads to its host import."""
    (tmp / "variant.rs").write_bytes(source + b"""
struct Forward;
impl api::Guest for Forward {
    fn test(obj: api::Msg) -> api::Msg { api::test(obj) }
}
export!(Forward);
""")
    subprocess.run(["rustc", "--edition=2024", "--target=wasm32-unknown-unknown", "--crate-type=cdylib",
                    "-O", "variant.rs", "-o", "variant.wasm"], cwd=tmp, check=True, timeout=90)
    subprocess.run(["node", "-e", r"""
const assert = require("node:assert/strict");
const wasm = new WebAssembly.Module(require("node:fs").readFileSync("variant.wasm"));
const text = Buffer.from("Goose 🪿");
let expected;
function stringArg() {
    const ptr = guest.cabi_realloc(0, 0, 1, text.length);
    new Uint8Array(guest.memory.buffer, ptr, text.length).set(text);
    return ptr;
}
const guest = new WebAssembly.Instance(wasm, { api: { test(tag, bits, len, ret) {
    assert.equal(tag, expected[0]);
    if (tag === 2) {
        assert.deepEqual(Buffer.from(guest.memory.buffer, Number(bits), len), text);
        // Return a new owned string. The argument belongs to the caller.
        bits = BigInt(stringArg());
    } else {
        assert.equal(bits, expected[1]);
        assert.equal(len, 0);
    }
    const view = new DataView(guest.memory.buffer);
    view.setUint8(ret, tag);
    view.setBigInt64(ret+8, bits, true);
    if (tag === 2) view.setUint32(ret+12, len, true);
}}}).exports;
for (let i=0; i<10; i++) {
    for (const [tag, bits] of [[0, 0xfffffff9n], [1, -3n], [2, BigInt(stringArg())], [3, 0x7ff8000012345678n]]) {
        expected = [tag, bits];
        const ret = guest["api#test"](tag, bits, tag === 2 ? text.length : 0);
        const v = new DataView(guest.memory.buffer);
        assert.equal(v.getUint8(ret), tag);
        if (tag === 2) {
            assert.deepEqual(Buffer.from(guest.memory.buffer, v.getUint32(ret+8,true), v.getUint32(ret+12,true)), text);
        } else if (tag === 0) assert.equal(v.getInt32(ret+8,true), -7);
        else assert.equal(v.getBigInt64(ret+8,true), bits);
        guest["cabi_post_api#test"](ret);
    }
}
"""], cwd=tmp, check=True, timeout=30)


def execute_guest(tmp, source):
    (tmp / "guest.rs").write_bytes(source + b"""
struct Example;
impl Guest for Example {
    fn transform(s: String, n: i32) -> String { format!("{s} = {}", offset(n)) }
    fn echo(value: types::Message) -> types::Message { value }
    fn maybe(value: Option<String>) -> Option<String> { value }
}
export!(Example);
""")
    subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--crate-type=cdylib", "--target=wasm32-unknown-unknown",
                    "-O", "guest.rs", "-o", "guest.wasm"], cwd=tmp, check=True, timeout=90)
    subprocess.run(["node", "-e", """
const assert = require("node:assert/strict");
const wasm = new WebAssembly.Module(require("node:fs").readFileSync("guest.wasm"));
const guest = new WebAssembly.Instance(wasm, { $root: { offset: n => n + 4 } }).exports;
for (const s of ["", "café", "🐥".repeat(20000), "again"]) {
    const input = Buffer.from(s);
    const ptr = guest.cabi_realloc(0, 0, 1, input.length);
    new Uint8Array(guest.memory.buffer, ptr, input.length).set(input);
    const result = guest.transform(ptr, input.length, -7);
    const mem = new DataView(guest.memory.buffer);
    const start = mem.getUint32(result, true);
    const len = mem.getUint32(result + 4, true);
    assert.equal(Buffer.from(guest.memory.buffer, start, len).toString(), s + " = -3");
    guest.cabi_post_transform(result);
    // Record layout includes padding after the u8 and alignment for the u64.
    const copy = guest.cabi_realloc(0, 0, 1, input.length);
    new Uint8Array(guest.memory.buffer, copy, input.length).set(input);
    const rec = guest.echo(23, 9876543210n, copy, input.length, 1);
    const data = new DataView(guest.memory.buffer);
    assert.equal(data.getUint8(rec), 23);
    assert.equal(data.getBigUint64(rec + 8, true), 9876543210n);
    assert.equal(Buffer.from(guest.memory.buffer, data.getUint32(rec+16, true), data.getUint32(rec+20, true)).toString(), s);
    assert.equal(data.getUint8(rec + 24), 1);
    guest.cabi_post_echo(rec);
    const opt = guest.maybe(0, 0, 0);
    assert.equal(new DataView(guest.memory.buffer).getUint8(opt), 0);
    guest.cabi_post_maybe(opt);
    const payload = guest.cabi_realloc(0, 0, 1, input.length);
    new Uint8Array(guest.memory.buffer, payload, input.length).set(input);
    const some = guest.maybe(1, payload, input.length);
    const view = new DataView(guest.memory.buffer);
    assert.equal(view.getUint8(some), 1);
    assert.equal(Buffer.from(guest.memory.buffer, view.getUint32(some+4, true), view.getUint32(some+8, true)).toString(), s);
    guest.cabi_post_maybe(some);
}
"""], cwd=tmp, check=True, timeout=15)



def execute_serde(tmp, bindings, library):
    """Build serde separately so the comparison uses the supplied host rlib."""
    import json
    project = tmp / "serde-test"
    project.mkdir()
    (project / "Cargo.toml").write_text("""[workspace]
[package]
name = "binding-check"
version = "0.0.0"
edition = "2024"
[lib]
path = "lib.rs"
[dependencies]
serde = { version = "=1.0.230", features = ["derive"] }
serde_json = "=1.0.157"
""")
    (project / "lib.rs").touch()
    output = subprocess.check_output(["cargo", "build", "--message-format=json-render-diagnostics",
                                      "--target-dir", "target"], cwd=project, text=True, timeout=180)
    links = []
    for line in output.splitlines():
        msg = json.loads(line)
        name = msg.get("target", {}).get("name")
        if name in ("serde", "serde_json"):
            lib, = [f for f in msg["filenames"] if f.endswith(".rlib")]
            links.extend(["--extern", f"{name}={lib}"])
    (project / "roundtrip.rs").write_bytes(bindings + r"""
fn main() {
    use model::{Answer, Row};
    let item = Answer::Found(vec![Row { key: "λ".into(), value: i64::MIN }]);
    let data = serde_json::to_string(&item).unwrap();
    assert_eq!(data, r#"{"Found":[{"key":"λ","value":-9223372036854775808}]}"#);
    assert_eq!(serde_json::from_str::<Answer>(&data).unwrap(), item);
    assert_eq!(serde_json::from_str::<Answer>(r#""Missing""#).unwrap(), Answer::Missing);
    assert!(serde_json::from_str::<Answer>(r#"{"Found":[{"key":1}]}"#).is_err());
}
""".encode())
    subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--extern", f"wtime_component_host={library}",
                    "-L", f"dependency={library.parent / 'deps'}", "-L", "dependency=target/debug/deps",
                    *links, "roundtrip.rs"], cwd=project, check=True, timeout=90)
    subprocess.run([project / "roundtrip"], check=True, timeout=10)
    print("Serialized and restored a nested WIT variant, list and record")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--bindgen", type=Path, default=Path("build/wtime-bindgen"))
    parser.add_argument("--component-host", type=Path, help="Rust wtime_component_host rlib for compile checks")
    parser.add_argument("--guest-execution", action="store_true", help="Compile a wasm32 guest and execute it with Node")
    parser.add_argument("--serde", action="store_true", help="run generated JSON bindings with serde")
    args = parser.parse_args()
    if args.serde and not args.component_host:
        parser.error("--serde needs --component-host")
    programs = {
        "serde": """package demo:types; interface model { record row { key: string, value: s64 }
            variant answer { missing, found(list<row>) } }""",
        "cross-borrow": """interface handles { resource fd; type ref = borrow<fd>; }
            interface messages { use handles.{ref as file}; variant msg { data(file), stop } }
            world app { use messages.{msg}; export fetch: async func() -> future<list<msg>>; }""",
        "borrow-sibling": """interface api { resource r;
            send: async func(h: borrow<r>, input: stream<u8>) -> future<u32>; }""",
        "borrow-nested": """interface api { resource file;
            type handle = borrow<file>;
            record data { body: option<future<stream<handle>>> } }""",
        "gates": """@since(version = 1.0.0) interface api {
            resource r { @unstable(feature = dev) get: func() -> u32; }
            @deprecated(version = 1.1.0) @since(version = 1.0.0) count: func();
        }
        world app { @since(version = 1.0.0) import api; }""",
        "unfinished-comment": "/* A /* B */",
        "broken-method": "interface api { resource r { f: func(,); } }",
        "broken-world": "world app { export run: func(: u32); }",
        "rename-type": """interface colors { enum color { red, blue } }
            world base { use colors.{color}; export paint: func(x: color); }
            world child { include base with { color as tone } export ink: func(x: tone); }""",
        "shared-import": """package test:merge; interface api { read: func(); }
            world base { import api; } world app { import api; include base; }""",
        "type-conflict": """interface types { enum a { y } enum b { z } }
            world base { use types.{a}; }
            world child { use types.{b}; include base with { a as b } }""",
        "rename": """package demo:inc;
            world base { export a: func(x: u32) -> u64; import b: func(); }
            world derived { include base with { a as renamed, b as other } }""",
        "cycle": "world a { include b; } world b { include a; }",
        "missing-member": "interface foo {} interface z { use foo.{aa}; }",
        "missing-alias": "use missing as foo; interface z { use foo.{aa}; }",
        "missing-known": "package pkg:x; interface z { use pkg:x/foo.{aa}; }",
        "opaque": "package pkg:x; interface z { use abc:y/foo.{aa}; f: func(x: aa); }",
        "demo": """package demo:cli@0.1.0;
            world cli-world { export greet: func(name: string) -> string; }""",
        "scalar": """package demo:math;
            world simple { export no-op: func(); export add: func(a: u32, b: s32) -> s32; }""",
        "multi": """world alpha {
                export ratio: func(v: f32, type: f64, store: bool) -> f64;
                export first: func(x: string) -> char;
            }
            world beta {}""",
        "async": "world sample { export start: async func(input: u8); }",
        "imports": """world demo {
            import sum: func(a: u32, b: s32) -> s32;
            import log: func(msg: string);
        }""",
        "async-in": "world demo { import get: async func() -> string; }",
        "interface": """package test:demo@0.1.0;
            interface math { square: func(n: s64) -> s64; }
            world calc { export math; }""",
        "async-interface": """package demo:async@0.1.0;
            interface net { get: async func(path: string) -> string; }
            world app { import net; }""",
        "async-export": """package demo:async@0.1.0;
            interface svc { serve: async func(x: u32) -> u32; }
            world app { export svc; }""",
        "collisions": """world demo {
            export instance: func();
            export request: async func(input: u8);
            export request-async: func(a: u8);
        }""",
        "keywords": """world self {
            export type: func(match: string, gen: bool, self: s64) -> u64;
            export update: func(crate: u8, super: s8, async: u16) -> s16;
        }""",
    }
    programs["aggregates"] = """package demo:host@1.2.3;
        interface data {
            record point { x: s32, y: s32 }
            enum status { ok, bad }
            flags perms { view, edit }
            variant event { idle, moved(point), error(status), text(string) }
            record batch { items: list<point>, raw: list<u8>, limit: option<u32> }
        }
        interface api {
            use data.{point, status, event, batch};
            perform: func(p: point, b: batch) -> result<event, status>;
        }
        world app { use data.{point, status}; import api; export api; export echo: func(v: point) -> list<point>; }
    """
    programs["alias-values"] = """interface blobs {
        type data = list<u8>;
        type number = u32;
        get: func(idx: number) -> data;
    } world demo { import blobs; export blobs; }"""
    programs["resources"] = """interface channels {
        resource channel {
            constructor(capacity: u32);
            close: func();
            read: async func() -> result<list<u8>, error-context>;
            open: static func() -> channel;
        }
        send: func(ch: borrow<channel>, data: list<u8>);
    } world app { import channels; export channels; }"""
    programs["streams"] = """world app {
        import receive: func(input: stream) -> future<result<string, error-context>>;
        export send: func(input: future, out: stream<u8>) -> future<stream<string>>;
    }"""
    programs["tuples"] = """world tuples {
        import send: func(x: tuple<bool, string>) -> result<u32, string>;
        export decode: func(b: list<u8>) -> result<tuple<u32, bool>, u32>;
        export nested: func(x: option<tuple<u32, bool>>) -> list<option<string>>;
    }"""
    guest = {
        "borrow": """interface box { resource handle; }
            world demo { use box.{handle as ticket}; import box; export one: func(x: borrow<ticket>) -> u32; }""",
        "enum-layout": """interface service {
            enum status { busy, free }
            record group { code: status, id: u32 }
            get: func() -> group;
        } world demo { use service.{group}; import service; export x: func() -> group; }""",
        "choices": """interface service {
            enum status { busy, free }
            variant message { stop, send(string) }
            get: func(x: status) -> status;
            sample: func() -> result<u32,string>;
            mode: func() -> message;
        }
        world demo {
            use service.{status, message}; import service;
            export x: func(x: status) -> status;
            export y: func() -> result<u32,string>;
            export z: func() -> message;
        }""",
        "list-text": """world demo {
            import get: func(xs: list<string>) -> list<u8>;
            export text: func(xs: list<u8>) -> list<list<string>>;
        }""",
        "list-options": """world demo {
            import values: func(items: list<option<u64>>) -> list<option<f32>>;
            export echo: func(items: list<option<string>>) -> list<option<string>>;
        }""",
        "bytes": "world demo { import take: func(b: list<u8>); export send: func() -> list<u8>; }",
        "inline": """package example:multi@0.1.0;
            world a {
                import io: interface { write: func(s: string); }
                export io: interface { read: func() -> string; }
            }
            world b { export io: interface { count: func(n: u32) -> u64; } }""",
        "aliases": """interface types { record id { raw: u64 } record other { raw: u64 } }
            interface ops { use types.{id as token}; apply: func(v: token) -> token; }
            world run { use types.{other as key}; import ops; export play: func(v: key) -> key; }""",
        "ordered": """package acme:app@0.1.0;
            interface z { convert: func(n: u32) -> u64; }
            interface a { run: func(n: s32) -> s32; }
            world demo { export z; export a; }""",
        "records": """package acme:app@0.1.0; interface api {
            record id { value: u64 }
            record item { id: u32, name: string, a: s8, b: f32, c: f64, d: u16, e: char, f: bool }
            lookup: func(key: id) -> id; rev: func(x: item) -> item;
        } world app { use api.{id, item}; import api; export test: func(key: id) -> id; export rev: func(x: item) -> item; }""",
        "handles": """interface handles {
            record pair { fut: future<u32>, stm: stream<string>, err: error-context }
            get: func() -> pair; put: func(v: pair);
        } world handle-app { use handles.{pair}; import handles; export echo: func(v: pair) -> pair; }""",
        "options": """interface api {
            lookup: func(a: option<u64>, b: option<string>) -> option<string>;
            floats: func(x: option<f64>, b: option<bool>, y: option<f32>) -> option<u64>;
        } world app { import api; export api; }""",
        "roundtrip": """interface types {
            record message { tag: u8, id: u64, body: string, live: bool }
        }
        world demo {
            use types.{message};
            export echo: func(value: message) -> message;
            export maybe: func(value: option<string>) -> option<string>;
            import offset: func(n: s32) -> s32;
            export transform: func(s: string, n: s32) -> string;
        }""",
        "all-scalars": """world first {
            import convert: func(n: u8, c: char, s: string, b: bool, k: u64) -> string;
            export cast: func(v: f64, n: s8, key: u16, x: s16, c: char) -> bool;
        }
        world second { import update: func(); export test: func(i: s64) -> f32; }""",
        "shared": """package demo:api@1.2.3;
            world client { import api; }
            world server { export api; }
            interface api { name: func() -> string; tick: func(); }""",
        "standalone": "interface math { square: func(n: s64) -> s64; }",
    }
    for width in (8, 9, 16, 17, 32, 33, 64, 65, 97):
        fields = ", ".join(f"f{i}" for i in range(width))
        guest[f"flags{width}"] = """interface perms {
            flags rights { """ + fields + """ }
            record pack { a: u8, bits: rights, b: bool }
            check: func(v: rights) -> rights;
            bundle: func(p: pack) -> pack;
        }
        world app {
            use perms.{rights, pack};
            import perms;
            export pass: func(p: pack) -> pack;
            export one: func(v: rights) -> rights;
        }"""
    options = ["demo.wit", "--world", "cli-world", "--async-exports"]
    # Both directions share a signature, including the 16-slot spill boundary.
    for name, definition in {
        "deep": "record item { id: u64, text: string } record msg { data: item, seen: bool }",
        "number": "variant msg { no, number(u64), text(string) }",
        "negative": "variant msg { a(s32), b(f32) }",
        "cast": "variant msg { a(f32), b(f64), c(s32), d(u64), e(list<u32>) }",
        "tree": "record pair { a: f64, b: option<string> } variant choice { start, go(pair), stop(f32) } record msg { a: choice, tail: u32 }",
        "wide": "record item { a: u32, b: f32, c: f64 } record msg { f0: item, f1: item, f2: item, f3: item, f4: item, f5: item }",
        "inner": "record item { id: u64, text: string } record msg { x: option<item> }",
        "empty": "variant msg { a, b, c }",
        "opts": "record msg { x: option<option<u64>> }",
        "result": "record msg { x: result<u32,string> }",
        "list": "variant msg { a(list<u8>), b(f64), c(s64) }",
        "many": "variant msg { a(s32), b(u64), c(string), d(f64) }",
        "floats": "variant msg { a(f32), b(f32) }",
        "nested": "variant val { i(s32), f(f32) } variant msg { x(val), y(string) }",
        "single": "record a { n: u64 } record msg { v: a }",
        "res": "resource counter; record inner { x: own<counter>, y: string } record msg { v: inner }",
        "cap": "record item { a: u32, b: f32, c: f64, d: u64 } record msg { f0: item, f1: item, f2: item, f3: item }",
        "alias": "record item { x: string } variant msg { x(item), y(f64) }",
    }.items():
        guest["flat-" + name] = (f"interface api {{ {definition} test: func(obj: msg) -> msg; }} "
                                "world app { import api; export api; }")

    cases = [[], ["--help"], ["--version"], ["-V"], ["-h"], ["--bogus"],
             ["--world"], ["--module-prefix"], ["-o"], ["--output"],
             ["demo.wit", "extra.wit"], ["missing.wit"], ["demo.wit", "--world", "missing"],
             ["multi.wit", "--world", "missing"], options, [*options, "-o", "out.rs"],
             ["demo.wit", "--output", "out.rs"], ["demo.wit", "-o", "missing/out.rs"],
             ["demo.wit", "--module-prefix", "demo::api"], ["scalar.wit", "--async-exports"],
             ["multi.wit", "--world", "beta"], ["async.wit", "--guest"],
             ["async-in.wit", "--guest"], ["imports.wit", "--async-imports"],
             ["interface.wit", "--async-exports", "--async-imports"],
             ["async-interface.wit", "--guest"], ["async-export.wit", "--guest"],
             ["scalar.wit", "--module-prefix", "  "],
             ["scalar.wit", "--module-prefix", "\u2002\t\u00a0"],
             ["demo.wit", "--module-prefix", "\u1680\u0085demo::api\u2028\u3000"],
             ["demo.wit", "--module-prefix", "\vdemo::api\f"],
             ["scalar.wit", "--guest", "--module-prefix", "  "],
             *[[name + ".wit"] for name in programs]]
    cases.extend([[name + ".wit"] for name in
                  ("flags8", "flags33", "flags65", "records", "aliases", "options", "roundtrip", "ordered")])
    cases.extend([["packages"], ["nested"], ["nested", "--guest"], ["empty"], ["deep"],
                  ["streams.wit", "--module-prefix", "crate::demo::api"],
                  ["resources.wit", "--async-imports", "--async-exports"],
                  ["aggregates.wit", "--async-imports", "--async-exports"],
                  ["aggregates.wit", "--module-prefix", "crate::demo::api"], ["aggregates.wit", "--derive-serde"], ["serde.wit", "--derive-serde"]])
    cases.extend([[name + ".wit", "--guest"] for name in
                  (*guest, "demo", "scalar", "multi", "imports", "interface", "keywords")])
    cases.extend([[name + ".wit", "--guest", "--derive-serde"]
                  for name in ("flags8", "flags33", "flags65", "records", "handles")])
    cases.extend([["rename.wit", "--world", "derived"], ["rename.wit", "--guest", "--world", "derived"]])
    cases.extend([["inline.wit", "--guest", "--world", "b"], ["shared.wit", "--guest", "--world", "client"],
                  ["demo.wit", "--guest", "-o", "out.rs"], ["directory", "--guest"], ["directory"], ["packages", "--guest"]])
    passed = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        directory = tmp / "directory"
        directory.mkdir()
        (directory / "api.wit").write_text("package test:demo; interface api { hello: func(); }")
        (directory / "app.wit").write_text("package test:demo; world demo { export api; }")
        packages = tmp / "packages"
        dep = packages / "deps" / "acme-common"
        dep.mkdir(parents=True)
        (dep / "id.wit").write_text("package acme:common@0.2.0; interface shared { record id { value: u64 } }")
        (packages / "api.wit").write_text("package test:pkg; interface api { use acme:common/shared@0.2.0.{id}; lookup: func(key: id) -> option<string>; }")
        (packages / "world.wit").write_text("package test:pkg; world app { import api; export run: func(); }")
        nested = tmp / "nested"
        group = nested / "deps" / "shared" / "acme-common"
        group.mkdir(parents=True)
        for source in packages.glob("*.wit"):
            (nested / source.name).write_bytes(source.read_bytes())
        (group / "id.wit").write_bytes((dep / "id.wit").read_bytes())
        (tmp / "empty").mkdir()
        deep = tmp / "deep"
        (deep / "deps" / Path(*(["d"] * 17))).mkdir(parents=True)
        (deep / "root.wit").write_text("package test:deep; world deep {}")
        # Preserve the source boundaries in the package and namespace cases
        # from tools/wtime-component/src/wit.rs.
        groups = {
            "conflict": {"a.wit": "package acme:one@0.1.0; interface a {}",
                         "b.wit": "package acme:two@0.1.0; interface b {}"},
            "duplicate": {"a.wit": "package acme:dup@0.1.0; interface shared {}",
                          "b.wit": "package acme:dup@0.1.0; interface shared {}"},
            "inherited": {"a.wit": "interface abc {}",
                          "b.wit": "package acme:one; world demo { export abc; }"},
            "mixed": {"a.wit": "package acme:collide@0.1.0; interface shared {}",
                      "b.wit": "world shared {}"},
            "worlds": {"a.wit": "package acme:one; world a {}", "b.wit": "world a {}"},
            "collide": {"a.wit": "package acme:one; interface a {} interface a {}"},
            "root-dep": {"deps/shared.wit": "package acme:shared@1.0.0; interface api { a: func(); }",
                         "root.wit": "package acme:shared@1.0.0; interface api { b: func(); }"},
        }
        for folder, sources in groups.items():
            for name, source in sources.items():
                path = tmp / folder / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(source)
            cases.append([folder])
        cases.extend([["collide/a.wit"], ["inherited", "--guest"]])
        for name, source in (programs | guest).items():
            (tmp / (name + ".wit")).write_text(source)

        def run(exe, argv):
            output = tmp / "out.rs"
            output.unlink(missing_ok=True)
            result = subprocess.run([exe.resolve(), *argv], cwd=tmp, capture_output=True, timeout=10)
            return result.returncode, result.stdout, result.stderr, output.read_bytes() if output.exists() else b""

        for argv in cases:
            rust, goose = (run(exe, argv) for exe in (args.oracle, args.bindgen))
            if rust[0] == 0:
                stdout = (version_line("wtime-bindgen", rust[1]) if argv in (["-V"], ["--version"])
                          else generated_source(rust[1]))
                rust = (0, stdout, rust[2], generated_source(rust[3]))
            if rust == goose and rust[0] in (0, 1, 2):
                if args.serde and argv == ["serde.wit", "--derive-serde"]:
                    assert goose[0] == 0, goose[2]
                    execute_serde(tmp, goose[1], args.component_host.resolve(strict=True))
                if args.guest_execution and argv == ["roundtrip.wit", "--guest"]:
                    execute_guest(tmp, goose[1])
                if argv and argv[0].startswith("flat-") and argv[0].endswith(".wit"):
                    assert goose[0] == 0, goose[2]
                    if args.guest_execution:
                        (tmp / "flat.rs").write_bytes(goose[1])
                        subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--target=wasm32-unknown-unknown",
                                        "--crate-type=lib", "--emit=metadata", "flat.rs"], cwd=tmp, check=True, timeout=90)
                        if argv[0] == "flat-many.wit":
                            execute_variant(tmp, goose[1])
                if args.component_host and goose[0] == 0 and "--guest" not in argv and "--derive-serde" not in argv and not argv[0].startswith("-"):
                    library = args.component_host.resolve(strict=True)
                    source = tmp / "bindings.rs"
                    code = goose[3] or goose[1]
                    if "--module-prefix" in argv:
                        code = b"mod demo { pub use wtime_component_host as api; }\n" + code
                    source.write_bytes(code)
                    subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--crate-type=lib",
                                    "--emit=metadata", "--extern", f"wtime_component_host={library}",
                                    "-L", f"dependency={library.parent}", "-L", f"dependency={library.parent / 'deps'}", source], cwd=tmp, check=True)
                passed += 1
                continue
            print(argv, "exit", rust[0], goose[0])
            for label, left, right in zip(("stdout", "stderr", "file"), rust[1:], goose[1:]):
                if left != right:
                    offset = next((i for i, (x, y) in enumerate(zip(left, right)) if x != y), min(len(left), len(right)))
                    print(label, offset, left[offset:offset+80], right[offset:offset+80])
    print(f"Matched {passed}/{len(cases)} bindgen comparisons")
    if passed != len(cases):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
