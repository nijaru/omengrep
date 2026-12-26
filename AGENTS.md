# omengrep (og)

**Local semantic search for code and text — static embeddings + BM25, owned SQLite storage**

Keep `og "query" [path]` the primary interface. Prioritize fast, relevant matches and precise source locations over repository navigation or agent workflows.

## Quick Reference

```bash
cargo build --release                 # Build
cargo install --locked --path .       # Install og from the checkout
og "query" ./src                      # Search; auto-index a small directory
og build ./src                        # Warm, build, or repair explicitly
og similar 'file.rs#func'              # Find similar code (by name)
og similar file.rs:42                 # Find similar code (by line)
cargo test                            # Run tests
```

## Current Architecture

```
Build: Scan -> Extract -> Catalog (SQLite FTS5); optional embedding -> Vectors (mmap fp16)
Search: BM25 + trigram + optional exact vector scan -> Shortlist -> Lexical boosts + semantic score -> Results

Index generations (user cache keyed by canonical root; never use checkout `.og/`):
- Build stages a generation dir, writes the manifest inside it, then flips CURRENT atomically.
- An opened `src/index/snapshot.rs` snapshot keeps its catalog, manifest, and vector store together; never update published files in place.
- Generation identity includes content, model, schema, and the pending vector count.
- Use SQLite-assigned rowids for vector positions: SQLite reuses freed max rowids, so don't append by arithmetic.
- Searching: walks up to find index, filters results to search scope, stale-check auto-updates before search
```

| Component  | Implementation                                        |
| ---------- | ----------------------------------------------------- |
| Scanner    | `ignore` crate (gitignore-aware, binary detection)    |
| Extraction | Tree-sitter AST and passages outside definitions     |
| Embeddings | Native static Model2Vec (`minishlab/potion-code-16M-v2`, 256-d) |
| Vector store | mmap fp16 sidecar + rayon exact scan (no ANN)       |
| Lexical    | SQLite FTS5 (unicode61 identifier-split terms + trigram names) |
| Fusion     | RRF (k=60); multiword queries add cosine scores separately |

## Project Structure

Publish one Cargo package, `omengrep`, from the repository root. Keep command
parsing and exit codes in the `og` binary; keep the search engine in the same
package's library target so integration tests can exercise it without spawning
the CLI.

```
src/
├── main.rs         # og entry point
├── cli/            # usage-rs commands and CLI presentation
├── lib.rs          # Search engine module entry point
├── types.rs        # Block, SearchResult, FileRef
├── index.rs        # Incremental builds, generation publication and cleanup
├── index/snapshot.rs # Validated, read-only generation and pinned-model queries
├── catalog.rs      # SQLite: files, blocks, block_fts, block_trigram (SCHEMA_VERSION)
├── vectors.rs      # mmap fp16 sidecar, rayon exact scan, position-addressed writer
├── retrieve.rs     # BM25 + trigram + vector channels, RRF fusion
├── search.rs       # Query surface incl. file#name / file:line refs
├── scope.rs        # Shared path scoping for search and similarity
├── model/          # Embedder trait, native potion loader, deterministic test embedder
├── extract/        # Tree-sitter extraction coordinator (25 languages)
├── scan.rs         # File walker (ignore crate, gitignore-aware)
├── manifest.rs     # Generation manifest (model identity, dims, schema)
├── boost.rs        # Code-aware ranking boosts
├── output.rs       # Result formatting (default, json, no-content, files-only)
├── tokenize.rs     # BM25 identifier splitting
└── synonyms.rs     # Query synonym expansion
tests/              # CLI and engine integration tests and their fixtures
bench/              # Benchmarks and frozen corpora; not shipped in the package
```

## Technology Stack

| Component    | Version                  | Notes                                 |
| ------------ | ------------------------ | ------------------------------------- |
| Rust         | nightly-2025-12-04       | Pinned in rust-toolchain.toml         |
| rusqlite     | bundled                  | SQLite catalog + FTS5 (no system dep) |
| memmap2      | —                        | Vector sidecar mmap                   |
| tokenizers / safetensors / half / hf-hub | —       | Native static-model loading (no ort)  |
| tree-sitter  | 0.25–0.26                | AST parsing (25 languages)            |
| Embeddings   | potion-code-16M-v2       | Static Model2Vec, 256-d, MIT          |

## Code Standards

| Aspect     | Standard                                           |
| ---------- | -------------------------------------------------- |
| Edition    | 2024                                               |
| Errors     | `anyhow` (app), `thiserror` (lib boundaries)       |
| Imports    | `crate::` over `super::`, stdlib -> external -> local |
| Parallelism| `rayon` for CPU-bound extraction                   |
| Strings    | `&str` > `String`, `&[T]` > `Vec<T>` where possible |

## Verification

| Check  | Command                          | Pass Criteria   |
| ------ | -------------------------------- | --------------- |
| Build  | `cargo build --release`          | Zero errors     |
| Test   | `cargo test`                     | All pass        |
| Smoke  | `og "test" ./src`                | Returns results |
| Lint   | `cargo clippy --all-targets -- -D warnings` | No warnings (CI lints tests too; plain `clippy` does not) |

## Public Docs and Benchmarks

- Public docs may compare `og` to grep/ripgrep as exact-string baselines.
- Do not publicly compare, rank, or name other semantic/code search tools.
- Public benchmarks must report `og` only: dataset, environment, methodology, raw results, index size, throughput, and latency.
- Local comparisons against other public tools are allowed for private product judgment, but do not publish those results or tool names.

## Key Behaviors

- First text search auto-indexes a bounded directory if no enclosing index exists. `OG_AUTO_BUILD=0` disables this; use `og build` for larger scopes.
- `OG_CACHE_DIR` overrides the cache base. Keep it outside the indexed tree. `og status` reports the selected cache.
- Multiple paths share a result limit. Unindexed files, explicit stdin (`-`), `--hidden` and `--no-ignore` use temporary snapshots.
- Auto-update: search detects stale files and re-indexes before searching
- Use `og build --force` for a full rebuild.
- Model identity pins the vector space: query embedding always uses the manifest's model; model/schema change forces full rebuild
- Current interface: CLI + `--json`; no MCP or daemon is implemented
- Exit codes: 0 = match found, 1 = no match, 2 = error
- `og similar` takes `file#name` or `file:line`; ordinary queries are always text.
- `--no-semantic` avoids model loading on both search and build. Semantic queries fill in missing vectors against the same catalog.
- Search and similarity JSON paths use `root` + `file`; text paths resolve from the calling directory.
- Output formats: default (colored), `--json`, `--no-content`, `-l` (files only)
- Release tags build GitHub binaries and update Homebrew independently of crates.io. Manual Release dispatch defaults to build-only; publish `omengrep` by dispatching from the public release tag with `publish-crate` enabled.

## Historical Context

`ai/` is a local symlink to legacy records, not maintained project documentation.
Those records preserve past designs and experiments; they are not current
instructions or constraints on future designs. Reconcile implementation claims
with current source.
