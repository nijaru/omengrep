//! Vector sidecar: contiguous fp16 rows, one per block, mmapped for search.
//!
//! Row positions use SQLite-assigned block IDs (1-based). Deleted rows
//! are zeroed, leaving holes. Queries scan exact cosine similarity.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use memmap2::Mmap;
use rayon::prelude::*;

/// Bytes per vector component in the fp16 sidecar.
const FP16_BYTES: usize = 2;

#[cfg(test)]
const SIMILARITY_FLOOR: f32 = 0.30;

/// An open vector store for a published generation.
pub struct VectorStore {
    mmap: Option<Mmap>,
    dims: usize,
    row_bytes: usize,
}

impl VectorStore {
    /// Open `vectors-000.bin` with `dims` dimensions, fp16 rows.
    pub fn open(path: &Path, dims: usize) -> Result<Self> {
        let file =
            File::open(path).with_context(|| format!("opening vector store {}", path.display()))?;
        let row_bytes = dims
            .checked_mul(FP16_BYTES)
            .filter(|&n| n != 0)
            .context("invalid vector dimensions")?;
        let size = file.metadata()?.len();
        anyhow::ensure!(
            size % row_bytes as u64 == 0,
            "vector store size {size} not a multiple of row size {row_bytes}"
        );
        let mmap = if size == 0 {
            None
        } else {
            Some(
                // SAFETY: Published files are never modified in place by og.
                // Refresh writes a separate staging copy; clean only unlinks.
                unsafe { Mmap::map(&file) }
                    .with_context(|| format!("mmapping vector store {}", path.display()))?,
            )
        };
        Ok(Self {
            mmap,
            dims,
            row_bytes,
        })
    }

    pub fn len(&self) -> usize {
        self.mmap.as_ref().map_or(0, |m| m.len() / self.row_bytes)
    }

    pub fn is_empty(&self) -> bool {
        self.mmap.is_none()
    }

    fn row(&self, i: usize) -> &[u8] {
        &self.mmap.as_deref().expect("nonempty vector store")
            [i * self.row_bytes..(i + 1) * self.row_bytes]
    }

    pub(crate) fn encoded_row(&self, id: i64) -> Result<&[u8]> {
        anyhow::ensure!(
            id > 0 && id as usize <= self.len(),
            "missing vector for block {id}"
        );
        Ok(self.row(id as usize - 1))
    }

    /// Similarity uses the same representation as the indexed documents.
    pub(crate) fn embedding(&self, id: i64) -> Result<Vec<f32>> {
        Ok(self
            .encoded_row(id)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&lane| half::f16::from_le_bytes(lane).to_f32())
            .collect())
    }

    /// Exact cosine scan: top-k (block rowid, similarity) pairs.
    /// `query` must be unit-normalized. Rowids are 1-based, matching blocks.id.
    #[cfg(test)]
    fn top_k(&self, query: &[f32], k: usize) -> Vec<(i64, f32)> {
        self.top_k_where(query, k, SIMILARITY_FLOOR, |_| true)
    }

    pub(crate) fn top_k_where(
        &self,
        query: &[f32],
        k: usize,
        floor: f32,
        eligible: impl Fn(i64) -> bool + Sync,
    ) -> Vec<(i64, f32)> {
        debug_assert_eq!(query.len(), self.dims, "query/vector dim mismatch");
        debug_assert!(floor > 0.0, "deleted rows must remain ineligible");
        if k == 0 {
            return Vec::new();
        }
        let mut ranked: Vec<(i64, f32)> = (0..self.len())
            .into_par_iter()
            .filter_map(|i| {
                let rowid = i as i64 + 1;
                if !eligible(rowid) {
                    return None;
                }
                let bytes = self.row(i);
                let mut dot = 0.0f32;
                for (j, &q) in query.iter().enumerate() {
                    // fp16 rows: little-endian lanes, decoded to f32
                    let lane = [bytes[j * FP16_BYTES], bytes[j * FP16_BYTES + 1]];
                    dot += q * half::f16::from_le_bytes(lane).to_f32();
                }
                (dot >= floor).then_some((rowid, dot))
            })
            .collect();
        // The same total order selects and sorts, including ties at the cutoff.
        let compare = |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        if k < ranked.len() {
            ranked.select_nth_unstable_by(k, compare);
            ranked.truncate(k);
        }
        ranked.sort_unstable_by(compare);
        ranked
    }
}

/// Position-addressed writer for the vector sidecar.
///
/// Rows live at explicit 1-based rowid positions matching `blocks.id`.
/// SQLite may reuse deleted max rowids, so rows are NEVER appended by
/// position arithmetic — callers pass the rowid that SQLite actually
/// assigned. Gaps (never-reused holes) are zero-padded; the similarity
/// floor makes them unreachable. No BufWriter: seek+write per row keeps
/// positioning unambiguous.
pub struct VectorWriter {
    file: std::fs::File,
    dims: usize,
    /// Highest rowid ever written (== sidecar row count).
    max_row: i64,
}

impl VectorWriter {
    pub fn create(path: &Path, dims: usize) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(path)
            .with_context(|| format!("creating vector store {}", path.display()))?;
        Ok(Self {
            file,
            dims,
            max_row: 0,
        })
    }

    /// Open an existing sidecar for in-place row updates (incremental path).
    pub fn open_existing(path: &Path, dims: usize) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .with_context(|| format!("opening vector store for update {}", path.display()))?;
        let rows = file.metadata()?.len() as i64 / (dims as i64 * FP16_BYTES as i64);
        Ok(Self {
            file,
            dims,
            max_row: rows,
        })
    }

    fn row_bytes(&self) -> usize {
        self.dims * FP16_BYTES
    }

    /// Write a vector at its 1-based rowid. Zero-pads gaps below `rowid`.
    pub fn write_at(&mut self, rowid: i64, vec: &[f32]) -> Result<()> {
        anyhow::ensure!(
            vec.len() == self.dims,
            "vector dim {} != expected {}",
            vec.len(),
            self.dims
        );
        let mut bytes = Vec::with_capacity(self.row_bytes());
        for &v in vec {
            bytes.extend_from_slice(&half::f16::from_f32(v).to_le_bytes());
        }
        self.write_encoded(rowid, &bytes)
    }

    pub(crate) fn write_encoded(&mut self, rowid: i64, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        anyhow::ensure!(bytes.len() == self.row_bytes(), "vector row size mismatch");
        anyhow::ensure!(rowid >= 1, "rowid must be >= 1, got {rowid}");
        self.seek_row(rowid)?;
        self.file.write_all(bytes)?;
        if rowid > self.max_row {
            self.max_row = rowid;
        }
        Ok(())
    }

    /// Zero the rows of deleted blocks (holes stay unreachable via floor).
    pub fn zero_rows(&mut self, rowids: &[i64]) -> Result<()> {
        let zeros = vec![0; self.row_bytes()];
        for id in rowids {
            if *id >= 1 && *id <= self.max_row {
                self.write_encoded(*id, &zeros)?;
            }
        }
        Ok(())
    }

    fn seek_row(&mut self, rowid: i64) -> Result<()> {
        use std::io::Seek;
        let offset = (rowid - 1) as u64 * self.row_bytes() as u64;
        self.file
            .seek(std::io::SeekFrom::Start(offset))
            .with_context(|| format!("seeking vector row {rowid}"))?;
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("vectors-000.bin");
        (dir, p)
    }

    #[test]
    fn write_read_roundtrip() {
        let (_dir, path) = tempdir();
        let dims = 8;
        let a: Vec<f32> = (0..dims).map(|i| i as f32).collect();
        let b: Vec<f32> = (0..dims).map(|i| (dims - i) as f32).collect();

        let a = normalize(&a);
        let b = normalize(&b);

        let mut w = VectorWriter::create(&path, dims).unwrap();
        w.write_at(1, &a).unwrap();
        w.write_at(2, &b).unwrap();
        w.finish().unwrap();

        let store = VectorStore::open(&path, dims).unwrap();
        assert_eq!(store.len(), 2);

        let top = store.top_k(&a, 2);
        // a matches itself with cosine ~1.0 (fp16 lane error ~2^-11)
        assert_eq!(top[0].0, 1);
        assert!((top[0].1 - 1.0).abs() < 5e-3, "cosine: {}", top[0].1);
    }

    #[test]
    fn partial_top_k_matches_full_sort() {
        let (_dir, path) = tempdir();
        let mut writer = VectorWriter::create(&path, 2).unwrap();
        let mut eligible_scores = Vec::new();
        let eligible = |rowid| rowid % 5 != 0;
        for rowid in 1..=128 {
            if rowid % 11 == 0 {
                continue; // Sidecar holes have an implicit zero score.
            }
            // Exactly representable as fp16, with many ties across the cutoff.
            let score = (rowid % 8) as f32 / 8.0;
            writer.write_at(rowid, &[score, 0.0]).unwrap();
            if eligible(rowid) && score >= SIMILARITY_FLOOR {
                eligible_scores.push((rowid, score));
            }
        }
        writer.finish().unwrap();
        let store = VectorStore::open(&path, 2).unwrap();
        // Scores were appended in rowid order; stable sort preserves that on ties.
        eligible_scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        for k in [0, 1, 7, 15, 32, eligible_scores.len(), usize::MAX] {
            assert_eq!(
                store.top_k_where(&[1.0, 0.0], k, SIMILARITY_FLOOR, eligible),
                eligible_scores[..k.min(eligible_scores.len())],
                "k={k}"
            );
        }
    }

    #[test]
    fn fp16_cosine_deviation_negligible() {
        // 256-d unit vectors: fp16 storage must not move cosine past the
        // ranking noise floor (floor is 0.30; deviation budget 1e-3).
        let (_dir, path) = tempdir();
        let dims = 256;
        let a = normalize(
            &(0..dims)
                .map(|i| (i as f32 * 0.7).sin() + 2.0)
                .collect::<Vec<_>>(),
        );
        // b close to a: high cosine, exercises lane precision, not filtering
        let b = normalize(
            &a.iter()
                .enumerate()
                .map(|(i, x)| x + 0.01 * ((i as f32 * 1.3).sin()))
                .collect::<Vec<_>>(),
        );
        let mut w = VectorWriter::create(&path, dims).unwrap();
        w.write_at(1, &a).unwrap();
        w.write_at(2, &b).unwrap();
        w.finish().unwrap();

        let f32_dot: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!(f32_dot > 0.99, "test setup: f32 dot {f32_dot}");
        let store = VectorStore::open(&path, dims).unwrap();
        let top = store.top_k(&a, 2);
        assert_eq!(top[0].0, 1);
        let cross = top.iter().find(|(id, _)| *id == 2).map(|(_, s)| *s);
        match cross {
            Some(c) => assert!((c - f32_dot).abs() < 1e-3, "f32 {f32_dot} vs fp16 {c}"),
            None => panic!("near-duplicate row filtered: f32 dot {f32_dot}"),
        }
    }

    fn normalize(v: &[f32]) -> Vec<f32> {
        let norm = v
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt();
        v.iter().map(|x| (*x as f64 / norm) as f32).collect()
    }
}
