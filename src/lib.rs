//! omengrep: semantic code search on owned SQLite + mmap storage.
//!
//! [index] owns immutable generations, [search] resolves user queries and
//! scopes, and [retrieve] ranks results inside an opened generation.
//! [context] uses the same catalog for outlines and ranked summaries.

mod boost;
mod catalog;
pub mod context;
pub mod evidence;
pub mod extract;
pub mod index;
pub mod manifest;
pub mod model;
pub mod output;
pub mod relations;
pub mod retrieve;
mod scan;
mod scope;
pub mod search;
mod synonyms;
mod tokenize;
pub mod types;
mod vectors;

pub use types::{EXIT_ERROR, EXIT_NO_MATCH};
