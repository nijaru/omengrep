use std::sync::LazyLock;

use regex::Regex;

/// Regex matching identifier-like tokens (at least 2 chars, starts with letter).
static IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-zA-Z][a-zA-Z0-9_]*[a-zA-Z0-9]").unwrap());

/// Regex matching camelCase boundaries (e.g., getUserProfile -> get|User|Profile).
static CAMEL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());

/// Regex matching ALLCAPS -> lowercase transitions (e.g., HTTPSClient -> HTTPS|Client).
static UPPER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Z]+)([A-Z][a-z])").unwrap());

/// Split a single identifier into its component parts, lowercased.
///
/// Handles camelCase, PascalCase, ALLCAPS, and snake_case.
/// Returns empty vec if the word doesn't need splitting.
fn split_word(word: &str) -> Vec<String> {
    let has_camel = CAMEL_RE.is_match(word);
    let has_upper = UPPER_RE.is_match(word);
    let has_underscore = word.contains('_');

    if !has_camel && !has_upper && !has_underscore {
        return Vec::new();
    }

    // HTTPSClient -> HTTPS Client
    let expanded = UPPER_RE.replace_all(word, "$1 $2");
    // getUserProfile -> get User Profile
    let expanded = CAMEL_RE.replace_all(&expanded, "$1 $2");

    let parts: Vec<String> = expanded
        .split(['_', ' '])
        .filter(|s| s.len() >= 2)
        .map(|s| s.to_lowercase())
        .collect();

    if parts.len() > 1 { parts } else { Vec::new() }
}

/// Split code identifiers for BM25 text search.
///
/// Finds camelCase and snake_case identifiers in the text and appends
/// their lowercase split forms. This allows BM25 to match queries like
/// "get user profile" against identifiers like `getUserProfile`.
///
/// The original text is preserved — split terms are appended at the end.
pub fn split_identifiers(text: &str) -> String {
    let extra: Vec<_> = identifier_parts(text).flatten().collect();

    if extra.is_empty() {
        return text.to_string();
    }

    format!("{text} {}", extra.join(" "))
}

fn identifier_parts(text: &str) -> impl Iterator<Item = Vec<String>> + '_ {
    IDENT_RE
        .find_iter(text)
        .filter(|m| m.len() >= 4)
        .map(|m| split_word(m.as_str()))
        .filter(|parts| !parts.is_empty())
}

/// Apply the same normalization in the catalog, queries and source
/// previews. Keep whole identifiers alongside their components.
fn normalize(word: String) -> String {
    use rust_stemmers::{Algorithm, Stemmer};
    static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));
    if (4..=48).contains(&word.len())
        && word.bytes().all(|b| b.is_ascii_lowercase())
        && let std::borrow::Cow::Owned(root) = STEMMER.stem(&word)
    {
        return root;
    }
    word
}

/// Lowercase words including whole identifiers and their components, before stemming.
pub fn words(text: &str) -> Vec<String> {
    literal_words(text)
        .chain(identifier_parts(text).flatten())
        .collect()
}

fn literal_words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
}

pub(crate) fn extract_terms(text: &str) -> Vec<String> {
    words(text).into_iter().map(normalize).collect()
}

pub(crate) fn query_terms(query: &str) -> Vec<String> {
    query_words(query).into_iter().map(normalize).collect()
}

/// Unstemmed query words with the same question-word filtering as lexical search.
pub fn query_words(query: &str) -> Vec<String> {
    let (groups, keep) = query_groups(query);
    groups
        .into_iter()
        .flatten()
        .filter(|word| keep(word))
        .collect()
}

/// The literal query and each expanded identifier are independent sequences.
fn query_groups(query: &str) -> (Vec<Vec<String>>, impl Fn(&str) -> bool) {
    let groups: Vec<_> = std::iter::once(literal_words(query).collect())
        .chain(identifier_parts(query))
        .collect();
    // A question word by itself isn't evidence for an unrelated query.
    // Keep literal single terms and identifiers, including "where" and "is".
    const STOP: &[&str] = &[
        "a", "an", "the", "how", "which", "what", "when", "where", "why", "does", "do", "are",
        "is", "of", "in", "for", "and", "or", "to", "as", "on", "it", "at", "by", "with", "i",
        "my", "our", "we", "can", "could", "would", "should", "who", "there",
    ];
    let filter = query.split_whitespace().nth(1).is_some()
        && groups.iter().flatten().any(|t| !STOP.contains(&t.as_str()));
    (groups, move |t| !filter || !STOP.contains(&t))
}

/// Credit adjacent keywords without joining across filtered words:
/// "images to the model" should not boost "image models".
pub(crate) fn lexical_phrases(query: &str) -> Vec<String> {
    let (groups, keep) = query_groups(query);
    let mut phrases = Vec::new();
    for group in groups {
        let tokens: Vec<_> = group
            .into_iter()
            .map(|word| keep(&word).then(|| normalize(word)))
            .collect();
        phrases.extend(
            tokens
                .windows(2)
                .filter_map(|pair| Some(format!("{} {}", pair[0].as_ref()?, pair[1].as_ref()?))),
        );
        phrases.extend(tokens.into_iter().flatten());
    }
    phrases
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_respect_stop_word_and_identifier_boundaries() {
        assert_eq!(
            lexical_phrases("send images to the model"),
            ["send imag", "send", "imag", "model"]
        );
        let phrases = lexical_phrases("readFile and writeLog");
        let pairs: Vec<_> = phrases
            .iter()
            .filter(|p| p.contains(' '))
            .map(String::as_str)
            .collect();
        assert_eq!(pairs, ["read file", "write log"]);
        assert_eq!(lexical_phrases("where is"), ["where is", "where", "is"]);
    }

    #[test]
    fn camel_case() {
        let result = split_identifiers("getUserProfile");
        assert!(result.starts_with("getUserProfile"));
        assert!(result.contains("get"));
        assert!(result.contains("user"));
        assert!(result.contains("profile"));
    }

    #[test]
    fn snake_case() {
        let result = split_identifiers("get_user_profile");
        assert!(result.starts_with("get_user_profile"));
        assert!(result.contains("get"));
        assert!(result.contains("user"));
        assert!(result.contains("profile"));
    }

    #[test]
    fn upper_camel() {
        let result = split_identifiers("HTTPSConnection");
        assert!(result.contains("https"));
        assert!(result.contains("connection"));
    }

    #[test]
    fn no_split_needed() {
        let result = split_identifiers("hello world");
        assert_eq!(result, "hello world");
    }

    #[test]
    fn short_words_skipped() {
        let result = split_identifiers("fn do");
        assert_eq!(result, "fn do");
    }

    #[test]
    fn mixed_content() {
        let result = split_identifiers("pub fn handleSearch(query: &str)");
        assert!(result.contains("handle"));
        assert!(result.contains("search"));
    }

    #[test]
    fn embedding_text_format() {
        let text = "function getUserProfile\npub fn get_user_profile(db: &Db) -> Result<Profile> {";
        let result = split_identifiers(text);
        assert!(result.contains("get"));
        assert!(result.contains("user"));
        assert!(result.contains("profile"));
    }

    #[test]
    fn preserves_term_frequency() {
        let result = split_identifiers("getUserProfile setUserProfile");
        let extra = result.split("setUserProfile ").nth(1).unwrap_or("");
        let terms: Vec<&str> = extra.split_whitespace().collect();
        // "user" and "profile" appear in both identifiers, so they should be repeated
        assert_eq!(terms.iter().filter(|&&t| t == "user").count(), 2);
        assert_eq!(terms.iter().filter(|&&t| t == "profile").count(), 2);
    }

    #[test]
    fn extract_terms_camel() {
        let terms = words("getUserProfile");
        assert!(terms.contains(&"get".to_string()));
        assert!(terms.contains(&"user".to_string()));
        assert!(terms.contains(&"profile".to_string()));
    }

    #[test]
    fn extract_terms_plain() {
        let terms = extract_terms("search");
        assert!(terms.contains(&"search".to_string()));
    }

    #[test]
    fn extract_terms_query() {
        let terms = words("error handling");
        assert!(terms.contains(&"error".to_string()));
        assert!(terms.contains(&"handling".to_string()));
    }

    #[test]
    fn extract_terms_short() {
        let terms = extract_terms("fn db io");
        assert!(terms.contains(&"fn".to_string()));
        assert!(terms.contains(&"db".to_string()));
        assert!(terms.contains(&"io".to_string()));
    }
}
