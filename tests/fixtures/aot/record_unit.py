#!/usr/bin/env -S python3 -B
from pathlib import Path
import subprocess
import sys
import tempfile

base = Path(__file__).parent
case = Path(tempfile.mkdtemp(prefix="call-", dir=base))
(case / "test").write_bytes((base / "active").read_bytes())
assert len(sys.argv) == 2
data = sys.stdin.buffer.read()
(case / "library.so").write_bytes(Path(sys.argv[1]).read_bytes())
(case / "input").write_bytes(data)
result = subprocess.run([base / "driver", sys.argv[1]], input=data, stdout=subprocess.PIPE)
(case / "expected").write_bytes(result.stdout)
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
