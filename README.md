# omengrep (og)

Local semantic code search: hybrid BM25 + static embeddings, single binary, no daemon.

```bash
cargo install --path crates/og
og "authentication flow" .
```

## What it does

Use a few words to find relevant source when you don't know what the repo calls it. omengrep searches functions, methods, and other code blocks alongside passages from docs, config, and other text files. It combines keyword ranking with a small local embedding model, so "error handling" can find `errorHandler()` and `AppError` even when the phrase isn't present.

| Query            | grep finds                | omengrep finds                |
| ---------------- | ------------------------- | ----------------------------- |
| "error handling" | Comments mentioning it    | `errorHandler()`, `AppError`  |
| "authentication" | Strings containing "auth" | `login()`, `verify_token()`   |
| "database"       | Config files, comments    | `Connection`, `query()`, `Db` |

Use grep/ripgrep for exact strings. Use omengrep when you want implementations, not mentions.

## Install

Requires the pinned Rust nightly toolchain (`rust-toolchain.toml`).

```bash
git clone https://github.com/nijaru/omengrep && cd omengrep
cargo install --path crates/og        # binary: og
```

From crates.io (once published): `cargo install omengrep` — same `og` binary.

The embedding model (~33 MB) downloads automatically on first use — announced before it starts — and is cached for offline use. The cache honors `HF_HOME`; `og model status` is read-only, `og model install` prefetches.

## Usage

```bash
og "query" [path]              # Search; index a small directory on first use
og build [path]                # Build, warm, or repair an index explicitly
og file.rs#func_name           # Find code similar to a named block
og file.rs:42                  # Find code similar to a specific line (1-based)
og outline [path]              # Show indexed block structure
og context [path]              # Show ranked file/symbol context
og status [path]               # Index health: freshness, size, corruption
og clean [path]                # Delete index data
og model status                # Show embedding model status
og model install               # Download the embedding model

# Options
og -n 5 "error handling" .     # Limit to 5 results
og --json "auth" .             # JSON output
og --no-content "auth" .       # JSON output without source content
og --highlight "auth" .        # Highlight query-related tokens in previews
og -l "config" .               # List matching files only
og -t py,js "api" .            # Filter by file type
og --exclude "tests/*" "fn" .  # Exclude patterns
og --code-only "handler" .     # Skip docs (md, txt, rst)
og --no-semantic "handler" .   # Keyword search without loading a model
og build --no-semantic .       # Explicit keyword-only build
og outline --skeleton .        # Full signatures without bodies
og context -n 12 --symbols 5 . # Ranked files/symbols, token-budgeted
```

A query uses the nearest enclosing index if there is one. Otherwise, it indexes the requested directory (the current directory by default), up to 4,000 scanned entries and 32 MiB of candidate files. For a larger tree, your home directory, or a filesystem root, narrow the path or run `og build` explicitly. A single-file scope never triggers an index build in its parent. Set `OG_AUTO_BUILD=0` to disable first-search indexing. Keyword-only searches build and refresh the catalog without the model. A later semantic search fills in missing vectors without rereading unchanged source.

File-reference similarity, outline, and context use an existing index. Searching a changed tree refreshes it first; a failed refresh is reported as an error.

Path, type, exclude, and regex filters apply before the result limit. Exclude globs match index-relative paths or basenames (use `**` to match across directories). Plain filenames are text queries; use `file#name` or `file:line` for similar code.

Terminal search and `-l` print paths you can open from your current directory. Search JSON includes an absolute `root` and a `file` relative to it; outline and context paths remain relative to the index root. Lines are 1-based. The terminal links to the start of its preview; JSON keeps the full block and its original range.

Exit codes: 0 = match found, 1 = no match, 2 = error.

### Shell completions

`og` emits a [usage](https://usage.build) KDL spec consumable by
[usage-cli](https://usage.build) shell completion:

```bash
og __usage_spec__ > /tmp/og.kdl
usage g completion -s zsh /tmp/og.kdl   # also: bash, fish
```

### `og status`

```
Index root:    /path/to/repo
Generation:   g-a992432d728b (2.8 MB)
Status:       up to date        # or: stale / corrupt (with recovery hint)
Files:         141
Blocks:        941
Model:         minishlab/potion-code-16M-v2@b06ea69c8c55@1879a46ba038
Dimensions:    256
```

## How it works

Tree-sitter finds functions, classes, and other definitions. Passages cover text outside those definitions, including comments and declarations. When enabled, the vector channel is built from the same blocks as keyword search:

1. **Embeddings** — static Model2Vec vectors ([potion-code-16M-v2](https://huggingface.co/minishlab/potion-code-16M-v2), 256-d), stored as fp16 rows in a memory-mapped sidecar and searched with an exact parallel scan.
2. **BM25** — keyword search over identifier-split terms (SQLite FTS5), OR-matched so partial terms rank instead of filtering to zero.
3. **Trigram** — substring identifier matching (FTS5 trigram index over block names).

A bare query that matches a function, method, or class name exactly (including case) returns that definition ahead of partial matches. For other results, reciprocal rank fusion combines the three channels and code-aware boosts reorder them. Everything runs locally on CPU; no server, no daemon.

## Index format (`.og/`)

```text
.og/
├── LOCK                     # writer lock (retained by og clean)
├── CURRENT                  # pointer file: published generation name
└── generations/
    └── g-<hash>/            # content + model + schema hash
        ├── catalog.sqlite   # files, blocks, block_fts, block_trigram
        ├── vectors-000.bin  # fp16 rows at blocks.id positions, when built
        └── manifest.json    # model identity, dims, schema version
```

Builds publish atomically: a staging generation is completed, then `CURRENT` flips to it. Readers never see a partial index, and a killed build leaves the previous generation readable. Incremental builds compare file metadata first (including change time on Unix), then read only new or changed files. Keyword-only builds can leave vectors pending; semantic search fills them in before retrieving vector matches.

**Upgrading:** run `og build` (or `og build --no-semantic`) to regenerate an index from an older version. You can reclaim space used by legacy index files with `og clean`.

## Benchmarks

Measured numbers live in [`bench/results/`](bench/results/) with methodology, environment, and raw-data notes (og-only, per project policy). Current gates: p99 575ms at 500k blocks, search RSS under 500 MB, identifier Recall@10 1.000 on the repo qrels.

## Supported languages

**Code** (25 languages): Bash, C, C++, C#, CSS, Elixir, Go, HCL, HTML, Java, JavaScript, JSON, Kotlin, Lua, PHP, Python, Ruby, Rust, Swift, TOML, TypeScript, YAML, Zig

**Text**: Markdown is split at headings where possible. Other eligible UTF-8 text uses bounded passages when no code structure is available. Ignore rules, binary detection, and file-size limits still apply.

## License

MIT
