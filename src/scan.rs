use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use rayon::prelude::*;

/// Maximum file size to index (1MB).
pub(crate) const MAX_FILE_SIZE: u64 = 1_000_000;

// Keep small and first-search walks serial. For larger existing indexes,
// amortize the walker and merge locks over each batch of metadata probes.
const PARALLEL_MIN_TRACKED: usize = 4096;
const METADATA_BATCH: usize = 128;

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

    if name.starts_with(".env.") || name.ends_with("-lock.json") {
        return true;
    }

    // Both lists contain lowercase suffixes. Fold the filename once, and
    // don't allocate for the common ASCII lowercase case.
    let folded;
    let name = if name
        .bytes()
        .any(|b| !b.is_ascii() || b.is_ascii_uppercase())
    {
        folded = name.to_lowercase();
        &folded
    } else {
        name
    };
    SENSITIVE_PATTERNS
        .iter()
        .any(|suffix| name.ends_with(suffix))
        || name
            .rfind('.')
            .is_some_and(|dot| BINARY_EXTENSIONS.contains(&&name[dot..]))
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

#[derive(Default)]
pub(crate) struct Changes {
    pub changed: Vec<SourceFile>,
    pub removed: Vec<String>,
    pub unchanged: usize,
    pending: std::vec::IntoIter<Candidate>,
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

    /// Bounded first searches and one-off walks consume their entire plan
    /// before loading a model. Explicit builds and refreshes stream batches
    /// in catalog insertion order so memory doesn't scale with source bytes.
    pub fn load(mut self) -> Result<Changes> {
        self.candidates
            .sort_unstable_by(|a, b| a.relative.cmp(&b.relative));
        let mut changes = Changes {
            pending: self.candidates.into_iter(),
            removed: self.removed,
            unchanged: self.unchanged,
            changed: Vec::new(),
        };
        changes.read_batch(self.bounded)?;
        Ok(changes)
    }
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }

    pub fn from_files(changed: Vec<SourceFile>) -> Self {
        Self {
            changed,
            ..Self::default()
        }
    }

    pub fn candidates(&self) -> usize {
        self.changed.len() + self.pending.len()
    }

    /// Release the current batch and skip any untracked non-text batches.
    pub fn advance(&mut self) -> Result<bool> {
        self.changed.clear();
        self.removed.clear();
        self.read_batch(false)?;
        Ok(!self.is_empty())
    }

    fn read_batch(&mut self, bounded: bool) -> Result<()> {
        const BATCH_BYTES: i64 = 8 * 1024 * 1024;
        while self.pending.len() > 0 {
            let mut bytes = 0;
            let mut files = Vec::new();
            for file in self.pending.by_ref() {
                bytes += file.fingerprint.size;
                files.push(file);
                if !bounded && (bytes >= BATCH_BYTES || files.len() >= 256) {
                    break;
                }
            }
            self.read_files(files, bounded)?;
            if !self.is_empty() {
                break;
            }
        }
        Ok(())
    }

    fn read_files(&mut self, candidates: Vec<Candidate>, bounded: bool) -> Result<()> {
        let read = |file: Candidate| {
            let source = read_text(&file, bounded)?;
            Ok::<_, anyhow::Error>((file, source))
        };
        let files = if candidates.len() <= 1 {
            candidates
                .into_iter()
                .map(read)
                .collect::<Result<Vec<_>>>()?
        } else {
            candidates
                .into_par_iter()
                .map(read)
                .collect::<Result<Vec<_>>>()?
        };
        for (file, source) in files {
            if let Some(source) = source {
                self.changed.push(SourceFile {
                    path: file.relative,
                    fingerprint: Fingerprint {
                        size: source.len() as i64,
                        ..file.fingerprint
                    },
                    source,
                });
            } else if file.tracked {
                self.removed.push(file.relative);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub struct WalkOptions {
    pub hidden: bool,
    pub no_ignore: bool,
}

pub(crate) fn plan(
    root: &Path,
    previous: HashMap<String, Fingerprint>,
    budget: Option<Budget>,
) -> Result<Plan> {
    plan_with(root, previous, budget, WalkOptions::default())
}

pub(crate) fn plan_with(
    root: &Path,
    mut previous: HashMap<String, Fingerprint>,
    budget: Option<Budget>,
    options: WalkOptions,
) -> Result<Plan> {
    let mut unchanged = 0;
    let mut candidates = Vec::new();
    let mut bytes = 0;
    let mut walker = WalkBuilder::new(root)
        .hidden(!options.hidden)
        .ignore(!options.no_ignore)
        .git_ignore(!options.no_ignore)
        .git_global(!options.no_ignore)
        .git_exclude(!options.no_ignore)
        .filter_entry(|entry| {
            entry.depth() == 0
                || !matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".hg" | ".svn" | ".og" | ".ssh" | ".aws" | ".gnupg" | ".kube")
                )
        })
        .follow_links(false)
        .build();
    let parallel = budget.is_none()
        && previous.len() >= PARALLEL_MIN_TRACKED
        && rayon::current_num_threads() > 1;
    let mut record = |(path, fingerprint): (PathBuf, Fingerprint)| -> Result<()> {
        if let Some(budget) = budget {
            bytes += fingerprint.size as u64;
            anyhow::ensure!(
                bytes <= budget.bytes,
                "more than {} MiB of source files",
                budget.bytes / (1024 * 1024)
            );
        }
        // Catalog paths are UTF-8. Lossy conversion aliases distinct paths
        // (including descendants of non-UTF-8 directories).
        let Some(relative) = path.strip_prefix(root)?.to_str() else {
            return Ok(());
        };
        let prior = previous.remove(relative);
        if prior == Some(fingerprint) {
            unchanged += 1;
        } else {
            candidates.push(Candidate {
                relative: relative.to_owned(),
                path,
                fingerprint,
                tracked: prior.is_some(),
            });
        }
        Ok(())
    };
    if parallel {
        // One ignore-aware walker owns traversal and ignore rules. Only the
        // metadata probes run in parallel; each worker merges one batch before
        // taking another, so unchanged paths don't accumulate across the walk.
        let batches = std::iter::from_fn(|| {
            let batch: Vec<_> = walker.by_ref().take(METADATA_BATCH).collect();
            (!batch.is_empty()).then_some(batch)
        });
        let record = Mutex::new(record);
        batches.par_bridge().try_for_each(|batch| {
            let scanned: Vec<_> = batch
                .into_iter()
                .filter_map(|entry| probe(root, entry).transpose())
                .collect::<Result<_>>()?;
            let mut record = record.lock().expect("scan merge mutex poisoned");
            for item in scanned {
                record(item)?;
            }
            Ok::<_, anyhow::Error>(())
        })?;
    } else {
        for (visited, entry) in walker.enumerate() {
            if let Some(budget) = budget {
                anyhow::ensure!(
                    visited < budget.entries,
                    "more than {} directory entries",
                    budget.entries
                );
            }
            if let Some(item) = probe(root, entry)? {
                record(item)?;
            }
        }
    }
    Ok(Plan {
        candidates,
        removed: previous.into_keys().collect(),
        unchanged,
        bounded: budget.is_some(),
    })
}

fn probe(
    root: &Path,
    entry: Result<ignore::DirEntry, ignore::Error>,
) -> Result<Option<(PathBuf, Fingerprint)>> {
    let entry = entry.with_context(|| format!("scanning {}", root.display()))?;
    let path = entry.path();
    if entry.file_type().is_none_or(|ft| !ft.is_file()) || should_skip(path) {
        return Ok(None);
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("reading metadata for {}", path.display()));
        }
    };
    if !meta.is_file() || meta.len() > MAX_FILE_SIZE {
        return Ok(None);
    }
    Ok(Some((
        entry.into_path(),
        Fingerprint {
            size: meta.len() as i64,
            mtime: metadata_mtime(&meta),
            ctime: metadata_ctime(&meta),
        },
    )))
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
    let Some(raw) = read_source(file, candidate.fingerprint.size as usize, limit + 1)
        .with_context(|| format!("reading {}", path.display()))?
    else {
        return Ok(None);
    };
    if raw.len() as u64 > limit {
        anyhow::ensure!(
            !bounded,
            "{} grew while scanning; retry the search",
            path.display()
        );
        return Ok(None);
    }
    Ok(String::from_utf8(raw).ok())
}

fn read_source(input: impl Read, file_size: usize, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    const SNIFF_BYTES: usize = 8192;
    let mut reader = input.take(limit);
    let mut raw = Vec::with_capacity(file_size.min(SNIFF_BYTES));
    let mut prefix = (&mut reader).take(SNIFF_BYTES as u64);
    prefix.read_to_end(&mut raw)?;
    if raw.contains(&0) {
        return Ok(None);
    }
    if prefix.limit() == 0 {
        raw.reserve(file_size.saturating_sub(raw.len()));
        let prefix_len = raw.len();
        reader.read_to_end(&mut raw)?;
        if raw[prefix_len..].contains(&0) {
            return Ok(None);
        }
    }
    Ok(Some(raw))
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
    use std::path::Path;

    use crate::scan::{
        Budget, METADATA_BATCH, PARALLEL_MIN_TRACKED, plan, read_source, should_skip,
    };

    #[test]
    fn opaque_binary_files_only_read_the_prefix() {
        let mut bytes = vec![b'x'; 24_000];
        bytes[1024] = 0;
        let mut input = std::io::Cursor::new(&bytes);
        assert!(
            read_source(&mut input, bytes.len(), bytes.len() as u64 + 1)
                .unwrap()
                .is_none()
        );
        assert_eq!(input.position(), 8192);

        bytes[1024] = b'y';
        let text = read_source(&bytes[..], bytes.len(), bytes.len() as u64 + 1)
            .unwrap()
            .unwrap();
        assert_eq!(text, bytes);
        bytes[20_000] = 0;
        assert!(
            read_source(&bytes[..], bytes.len(), bytes.len() as u64 + 1)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn different_non_utf8_directories_do_not_alias() {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for byte in [0xfe, 0xff] {
            let name = [b'd', byte];
            let subdir = root.join(std::ffi::OsStr::from_bytes(&name));
            std::fs::create_dir(&subdir).unwrap();
            std::fs::write(subdir.join("source.rs"), "fn opaque_path() {}").unwrap();
        }
        std::fs::write(root.join("visible.rs"), "fn visible_path() {}").unwrap();
        let changes = plan(root, Default::default(), None)
            .unwrap()
            .load()
            .unwrap();
        assert_eq!(changes.changed.len(), 1);
        assert_eq!(changes.changed[0].path, "visible.rs");
    }

    #[test]
    fn filename_rules_keep_case_insensitive_suffixes() {
        for name in [
            ".env",
            "package-lock.json",
            "archive.TAR.GZ",
            "CI.TOKEN",
            "project-CLIENT_SECRET.JSON",
            "résumé.PDF",
        ] {
            assert!(should_skip(Path::new(name)), "{name}");
        }
        for name in [
            "buildconfig",
            "LIB.RS",
            "config.toml.example",
            "archive.TAR.GZ.md",
            "日本語.rs",
        ] {
            assert!(!should_skip(Path::new(name)), "{name}");
        }
    }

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
    fn parallel_metadata_merges_changes_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let count = 3 * METADATA_BATCH;
        for i in 0..count {
            std::fs::write(root.join(format!("src-{i}.rs")), "fn baseline() {}\n").unwrap();
        }
        let mut initial = plan(root, Default::default(), None)
            .unwrap()
            .load()
            .unwrap();
        let fingerprint = initial.changed[0].fingerprint;
        let mut previous = std::collections::HashMap::new();
        assert!(initial.changed.len() < count);
        loop {
            for file in &initial.changed {
                previous.insert(file.path.clone(), file.fingerprint);
            }
            if !initial.advance().unwrap() {
                break;
            }
        }
        assert_eq!(previous.len(), count);
        // Fill the prior generation to the existing-index threshold with
        // files in a directory that has since been removed.
        for i in count..PARALLEL_MIN_TRACKED {
            previous.insert(format!("deleted-{i}.rs"), fingerprint);
        }
        std::fs::write(root.join("src-0.rs"), "fn updated() {}\n").unwrap();
        std::fs::remove_file(root.join("src-1.rs")).unwrap();
        std::fs::write(root.join(".ignore"), "src-2.rs\nignored.rs\n").unwrap();
        std::fs::write(root.join("ignored.rs"), "fn ignored() {}\n").unwrap();
        std::fs::write(root.join("new.rs"), "fn added() {}\n").unwrap();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .build()
            .unwrap();
        let mut changes = pool.install(|| plan(root, previous, None).unwrap().load().unwrap());
        assert_eq!(changes.unchanged, count - 3);
        assert_eq!(changes.removed.len(), PARALLEL_MIN_TRACKED - count + 2);
        assert!(changes.removed.iter().any(|path| path == "src-1.rs"));
        assert!(changes.removed.iter().any(|path| path == "src-2.rs"));
        changes.changed.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(changes.changed.len(), 2);
        assert_eq!(changes.changed[0].path, "new.rs");
        assert_eq!(changes.changed[1].path, "src-0.rs");
        assert_eq!(changes.changed[1].source, "fn updated() {}\n");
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
