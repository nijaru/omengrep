use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use rayon::prelude::*;

/// Maximum file size to index (1MB).
const MAX_FILE_SIZE: u64 = 1_000_000;

/// Binary file extensions to skip.
const BINARY_EXTENSIONS: &[&str] = &[
    // Compiled/object files
    ".pyc",
    ".pyo",
    ".o",
    ".so",
    ".dylib",
    ".dll",
    ".bin",
    ".exe",
    ".a",
    ".lib",
    ".out",
    ".app",
    ".ipa",
    ".apk",
    // Archives
    ".zip",
    ".tar",
    ".gz",
    ".bz2",
    ".xz",
    ".7z",
    ".rar",
    ".jar",
    ".war",
    ".whl",
    ".dmg",
    ".iso",
    // Documents/media
    ".pdf",
    ".doc",
    ".docx",
    ".xls",
    ".xlsx",
    ".ppt",
    ".pptx",
    ".epub",
    // Images
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".ico",
    ".svg",
    ".webp",
    ".bmp",
    ".tiff",
    ".raw",
    ".psd",
    ".ai",
    // Audio/video
    ".mp3",
    ".mp4",
    ".wav",
    ".avi",
    ".mov",
    ".mkv",
    ".flv",
    ".wmv",
    ".m4a",
    // Data/Database files
    ".db",
    ".sqlite",
    ".sqlite3",
    ".pkl",
    ".npy",
    ".npz",
    ".onnx",
    ".pt",
    ".pth",
    ".safetensors",
    ".model",
    ".bin",
    ".weights",
    ".h5",
    ".tflite",
    ".parquet",
    ".avro",
    ".orc",
    // Lock files
    ".lock",
];

/// Patterns and extensions for sensitive files (secrets, credentials, etc.)
const SENSITIVE_PATTERNS: &[&str] = &[
    // Credentials and Secrets
    ".env",
    ".env.local",
    ".env.development",
    ".env.test",
    ".env.production",
    ".password",
    ".secret",
    ".token",
    ".key",
    // Cloud/Platform Credentials
    "credentials",
    "service-account.json",
    "client_secret.json",
    // SSH Keys
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "authorized_keys",
    "known_hosts",
    // Certificates
    ".pem",
    ".crt",
    ".cer",
    ".pfx",
    ".p12",
    ".jks",
    ".keystore",
    // Infrastructure/CI State
    ".tfstate",
    ".tfstate.backup",
    "terraform.tfstate",
    // Database Journals/Dumps
    ".db-journal",
    ".sql.gz",
    ".sql.bz2",
];

/// Check if a file path should be skipped during scanning.
fn should_skip(path: &Path) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return true,
    };

    // Hidden files and specific exclusion patterns
    if name.starts_with('.') || name.ends_with("-lock.json") {
        // Double check for common env patterns that might not be hidden on all OSes
        if name.starts_with(".env") {
            return true;
        }
        return true;
    }

    // Sensitive patterns (case-insensitive)
    let name_lower = name.to_lowercase();
    for pattern in SENSITIVE_PATTERNS {
        if name_lower == pattern.to_lowercase() || name_lower.ends_with(&pattern.to_lowercase()) {
            return true;
        }
    }

    // Binary extensions (case-insensitive)
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext_lower = format!(".{}", ext.to_lowercase());
        if BINARY_EXTENSIONS.contains(&ext_lower.as_str()) {
            return true;
        }
    }

    false
}

struct Candidate {
    path: PathBuf,
    relative: String,
    fingerprint: Fingerprint,
    tracked: bool,
}

/// Size and wall-clock timestamps captured before reading source.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub entries: usize,
    pub bytes: u64,
}

/// One metadata comparison against an index generation. An untracked
/// candidate might be non-text and needs a read before it counts as stale.
pub(crate) struct Plan {
    candidates: Vec<Candidate>,
    removed: Vec<String>,
    unchanged: usize,
    bounded: bool,
}

pub(crate) struct SourceFile {
    pub path: String,
    pub source: String,
    pub fingerprint: Fingerprint,
}

pub(crate) struct Changes {
    pub changed: Vec<SourceFile>,
    pub removed: Vec<String>,
    pub unchanged: usize,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }
}

impl Plan {
    /// Status can stop at a known change without loading affected files.
    pub fn is_stale(&self) -> Result<bool> {
        if !self.removed.is_empty() || self.candidates.iter().any(|file| file.tracked) {
            return Ok(true);
        }
        for file in &self.candidates {
            if read_text(file, self.bounded)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Only candidates with a differing or missing fingerprint are read.
    pub fn load(self) -> Result<Changes> {
        let mut changes = Changes {
            changed: Vec::new(),
            removed: self.removed,
            unchanged: self.unchanged,
        };
        let read = |file: Candidate| {
            let source = read_text(&file, self.bounded)?;
            Ok::<_, anyhow::Error>((file, source))
        };
        let files = if self.candidates.len() <= 1 {
            self.candidates
                .into_iter()
                .map(read)
                .collect::<Result<Vec<_>>>()?
        } else {
            self.candidates
                .into_par_iter()
                .map(read)
                .collect::<Result<Vec<_>>>()?
        };
        for (file, source) in files {
            if let Some(source) = source {
                changes.changed.push(SourceFile {
                    path: file.relative,
                    fingerprint: Fingerprint {
                        size: source.len() as i64,
                        ..file.fingerprint
                    },
                    source,
                });
            } else if file.tracked {
                changes.removed.push(file.relative);
            }
        }
        Ok(changes)
    }
}

pub(crate) fn plan(
    root: &Path,
    mut previous: HashMap<String, Fingerprint>,
    budget: Option<Budget>,
) -> Result<Plan> {
    let mut unchanged = 0;
    let mut candidates = Vec::new();
    let mut bytes = 0;
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .build();
    for (visited, entry) in walker.enumerate() {
        if let Some(budget) = budget {
            anyhow::ensure!(
                visited < budget.entries,
                "more than {} directory entries",
                budget.entries
            );
        }
        let entry = entry.with_context(|| format!("scanning {}", root.display()))?;
        let path = entry.path();
        if entry.file_type().is_none_or(|ft| !ft.is_file()) || should_skip(path) {
            continue;
        }
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("reading metadata for {}", path.display()));
            }
        };
        if !meta.is_file() || meta.len() > MAX_FILE_SIZE {
            continue;
        }
        if let Some(budget) = budget {
            bytes += meta.len();
            anyhow::ensure!(
                bytes <= budget.bytes,
                "more than {} MiB of source files",
                budget.bytes / (1024 * 1024)
            );
        }
        let relative = path.strip_prefix(root)?.to_string_lossy();
        let prior = previous.remove(relative.as_ref());
        let fingerprint = Fingerprint {
            size: meta.len() as i64,
            mtime: metadata_mtime(&meta),
            ctime: metadata_ctime(&meta),
        };
        if prior == Some(fingerprint) {
            unchanged += 1;
        } else {
            candidates.push(Candidate {
                path: path.to_path_buf(),
                relative: relative.into_owned(),
                fingerprint,
                tracked: prior.is_some(),
            });
        }
    }
    Ok(Plan {
        candidates,
        removed: previous.into_keys().collect(),
        unchanged,
        bounded: budget.is_some(),
    })
}

fn metadata_mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn metadata_ctime(meta: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec())
}

#[cfg(not(unix))]
fn metadata_ctime(_: &std::fs::Metadata) -> i64 {
    0
}

fn read_text(candidate: &Candidate, bounded: bool) -> Result<Option<String>> {
    let path = &candidate.path;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let limit = if bounded {
        candidate.fingerprint.size as u64
    } else {
        MAX_FILE_SIZE
    };
    let mut raw = Vec::with_capacity(candidate.fingerprint.size as usize);
    file.take(limit + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("reading {}", path.display()))?;
    if raw.len() as u64 > limit {
        anyhow::ensure!(
            !bounded,
            "{} grew while scanning; retry the search",
            path.display()
        );
        return Ok(None);
    }
    if raw[..raw.len().min(8192)].contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(raw).ok())
}

/// Whether ignore rules (gitignore/exclude files) are present in the tree.
/// The ignore crate filters excluded entries inside the walker, so an
/// exact count is not observable from the walk itself; this detects the
/// common case (ignore files exist) so builds can tell users their
/// .gitignore is being honored rather than silently filtering.
pub(crate) fn count_ignore_files(root: &Path) -> usize {
    let mut n = 0;
    for name in [".gitignore", ".ignore", ".git/info/exclude"] {
        let p = if name == ".git/info/exclude" {
            root.join(".git").join("info").join("exclude")
        } else {
            root.join(name)
        };
        if p.is_file() {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use crate::scan::{Budget, plan};

    #[test]
    fn ordinary_config_files_are_indexable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("buildconfig"), "build_mode = local\n").unwrap();
        let hidden = dir.path().join(".aws");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join("config"), "private config\n").unwrap();
        let changes = plan(dir.path(), Default::default(), None)
            .unwrap()
            .load()
            .unwrap();
        assert_eq!(changes.changed.len(), 1);
        assert_eq!(changes.changed[0].path, "buildconfig");
    }

    #[test]
    fn bounded_plan_cannot_read_more_bytes_than_it_counted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source.txt");
        std::fs::write(&file, "ab").unwrap();
        let budget = Budget {
            entries: 2,
            bytes: 2,
        };
        let planned = plan(dir.path(), Default::default(), Some(budget)).unwrap();
        std::fs::write(&file, "abc").unwrap();
        let Err(error) = planned.load() else {
            panic!("a file grew beyond the bytes reserved in the plan");
        };
        assert!(error.to_string().contains("grew while scanning"));
    }
}
