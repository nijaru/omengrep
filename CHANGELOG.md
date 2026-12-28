# Changelog

## Unreleased

## [0.0.5] - 2026-12-26

Search several paths at once, search a single file without indexing its parent, or pipe text to `og` with `-`.

```sh
og "retry policy" src docs
og -g '*.rs' -g '!tests/**' "connection timeout" .
git diff | og "migration" -
```

### Upgrading

- Indexes now live in the user cache. Existing `.og/` directories are ignored and left untouched. Search again or run `og build PATH` to create a schema 18 index. If you have an older cached index, run `og build PATH` once at its root to rebuild it. Use `og status` to see its location or `OG_CACHE_DIR` to choose another cache directory.
- Removed `og outline` and `og context`. Both words now work as ordinary queries.
- Default previews show up to three lines, with shared indentation removed and shorter paths for nearby files. Use `-C 5` for longer previews or `-C 0` for headers only. Text links point to the first line shown; JSON keeps the full block and original line range.

### Search

- Paths sharing an index are ranked in one pass. Searching `src docs` no longer gives each directory its own first-place hit before the results are merged.
- Multiword searches recognize complete code names across word order and naming styles. For example, `image resize` can find `resizeImage` without requiring that literal phrase.
- Only source names and headings count as block names. Unnamed results have an empty JSON `name`; use `file:line` to reference them. Filenames still provide ranking context.
- Repeat `-e` to require multiple patterns in the same block, even on different lines. Previews show as many matching patterns together as will fit.
- `og similar` skips results that overlap the reference and highlights shared terms. If a name is ambiguous, use `file:line` instead.
- JavaScript and TypeScript results keep exports, arrow bindings (including object keys) and labeled callbacks with their code. JSDoc immediately above a declaration is searchable separately from preceding imports and constants. Rust results keep attributes with declarations and separate their documentation from preceding code.
- Markdown results keep examples with their introductions when they fit. Semantic search uses table values without repeated formatting.
- Previews favor specific settings over repeated labels when matches tie.
- Repeat `-g` to include or exclude paths. `--hidden` and `--no-ignore` search temporary indexes without changing the normal cache.
- Exact definition names rank first. Keyword search matches English word forms, adjacent words and split identifiers. Filename context can distinguish otherwise identical code.
- Search combines keyword, name and vector ranks directly. Semantic search uses your original query without a synonym dictionary. `og similar` reuses the stored vector for the reference block.
- Semantic searches load the model faster and share it across paths. Sibling paths reuse an open index, and scoped searches skip unrelated ranges of the full-text index.

### Reliability

- Refreshes reuse vectors for unchanged embedding inputs within edited files, even when blocks move.
- Large builds and refreshes read changed files in batches. Scans skip files with NUL bytes anywhere in the content.
- Searches recover when a concurrent `og clean` removes an index during opening. To clear a moved or deleted project's old cache, run `og clean /former/project/root`.
- `og model install` can repair an unreadable cached model.

## [0.0.4] - 2026-11-30

Complete Rust rewrite on owned storage (no OmenDB, no ONNX runtime). The
index format changed: delete old `.og` directories or run `og build`,
which builds a fresh generation alongside legacy files without touching
them. Old `.og` indexes are not readable by 0.0.4 and vice versa.

### Added

- `og outline` / `og context` ported onto the new catalog, with
  token-budgeted packing (`--max-tokens`, default 8000) for agent use.
- `og model status` / `og model install` for the default embedding model.
- `og build --force` for explicit full rebuilds; `--deterministic` test
  embedder hatch (no model download, no semantic signal).
- Incremental builds: fingerprint diffing re-embeds only changed files;
  generations publish atomically via CURRENT; stale auto-update before
  search.
- Text queries auto-index small directories on first use. Larger scopes
  require an explicit build; `OG_AUTO_BUILD=0` disables first-use indexing.
- `bench/`: deterministic corpus generator, scale/parity/eval harnesses,
  repo qrels fixture, and measured gate results in `bench/results/`.
- Measured gates (M3 Max, 16 cores): query p99 575ms at 500k blocks,
  search RSS under 500 MB (flat exact scan, no ANN), identifier
  Recall@10 1.000 on the repo qrels.

### Changed

- Use `og similar 'file.rs#name'` or `og similar file.rs:42` for block
  similarity. Ordinary queries are always text. Invalid references report
  an error instead of falling through to another search.
- Search, outline, and context print openable paths in text output and a
  `root` alongside each index-relative `file` in JSON output. Empty results
  use exit 1 and valid empty JSON. Piped text is uncolored by default.
- Default model is now `minishlab/potion-code-16M-v2` (static Model2Vec,
  256-d, MIT), loaded natively — no ONNX runtime, sub-100ms startup,
  offline after first download.
- Vector sidecar rows are fp16 (halved scan RSS); BM25 runs on SQLite
  FTS5 with identifier-split terms (OR-matched) plus a trigram channel;
  channels fuse with RRF (k=60) then code-aware boosts.
- The CLI and search engine ship in one Cargo package, `omengrep`. Run
  `cargo install --locked --path .` from the checkout to install `og`.

### Removed

- OmenDB storage backend and the ONNX embedding runtime (+ `ort`).
- MCP server (`og mcp`), `og list`, and `og install-claude-code`.
  CLI + `--json` is the agent interface.

### Fixed

- Outline includes file headings in its approximate token budget. Context
  no longer charges the budget for a file it omits.
- Index loading rejects incompatible vector metadata instead of reporting a
  generation with unbuilt vectors as ready.
- Distinct non-UTF-8 paths no longer collapse into one indexed file. The
  index skips unrepresentable paths and checks only the first 8 KiB of
  files it can already identify as binary.
- Human-readable results escape embedded control characters. Use `-l -0`
  for unambiguous filenames in scripts, including names with newlines.
- Build validates its path before loading the model. Invalid status,
  outline, context, and clean paths no longer fall back to an ancestor.
- Clean preserves unrelated files. Builds and cleanup refuse a symlinked
  index directory, and publishing never writes through a leftover
  `CURRENT.tmp` symlink.
- Similarity ignores shared language keywords such as `def` and `return`
  in its keyword channel; boilerplate alone doesn't count as a match.
- Same-line definitions get distinct source-span keys. Classes with methods
  remain searchable, and text outside definitions (including constants and
  comments) is indexed. Run `og build` to update older indexes.
- On Unix, freshness also checks change time: a same-size edit remains
  detectable even when the modification time is restored.
- Keyword-only search and `og build --no-semantic` do not load the embedding
  model. Semantic search fills in pending vectors when needed.
- Directory and file scopes use indexed catalog lookups. Narrow scopes
  constrain FTS before ranking, and exact vector search sorts only the
  selected top results.
- Text without a supported parser is indexed beyond the first 50 lines.
  Text and Markdown hits carry the source lines of each passage, not a
  section-wide or reconstructed range. Run `og build` to refresh older indexes.
- Terminal search previews can show query terms deeper in a block and link to
  the displayed source lines. JSON ranges and content are unchanged.
- Exact function, method, and class names rank ahead of mentions and partial
  names in text search, even with a one-result limit.
- Search scope and filters apply before the result limit in both text and
  file-reference searches. Exclusions are globs, not substring matches.
- Search output and `file:line` references use 1-based lines.
- File timestamps retain subsecond precision. Run `og build` to upgrade
  an index written by an earlier development build. Search reports
  refresh errors rather than silently returning older results.
- Concurrent builds and cleans serialize per index. Readers never create
  a missing catalog; rebuilds publish repaired data under a new name
  before replacing the current pointer.
- Lexical search OR-matches and BM25-ranks instead of AND-filtering to
  empty on partial term matches.
- Generation names mix content + model + schema, so upgrades publish a
  new directory instead of stranding an old row format behind a new
  reader.
- The default model uses a fixed Hub revision and reuses a cached copy
  of that revision without network revalidation.
- `og build <nonexistent-path>` no longer silently creates the directory
  plus an index inside it; missing/file roots are hard errors.
- Corrupt-catalog recovery: incremental build falls back to a full
  rebuild and replaces the corrupt generation; `og status` reports
  `corrupt` with a recovery hint instead of `up to date` over garbage;
  `build --force` no longer discards its fresh build when the
  generation name collides with a corrupt one.
- `og context -n 0` / `--symbols 0` report an empty result instead of
  reporting "No indexed files".
- Empty-result `--json` output is a valid `[]` (was zero bytes of
  stdout before exit 1).
- Invalid regexes in `-e` and negative `-C` are usage errors (exit 2),
  not panics; unknown flags are hard errors rather than silently
  becoming the query (usage-rs derives were pinned to clap parity).
- First-run model flow: `HF_HOME` is respected (relocated caches are
  used instead of re-downloading a second copy), the ~33 MB first-use
  download is announced before it starts (was a silent multi-second
  pause mid-build), offline failures name the remedy instead of the
  raw io error, and `og model status` is read-only — it no longer
  downloads the model just to print "installed".

### Changed (post-rewrite hardening)

- CLI rebuilt on usage-rs: same flag surface (search-as-default, `-j`,
  `-l`, `--no-content`, `--type`, `--symbols`, `-C`), now with
  `og __usage_spec__` for shell completions via usage-cli, spec-driven
  help, and a tested help tree.
- `og status` reports staleness (`up to date` / `stale`) and generation
  size, and no longer prints internal schema/vector-row counters that
  read like inconsistencies.
- Build output surfaces ignore-file counts, zero-block files, and a
  note when results are semantic-only (lexical channels found nothing);
  JSON output stays machine-clean.
- No-op rebuilds skip the generation copy and republish entirely
  (diff happens against the previous catalog first): ~80ms → ~70ms on
  this repo, and nothing mutates a published generation when the tree
  is unchanged.
- Status, builds, and search refresh use the same file comparison. In
  the usual uncontended refresh, og walks the tree once, reads only new
  or changed files, and leaves the published index intact if a read fails.

## [0.0.3] - 2026-04-26

### Added

- `og context <file|dir>` — show ranked file and symbol context from the existing index. Supports `--json`, `--skeleton`, `-n`, and `--symbols`.
- `--highlight` — highlight query-related tokens in default terminal preview output without changing JSON/files-only output.
- Migration to Rust Edition 2024.
- High-performance zero-copy indexing using `into_par_iter` to reduce string allocations.
- Optimized Tree-sitter extraction with direct UTF-8 text access.
- Improved fallback indexing for large/unparseable files using byte-indexed line limits.
- **Performance:** Parallelized `ignore::WalkBuilder` during file scanning.
- **Performance:** Parallelized hybrid search (BM25 and MaxSim run concurrently via `rayon::join`) on multi-core CPUs.
- **UX:** Integrated `indicatif` spinner for clean, glitch-free progress reporting during `og build`.

### Changed

- Updated `omendb` to `0.0.37` (registry).
- Updated direct dependencies for the release baseline, including `hf-hub`, `indicatif`, `ort`, `rand`, and Tree-sitter crates.
- Clean builds now stream file contents through indexing instead of retaining all file bodies up front.
- Reduced embed batch size to bound ONNX runtime memory during indexing.
- `og context` now caps high-fanout reference scoring and filters generic high-frequency definitions from ranked context.
- Benchmarks modernized to match latest `omendb` API and traits.

### Fixed

- Avoided a build deadlock caused by nested Rayon use between extraction workers and tokenizer padding.
- Fixed noisy context output where generic symbol names could dominate file rankings.
- Fixed extraction of decorated Python symbols so decorators do not replace function/class names or types.

### Removed

- Removed the experimental MCP server and install command. The supported agent interface is the CLI with JSON/no-content/files-only output.
- Removed the `repomap` alias. Use `og context` for ranked file and symbol context.

## [0.0.2] - 2026-03-04

### Added

- `og outline <file|dir>` — show block structure (name, type, line) for indexed files without content. Reads manifest metadata directly, no embedder load. Supports `--json` output.
- `--context/-C N` — configurable content preview lines (default 5). No width truncation; terminal wraps naturally.
- `--regex/-e PATTERN` — post-search filter applied to content and block name.
- BM25 synonym expansion uses a ~120-entry vocabulary at search time (e.g.,
  `auth` → `authenticate login session token`). No model or index rebuild required.

### Changed

- `--no-content` replaces `--compact/-c`.
- `--threshold` is now the primary flag; `--min-score` alias removed (v0.0.x, no compatibility obligation).
- `doc_max_length` bumped from 512 to 1024 tokens — large functions no longer truncated. Model supports up to 2048.

### Fixed

- Scope filter sibling directory leak (`starts_with` → exact match + slash guard).
- Markdown chunk IDs — only the last chunk survived before; `chunk_idx` now part of block ID.
- Score display — showed "N% similar" instead of raw score.
- Double ONNX model load on `og clean` and `og status`.
- Dead code branches in status/clean model version check.

## [0.0.1] - 2026-02-23

Initial release.

- Semantic code search with multi-vector embeddings + BM25 hybrid
- Tree-sitter extraction (25 languages)
- LateOn-Code-edge INT8 model (17M params, 48d/token)
- omendb multi-vector store with MuVERA MaxSim reranking
- File references: `file#name`, `file:line`
- Index hierarchy: build checks parent, merges subdirs
- Auto-update: mtime pre-check before each search
- Code-aware ranking boosts
