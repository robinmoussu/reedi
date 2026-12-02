//! `reediif` computes the diffs displayed by `reedi`: the hunks of each modified file, the pairing
//! of their removed and added lines, and the lines moved within a revision.

pub mod diff;
pub mod model;
pub mod moves;
pub mod pairing;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
