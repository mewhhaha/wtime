"""Check the public C API and scalar embedding library."""
import ctypes as c
from pathlib import Path
import re
import subprocess
ROOT = Path(__file__).resolve().parents[1]


def header_names(header):
    text = re.sub(r"/\*.*?\*/", "", header.read_text(), flags=re.S)
    return set(re.findall(r"\b(wtime_\w+)\s*\(", text))


def check_scalar(library):
    clib = c.CDLL(str(library))
    clib.wtime_aot_abi_version.restype = c.c_uint32
    clib.wtime_abi_version.restype = c.c_int32
    assert clib.wtime_aot_abi_version() == 8
    assert clib.wtime_abi_version() == 1
    # Exercise the scalar embedding interface beyond the version symbols.
    add = bytes.fromhex("0061736d0100000001070160027f7f017f030201000707010361646400000a09010700200020016a0b")
    clib.wtime_module_compile.restype = c.c_int64
    clib.wtime_scalar_instance_new.argtypes = [c.c_int64]
    clib.wtime_scalar_instance_new.restype = c.c_int64
    clib.wtime_call_i32_2.argtypes = [c.c_int64, c.c_int32, c.c_int32]
    clib.wtime_buf_len.restype = c.c_int64
    clib.wtime_buf_clear()
    for b in add:
        clib.wtime_buf_push(b)
    assert clib.wtime_buf_len() == len(add)
    assert clib.wtime_module_validate() == 0
    module = clib.wtime_module_compile()
    assert module >= 0
    instance = clib.wtime_scalar_instance_new(module)
    assert instance >= 0
    clib.wtime_name_clear()
    for b in b"add":
        clib.wtime_name_push(b)
    assert clib.wtime_call_i32_2(instance, 21, 21) == 42
    assert clib.wtime_call_i32_2(instance, -2, 1) == -1


def check_exports(library, api):
    symbols = subprocess.check_output(["nm", "-D", "--defined-only", library], text=True)
    names = {line.split()[-1] for line in symbols.splitlines() if line.strip()}
    if names != api:
        raise RuntimeError(f"{library} missing {sorted(api - names)}, unexpected {sorted(names - api)}")
