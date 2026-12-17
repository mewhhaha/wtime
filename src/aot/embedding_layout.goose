namespace waot;

import aot.elf;

root struct EmbeddingObject {
    mac: bool = false,
    arm: bool = false,
    windows: bool = false,
    file: i64 = 0,
    code: i64 = 0,
    ro_file: i64 = 0,
    ro_len: i64 = 0,
    gap: i64 = 0,
    symbols: ElfSym[>..] = [],
    names: u8[>..] = [],
    state: i64[>..] = [],
    linear: i64[>..] = [],
    calls: i64[>..] = [],
    libraries: u8[>..] = [],
    offsets: i64[>..] = [],
    imports: u8[>..] = [],
}

fn embedding_layout(obj: EmbeddingObject&, code: u64, ro: u64, names: const u8[:], syms: const ElfSym[:]) {
    let file, constants, _ = cdylib_layout(code,ro,names.len,syms.len);
    obj.file = file as i64;
    obj.code = (constants-file) as i64;
    obj.ro_file = constants as i64;
    obj.ro_len = ro as i64;
    obj.names.append(names);
    obj.symbols.append(syms);
}
