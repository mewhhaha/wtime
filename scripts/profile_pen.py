"""Profile precompiled Pen games on Linux, verifying packets before timing."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile


EVENTS = "cycles:u,instructions:u,branches:u,branch-misses:u,cache-misses:u"


def packets(folder):
    digest = hashlib.sha256()
    files = sorted(p for p in folder.rglob("*") if p.is_file())
    if not files:
        raise RuntimeError(f"No Pen packets in {folder}")
    for path in files:
        digest.update(path.relative_to(folder).as_posix().encode() + b"\0")
        digest.update(path.read_bytes() + b"\0")
    return len(files), digest.hexdigest()


def run(command, env):
    proc = subprocess.run(command, env=env, capture_output=True, text=True)
    if proc.returncode or "(wtime-aot)" not in proc.stderr:
        raise RuntimeError(f"Expected Pen with wtime-aot, got {proc.returncode}\n{proc.stderr}")
    return proc.stdout


def sample(args, env, bench, tmp, library):
    data = tmp / "cycles.data"
    run([args.perf, "record", "-m", "8", "-o", data, "--no-buildid", "-e", "cycles:u",
         "-F", "3000", "--", *bench], env)
    # File offsets stay comparable under ASLR and on stripped libraries.
    rows = subprocess.check_output(
        [args.perf, "script", "-i", data, "-F", "ip,dso,dsoff"], text=True
    ).splitlines()
    offsets = Counter()
    for row in rows:
        _, sep, offset = row.rpartition(f"({library}+0x")
        if sep:
            offsets[int(offset.rstrip().removesuffix(")"), 16)] += 1
    if not offsets:
        raise RuntimeError(f"No samples in {library}. Check perf permissions and frame count.")
    return dict(total_samples=len(rows), guest_samples=offsets.total(),
                file_offsets={hex(k): n for k, n in offsets.most_common()})


def compare(args, tmp):
    if args.rounds < 1 or args.frames <= 120 or len(args.libraries) < 2 or len(set(args.libraries)) != len(args.libraries):
        raise ValueError("Provide two different libraries, positive rounds and over 120 frames")
    results = {}
    environments = {}
    baseline = None
    for i, library in enumerate(args.libraries):
        env = dict(os.environ, PEN_WTIME_AOT="1", PEN_WTIME_AOT_BACKEND="x64",
                   PEN_WTIME_AOT_SO=str(library), PEN_REPORTS="off", PEN_STARTUP="1",
                   PEN_WTIME_AOT_CACHE=str(tmp / "cache"), LC_ALL="C")
        out = tmp / f"frames-{i}"
        run([args.pen, "packets", out, "--game", args.game, "--frames", "120"], env)
        proof = packets(out)
        if baseline is not None and proof != baseline:
            raise RuntimeError(f"Packet mismatch for {library}: {proof} vs {baseline}")
        baseline = proof
        environments[library] = env
        results[str(library)] = dict(sha256=hashlib.sha256(library.read_bytes()).hexdigest(),
                                     bytes=library.stat().st_size, rounds=[])
    bench = ["taskset", "-c", str(args.cpu), args.pen, "bench", "--game", args.game,
             "--frames", str(args.frames), "--json"]
    counts = tmp / "counters.csv"
    for i in range(args.rounds):
        for lib in args.libraries[::(-1 if i % 2 else 1)]:
            out = run([args.perf, "stat", "--no-big-num", "-x,", "-e", EVENTS,
                       "-o", counts, "--", *bench], environments[lib])
            row = json.loads(out)["metrics"]
            for line in counts.read_text().splitlines():
                fields = line.split(",")
                if len(fields) >= 3 and fields[2] in EVENTS.split(","):
                    row[fields[2]] = int(fields[0])
            if not all(name in row for name in EVENTS.split(",")):
                raise RuntimeError(f"Missing hardware counters\n{counts.read_text()}")
            results[str(lib)]["rounds"].append(row)
    for lib, env in environments.items():
        result = results[str(lib)]
        rounds = result["rounds"]
        result["medians"] = {key: statistics.median(r[key] for r in rounds)
                             for key in rounds[0] if isinstance(rounds[0][key], (int, float))}
        print(lib.name, result["medians"], flush=True)
        if args.sample:
            result["samples"] = sample(args, env, bench, tmp, lib)
    return dict(cpu=args.cpu, frames=args.frames, packet_proof=baseline, libraries=results)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("libraries", type=Path, nargs="+")
    parser.add_argument("--game", type=Path, required=True)
    parser.add_argument("--pen", default="pen")
    parser.add_argument("--perf", default="perf")
    parser.add_argument("--cpu", type=int, default=min(os.sched_getaffinity(0)))
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--frames", type=int, default=6000)
    parser.add_argument("--sample", action="store_true")
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    args.libraries = [p.resolve(strict=True) for p in args.libraries]
    with tempfile.TemporaryDirectory() as work:
        result = compare(args, Path(work))
    args.report.write_text(json.dumps(result, indent=2) + "\n")
