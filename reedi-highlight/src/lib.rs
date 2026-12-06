//! `reedi-highlight` gives the syntax colors of source files, with the tree-sitter grammars,
//! queries and themes of helix. It fetches and builds the grammars, and detects the language of a
//! file from its name or its `#!` line.

pub mod config;
pub mod grammar;
pub mod runtime;
pub mod syntax;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod theme;
