"""Record exact input and tool identities for the local benchmark runners."""
import hashlib
from pathlib import Path
import platform


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def identity(path):
    # Development launchers delegate to companion binaries.
    files = (path, path.with_suffix(".host.elf"), path.with_suffix(".elf"))
    return {str(p): digest(p) for p in files if p.is_file()}


def machine():
    model = platform.processor()
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.is_file():
        for line in cpuinfo.read_text().splitlines():
            if line.startswith("model name"):
                model = line.partition(":")[2].strip()
                break
    return dict(platform=platform.platform(), cpu=model)
