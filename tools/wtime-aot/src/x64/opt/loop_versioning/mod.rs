//! Loop versioning for bounds-check elimination and branchless merges.

mod checked;
mod checked_emit;
mod dynamic;
mod dynamic_emit;
mod host_ro;
mod merge_if_convert;

pub(super) use checked::version_checked_counted_loops;
pub(super) use dynamic::version_dynamic_counted_loops;
pub(super) use host_ro::version_host_ro_loops;
pub(super) use merge_if_convert::if_convert_two_ptr_merge_loops;
