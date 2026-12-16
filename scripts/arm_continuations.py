"""Turn the original stack-switching calls into runnable Preview 1 commands."""
import argparse
from collections import Counter
from pathlib import Path
import re
import subprocess
import tempfile


def commands(reference):
    from check_native_continuations import original_actions
    from check_precompiled import resume_command

    prefix, body = resume_command()
    yield "resume-start", "return", "", f"(module {prefix})", body
    for name, wat, calls in original_actions(reference):
        checks = []
        for line in calls.splitlines():
            if not line:
                continue
            action, export, args, expected = re.fullmatch(
                r'\(assert_(\w+) \(invoke "(\w+)"((?: \(\w+\.const [^)]+\))*)\)(.*)\)', line).groups()
            target = f'$probe_{export}'
            wat = wat.replace(f'(func (export "{export}")', f'(func {target} (export "{export}")')
            assert f'(func {target} ' in wat, export
            call = f'{args} call {target}'
            if action != "return":
                # Never drop a failure by running later actions after it.
                # A normal return must also fail the diagnostic comparison.
                yield export, action, expected.strip().strip('"'), wat, call + ' unreachable'
                continue
            checks.append(call)
            values = re.findall(r'\((\w+)\.const ([^)]+)\)', expected)
            assert values, line
            for kind, value in reversed(values):
                checks.append(f'{kind}.const {value} {kind}.ne if unreachable end')
        if checks:
            yield name, "return", "", wat, '\n'.join(checks)


def prepare(reference, conf, output):
    from check_store_original import native_poll_wat

    counts = Counter()
    lines = []
    output.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory() as td:
        poll = Path(td) / "poll.wat"
        poll.write_text(native_poll_wat(reference / "tools/wtime-aot/host"))
        subprocess.run([conf, "encode", poll, "-o", output / "poll.wasm"], check=True)
        spin = Path(td) / "spin.wat"
        spin.write_text('''
(module
  (func (export "run_spin") (param i32) (result i32) (local i32)
    (loop $spin
      (local.set 1 (i32.add (local.get 1) (i32.const 1)))
      (br_if $spin (i32.lt_u (local.get 1) (local.get 0))))
    (local.get 1)))
''')
        subprocess.run([conf, "encode", spin, "-o", output / "spin.wasm"], check=True)
        for name, action, message, wat, body in commands(reference):
            counts[action] += 1
            module = wat.rstrip().removesuffix(')') + f'\n(func (export "_start") {body}))'
            source = Path(td) / "probe.wat"
            source.write_text(module)
            subprocess.run([conf, "encode", source, "-o", output / f"{name}.wasm"], check=True)
            lines.append(f"{name}\t{action}\t{message}\n")
    assert counts == Counter({"return": 9, "trap": 8, "exception": 1, "suspension": 3}), counts
    (output / "commands.tsv").write_text("".join(lines))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("conf", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    prepare(args.reference, args.conf, args.output)
