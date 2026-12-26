# omengrep (og)

Find code when you know what it does but don't know what it's called. `og` ranks functions, methods, and passages from docs and config using keywords and a small local embedding model. It runs on your CPU, with no daemon or hosted search service.

```bash
og "refresh index after edits" .
og --no-semantic "open_for_search" .
```

Use `rg` for exact strings or every occurrence of a pattern. Use `og` for ranked leads: a test or helper may rank above the implementation, and no match doesn't prove the code is absent.

## Install

Install `og` from crates.io:

```bash
cargo install omengrep
```

On Apple Silicon Macs, you can install with Homebrew:

```bash
brew install nijaru/tap/og
```

The [GitHub releases](https://github.com/nijaru/omengrep/releases) also offer prebuilt binaries for Apple Silicon macOS and x86-64 Linux. To build the current checkout, use the pinned Rust toolchain (`rust-toolchain.toml`):

```bash
git clone https://github.com/nijaru/omengrep && cd omengrep
cargo install --locked --path .  # installs og
```

The first semantic search may download a model (~33 MB). Use `--no-semantic` to search or build without downloading it. The cache honors `HF_HOME`; `og model status` checks it, and `og model install` downloads the model ahead of time.

**Upgrading an index created before schema 6?** Run `og build` (or `og build --no-semantic`) at the project root to recreate an incompatible index.

## Usage

```bash
og "query" [path]              # Search; index a small directory on first use
og explore "query" [paths...]  # Gather related excerpts across scopes
og refs name [path]            # Observed identifier uses in an indexed scope
og files "query" [paths...]    # Rank paths without reading file contents
og show 'file.rs#func_name'    # Read a block directly, also accepts file.rs:42
og build [path]                # Build, warm, or repair an index explicitly
og similar 'file.rs#func_name' # Find code similar to a named block
og similar file.rs:42          # Find code similar to a specific line (1-based)
og outline [path]              # Show indexed block structure
og context [path]              # Show ranked file/symbol context
og status [path]               # Index health: freshness, size, corruption
og clean [path]                # Delete the nearest index's generated data
og model status                # Show embedding model status
og model install               # Download the embedding model

# Options
og -n 5 "error handling" .     # Limit to 5 results
og -- files .                  # Search for a literal command name, e.g. files
og --json "auth" .             # JSON output
og --no-content "auth" .       # JSON output without source content
og --highlight "auth" .        # Highlight query-related tokens in previews
og -l "config" .               # List matching files only
og -l -0 "config" .            # NUL-delimited paths for scripts
og -t py,js "api" .            # Filter by file type
og --exclude "tests/*" "fn" .  # Exclude patterns
og --code-only "handler" .     # Skip docs (md, txt, rst)
og --no-semantic "handler" .   # Keyword search without loading a model
og build --no-semantic .       # Explicit keyword-only build
og outline --skeleton .        # Full signatures without bodies
og context -n 12 --symbols 5 . # Ranked files/symbols, token-budgeted
```

A query uses the nearest enclosing index if there is one. Otherwise, it indexes the requested directory (the current directory by default), up to 4,000 scanned entries and 32 MiB of candidate files. For a larger tree, your home directory, or a filesystem root, narrow the path or run `og build` explicitly. A single-file scope never triggers an index build in its parent. Set `OG_AUTO_BUILD=0` to disable first-search indexing. Keyword-only searches build and refresh the catalog without the model. A later semantic search fills in missing vectors without rereading unchanged source.

`similar`, `refs`, directory `outline`, and `context` use an existing index. A single-file outline also works without one. Searching a changed tree refreshes the index first; a failed refresh is reported as an error.

Path, type, exclude, and regex filters apply before the result limit. Exclude globs match index-relative paths or basenames (use `**` to match across directories). Search queries are always text. Use `og similar` to resolve a block reference; an invalid reference is an error, not a fallback to text search.

Text output and `-l` print paths you can open from your current directory. JSON results include an absolute `root` and a `file` relative to it. Lines are 1-based. Search previews favor an exact phrase or a cluster of query terms and link to the first line shown. Search JSON keeps the full block and its original range. Human-readable results escape embedded control characters. Color is enabled on terminals; use `NO_COLOR=1` to disable it or `CLICOLOR_FORCE=1` to keep it in a pipe.

Search, similarity, outline, and context exit with 0 for results, 1 for no results (`[]` in JSON mode), or 2 for an error.

### Gather related source

```bash
og explore "index refresh" --also "detect edits" src tests --budget 1500 --json
og refs open_for_search src --json
```

`og show file.rs:42` returns nearby lines if line 42 falls between blocks.

When a leading search result is a standalone comment, `og` can return the declaration immediately below it as a separate result. Both count toward the result limit and respect filters.

`explore` prioritizes exact definitions, then lexical and related evidence, then semantic-only hits. Within each tier it interleaves paths and queries. It can follow one hop from a leading lexical match:

- **Calls and imports:** Calls prefer a unique definition in the same file. Otherwise the name must be unique in scope.
- **Callers:** For multiword queries, `explore` can show a unique local caller. If there are no local calls, a helper whose name matches a query term can lead to a single caller across files, provided its definition is unique in scope. Repeated calls in one function share an excerpt when they fit.
- **API references:** A guide or standalone comment can point to an implementation through an inline call like `store.flush()` or a Rustdoc, Sphinx, or JSDoc link. The final name must identify one definition in scope.
- **Markdown links:** Local links prefer a matching heading fragment, then query terms. `og` never fetches URLs.

Name matches are leads, not verified bindings. `explore` favors distinct files and drops overlapping excerpts. Each `--also` query selects its own excerpt, so two queries can show different parts of one definition. JSON ranges refer to the returned excerpts, not entire definitions.

`--budget` estimates source tokens at four characters each, excluding metadata. Oversized first lines are clipped around the match. Use `-n` to limit excerpts and `--no-semantic` to avoid the model. `refs` reports syntax-based observations by exact name with 1-based lines and byte columns. Coverage varies by language; it cannot prove caller identity or absence.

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
2. **BM25** — keyword search over identifier-split terms (SQLite FTS5), OR-matched so partial terms rank instead of filtering to zero. For multiword queries, `og` also looks for English word forms in the index (for example, `execute` and `executable`). This works with `--no-semantic` and requires no index rebuild.
3. **Trigram** — substring identifier matching (FTS5 trigram index over block names).

A bare query that matches a function, method, or class name exactly (including case) returns that definition ahead of partial matches. For other results, reciprocal rank fusion combines the three channels and code-aware boosts reorder them. Everything runs locally on CPU; no server, no daemon.

## Index format (`.og/`)

```text
.og/
├── LOCK                     # writer lock (retained by og clean)
├── CURRENT                  # pointer file: published generation name
└── generations/
    └── g-<hash>/            # content + model + schema hash
        ├── catalog.sqlite   # files, blocks, relations, block_fts, block_trigram
        ├── vectors-000.bin  # fp16 rows at blocks.id positions, when built
        └── manifest.json    # model identity, dimensions, pending vectors, schema
```

Builds publish atomically: a staging generation is completed, then `CURRENT` flips to it. Readers never see a partial index, and a killed build leaves the previous generation readable. Incremental builds compare file metadata first (including change time on Unix), then read only new or changed files. Keyword-only builds can leave vectors pending; semantic search fills them in before retrieving vector matches.

You can delete current and legacy index data with `og clean`; rebuild when you want to search again.

## Benchmarks

[`bench/results/`](bench/results/) contains dated measurements and their methodology. Those runs describe the tested revisions and workloads, not performance guarantees. Searches check the full index root for edits; broad semantic queries also scan the vectors.

## Supported languages

**Tree-sitter languages:** Bash, C, C++, C#, CSS, Elixir, Go, HCL, HTML, Java, JavaScript, JSON, Kotlin, Lua, PHP, Python, Ruby, Rust, Swift, TOML, TypeScript, YAML, Zig

**Text**: Markdown is split at headings where possible. Other eligible UTF-8 text uses bounded passages when no code structure is available. The index skips non-UTF-8 paths and files, binary files, and files larger than 1 MB. Ignore rules still apply.

## License

MIT
