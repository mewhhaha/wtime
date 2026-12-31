#!/usr/bin/env python3
"""Runs WebAssembly's own test scripts as standalone programs.

spec.py [--compiler PATH] [--jobs N] [--list] script.wast...
Needs wasm-tools in PATH. Each module gets a _start that makes the script's
calls and checks their results. A call that must trap runs in a program of its
own, behind the calls that come before it. Imports from "spectest" become
definitions. Modules that import from each other are left out.
What a call wrote before it trapped is missing for the calls behind it, so a
script that reads it could show a fault that isn't one.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import json
import os
import subprocess
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ORDER = [1, 2, 3, 4, 5, 13, 6, 7, 8, 9, 12, 10, 11]
TRAPS = {
    "integer divide by zero": ["integer divide by zero"],
    "integer overflow": ["integer overflow", "invalid integer conversion"],
    "invalid conversion to integer": ["invalid integer conversion"],
    "indirect call type mismatch": ["indirect call type mismatch"],
    "undefined element": ["table out of bounds"],
    "uninitialized element": ["indirect call type mismatch"],
    "out of bounds memory access": ["out of bounds"],
    "out of bounds table access": ["out of bounds", "table out of bounds"],
    "unreachable": ["unreachable"],
    "call stack exhausted": ["call stack exhausted"],
}


class Skip(Exception):
    pass


class Reader:
    def __init__(self, data, at=0):
        self.data, self.at = data, at

    def byte(self):
        self.at += 1
        return self.data[self.at - 1]

    def number(self):
        value = shift = 0
        while True:
            b = self.byte()
            value |= (b & 127) << shift
            shift += 7
            if b < 128:
                return value

    def take(self, n):
        self.at += n
        return self.data[self.at - n:self.at]

    def name(self):
        return self.take(self.number())

    def limits(self):
        start = self.at
        flags = self.byte()
        self.number()
        if flags & 1:
            self.number()
        return self.data[start:self.at]


def leb(value):
    out = bytearray()
    while value > 127:
        out.append(value & 127 | 128)
        value >>= 7
    return bytes(out) + bytes([value])


def signed(value, bits):
    value &= (1 << bits) - 1
    if value >> (bits - 1):
        value -= 1 << bits
    out = bytearray()
    while not -64 <= value < 64:
        out.append(value & 127 | 128)
        value >>= 7
    return bytes(out) + bytes([value & 127])


def vector(arg, value=int):
    """The bytes of a v128 whose lanes the script gives one by one."""
    bits = int(arg["lane_type"][1:])
    return b"".join((value(x) & (1 << bits) - 1).to_bytes(bits // 8, "little") for x in arg["value"])


def check_vector(expected):
    if "lane_type" not in expected:
        raise Skip("reference or vector value")
    bits = int(expected["lane_type"][1:])
    quiet = 0x7FC00000 if bits == 32 else 0x7FF8 << 48
    mask = {"nan:canonical": (1 << bits - 1) - 1, "nan:arithmetic": quiet}
    kept = vector(expected, lambda x: mask.get(x, -1))
    want = vector(expected, lambda x: quiet if x in mask else int(x))
    return b"\xfd\x0c" + kept + b"\xfd\x4e\xfd\x0c" + want + b"\xfd\x51\xfd\x53\x04\x40\x00\x0b"


def constant(arg):
    kind = arg["type"]
    if kind == "v128":
        return b"\xfd\x0c" + vector(arg)
    if kind not in ("i32", "i64", "f32", "f64"):
        raise Skip("reference or vector value")
    bits = int(kind[1:])
    value = int(arg["value"])
    if kind[0] == "f":
        return (b"\x43" if bits == 32 else b"\x44") + (value & (1 << bits) - 1).to_bytes(bits // 8, "little")
    return (b"\x41" if bits == 32 else b"\x42") + signed(value, bits)


def check(expected):
    """Code that takes a value and traps if it isn't the expected one."""
    kind = expected["type"]
    if kind == "v128":
        return check_vector(expected)
    if kind not in ("i32", "i64", "f32", "f64"):
        raise Skip("reference or vector value")
    bits, value = int(kind[1:]), expected["value"]
    short = bits == 32
    code = {"f32": b"\xbc", "f64": b"\xbd"}.get(kind, b"")
    if str(value).startswith("nan"):
        quiet = 0x7FC00000 if short else 0x7FF8 << 48
        mask = (1 << bits - 1) - 1 if value == "nan:canonical" else quiet
        code += (b"\x41" if short else b"\x42") + signed(mask, bits) + (b"\x71" if short else b"\x83")
        value = quiet
    code += (b"\x41" if short else b"\x42") + signed(int(value), bits)
    return code + (b"\x47" if short else b"\x52") + b"\x04\x40\x00\x0b"


class Module:
    def __init__(self, raw):
        self.sections, self.exports = {}, {}
        r = Reader(raw, 8)
        while r.at < len(raw):
            kind = r.byte()
            data = r.name()
            if kind:
                self.sections[kind] = data
        self.define_imports()
        r = Reader(self.sections.get(7, b"\0"))
        for _ in range(r.number()):
            name = r.name()
            kind = r.byte()
            self.exports[name] = kind, r.number()
        if b"_start" in self.exports:
            raise Skip("own _start")

    def insert(self, section, items, front):
        r = Reader(self.sections.get(section, b"\0"))
        count = r.number()
        rest = r.data[r.at:]
        new = b"".join(items)
        self.sections[section] = leb(count + len(items)) + (new + rest if front else rest + new)
        return count

    def define_imports(self):
        r = Reader(self.sections.pop(2, b"\0"))
        functions, bodies, tables, memories, globals_ = [], [], [], [], []
        for _ in range(r.number()):
            where, name, kind = r.name(), r.name(), r.byte()
            if where != b"spectest" or not (name.startswith((b"print", b"global_")) or name in (b"table", b"memory")):
                raise Skip("imports from another module")
            if kind == 0:
                functions.append(leb(r.number()))
                bodies.append(b"\x02\x00\x0b")
            elif kind == 1:
                r.byte()
                r.limits()
                tables.append(b"\x70\x01\x0a\x14")
            elif kind == 2:
                r.limits()
                memories.append(b"\x01\x01\x02")
            elif kind == 3:
                kind = r.take(2)
                value = {b"global_i32": b"\x41" + signed(666, 32), b"global_i64": b"\x42" + signed(666, 64),
                         b"global_f32": b"\x43\x66\xa6\x26\x44",
                         b"global_f64": b"\x44\xcd\xcc\xcc\xcc\xcc\xd4\x84\x40"}[name]
                globals_.append(kind + value + b"\x0b")
            else:
                raise Skip("imports a tag")
        for section, items in ((3, functions), (10, bodies), (4, tables), (5, memories), (6, globals_)):
            if items:
                self.insert(section, items, True)

    def program(self, commands):
        kept = dict(self.sections)
        body = bytearray(b"\0")
        for command in commands:
            action = command["action"]
            kind, index = self.exports[action["field"].encode()]
            if action["type"] == "get":
                body += b"\x23" + leb(index)
            else:
                for arg in action["args"]:
                    body += constant(arg)
                body += b"\x10" + leb(index)
            if command["type"] in ("assert_trap", "assert_exhaustion"):
                body += b"\x0f"  # results may stay on the stack
                continue
            if command["type"] == "action":
                body += b"\x1a" * len(command.get("expected", []))
                continue
            for value in reversed(command["expected"]):
                body += check(value)
        body.append(0x0B)
        kind = self.insert(1, [b"\x60\0\0"], False)
        count = self.functions = self.insert(3, [leb(kind)], False)
        self.insert(7, [b"\x06_start\0" + leb(count)], False)
        self.insert(10, [leb(len(body)) + bytes(body)], False)
        out = b"\0asm\1\0\0\0"
        for section in ORDER:
            if section in self.sections:
                out += bytes([section]) + leb(len(self.sections[section])) + self.sections[section]
        self.sections = kept
        return out


def run_script(path, args):
    counts, faults, refused = Counter(), [], Counter()
    script = os.path.basename(path)
    with tempfile.TemporaryDirectory() as work:
        def compile_(wasm):
            done = subprocess.run([args.compiler, wasm, "-o", work + "/program"], capture_output=True, timeout=60)
            text = done.stderr.decode(errors="replace").strip()
            if done.returncode not in (0, 1) or done.returncode and not text:
                faults.append(f"{script}: compiler ends with {done.returncode}")
            return done.returncode == 0, text

        def attempt(module, commands, line, start_trap=None):
            """True if it did what the script says, None if the module is refused."""
            with open(work + "/driver.wasm", "wb") as file:
                file.write(module.program(commands))
            ok, text = compile_(work + "/driver.wasm")
            if not ok:
                if "supported" in text:
                    refused[text.split(" at ")[0]] += 1
                    return None
                return start_trap is not None and "outside" in text or text
            os.chmod(work + "/program", 0o700)
            try:
                done = subprocess.run([work + "/program"], capture_output=True, timeout=20)
            except subprocess.TimeoutExpired:
                return "runs too long"
            trap = start_trap or (commands[-1].get("text") if commands and commands[-1]["type"] in
                                  ("assert_trap", "assert_exhaustion") else None)
            got = done.stderr.decode(errors="replace").strip()
            if trap is None:
                return done.returncode == 0 or f"exit {done.returncode} {got}"
            allowed = next((TRAPS[k] for k in TRAPS if trap.startswith(k)), None)
            if allowed is None:
                return "unknown trap " + trap
            return (done.returncode == 1 and got in ["Trap: " + a for a in allowed]) or f"{trap} expected, got {done.returncode} {got}"

        done = subprocess.run(["wasm-tools", "json-from-wast", path, "-o", work + "/script.json", "--wasm-dir", work],
                              capture_output=True)
        if done.returncode:
            return script, counts, [f"{script}: {done.stderr.decode()[:200]}"], refused
        with open(work + "/script.json") as file:
            commands = json.load(file)["commands"]
        instances, current = {}, None  # name: [module, calls so far, line, nothing else changes it]
        everything = []
        for command in commands:
            kind = command["type"]
            if kind == "module":
                current = None
                if command.get("module_type") == "text":
                    counts["left out: written as text"] += 1
                    continue
                with open(f"{work}/{command['filename']}", "rb") as file:
                    raw = file.read()
                try:
                    module = Module(raw)
                    current = [module, [], command["line"], True]
                    everything.append(current)
                except Skip as why:
                    if "another" in str(why):  # it may change the others
                        for other in everything:
                            other[3] = False
                    counts["left out: " + str(why)] += 1
                    current = None
                except (IndexError, KeyError) as why:
                    counts["left out: can't be read here"] += 1
                    current = None
                if "name" in command:
                    instances[command["name"]] = current
            elif kind in ("assert_return", "action", "assert_trap", "assert_exhaustion"):
                name = command["action"].get("module")
                target = instances.get(name) if name else current
                if target is None or not target[3]:
                    counts["calls left out"] += 1
                else:
                    target[1].append(command)
            elif kind in ("assert_invalid", "assert_malformed"):
                if command.get("module_type") != "binary":
                    continue
                ok, text = compile_(f"{work}/{command['filename']}")
                counts["bad modules refused"] += not ok
                if ok:
                    faults.append(f"{script}:{command['line']}: accepted, but {command['text']}")
            elif kind == "assert_uninstantiable":
                with open(f"{work}/{command['filename']}", "rb") as file:
                    raw = file.read()
                try:
                    result = attempt(Module(raw), [], command["line"], command["text"])
                except (Skip, IndexError, KeyError):
                    counts["calls left out"] += 1
                    for other in everything:
                        other[3] = False
                    continue
                if result is True:
                    counts["starts that trap"] += 1
                elif result is not None:
                    faults.append(f"{script}:{command['line']}: {result}")
        for module, calls, line, _ in everything:
            usable = []
            for call in calls:
                try:
                    for value in call["action"].get("args", []):
                        constant(value)
                    if call["type"] == "assert_return":
                        for value in call["expected"]:
                            check(value)
                    usable.append(call)
                except Skip:
                    counts["calls left out"] += 1
            calls = usable
            before = [c for c in calls if c["type"] in ("assert_return", "action")]
            result = attempt(module, before, line)
            if result is None:
                counts["modules refused"] += 1
                counts["calls in refused modules"] += len(calls)
                continue
            counts["modules run"] += 1
            if result is not True:
                low, high = 0, len(before)  # the first wrong call
                while low + 1 < high:
                    middle = (low + high) // 2
                    if attempt(module, before[:middle], line) is True:
                        low = middle
                    else:
                        high = middle
                at = before[high - 1] if before else {"line": line, "action": None}
                faults.append(f"{script}:{at['line']}: {result} {json.dumps(at['action'])[:150]}")
                continue
            counts["calls right"] += len(before)
            before = []
            for call in calls:
                if call["type"] in ("assert_return", "action"):
                    before.append(call)
                    continue
                result = attempt(module, before + [call], line)
                if result is True:
                    counts["traps right"] += 1
                else:
                    faults.append(f"{script}:{call['line']}: {result} {json.dumps(call['action'])[:150]}")
    return script, counts, faults, refused


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--compiler", default=HERE + "/build/onepass")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--list", action="store_true", help="show the counts of each script")
    parser.add_argument("scripts", nargs="+")
    args = parser.parse_args()
    total, reasons, bad = Counter(), Counter(), 0
    with ThreadPoolExecutor(args.jobs) as pool:
        for script, counts, faults, refused in pool.map(lambda path: run_script(path, args), args.scripts):
            total += counts
            reasons += refused
            bad += len(faults)
            if args.list:
                print(script, dict(counts), dict(refused))
            for fault in faults:
                print(fault, flush=True)
    for name, count in sorted(total.items()):
        print(f"{count:7} {name}")
    for name, count in reasons.most_common():
        print(f"{count:7} {name}")
    print(f"{bad} faults in {len(args.scripts)} scripts")
    raise SystemExit(bad != 0)


main()
