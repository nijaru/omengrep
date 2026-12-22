//! og CLI: search, similar, build, status, clean, outline, context, model.
//! usage-rs surface: one declaration drives parsing, help, dispatch,
//! and the portable spec (docs/completions via usage-cli).

pub mod build;
pub mod clean;
pub mod context;
mod discovery;
mod investigate;
pub mod model;
pub mod outline;
pub mod search;
pub mod status;

use std::path::PathBuf;

use usage::{Args, Cli, Run, Subcommands};

/// Semantic code search — hybrid BM25 + vectors
#[derive(Cli)]
// unknown_flags = "error": clap parity — a mistyped flag must be a hard
// error, not silently swallowed into the query positional (the default
// "value" mode does that and a typo degrades into a nonsense search).
#[usage(bin = "og", version, unknown_flags = "error")]
struct Og {
    /// Words or identifier to search for
    query: Option<String>,

    /// Directory or file to search (default: current directory)
    path: Option<PathBuf>,

    #[usage(flatten)]
    search: SearchOptions,

    #[usage(subcommand)]
    command: Option<Command>,
}

#[derive(Args)]
struct SearchOptions {
    /// Number of results
    #[usage(short = 'n', default = "10")]
    num_results: usize,

    /// JSON output
    #[usage(short = 'j', long)]
    json: bool,

    /// List files only
    #[usage(short = 'l', long, conflicts("--json", "--no-content"))]
    files_only: bool,

    /// Separate file paths with NUL instead of newlines (requires -l)
    #[usage(short = '0', long, name = "null", requires("--files-only"))]
    nul: bool,

    /// JSON output without source content
    #[usage(long)]
    no_content: bool,

    /// Suppress progress
    #[usage(short = 'q', long)]
    quiet: bool,

    /// Filter file types (py,js,ts)
    #[usage(short = 't', long, name = "type")]
    file_types: Option<String>,

    /// Exclude glob patterns
    #[usage(long)]
    exclude: Vec<String>,

    /// Exclude docs (md, txt, rst)
    #[usage(long)]
    code_only: bool,

    /// Keyword-only search (no embedding model)
    #[usage(long)]
    no_semantic: bool,

    /// Content preview lines (0 = none)
    #[usage(short = 'C', long, name = "context", default = "5")]
    context_lines: usize,

    /// Filter results by regex (applied to content and name)
    #[usage(short = 'e', long)]
    regex: Option<String>,

    /// Highlight query-related tokens in terminal previews
    #[usage(long)]
    highlight: bool,
}

impl SearchOptions {
    fn params(&self) -> search::SearchParams<'_> {
        search::SearchParams {
            num_results: self.num_results,
            format: omengrep::types::OutputFormat::from_flags(
                self.json,
                self.files_only,
                self.no_content,
                self.nul,
            ),
            quiet: self.quiet,
            file_types: self.file_types.as_deref(),
            exclude: &self.exclude,
            code_only: self.code_only,
            no_semantic: self.no_semantic,
            context_lines: self.context_lines,
            regex: self.regex.as_deref(),
            highlight: self.highlight,
        }
    }
}

#[derive(Subcommands)]
#[usage(run)]
enum Command {
    /// Gather source excerpts and possible related definitions
    Explore(investigate::Explore),
    /// Find syntactic occurrences of a name (not resolved targets)
    Refs(investigate::Refs),
    /// Rank file paths without indexing
    Files(discovery::Files),
    /// Read a source block by file:line or file#name without indexing
    Show(discovery::Show),
    /// Find code similar to an indexed block
    Similar(Similar),
    /// Build or update index
    Build(Build),
    /// Show index status
    Status(Status),
    /// Delete index
    Clean(Clean),
    /// Show block structure of an indexed file
    Outline(Outline),
    /// Show ranked files and symbols for compact code context
    Context(Context),
    /// Embedding model management
    Model(Model),
}

#[derive(Args)]
struct Similar {
    /// Reference block as FILE:LINE (1-based) or FILE#NAME
    reference: String,
    /// Restrict matches to this file or directory (default: the reference's index)
    path: Option<PathBuf>,
    #[usage(flatten)]
    search: SearchOptions,
}

impl Run for Similar {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        search::run_similar(
            &self.reference.parse()?,
            self.path.as_deref(),
            &self.search.params(),
        )
    }
}

#[derive(Args)]
struct Build {
    /// Directory to index
    #[usage(default = ".")]
    path: PathBuf,
    /// Use the deterministic test embedder (no model download; no semantic signal)
    #[usage(long)]
    deterministic: bool,
    /// Build the keyword index without an embedding model
    #[usage(long, conflicts("--deterministic"))]
    no_semantic: bool,
    /// Force a full rebuild
    #[usage(short = 'f', long)]
    force: bool,
    /// Suppress progress
    #[usage(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
struct Status {
    /// Directory to check
    #[usage(default = ".")]
    path: PathBuf,
}

#[derive(Args)]
struct Clean {
    /// Directory
    #[usage(default = ".")]
    path: PathBuf,
    /// Suppress the removal confirmation
    #[usage(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
struct Outline {
    /// File or directory to outline
    #[usage(default = ".")]
    path: PathBuf,
    /// JSON output
    #[usage(short = 'j', long)]
    json: bool,
    /// Output full function/class signatures without bodies
    #[usage(long)]
    skeleton: bool,
    /// Token budget for packed output (~4 chars/token)
    #[usage(long, default = "8000")]
    max_tokens: usize,
    /// Suppress progress
    #[usage(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
struct Context {
    /// File or directory to summarize
    #[usage(default = ".")]
    path: PathBuf,
    /// Number of files to show
    #[usage(short = 'n', default = "12")]
    num_files: usize,
    /// Number of symbols per file
    #[usage(long, name = "symbols", default = "5")]
    symbols_per_file: usize,
    /// JSON output
    #[usage(short = 'j', long)]
    json: bool,
    /// Include skeleton snippets
    #[usage(long)]
    skeleton: bool,
    /// Token budget for packed output (~4 chars/token)
    #[usage(long, default = "8000")]
    max_tokens: usize,
    /// Suppress progress
    #[usage(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
struct Model {
    #[usage(subcommand)]
    command: Option<ModelAction>,
}

#[derive(Subcommands)]
enum ModelAction {
    /// Show model status
    Status,
    /// Download the default model
    Install,
}

impl Run for Build {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        build::run(
            &self.path,
            self.deterministic,
            self.no_semantic,
            self.force,
            self.quiet,
        )
    }
}

impl Run for Status {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        status::run(&self.path)
    }
}

impl Run for Clean {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        clean::run(&self.path, self.quiet)
    }
}

impl Run for Outline {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        outline::run(&outline::OutlineParams {
            path: &self.path,
            json: self.json,
            skeleton: self.skeleton,
            max_tokens: self.max_tokens,
            quiet: self.quiet,
        })
    }
}

impl Run for Context {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        context::run(&context::ContextParams {
            path: &self.path,
            num_files: self.num_files,
            symbols_per_file: self.symbols_per_file,
            json: self.json,
            skeleton: self.skeleton,
            max_tokens: self.max_tokens,
            quiet: self.quiet,
        })
    }
}

impl Run for Model {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        match self.command {
            Some(ModelAction::Status) => model::status(),
            Some(ModelAction::Install) => model::install(),
            None => model::status(),
        }
    }
}

/// Main CLI entry point.
pub fn run() -> anyhow::Result<()> {
    let cli = Og::parse();

    match cli.command {
        Some(command) => command.run(),
        // No subcommand: `og "query" [path]` is the default search
        // surface; a completely bare `og` prints help.
        None => match cli.query {
            Some(query) => search::run(&query, cli.path.as_deref(), &cli.search.params()),
            None => {
                let page = Og::render_help(Og::command(), false).unwrap_or_default();
                print!("{page}");
                Ok(())
            }
        },
    }
}

#[cfg(test)]
mod spec_tests {
    // Help-tree drift tests: the usage-rs migration's silent-failure
    // category (renamed flags, swallowed unknown flags, moved help text)
    // stays detectable. Pages come from usage's own renderer — no
    // approximations. A diff here is a user-visible CLI change that
    // belongs in the CHANGELOG; update the snapshot deliberately.
    use super::Og;
    use usage::test::{self, Outcome};

    // The single drift surface: every command's long help, depth-first.
    #[test]
    fn help_tree_snapshot() {
        let tree = test::help_tree(Og::spec(), test::Page::Long);
        insta::assert_snapshot!(tree);
    }

    // Unknown flags stay errors (the usage-rs default was `value`:
    // mistyped flags silently became the query positional).
    #[test]
    fn unknown_flag_is_error_not_query() {
        let words = test::argv(["--nope", "query", "."]);
        let outcome = test::outcome(Og::spec(), &words.words(), Og::parse_from);
        let text = outcome.text().unwrap_or_default().to_string();
        assert!(
            matches!(outcome, Outcome::Failed(_)),
            "unknown flag must be a hard error, got text: {text}"
        );
    }

    // Long-flag spellings pinned where clap names differed from
    // kebab-case (`--symbols`, `--type`) and dispatch stays intact.
    #[test]
    fn pinned_flag_spellings_parse() {
        for words in [
            vec!["-t", "py", "q", "."],
            vec!["--type", "py", "q", "."],
            vec!["context", "--symbols", "7", "."],
            vec!["--no-semantic", "q", "."],
            vec!["--no-content", "q", "."],
            vec!["--code-only", "q", "."],
            vec!["--highlight", "q", "."],
            vec!["build", "--force", "."],
            vec!["build", "--deterministic", "."],
            vec!["-j", "q", "."],
        ] {
            let argv = test::argv(words.clone());
            let outcome = test::outcome(Og::spec(), &argv.words(), Og::parse_from);
            assert!(
                matches!(outcome, Outcome::Parsed(_)),
                "argv {words:?} must parse"
            );
        }
    }

    // Search-first surface: a bare word is a query, not an error.
    #[test]
    fn bare_word_is_query_not_error() {
        let words = test::argv(["justaword", "."]);
        let outcome = test::outcome(Og::spec(), &words.words(), Og::parse_from);
        assert!(matches!(outcome, Outcome::Parsed(_)));
    }
}
