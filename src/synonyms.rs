/// Code vocabulary synonym table for BM25 query expansion.
///
/// Applied at query time only — expands natural language query terms to
/// common code equivalents, raising BM25 recall without touching indexed text.
///
/// Format: (term, &[synonyms]). Lookup is exact, lowercased match.
static SYNONYMS: &[(&str, &[&str])] = &[
    // Authentication / identity
    (
        "auth",
        &[
            "authenticate",
            "login",
            "session",
            "token",
            "credential",
            "oauth",
            "jwt",
        ],
    ),
    (
        "login",
        &["auth", "authenticate", "signin", "session", "credential"],
    ),
    ("logout", &["signout", "session", "invalidate", "revoke"]),
    ("signin", &["login"]),
    ("signout", &["logout"]),
    ("signup", &["register"]),
    ("token", &["auth", "jwt", "session", "credential", "bearer"]),
    ("session", &["auth", "token", "cookie", "state"]),
    (
        "password",
        &["secret", "credential", "hash", "bcrypt", "passwd"],
    ),
    (
        "credential",
        &["auth", "token", "password", "secret", "oauth"],
    ),
    ("oauth", &["auth", "token", "jwt", "credential"]),
    // Error handling
    (
        "error",
        &["exception", "err", "fail", "failure", "panic", "bail"],
    ),
    ("exception", &["error", "err", "throw", "raise", "panic"]),
    ("err", &["error", "exception", "fail", "result"]),
    ("panic", &["error", "exception", "bail", "abort", "crash"]),
    ("fail", &["error", "exception", "err", "abort", "invalid"]),
    ("retry", &["backoff", "reconnect", "attempt", "repeat"]),
    // Parsing / serialization
    (
        "parse",
        &[
            "tokenize",
            "lex",
            "decode",
            "deserialize",
            "unmarshal",
            "read",
        ],
    ),
    (
        "serialize",
        &["encode", "marshal", "write", "dump", "format"],
    ),
    ("deserialize", &["parse", "decode", "unmarshal", "read"]),
    ("decode", &["parse", "deserialize", "unmarshal", "read"]),
    ("encode", &["serialize", "marshal", "write", "format"]),
    (
        "format",
        &["serialize", "encode", "render", "display", "print"],
    ),
    // HTTP / networking
    (
        "http",
        &[
            "request", "response", "client", "fetch", "endpoint", "rest", "api",
        ],
    ),
    ("request", &["http", "query", "call", "fetch", "endpoint"]),
    ("response", &["http", "reply", "result", "output"]),
    ("client", &["http", "api", "connect", "call"]),
    ("endpoint", &["route", "handler", "url", "path", "api"]),
    ("url", &["uri", "link", "path", "endpoint", "route"]),
    ("fetch", &["http", "request", "get", "download", "call"]),
    ("webhook", &["callback", "endpoint", "event", "handler"]),
    // Database / persistence
    (
        "db",
        &["database", "query", "store", "repository", "model", "sql"],
    ),
    (
        "database",
        &["db", "store", "repository", "model", "sql", "orm"],
    ),
    (
        "query",
        &["search", "select", "find", "fetch", "filter", "sql"],
    ),
    (
        "store",
        &["db", "database", "repository", "save", "persist", "cache"],
    ),
    ("repository", &["db", "store", "database", "model"]),
    ("model", &["schema", "entity", "record", "struct"]),
    ("schema", &["model", "struct", "definition", "type"]),
    ("migrate", &["schema", "database", "upgrade", "alter"]),
    ("transaction", &["commit", "rollback", "atomic", "db"]),
    ("backup", &["dump"]),
    // Caching
    ("cache", &["buffer", "memo", "store", "memoize", "ttl"]),
    ("buffer", &["cache", "queue", "channel", "stream"]),
    ("memo", &["cache", "memoize", "store"]),
    ("ttl", &["cache", "expire", "timeout"]),
    // Testing
    (
        "test",
        &["spec", "assert", "check", "verify", "expect", "mock"],
    ),
    ("assert", &["check", "verify", "expect", "test"]),
    ("mock", &["stub", "fake", "spy", "fixture", "test"]),
    ("fixture", &["mock", "stub", "seed", "test", "setup"]),
    // Configuration
    (
        "config",
        &["settings", "options", "params", "env", "configuration"],
    ),
    ("setup", &["init", "initialize", "configure"]),
    ("settings", &["config", "options", "params", "env"]),
    ("env", &["config", "environment", "settings", "vars"]),
    ("flag", &["option", "config", "feature", "toggle"]),
    // Logging / observability
    (
        "log",
        &["trace", "debug", "warn", "info", "event", "record", "audit"],
    ),
    ("logger", &["log", "trace", "event", "audit", "sink"]),
    ("trace", &["log", "span", "debug", "instrument"]),
    (
        "metric",
        &["counter", "gauge", "histogram", "stat", "telemetry"],
    ),
    ("telemetry", &["metric", "trace", "log", "monitor"]),
    // Cryptography / security
    ("hash", &["sha", "md5", "checksum", "digest", "hmac"]),
    ("encrypt", &["cipher", "sign", "secure", "crypto", "tls"]),
    ("decrypt", &["cipher", "decode", "unseal", "crypto"]),
    ("sign", &["signature", "verify", "hmac", "hash", "cert"]),
    ("cert", &["certificate", "tls", "ssl", "x509", "sign"]),
    ("tls", &["ssl", "cert", "encrypt", "secure", "https"]),
    // File / IO
    (
        "file",
        &["path", "disk", "read", "write", "stream", "fs", "io"],
    ),
    ("read", &["load", "fetch", "get", "parse", "file", "io"]),
    (
        "write",
        &["save", "store", "flush", "persist", "file", "io"],
    ),
    ("path", &["file", "dir", "directory", "url", "route"]),
    (
        "stream",
        &["buffer", "channel", "io", "pipe", "reader", "writer"],
    ),
    ("upload", &["file", "store", "write", "multipart", "blob"]),
    ("download", &["fetch", "file", "read", "get", "stream"]),
    // Async / concurrency
    (
        "async",
        &["future", "promise", "concurrent", "parallel", "spawn"],
    ),
    ("future", &["async", "promise", "task", "deferred"]),
    (
        "channel",
        &["queue", "buffer", "stream", "pipe", "send", "recv"],
    ),
    ("queue", &["channel", "buffer", "heap", "priority", "deque"]),
    ("mutex", &["lock", "sync", "concurrent", "guard", "rwlock"]),
    ("lock", &["mutex", "sync", "guard", "concurrent"]),
    (
        "thread",
        &["task", "worker", "spawn", "async", "concurrent"],
    ),
    ("spawn", &["thread", "task", "async", "goroutine"]),
    // Networking / connections
    (
        "connect",
        &["socket", "channel", "link", "bind", "handshake"],
    ),
    ("socket", &["tcp", "udp", "connect", "bind", "listen"]),
    ("server", &["listen", "host", "serve", "bind", "handler"]),
    (
        "middleware",
        &["handler", "filter", "interceptor", "plugin"],
    ),
    ("proxy", &["middleware", "forward", "gateway", "reverse"]),
    // Data structures
    ("list", &["array", "vec", "slice", "collection", "items"]),
    ("map", &["dict", "table", "hash", "index", "lookup"]),
    ("set", &["unique", "dedup", "collection", "hash"]),
    ("tree", &["graph", "node", "recursive", "traverse"]),
    ("graph", &["node", "edge", "tree", "traverse", "dag"]),
    // Search / retrieval
    (
        "search",
        &["find", "query", "lookup", "filter", "scan", "index"],
    ),
    ("find", &["search", "query", "lookup", "filter", "get"]),
    (
        "filter",
        &["search", "query", "select", "predicate", "where"],
    ),
    ("index", &["search", "lookup", "db", "store", "inverted"]),
    ("rank", &["score", "sort", "relevance", "weight", "boost"]),
    // Routing / dispatch
    ("route", &["path", "url", "endpoint", "handler", "router"]),
    ("router", &["route", "dispatch", "handler", "middleware"]),
    (
        "handler",
        &["callback", "listener", "hook", "middleware", "endpoint"],
    ),
    ("dispatch", &["route", "call", "invoke", "handle", "send"]),
    // Events / callbacks
    (
        "event",
        &["callback", "hook", "listener", "signal", "trigger"],
    ),
    ("callback", &["event", "handler", "closure", "hook"]),
    (
        "hook",
        &["callback", "event", "handler", "plugin", "middleware"],
    ),
    ("signal", &["event", "interrupt", "notify", "trigger"]),
    // Validation / sanitization
    (
        "validate",
        &["check", "verify", "assert", "sanitize", "parse"],
    ),
    (
        "sanitize",
        &["validate", "clean", "escape", "filter", "encode"],
    ),
    ("verify", &["validate", "assert", "check", "confirm"]),
    // Memory / allocation
    ("memory", &["heap", "stack", "alloc", "leak", "gc"]),
    ("alloc", &["memory", "heap", "new", "malloc"]),
    ("gc", &["memory", "cleanup", "free", "collect"]),
    // Pagination / limits
    ("paginate", &["page", "offset", "limit", "cursor", "scroll"]),
    ("limit", &["paginate", "max", "threshold", "cap", "quota"]),
    ("offset", &["paginate", "skip", "cursor", "page"]),
    // Notifications / messaging
    ("notify", &["alert", "push", "send", "event", "signal"]),
    ("email", &["smtp", "mail", "send", "notify", "message"]),
    ("message", &["event", "notify", "send", "queue", "payload"]),
    (
        "payload",
        &["body", "data", "message", "content", "request"],
    ),
    // Compression / encoding
    ("compress", &["zip", "gzip", "deflate", "encode", "pack"]),
    ("decompress", &["unzip", "inflate", "decode", "unpack"]),
    // Rate limiting
    (
        "ratelimit",
        &["throttle", "quota", "limit", "backoff", "burst"],
    ),
    ("throttle", &["ratelimit", "limit", "backoff", "slow"]),
];

/// Only conflate whole English word forms. A stem isn't a search
/// prefix: "universe" and "university" can still collide, so keep the
/// literal spelling and use these variants only for multiword queries.
pub(crate) fn stem(word: &str) -> Option<std::borrow::Cow<'_, str>> {
    use rust_stemmers::{Algorithm, Stemmer};
    static ENGLISH: std::sync::LazyLock<Stemmer> =
        std::sync::LazyLock::new(|| Stemmer::create(Algorithm::English));
    if !(4..=48).contains(&word.len()) || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let root = ENGLISH.stem(word);
    (root.len() >= 4).then_some(root)
}

/// Reuse the vocabulary for inflections ("validating" -> "validate"
/// -> "check"), without recursively expanding the resulting aliases.
fn vocabulary(word: &str, task: bool) -> Option<(&'static str, &'static [&'static str])> {
    use std::sync::LazyLock;
    static ROOTS: LazyLock<std::collections::HashMap<String, usize>> = LazyLock::new(|| {
        SYNONYMS
            .iter()
            .enumerate()
            .filter_map(|(i, (key, _))| Some((stem(key)?.into_owned(), i)))
            .collect()
    });
    SYNONYMS
        .iter()
        .copied()
        .find(|(key, _)| *key == word)
        .or_else(|| {
            if !task {
                return None;
            }
            ROOTS.get(stem(word)?.as_ref()).map(|&i| SYNONYMS[i])
        })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameMatch {
    None,
    Qualified,
    Full,
}

/// Keep the normalized query separate from BM25 expansions. A bare
/// identifier keeps its original spelling.
pub(crate) struct QueryTerms<'a> {
    pub semantic: std::borrow::Cow<'a, str>,
    pub compounds: Vec<String>,
    pub http_status: Option<String>,
    pub text: String,
    groups: Vec<Vec<String>>,
}

pub(crate) fn is_filler(word: &str) -> bool {
    const FILLER: &[&str] = &[
        "a", "an", "the", "how", "which", "what", "when", "where", "why", "does", "do", "are",
        "is", "of", "in", "for", "and", "or", "to", "as", "on", "it", "at", "by", "with", "i",
        "my", "our", "we", "can", "could", "would", "should", "who", "there",
    ];

    FILLER.contains(&word.to_ascii_lowercase().as_str())
}

pub(crate) fn singular(word: &str) -> Option<String> {
    if word.len() < 5 || !word.is_ascii() {
        return None;
    }
    if let Some(stem) = word.strip_suffix("ies") {
        return Some(format!("{stem}y"));
    }
    word.strip_suffix('s')
        .filter(|base| !base.ends_with(['s', 'u', 'i']))
        .map(str::to_owned)
}

fn http_error_code(query: &str) -> Option<String> {
    use http::StatusCode;
    let phrase = query.trim().trim_end_matches(['?', '.', '!']);
    // Short phrases like "not found" are common outside HTTP.
    phrase.split_whitespace().nth(2)?;
    (400..600).find_map(|n| {
        let status = StatusCode::from_u16(n).ok()?;
        let reason = status.canonical_reason()?;
        reason
            .eq_ignore_ascii_case(phrase)
            .then(|| status.as_str().to_owned())
    })
}

// Join only adjacent words with an established meaning in our vocabulary.
// "sign out" must not expand "sign" to hash, signature and certificate.
// Preserve the spaced form for prose and split identifiers.
fn join_compounds(query: &str) -> (std::borrow::Cow<'_, str>, Vec<String>) {
    if !(2..=24).contains(&query.split_whitespace().take(25).count()) {
        return (query.into(), Vec::new());
    }
    let mut words = query.split_whitespace().peekable();
    let mut compounds = Vec::new();
    let mut normalized = String::new();
    while let Some(word) = words.next() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        if let Some(next) = words.peek()
            && word.len() >= 2
            && !is_filler(word)
        {
            let next = next.trim_end_matches(['?', '.', '!', ',']);
            let joined = format!("{word}{next}").to_ascii_lowercase();
            if next.len() >= 2
                && SYNONYMS
                    .iter()
                    .any(|(key, aliases)| *key == joined || aliases.contains(&joined.as_str()))
            {
                compounds.push(format!("{word} {next}"));
                normalized.push_str(&joined);
                words.next();
                continue;
            }
        }
        normalized.push_str(word);
    }
    if compounds.is_empty() {
        (query.into(), compounds)
    } else {
        (normalized.into(), compounds)
    }
}

impl<'a> QueryTerms<'a> {
    pub fn new(query: &'a str) -> Self {
        use std::collections::HashSet;
        let (semantic, compounds) = join_compounds(query);
        let mut text = crate::tokenize::split_identifiers(&semantic);
        let terms = crate::tokenize::extract_terms(&text);
        let task = query.split_whitespace().nth(1).is_some() && (2..=24).contains(&terms.len());
        // BM25 ORs every word. Question scaffolding alone isn't evidence,
        // but it still belongs in the embedding and literal-only queries.
        if task {
            let filtered = text
                .split_whitespace()
                .filter(|word| {
                    !is_filler(word.trim_matches(|c: char| c.is_ascii_punctuation() && c != '_'))
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !filtered.is_empty() {
                text = filtered;
            }
        }
        let mut seen: HashSet<_> = terms.iter().cloned().collect();
        let mut groups = Vec::new();
        for term in terms {
            let mut forms = vec![term.clone()];
            if let Some((key, synonyms)) = vocabulary(&term, task) {
                if key != term {
                    forms.push(key.to_owned());
                }
                forms.extend(synonyms.iter().map(|s| s.to_string()));
            }
            if task {
                forms.extend(singular(&term));
                let related: &[&str] = match term.as_str() {
                    "vectors" | "vector" => &["embed", "embedding", "embeddings"],
                    "embedding" | "embeddings" => &["vector", "vectors", "embed"],
                    "permission" | "permissions" => &["access", "privilege", "authorize"],
                    "filesystem" | "filesystems" => &["fs", "path", "file"],
                    "missing" => &["pending"],
                    "cleanup" => &["gc", "prune"],
                    "stop" => &["cancel", "cancellation", "abort", "interrupt"],
                    "recover" | "recovery" => &["restore", "retry", "reconnect"],
                    "combine" => &["merge", "fuse"],
                    _ => &[],
                };
                forms.extend(related.iter().map(|s| s.to_string()));
            }
            for form in forms.iter().skip(1) {
                if seen.insert(form.clone()) {
                    text.push(' ');
                    text.push_str(form);
                }
            }
            if task && term.len() >= 3 {
                groups.push(forms);
            }
        }
        Self {
            semantic,
            compounds,
            http_status: http_error_code(query),
            text,
            groups,
        }
    }

    /// Look up actual spellings in this generation, without materializing
    /// a dictionary or changing the published FTS tokenizer. Only inspect
    /// a bounded range and verify complete stems before adding a term.
    pub(crate) fn expand_forms(&mut self, conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        if !self.is_task() {
            return Ok(());
        }
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.og_words
             USING fts5vocab(main, block_fts, row)",
        )?;
        let mut lookup = conn.prepare_cached(
            "SELECT term FROM temp.og_words WHERE term >= ?1 AND term < ?2 ORDER BY term LIMIT 32",
        )?;
        let mut seen: std::collections::HashSet<_> = self
            .text
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        for group in &mut self.groups {
            let word = &group[0];
            if is_filler(word) {
                continue;
            }
            let Some(root) = stem(word) else {
                continue;
            };
            // Snowball changes a terminal y to i (retry, retries).
            let prefix = root.strip_suffix('i').unwrap_or(&root);
            if prefix.len() < 4 {
                continue;
            }
            // '{' sorts just after the lowercase ASCII alphabet.
            let upper = format!("{prefix}{{");
            let mut rows = lookup.query([prefix, &upper])?;
            let root = root.into_owned();
            let mut added = 0;
            while let Some(row) = rows.next()? {
                let variant: &str = row.get_ref(0)?.as_str()?;
                if seen.contains(variant) || stem(variant).as_deref() != Some(root.as_str()) {
                    continue;
                }
                self.text.push(' ');
                self.text.push_str(variant);
                seen.insert(variant.to_owned());
                group.push(variant.to_owned());
                added += 1;
                if added == 6 {
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn is_task(&self) -> bool {
        self.groups.len() >= 2
    }

    pub(crate) fn forms(&self) -> impl Iterator<Item = &[String]> {
        self.groups.iter().map(Vec::as_slice)
    }

    /// One broad synonym list cannot explain a compound name. A single
    /// extra qualifier is weaker evidence and also needs a literal match.
    pub(crate) fn name_match(&self, name: &str) -> NameMatch {
        if !self.is_task() {
            return NameMatch::None;
        }
        let parts = crate::tokenize::extract_terms(name);
        let mut matched = 0u32;
        let mut literal = false;
        let mut full = true;
        for part in &parts {
            let exact = self.groups.iter().position(|forms| forms[0] == *part);
            literal |= exact.is_some();
            let group = exact.or_else(|| {
                let base = singular(part);
                self.groups.iter().position(|forms| {
                    forms.contains(part) || base.as_ref().is_some_and(|b| forms.contains(b))
                })
            });
            if let Some(idx) = group.filter(|&idx| !is_filler(&self.groups[idx][0])) {
                matched |= 1 << idx;
            } else {
                full = false;
            }
        }
        let covered = matched.count_ones() as usize;
        if covered < 2 {
            NameMatch::None
        } else if full {
            NameMatch::Full
        } else if literal && parts.len() == covered + 1 {
            NameMatch::Qualified
        } else {
            NameMatch::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn expand_query(query: &str) -> String {
        QueryTerms::new(query).text
    }

    #[test]
    fn resolve_compounds_before_expanding_individual_words() {
        let terms = QueryTerms::new("How do I SIGN OUT?");
        assert_eq!(terms.semantic, "How do I signout");
        assert_eq!(terms.compounds, ["SIGN OUT"]);
        assert_eq!(terms.text, "signout logout");
        assert_eq!(QueryTerms::new("set up").semantic, "setup");
        assert_eq!(QueryTerms::new("back up files").semantic, "backup files");
        assert_eq!(
            QueryTerms::new("Internal Server Error")
                .http_status
                .as_deref(),
            Some("500")
        );
        assert!(QueryTerms::new("not found").http_status.is_none());
        assert!(
            QueryTerms::new("too many requests pending")
                .http_status
                .is_none()
        );
        assert_eq!(QueryTerms::new("sign a token").semantic, "sign a token");
        assert_eq!(QueryTerms::new("sign_out").semantic, "sign_out");
        assert!(expand_query("sign a token").contains("signature"));
        assert_eq!(expand_query("where"), "where");
        assert_eq!(expand_query("to be or not"), "be not");
        assert_eq!(expand_query("as is"), "as is");
    }

    #[test]
    fn independent_words_are_required_for_compound_name_credit() {
        let terms = QueryTerms::new("auth login");
        assert_eq!(terms.name_match("authLogin"), NameMatch::Full);
        assert_eq!(
            QueryTerms::new("file metadata").name_match("read_write"),
            NameMatch::None
        );
        assert_eq!(terms.name_match("auth_login_fixture"), NameMatch::Qualified);
        assert_eq!(terms.name_match("auth_login_fixture_test"), NameMatch::None);
        assert_eq!(
            QueryTerms::new("missing_vectors").name_match("embed_pending"),
            NameMatch::None
        );
        let task = QueryTerms::new("fill missing vectors");
        assert_eq!(task.name_match("embed_pending"), NameMatch::Full);
        assert_eq!(task.name_match("embed_pending_jobs"), NameMatch::None);
    }

    #[test]
    fn plural_forms_preserve_literals_and_avoid_status_or_class() {
        let text = expand_query("policies tokens status class");
        let words: Vec<_> = text.split_whitespace().collect();
        for term in ["policies", "policy", "tokens", "token"] {
            assert!(words.contains(&term));
        }
        assert!(!words.contains(&"statu") && !words.contains(&"clas"));
    }

    #[test]
    fn inflections_reuse_vocabulary_only_for_tasks() {
        assert_eq!(
            QueryTerms::new("validating invoices").name_match("check_invoice"),
            NameMatch::Full
        );
        for identifier in ["validating", "permissions", "filesystem"] {
            assert_eq!(expand_query(identifier), identifier);
        }
    }

    #[test]
    fn expands_auth() {
        let result = expand_query("auth");
        assert!(result.contains("authenticate"), "got: {result}");
        assert!(result.contains("login"), "got: {result}");
        assert!(result.contains("token"), "got: {result}");
    }

    #[test]
    fn expands_error() {
        let result = expand_query("error handling");
        assert!(result.contains("exception"), "got: {result}");
        assert!(result.contains("fail"), "got: {result}");
    }

    #[test]
    fn no_duplicates_in_expansion() {
        // "auth" and "login" both expand to overlapping sets — no dups
        let result = expand_query("auth login");
        let words: Vec<&str> = result.split_whitespace().collect();
        let unique: std::collections::HashSet<&str> = words.iter().copied().collect();
        assert_eq!(words.len(), unique.len(), "duplicates found: {result}");
    }

    #[test]
    fn no_expansion_for_unknown_terms() {
        let result = expand_query("foobar baz");
        assert_eq!(result, "foobar baz");
    }

    #[test]
    fn skips_terms_already_in_text() {
        // "login" is already in text — should not be added again via auth expansion
        let result = expand_query("auth login");
        let login_count = result.split_whitespace().filter(|&w| w == "login").count();
        assert_eq!(login_count, 1, "login appears more than once: {result}");
    }
}
