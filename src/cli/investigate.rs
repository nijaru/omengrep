use anyhow::Result;
use omengrep::{EXIT_NO_MATCH, output::printable, search};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use usage::{Args, Run};

#[derive(Args)]
pub struct Explore {
    /// Words describing the task
    query: String,
    /// Additional query to investigate in the same snapshot (repeatable)
    #[usage(long)]
    also: Vec<String>,
    /// Files or directories to investigate
    paths: Vec<PathBuf>,
    /// Approximate source token budget
    #[usage(long, default = "2000")]
    budget: usize,
    /// Maximum excerpts
    #[usage(short = 'n', default = "10")]
    num_results: usize,
    /// Skip vector search and model loading
    #[usage(long)]
    no_semantic: bool,
    /// Return structured excerpts
    #[usage(short = 'j', long)]
    json: bool,
}

impl Run for Explore {
    type Output = Result<()>;
    fn run(mut self) -> Result<()> {
        self.also.insert(0, self.query);
        let hits = search::explore(
            &self.also,
            &self.paths,
            self.num_results,
            self.budget,
            !self.no_semantic,
        )?;
        let mut rows = Vec::new();
        let mut out = io::stdout().lock();
        let cwd = std::env::current_dir()?;
        let mut count = 0;
        for (root, hit) in hits {
            if self.json {
                let mut row = serde_json::to_value(hit)?;
                row["root"] = serde_json::to_value(&root)?;
                rows.push(row);
            } else {
                let full = root.join(&hit.file);
                let abs = full.as_path();
                let path = abs.strip_prefix(&cwd).unwrap_or(abs);
                writeln!(
                    out,
                    "{}:{}-{} {}",
                    printable(&path.to_string_lossy(), false),
                    hit.line,
                    hit.end_line,
                    printable(&hit.name, false)
                )?;
                for line in hit.content.as_deref().unwrap_or_default().lines() {
                    writeln!(out, "  {}", printable(line, true))?;
                }
            }
            count += 1;
        }
        if self.json {
            writeln!(out, "{}", serde_json::to_string(&rows)?)?;
        }
        if count == 0 {
            std::process::exit(EXIT_NO_MATCH)
        }
        Ok(())
    }
}

#[derive(Args)]
pub struct Refs {
    /// Exact identifier, not a resolved symbol
    name: String,
    /// Existing indexed scope
    path: Option<PathBuf>,
    /// Return structured occurrences
    #[usage(short = 'j', long)]
    json: bool,
}
impl Run for Refs {
    type Output = Result<()>;
    fn run(self) -> Result<()> {
        let (root, refs) =
            search::references(&self.name, self.path.as_deref().unwrap_or(Path::new(".")))?;
        let mut out = io::stdout().lock();
        let cwd = std::env::current_dir()?;
        let mut rows = Vec::new();
        for r in &refs {
            if self.json {
                rows.push(serde_json::json!({"root":root,"file":r.file,"line":r.start_line+1,"column":r.start_column+1,"name":r.name,"kind":r.kind.as_str(),"resolution":"observed"}));
            } else {
                let abs = root.join(&r.file);
                let path = abs.strip_prefix(&cwd).unwrap_or(&abs);
                writeln!(
                    out,
                    "{}:{}:{} {} {}",
                    printable(&path.to_string_lossy(), false),
                    r.start_line + 1,
                    r.start_column + 1,
                    r.kind.as_str(),
                    printable(&r.name, false)
                )?;
            }
        }
        if self.json {
            writeln!(out, "{}", serde_json::to_string(&rows)?)?;
        }
        if refs.is_empty() {
            std::process::exit(EXIT_NO_MATCH)
        }
        Ok(())
    }
}
