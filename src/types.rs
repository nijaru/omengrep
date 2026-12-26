use std::num::NonZeroUsize;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A code block extracted from a source file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    /// Extraction key, unique within the index.
    pub id: String,
    /// Relative file path from index root.
    pub file: String,
    /// Block type (function, class, method, text, section, etc.)
    pub block_type: String,
    /// Name of the block (function/class name, or header text).
    pub name: String,
    /// Start line (0-indexed).
    pub start_line: usize,
    /// End line (0-indexed).
    pub end_line: usize,
    /// Zero-based byte offset in the original file.
    pub start_byte: usize,
    /// Source content of the block.
    pub content: String,
    /// Skeleton (signature) of the block.
    pub skeleton: String,
}

/// Keep the lexical and vector channels on the same block text.
pub(crate) fn block_text(kind: &str, name: &str, content: &str) -> String {
    format!("{kind} {name}\n{content}")
}

/// Compare evidence across collections without comparing raw scores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MatchTier {
    Exact,
    #[default]
    Lexical,
    Semantic,
}

/// A search result returned to the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// File path (absolute for display, relative for JSON).
    pub file: String,
    /// Block type.
    #[serde(rename = "type")]
    pub block_type: String,
    /// Block name.
    pub name: String,
    /// Start line (1-indexed).
    pub line: usize,
    /// End line (1-indexed).
    pub end_line: usize,
    /// Source content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip)]
    pub(crate) tier: MatchTier,
    #[serde(skip)]
    pub(crate) start_byte: Option<usize>,
    /// Similarity/relevance score.
    pub score: f32,
}

/// Parsed file reference from CLI input.
#[derive(Debug, Clone)]
pub struct FileRef {
    pub path: PathBuf,
    pub block: BlockRef,
}

#[derive(Debug, Clone)]
pub enum BlockRef {
    Name(String),
    Line(NonZeroUsize),
}

impl std::str::FromStr for FileRef {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        use anyhow::Context;
        let (path, selector) = value
            .rsplit_once(['#', ':'])
            .context("expected a reference like 'src/main.rs:42' or 'src/main.rs#main'")?;
        anyhow::ensure!(!path.is_empty(), "reference file path cannot be empty");
        let block = if value.as_bytes()[path.len()] == b'#' {
            anyhow::ensure!(
                !selector.trim().is_empty(),
                "reference symbol name cannot be empty"
            );
            BlockRef::Name(selector.into())
        } else {
            BlockRef::Line(
                selector
                    .parse()
                    .context("reference line must be a positive integer")?,
            )
        };
        Ok(Self {
            path: path.into(),
            block,
        })
    }
}

/// Output format for search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Default: colored terminal output with content preview.
    Default,
    /// JSON output.
    Json,
    /// NoContent: JSON without content field.
    NoContent,
    /// Files only: unique file paths.
    FilesOnly { nul: bool },
}

impl OutputFormat {
    pub fn from_flags(json: bool, files_only: bool, no_content: bool, nul: bool) -> Self {
        if files_only {
            Self::FilesOnly { nul }
        } else if no_content {
            Self::NoContent
        } else if json {
            Self::Json
        } else {
            Self::Default
        }
    }

    pub fn is_human(self) -> bool {
        self == Self::Default
    }
}

/// Stats returned from indexing operations.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IndexStats {
    pub files: usize,
    pub blocks: usize,
    pub skipped: usize,
    /// File-local identifier occurrences (calls, imports, references).
    #[serde(default)]
    pub relations: usize,
}

/// CLI exit status for a completed query that returned no results.
pub const EXIT_NO_MATCH: i32 = 1;
pub const EXIT_ERROR: i32 = 2;
