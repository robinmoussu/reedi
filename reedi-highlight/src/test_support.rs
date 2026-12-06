//! The items that only the tests use.

use std::path::Path;

use tree_house::tree_sitter::Grammar;

use crate::runtime::Runtime;

/// The Rust grammar, from the `tree-sitter-rust` crate, whose version is the one of the grammar
/// fetched for Rust.
pub fn rust_grammar() -> Grammar {
    Grammar::try_from(tree_sitter_rust::LANGUAGE).expect("tree-house supports its ABI")
}

/// A runtime whose data and user directories are in `directory`, both empty.
pub fn runtime_in(directory: &Path) -> Runtime {
    Runtime {
        data_directory: directory.join("data"),
        user_directory: directory.join("user"),
    }
}
