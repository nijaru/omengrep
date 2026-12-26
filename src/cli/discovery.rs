//! Index-free discovery: `og files` (path-only) and `og show` (`Extractor` blocks).

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use regex::Regex;
use serde::Serialize;
use usage::{Args, Run};

use omengrep::extract::Extractor;
use omengrep::output::printable;
use omengrep::types::{Block, BlockRef, EXIT_NO_MATCH, FileRef};

fn display_path(root: &Path, file: &str) -> PathBuf {
    let absolute = root.join(file);
    if let Ok(cwd) = std::env::current_dir().and_then(|p| p.canonicalize())
        && let Ok(relative) = absolute.strip_prefix(&cwd)
    {
        return relative.to_path_buf();
    }
    absolute
}

static UPPER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Z]+)([A-Z][a-z])").unwrap());
static CAMEL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());

fn parts(text: &str) -> Vec<String> {
    let upper = UPPER_RE.replace_all(text, "$1 $2");
    let expanded = CAMEL_RE.replace_all(&upper, "$1 $2");
    expanded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[derive(Args)]
pub struct Files {
    /// Words or identifier to look for in file paths
    pub query: String,
    /// Files or directories to search (default: current directory)
    pub paths: Vec<PathBuf>,
    /// Number of results
    #[usage(short = 'n', default = "10")]
    pub num_results: usize,
    /// JSON output
    #[usage(short = 'j', long)]
    pub json: bool,
}

impl Run for Files {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        let hits = search_files(&self.query, &self.paths, self.num_results)?;
        if self.json {
            println!("{}", serde_json::to_string_pretty(&hits)?);
        } else if !hits.is_empty() {
            let mut out = std::io::stdout().lock();
            for hit in &hits {
                writeln!(
                    out,
                    "{}",
                    printable(&display_path(&hit.root, &hit.file).to_string_lossy(), false)
                )?;
            }
        }
        hits.is_empty().then(|| std::process::exit(EXIT_NO_MATCH));
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileHit {
    pub root: PathBuf,
    pub file: String,
    pub score: u32,
    pub matches: usize,
}

pub fn search_files(query: &str, paths: &[PathBuf], num_results: usize) -> Result<Vec<FileHit>> {
    let terms = parts(query);
    if terms.is_empty() || num_results == 0 {
        return Ok(Vec::new());
    }
    let mut hits = Vec::new();
    for given in paths
        .iter()
        .chain(paths.is_empty().then_some(&PathBuf::from(".")))
    {
        let root = given.canonicalize().context("opening path")?;
        if root.is_file() {
            let parent = root.parent().unwrap_or(Path::new("."));
            let name: &str = root.file_name().and_then(OsStr::to_str).unwrap_or_default();
            if let Some(hit) = score_path(parent, name, &terms, query) {
                hits.push(hit);
            }
        } else {
            anyhow::ensure!(root.is_dir(), "not a file or directory: {}", root.display());
            for entry in WalkBuilder::new(&root).require_git(false).build() {
                let Ok(entry) = entry else { continue };
                if entry.file_type().is_some_and(|t| t.is_file())
                    && let Ok(relative) = entry.path().strip_prefix(&root)
                    && let Some(relative) = relative.to_str()
                    && let Some(hit) = score_path(&root, relative, &terms, query)
                {
                    hits.push(hit);
                }
            }
        }
    }
    hits.sort_by_key(|hit| (Reverse(hit.score), hit.file.clone(), hit.root.clone()));
    hits.dedup_by(|a, b| a.root == b.root && a.file == b.file);
    hits.truncate(num_results);
    Ok(hits)
}

fn score_path(root: &Path, relative: &str, terms: &[String], query: &str) -> Option<FileHit> {
    let components: Vec<&str> = relative.split('/').filter(|c| !c.is_empty()).collect();
    let lower: Vec<String> = components.iter().map(|c| c.to_ascii_lowercase()).collect();
    let parts: HashSet<String> = lower.iter().flat_map(|c| parts(c)).collect();
    let (score, matches) = terms.iter().fold((0, 0), |(score, matches), term| {
        let exact = parts.contains(term);
        let substring = lower.iter().any(|c| c.contains(term.as_str()));
        (
            score + u32::from(exact) * 2 + u32::from(substring && !exact),
            matches + usize::from(exact || substring),
        )
    });
    let stem = relative.rsplit_once('.').map_or(relative, |(stem, _)| stem);
    let score = score + 4 * u32::from(stem.eq_ignore_ascii_case(query.trim()));
    (matches > 0).then_some(FileHit {
        root: root.to_path_buf(),
        file: relative.to_owned(),
        score,
        matches,
    })
}

#[derive(Args)]
pub struct Show {
    /// Reference block as FILE:LINE (1-based) or FILE#NAME
    pub reference: String,
    /// JSON output
    #[usage(short = 'j', long)]
    pub json: bool,
}

impl Run for Show {
    type Output = anyhow::Result<()>;
    fn run(self) -> Self::Output {
        let file_ref: FileRef = self.reference.parse()?;
        let absolute = file_ref.path.canonicalize().context("opening path")?;
        anyhow::ensure!(absolute.is_file(), "not a file: {}", absolute.display());
        let source = std::fs::read_to_string(&absolute).context("reading file")?;
        let blocks = Extractor::new()
            .extract(&absolute.to_string_lossy(), &source)
            .context("extracting file")?;
        let hit = resolve(&source, blocks, &file_ref.block, &absolute)?;
        if self.json {
            println!("{}", serde_json::to_string_pretty(&hit)?);
        } else {
            let path = display_path(&hit.root, &hit.file);
            let display = printable(path.to_str().context("non-UTF8 path")?, false);
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "{display}:{} {} {}",
                hit.line,
                hit.block_type,
                printable(&hit.name, false)
            )?;
            for line in hit.content.lines() {
                writeln!(out, "{}", printable(line, true))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowHit {
    pub root: PathBuf,
    pub file: String,
    #[serde(rename = "type")]
    pub block_type: String,
    pub name: String,
    pub line: usize,
    pub end_line: usize,
    pub content: String,
}

fn resolve(src: &str, blocks: Vec<Block>, reference: &BlockRef, path: &Path) -> Result<ShowHit> {
    let root = path.parent().unwrap_or(Path::new(".")).to_owned();
    let file = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_owned();
    let block = match reference {
        BlockRef::Name(name) => blocks
            .into_iter()
            .find(|b| b.name == *name && !matches!(b.block_type.as_str(), "file" | "text"))
            .ok_or_else(|| anyhow::anyhow!("no definition named {name:?} in {}", path.display()))?,
        BlockRef::Line(line) => {
            let row = line.get() - 1;
            let Some(block) = blocks
                .into_iter()
                .filter(|b| b.start_line <= row && row <= b.end_line)
                .min_by_key(|b| b.end_line - b.start_line)
            else {
                let start = row.saturating_sub(3);
                let lines: Vec<_> = src.lines().skip(start).take(row - start + 4).collect();
                anyhow::ensure!(
                    row - start < lines.len(),
                    "out of range: {}:{}",
                    path.display(),
                    line.get()
                );
                return Ok(ShowHit {
                    root,
                    name: file.clone(),
                    file,
                    block_type: "context".into(),
                    line: start + 1,
                    end_line: start + lines.len(),
                    content: lines.join("\n"),
                });
            };
            block
        }
    };
    Ok(ShowHit {
        root,
        file,
        block_type: block.block_type,
        name: block.name,
        line: block.start_line + 1,
        end_line: block.end_line + 1,
        content: block.content,
    })
}
