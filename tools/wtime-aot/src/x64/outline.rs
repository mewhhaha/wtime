//! Checked requests to share cold sequences of native instructions.
//!
//! Coordinates refer to one exact x86-64 function before branch relaxation and
//! loop alignment. Profiles choose sites; only the typed assembler supplies code.

use std::sync::Arc;

/// Half-open interval of original instruction offsets. All sites in a group
/// must produce identical instructions after stack adjustment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeOutlineSite {
    pub start: u32,
    pub end: u32,
    pub group: u32,
}

/// Candidates for one zero-based defined function, excluding imports.
#[derive(Clone, Debug)]
pub struct NativeOutlineFunction {
    pub defined_ordinal: u32,
    pub body_sha256: [u8; 32],
    pub sites: Vec<NativeOutlineSite>,
}

pub(crate) const MAX_INSTRUCTIONS: usize = 24;
const MAX_GROUP: u32 = 65_535;
const MAX_SITES: usize = 1 << 20;

#[derive(Clone, Debug)]
pub(crate) struct FunctionPlan {
    pub ordinal: u32,
    pub digest: [u8; 32],
    pub sites: Arc<[NativeOutlineSite]>,
}

/// Structurally validated request. Compilation also verifies the digest,
/// selected instructions, frame positions, and identical group definitions.
#[derive(Clone, Debug, Default)]
pub struct NativeOutlinePlan {
    functions: Vec<FunctionPlan>,
}

impl NativeOutlinePlan {
    /// Ordinals must increase and sites must be sorted and disjoint.
    pub fn new(functions: Vec<NativeOutlineFunction>) -> Result<Self, String> {
        let mut checked = Vec::new();
        let mut total = 0usize;
        for function in functions {
            if checked
                .last()
                .is_some_and(|p: &FunctionPlan| p.ordinal >= function.defined_ordinal)
            {
                return Err("native outline function ordinals must increase".into());
            }
            if function.sites.is_empty() || function.sites.len() > MAX_SITES - total {
                return Err("native outline plan has an empty function or too many sites".into());
            }
            total += function.sites.len();
            let mut previous_end = 0;
            for site in &function.sites {
                let len = site.end.saturating_sub(site.start);
                if site.start < previous_end
                    || !(6..=15 * MAX_INSTRUCTIONS as u32).contains(&len)
                    || site.end as usize > super::module::MAX_FN_CODE_BYTES
                    || site.group > MAX_GROUP
                {
                    return Err(format!(
                        "invalid native outline site in definition {}",
                        function.defined_ordinal
                    ));
                }
                previous_end = site.end;
            }
            checked.push(FunctionPlan {
                ordinal: function.defined_ordinal,
                digest: function.body_sha256,
                sites: function.sites.into(),
            });
        }
        Ok(Self { functions: checked })
    }

    /// An empty plan preserves default code and cache behavior.
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
    }

    pub(crate) fn check_definitions(&self, count: usize) -> Result<(), String> {
        if self
            .functions
            .last()
            .is_some_and(|f| f.ordinal as usize >= count)
        {
            return Err("native outline plan references a missing definition".into());
        }
        Ok(())
    }

    pub(crate) fn function(&self, index: usize) -> Option<&FunctionPlan> {
        let i = self
            .functions
            .binary_search_by_key(&index, |f| f.ordinal as usize)
            .ok()?;
        self.functions.get(i)
    }
}
