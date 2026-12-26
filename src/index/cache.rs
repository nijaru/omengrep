//! Only the user cache is authoritative. Never trust, import or remove a
//! checkout's `.og`: it may be unrelated data or supplied by the repository.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

fn base() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("OG_CACHE_DIR").filter(|s| !s.is_empty()) {
        return Ok(std::path::absolute(dir)?);
    }
    let os_cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            #[cfg(windows)]
            return std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
            #[cfg(not(windows))]
            std::env::home_dir().map(|home| {
                home.join(if cfg!(target_os = "macos") {
                    "Library/Caches"
                } else {
                    ".cache"
                })
            })
        })
        .context("cannot locate user cache; set OG_CACHE_DIR")?;
    Ok(os_cache.join("omengrep"))
}

/// Resolve without creating anything, including for status and ancestor probes.
pub(super) fn for_root(root: &Path) -> Result<PathBuf> {
    let base = base()?;
    check_dir(&base)?;
    let key = blake3::hash(root.as_os_str().as_encoded_bytes());
    let dir = base.join(key.to_hex().as_str());
    check_dir(&dir)?;
    Ok(dir)
}

pub(super) fn entry(path: &Path) -> Result<Option<std::fs::FileType>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}

pub(super) fn check_dir(path: &Path) -> Result<()> {
    anyhow::ensure!(
        entry(path)?.is_none_or(|kind| kind.is_dir()),
        "index path is not a real directory: {}",
        path.display()
    );
    Ok(())
}

pub(super) fn check_file(path: &Path) -> Result<()> {
    anyhow::ensure!(
        entry(path)?.is_none_or(|kind| kind.is_file()),
        "index path is not a regular file: {}",
        path.display()
    );
    Ok(())
}

/// Refuse to index our own cache, even through a symlinked parent or when
/// the configured cache doesn't exist yet.
pub(super) fn prepare(root: &Path, dir: &Path) -> Result<()> {
    for parent in std::path::absolute(dir)?.ancestors() {
        if parent.try_exists()? {
            anyhow::ensure!(
                !parent.canonicalize()?.starts_with(root),
                "cache must be outside the index root; set OG_CACHE_DIR"
            );
            break;
        }
    }
    ensure_dir(dir)
}

pub(super) fn ensure_dir(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.recursive(true).create(path) {
        Ok(()) => check_dir(path),
        Err(e) => Err(e).with_context(|| format!("creating index directory {}", path.display())),
    }
}
