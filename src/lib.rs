//! omengrep: local semantic search on owned SQLite + mmap storage.
//!
//! [index] owns immutable generations, [search] resolves user queries and
//! scopes, and [retrieve] ranks results inside an opened generation.

mod catalog;
pub mod extract;
pub mod index;
pub mod manifest;
pub mod model;
pub mod output;
pub mod retrieve;
mod scan;
mod scope;
pub mod search;
pub mod tokenize;
pub mod types;
mod vectors;

pub use types::{EXIT_ERROR, EXIT_NO_MATCH};
