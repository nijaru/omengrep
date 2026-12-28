# omengrep (og)

Search local files by describing what you mean. `og` ranks passages in text, documentation, configuration, and source code using keywords and a small embedding model. It runs on your CPU without a daemon or hosted service.

```bash
og "refresh index after edits" .
og "refund policy exceptions" docs/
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

The first semantic search may download a model (~33 MB). Use `--no-semantic` to search or build without downloading it. The cache honors `HF_HOME`; `og model status` checks it without downloading. Run `og model install` to prefetch the model, resume an interrupted download, or repair an unreadable cached snapshot.

**Upgrading from a checkout-local index?** `og` ignores existing `.og/` directories and leaves them untouched. Search again or run `og build` to create a new index in your user cache.

## Usage

```bash
og "query" [paths...]          # Search; index a small directory on first use
og build [path]                # Build, warm, or repair an index explicitly
og similar 'file.rs#func_name' # Find code similar to a named block
og similar file.rs:42          # Find code similar to a specific line (1-based)
og status [path]               # Index health: freshness, size, corruption
og clean [path]                # Delete the nearest index's generated data
og model status                # Show embedding model status
og model install               # Download the embedding model

og "retry policy" src docs     # Rank both paths together
og "timeout" settings.toml     # Search a single file
git diff | og "migration" -    # Read stdin explicitly
og -g '*.rs' -g '!tests/**' "retry" .
og --hidden --no-ignore "timeout" config

# Options
og -n 5 "error handling" .     # Limit to 5 results
og -C 0 "retry" src            # One header per match, without previews
og -- build .                  # Search for a literal command name, e.g. build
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
```

A query uses the nearest enclosing index if there is one. Otherwise, it indexes the requested directory (the current directory by default), up to 4,000 scanned entries and 32 MiB of candidate files. For a larger tree, your home directory, or a filesystem root, narrow the path or run `og build` explicitly. A single-file scope never triggers an index build in its parent. Set `OG_AUTO_BUILD=0` to disable first-search indexing. Keyword-only searches build and refresh the catalog without the model. A later semantic search fills in missing vectors without rereading unchanged source.

Unindexed files and explicit stdin (`-`) use temporary storage. Each input must be UTF-8 text without NUL bytes, up to 1,000,000 bytes. Piping data without `-` does not change the search scope.

Directory searches skip hidden and ignored files by default. `--hidden` includes hidden entries; `--no-ignore` disables ignore rules. Both use a temporary index with the same first-search size limits and leave the normal cache unchanged. Directory walks still skip binary files, version control metadata and sensitive paths such as `.ssh` and `.env.*`.

`og similar` requires an existing index. If `file#name` matches multiple blocks, use `file:line` to select the intended one. Searching a changed tree refreshes the index first; a failed refresh is reported as an error.

Path, type, glob, exclude, and regex filters apply before the result limit, which is shared across paths. Paths in the same index are ranked together, regardless of argument order. Repeat `-g` to include patterns or prefix a pattern with `!` to exclude it. The last matching pattern wins. Exclude globs match index-relative paths or basenames (use `**` to match across directories). Search queries are always text. Use `og similar` to resolve a block reference; an invalid reference is an error, not a fallback to text search.

Repeat `-e` (`--regex`) to require several clues in the same block, in any order. Each pattern must match the block name or content. For example, `og -e '(?i)redraw' -e '(?i)changed' "skip unchanged lines" src` excludes blocks that mention only one clue. Previews favor lines that show the most patterns together. Increase `-C` if the matches are far apart. Use a single pattern with `|` for alternatives. Leave filters off when you don’t know the wording.

Text output and `-l` print paths you can open from your current directory. JSON results include an absolute `root` and a `file` relative to it. Lines are 1-based. Previews show up to three lines around an exact phrase or a cluster of query terms. They omit blank edges and shared indentation. When nested matches show identical lines, only the first preview is printed. The result limit counts blocks before this step. The `path:line` header points to the first line shown. Use `-C 5` for more context or `-C 0` for headers at the original block locations. Search JSON keeps the full block and its original range. The `name` field is empty for unnamed blocks. The `anonymous` label shown in text output for unnamed code is not an indexed symbol. Human-readable results escape embedded control characters. Color is enabled on terminals; use `NO_COLOR=1` to disable it or `CLICOLOR_FORCE=1` to keep it in a pipe.

Search and similarity exit with 0 for results, 1 for no results (`[]` in JSON mode), or 2 for an error.

When a leading match is a standalone comment, `og` can show the declaration immediately below it as a separate result. Both count toward the limit and respect filters.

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
2. **BM25** — SQLite FTS5 searches the source and symbol name. It splits identifiers, matches English word forms, and looks for adjacent words together and separately. Filename matches help rank blocks but aren't enough on their own. Common question words drop out of keyword search when more specific words remain.
3. **Names** — trigram search matches substrings in names. A phrase can also match all the words of a code identifier in any order: `image resize` matches `resizeImage` and `image_resize`. Longer names like `ImageResizeWorker` can still match through keyword or semantic search.

A bare query that matches a function, method, or class name exactly (including case) returns that definition first. Other results combine channel ranks with reciprocal rank fusion. Equal scores favor name matches, then semantic matches, then keyword matches, preserving rank within each channel. The embedding model sees the original query, not a list of guessed synonyms. `--no-semantic` uses only the two lexical channels.

`og similar` uses the reference block's stored vector and shared keywords. It excludes the reference and any enclosing or nested blocks that overlap its source. Other blocks on the same line can still match. Previews center on the line with the most distinct shared keywords, or start at the declaration if none match. Use `-C 0` to jump directly to block starts.

Everything runs locally on CPU; no server, no daemon.

## Index cache

`og status` shows the cache path. Each canonical directory gets a separate index containing source text and, for semantic search, vectors. Set `OG_CACHE_DIR` to a private directory outside the searched tree to choose the cache location. Otherwise `og` uses `$XDG_CACHE_HOME/omengrep` when absolute, falling back to `~/Library/Caches/omengrep` on macOS, `~/.cache/omengrep` on Linux or `%LOCALAPPDATA%\\omengrep` on Windows.

```text
<cache>/<root hash>/
├── LOCK                     # writer lock (retained by og clean)
├── CURRENT                  # pointer file: published generation name
└── generations/
    └── g-<hash>/            # content + model + schema hash
        ├── catalog.sqlite   # files, blocks, block_fts, block_trigram
        ├── vectors-000.bin  # fp16 rows at blocks.id positions, when built
        └── manifest.json    # model identity, dimensions, pending vectors, schema
```

Builds publish atomically: a staging generation is completed, then `CURRENT` flips to it. Readers never see a partial index, and a killed build leaves the previous generation readable. Incremental builds compare file metadata first (including change time on Unix), then read only new or changed files. Keyword-only builds can leave vectors pending; semantic search fills them in before retrieving vector matches.

`og clean [path]` removes the nearest cached index, leaving its writer lock. It never deletes checkout-local `.og/` directories. If you move or delete a project, run `og clean /former/project/root` to remove its old cache. For a missing path, `og` checks only that exact root, never its parent.

## Benchmarks

[`bench/results/`](bench/results/) contains dated measurements and their methodology. Those runs describe the tested revisions and workloads, not performance guarantees. Searches check the full index root for edits; broad semantic queries also scan the vectors.

## Supported languages

**Tree-sitter languages:** Bash, C, C++, C#, CSS, Elixir, Go, HCL, HTML, Java, JavaScript, JSON, Kotlin, Lua, PHP, Python, Ruby, Rust, Swift, TOML, TypeScript, YAML, Zig

**Text**: Markdown is split at headings where possible. Other eligible UTF-8 text uses bounded passages when no code structure is available. The index skips non-UTF-8 paths and files, binary files, and files larger than 1 MB. Ignore rules still apply.

## License

MIT
