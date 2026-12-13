namespace wconf;

import std;
import runtime.digest;

// Source identities must match the reference runner exactly, including
// comments and whitespace. The locked inputs are never edited.
fn script_sha256(src: const u8[:], out: u8[>..]&) {
    wrt::sha256_hex(src, out);
}

// Matches the revisions in Rust v0.15.0 tools/wtime-conformance/src/script.rs.
// Every revised assertion still executes and must pass its current expectation.
enum Expectation {
    Original,
    Compile,
    Validation,
    TableWrite,
    MemoryWrite,
}

fn current_expectation(hash: const u8[:], offset: i64, legacy: bool, switching: bool) -> Expectation {
    // With stack switching, tags may have results.
    if switching && hash == "15a8c36165de51b8d006f5d2afb3a6e9b69ea4d9915451c86a1a62b74843957f"
        && (offset == 271 || offset == 349) { return Expectation.Compile; }
    if !legacy { return Expectation.Original; }
    if hash == "ac1071bbc99e1885db61fdc4fe5dc85b9c9173fc57d06b065124fb42b399560a" {
        // Reserved bytes became indices, and padded u32 encodings are legal.
        if offset == 2557 || offset == 5329 || offset == 8254 { return Expectation.Validation; }
        if offset == 5964 || offset == 6566 || offset == 7114 || offset == 7662
            || offset == 8843 || offset == 9399 || offset == 9901 || offset == 10403 { return Expectation.Compile; }
    }
    // A polymorphic unreachable operand stack now validates.
    if hash == "572b32f9ed9b29385b9150a68115946049d79c85d4b5ac494237d23cba0fac3f"
        && offset == 13566 { return Expectation.Compile; }
    // Instantiation leaves prior writes visible when a later segment traps.
    if hash == "4428e0ebb12381a510162708397e8cd8a5cfb98991503c27b8e8ff1e150ec264" {
        if offset == 7508 || offset == 7817 { return Expectation.TableWrite; }
        if offset == 10371 || offset == 10648 { return Expectation.MemoryWrite; }
    }
    return Expectation.Original;
}
