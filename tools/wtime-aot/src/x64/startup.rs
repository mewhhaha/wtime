//! Physical code/data placement and the compiler's build-time file-offset map.
use std::ops::Range;

/// Hot block indices use the original reachable reverse postorder, including
/// the entry at index zero. Unselected blocks retain their relative order.
#[derive(Clone, Debug)]
pub struct NativeStartupFunction {
    pub defined_ordinal: u32,
    pub block_count: u32,
    pub hot_blocks: Vec<u32>,
}

/// Optional x86-64 Store build configuration keyed to the exact input Wasm.
#[derive(Clone, Debug)]
pub struct NativeStartupPlan {
    wasm_sha256: [u8; 32],
    functions: Vec<NativeStartupFunction>,
    pub(super) metadata_adjacent: bool,
}

impl NativeStartupPlan {
    /// Functions and hot block indices must both be supplied in ascending order.
    pub fn new(
        wasm_sha256: [u8; 32],
        functions: Vec<NativeStartupFunction>,
        metadata_adjacent: bool,
    ) -> Result<Self, String> {
        let mut prev = None;
        let mut total = 0usize;
        for f in &functions {
            total = total
                .checked_add(f.hot_blocks.len())
                .filter(|v| *v <= 1 << 22)
                .ok_or("too many startup block hints")?;
            if prev.is_some_and(|n| n >= f.defined_ordinal)
                || f.block_count == 0
                || f.hot_blocks.first() != Some(&0)
                || f.hot_blocks.last().is_some_and(|&i| i >= f.block_count)
                || f.hot_blocks.windows(2).any(|w| w[0] >= w[1])
            {
                return Err(format!(
                    "invalid startup block indices or ordinal in definition {}",
                    f.defined_ordinal
                ));
            }
            prev = Some(f.defined_ordinal);
        }
        Ok(Self {
            wasm_sha256,
            functions,
            metadata_adjacent,
        })
    }

    pub(super) fn check_input(&self, wasm: &[u8]) -> Result<(), String> {
        if crate::sha256::digest(wasm) != self.wasm_sha256 {
            return Err("startup layout profile identifies a different Wasm module".into());
        }
        Ok(())
    }

    pub(super) fn check_definitions(&self, count: usize) -> Result<(), String> {
        if self
            .functions
            .last()
            .is_some_and(|f| f.defined_ordinal as usize >= count)
        {
            return Err("startup layout references a missing definition".into());
        }
        Ok(())
    }

    pub(super) fn function(&self, id: usize) -> Option<&NativeStartupFunction> {
        self.functions
            .binary_search_by_key(&id, |f| f.defined_ordinal as usize)
            .ok()
            .map(|i| &self.functions[i])
    }
}

/// Ranges are half-open byte offsets in the emitted ELF. Alignment between
/// definitions and outlined helpers are outside the per-function ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeStartupLayout {
    pub functions: Vec<NativeStartupFunctionRange>,
    pub store_metadata: Range<usize>,
}

/// Callable entry fragment, optional cold fragment, and function-local rodata.
/// Block ranges are in original reachable reverse postorder, even when physically
/// reordered; empty blocks can have empty ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeStartupFunctionRange {
    pub defined_ordinal: u32,
    pub entry: Range<usize>,
    pub cold: Option<Range<usize>>,
    pub local_rodata: Option<Range<usize>>,
    pub blocks: Vec<Range<usize>>,
}

impl NativeStartupFunction {
    pub(super) fn order(&self, original: &[u32]) -> Result<(Vec<u32>, usize), String> {
        if original.len() != self.block_count as usize {
            return Err(format!(
                "startup layout block count mismatch for definition {}",
                self.defined_ordinal
            ));
        }
        let mut selected = vec![false; original.len()];
        for &i in &self.hot_blocks {
            selected[i as usize] = true;
        }
        let mut order = Vec::with_capacity(original.len());
        for hot in [true, false] {
            order.extend(
                original
                    .iter()
                    .zip(&selected)
                    .filter_map(|(&id, &seen)| (seen == hot).then_some(id)),
            );
        }
        Ok((order, self.hot_blocks.len()))
    }
}
