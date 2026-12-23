//! muta_engine: AST-driven Python mutation testing.
//!
//! Pipeline:
//!   parse (tree-sitter, shared by all mutants of a file)
//!     -> generate mutants (byte-range replacements, no reparsing)
//!     -> run tests against mutated source in worker processes
//!     -> aggregate kill/survive/timeout/error verdicts.

pub mod cache;
pub mod mutate;
pub mod observe;
pub mod plan;
pub mod runner;
pub mod select;
pub mod source;

pub use mutate::{Mutant, Operator, collect_mutants};
pub use runner::{RunConfig, Runner, TestVerdict};
