//! Rust source for a validated module (see main.rs).

use std::fmt::Write as _;
use std::path::Path;
use wtime_types::{FeatureSet, ResourceLimits};
use wtime_validate::validate;

mod abi;
mod analysis;
mod arith;
mod blot;
mod control;
mod function;
mod mem;
mod module;
mod runtime;
#[cfg(test)]
mod tests;

pub(crate) use abi::{ConstVal, eval_constant};
pub(crate) use analysis::{BitSet, visit_live};
pub(crate) use module::Module;

type Res<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Function,
    Block,
    Loop,
    If,
}

/// Output crate kind: standalone Goose CLI executable or Blot ABI 8 shared library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    GooseBin,
    BlotCdylib,
}

/// A functions file is closed once it holds this many bytes. rustc's
/// lints copy the rest of a file to make some suggestions, so their cost
/// grows with the file.
const FILE_BYTES: usize = 1 << 20;

/// Locals the module's functions declare at most, together (the Goose
/// compilers declare about 56,000), and blocks nested at most (they nest
/// 39 deep; rustc's own stack overflows near 1,000).
pub(crate) const MAX_LOCALS: usize = 1_000_000;
pub(crate) const MAX_NESTING: usize = 512;

/// Pending expressions on the operand stack at most (see `push_pure`).
pub(crate) const MAX_PENDING: usize = 64;

/// The generated functions' source is refused past this size (the 64-bit
/// Goose compiler, a 9 MB module, makes about 130 MB).
pub(crate) const MAX_SOURCE_BYTES: usize = 1 << 30;

/// Globals held in locals add at most about this many lines per
/// instruction of a function (see `Function::emit`).
pub(crate) const GLOBAL_LINES_PER_INSTRUCTION: usize = 8;

/// Modules whose generated function source fits under this threshold build
/// with a single codegen unit for whole-program optimization.
const SINGLE_CGU_BYTES: usize = 4 << 20;

/// Target source bytes per part crate for large modules (balanced via LPT).
const TARGET_PART_BYTES: usize = 6 << 20;
const MAX_PARTS: usize = 12;

/// `memory.copy`s of a constant length up to this many bytes are inlined.
pub(crate) const COPY_INLINE: usize = 256;

/// `call_indirect` dispatchers with at least this many matching targets use
/// an O(1) static function-pointer table instead of a `match` branch tree.
pub(crate) const CI_TABLE_MIN_TARGETS: usize = 5;
pub(crate) const CI_TABLE_MAX_SPAN: usize = 65_536;

/// Validates a module with `wtime-aot`'s generous AOT resource limits.
pub(crate) fn validate_module(bytes: &[u8]) -> Res<wtime_validate::ValidatedModule> {
    let limits = ResourceLimits {
        max_module_bytes: 256 << 20,
        max_instructions: 100_000_000,
        max_memory_pages: 1 << 48,
        max_memory_bytes: u64::MAX,
        max_functions: 1 << 24,
        ..ResourceLimits::default()
    };
    validate(bytes, &FeatureSet::all_phase3_core(), &limits)
        .map_err(|e| format!("invalid module: {e}"))
}

/// The declared maximum of the module's 64-bit memory in pages (the index
/// type's limit where it declares none), if it has one: what a flat memory
/// would allocate.
pub fn memory64_max(bytes: &[u8]) -> Res<Option<u64>> {
    let limits = ResourceLimits {
        max_module_bytes: 256 << 20,
        max_instructions: 100_000_000,
        ..ResourceLimits::default()
    };
    let validated = validate(bytes, &FeatureSet::all_phase3_core(), &limits)
        .map_err(|e| format!("invalid module: {e}"))?;
    Ok(validated
        .decoded()
        .memories
        .first()
        .filter(|mt| mt.index_type == wtime_types::IndexType::I64)
        .map(|mt| mt.limits.max.unwrap_or(1 << 48)))
}

/// `flat64`: a 64-bit memory is allocated whole at its maximum
/// (`Memory::new_flat`) and accessed by `m64`'s flat accesses.
#[cfg(test)]
pub fn generate(
    bytes: &[u8],
    out: &Path,
    name: &str,
    rt: &Path,
    module_path: &str,
    flat64: bool,
) -> Res<()> {
    generate_target(bytes, out, name, rt, module_path, flat64, Target::GooseBin)
}

/// Generates a crate for `target` (Goose CLI binary or Blot ABI 8 cdylib).
#[allow(dead_code)]
pub fn generate_target(
    bytes: &[u8],
    out: &Path,
    name: &str,
    rt: &Path,
    module_path: &str,
    flat64: bool,
    target: Target,
) -> Res<()> {
    generate_target_with_deadline(bytes, out, name, rt, module_path, flat64, target, None)
}

/// Generates a crate for `target` while cooperatively polling `deadline`.
#[allow(clippy::too_many_arguments)]
pub fn generate_target_with_deadline(
    bytes: &[u8],
    out: &Path,
    name: &str,
    rt: &Path,
    module_path: &str,
    flat64: bool,
    target: Target,
    deadline: Option<std::time::Instant>,
) -> Res<()> {
    let check_dl = |phase: &str| -> Res<()> {
        if let Some(dl) = deadline
            && std::time::Instant::now() >= dl
        {
            return Err(format!("{phase}: exceeded build time limit"));
        }
        Ok(())
    };
    check_dl("rust codegen init")?;
    // Room for programs several times the size of the 64-bit Goose compiler
    // (9 MB, about 5 million instructions), and no more.
    let limits = ResourceLimits {
        max_module_bytes: 256 << 20,
        max_instructions: 100_000_000,
        max_memory_pages: 1 << 48,
        max_memory_bytes: u64::MAX,
        max_functions: 1 << 24,
        ..ResourceLimits::default()
    };
    let validated = validate(bytes, &FeatureSet::all_phase3_core(), &limits)
        .map_err(|e| format!("invalid module: {e}"))?;
    check_dl("rust codegen validate")?;
    let m = validated.decoded();
    let module = Module::new(m, flat64, target)?;
    if target == Target::BlotCdylib && module.memory64 {
        return Err(
            "Rust backend does not support memory64 Blot cdylibs; use --backend x64 or --backend c"
                .into(),
        );
    }
    if !module.host_ro_mems.is_empty() || !module.host_rw_mems.is_empty() {
        return Err(
            "Rust backend does not support multi-memory host views; use --backend x64 or --backend c"
                .into(),
        );
    }
    check_dl("rust codegen analyze")?;
    let write = |path: &Path, text: &str| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    let ident = |crate_name: &str| crate_name.replace('-', "_");
    let core = format!("{name}-core");
    let rt = rt.display().to_string();

    // Generate all defined functions, then balance them across part crates
    // with Longest-Processing-Time-first bin-packing so no single part crate
    // accumulates all of the largest functions and stalls parallel builds.
    let all_fns = module.functions(m, deadline)?;
    check_dl("rust codegen functions")?;
    let total_fn_bytes: usize = all_fns.iter().map(|(_, t)| t.len()).sum();
    let n_parts = if total_fn_bytes <= SINGLE_CGU_BYTES {
        1
    } else {
        (total_fn_bytes / TARGET_PART_BYTES + 1).clamp(2, MAX_PARTS)
    };
    let mut parts: Vec<Vec<(usize, String)>> = (0..n_parts).map(|_| Vec::new()).collect();
    let mut part_load = vec![0usize; n_parts];
    let mut order: Vec<usize> = (0..all_fns.len()).collect();
    if n_parts > 1 {
        order.sort_by_key(|&k| (std::cmp::Reverse(all_fns[k].1.len()), all_fns[k].0));
    }
    let mut all_slots: Vec<Option<(usize, String)>> = all_fns.into_iter().map(Some).collect();
    let mut part_of = vec![0; module.types.len()];
    for k in order {
        let (index, text) = all_slots[k].take().unwrap();
        let best = (0..n_parts).min_by_key(|&p| part_load[p]).unwrap();
        part_load[best] += text.len();
        part_of[index] = best;
        parts[best].push((index, text));
    }
    for part in &mut parts {
        part.sort_by_key(|(idx, _)| *idx);
    }
    let part_names: Vec<String> = (0..parts.len()).map(|j| format!("{name}-p{j}")).collect();

    let package = |crate_name: &str, dependencies: &str| {
        format!(
            "# Generated by wtime-aot. Do not edit.\n[package]\nname = \"{crate_name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n{dependencies}"
        )
    };
    let mut members = String::from("\"core\"");
    let mut dependencies = format!("{core} = {{ path = \"core\" }}\n");
    for (j, part) in part_names.iter().enumerate() {
        write!(members, ", \"p{j}\"").unwrap();
        writeln!(dependencies, "{part} = {{ path = \"p{j}\" }}").unwrap();
    }
    let cgu = if total_fn_bytes <= SINGLE_CGU_BYTES {
        1
    } else {
        16
    };
    let lib_section = if target == Target::BlotCdylib {
        "\n[lib]\ncrate-type = [\"cdylib\"]\n"
    } else {
        ""
    };
    write(
        &out.join("Cargo.toml"),
        &(package(name, &dependencies)
            + lib_section
            + &format!(
                "\n# Isolated from any enclosing workspace. The functions are split into\n\
                 # crates of their own so that rustc's front end, which is sequential\n\
                 # within a crate, runs on each part in parallel and in less memory.\n\
                 [workspace]\nmembers = [{members}]\n\n\
                 [profile.release]\nopt-level = 3\ncodegen-units = {cgu}\nlto = \"thin\"\npanic = \"abort\"\ndebug = 0\n"
            )),
    )?;
    write(
        &out.join("core/Cargo.toml"),
        &package(&core, &format!("wtime-aot-rt = {{ path = {rt:?} }}\n")),
    )?;
    write(&out.join("core/src/lib.rs"), &module.core(m)?)?;
    let file_head = format!(
        "// Generated by wtime-aot. Do not edit.\nuse {}::*;\n\n",
        ident(&core)
    );
    for (j, part) in parts.iter().enumerate() {
        write(
            &out.join(format!("p{j}/Cargo.toml")),
            &package(
                &part_names[j],
                &format!("{core} = {{ path = \"../core\" }}\n"),
            ),
        )?;
        let mut lib = String::from(
            "// Generated by wtime-aot. Do not edit.\n#![forbid(unsafe_code)]\n#![allow(unused, non_snake_case, unreachable_code, unused_parens, unused_mut, unused_assignments, clippy::all)]\n\n",
        );
        let mut file = file_head.clone();
        let mut k = 0;
        for (n, (_, text)) in part.iter().enumerate() {
            file.push_str(text);
            if file.len() >= FILE_BYTES || n + 1 == part.len() {
                write(&out.join(format!("p{j}/src/f{k}.rs")), &file)?;
                writeln!(lib, "mod f{k};\npub use f{k}::*;").unwrap();
                file = file_head.clone();
                k += 1;
            }
        }
        write(&out.join(format!("p{j}/src/lib.rs")), &lib)?;
    }
    let mut data = Vec::new();
    let paths: Vec<String> = (0..module.types.len())
        .map(|f| format!("{}::f{f}", ident(&part_names[part_of[f]])))
        .collect();
    match target {
        Target::GooseBin => {
            let main = module.main(m, &mut data, module_path, &ident(&core), &paths)?;
            write(&out.join("src/main.rs"), &main)?;
        }
        Target::BlotCdylib => {
            let lib = module.blot_lib(m, &mut data, &ident(&core), &paths)?;
            write(&out.join("src/lib.rs"), &lib)?;
        }
    }
    std::fs::write(out.join("src/data.bin"), &data).map_err(|e| format!("data.bin: {e}"))?;
    Ok(())
}
