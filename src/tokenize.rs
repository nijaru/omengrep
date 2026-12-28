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
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();

    if parts.len() > 1 { parts } else { Vec::new() }
}

/// Prepare a phrase for whole-name matching in retrieval and previews.
pub(crate) fn identifier_words(words: &[&str]) -> Option<Vec<String>> {
    if words.len() < 2
        || !words
            .iter()
            .all(|w| w.len() >= 2 && w.chars().all(char::is_alphanumeric))
    {
        return None;
    }
    let mut wanted: Vec<_> = words.iter().map(|s| s.to_lowercase()).collect();
    wanted.sort_unstable();
    Some(wanted)
}

/// Match a complete code identifier against sorted, lowercase query words.
/// Keep repetitions and short components; neither stemming nor a subset suffices.
pub(crate) fn matches_identifier(name: &str, sorted_words: &[String]) -> bool {
    let mut parts = split_word(name);
    parts.sort_unstable();
    !parts.is_empty() && parts == sorted_words
}

fn identifier_parts(text: &str) -> impl Iterator<Item = Vec<String>> + '_ {
    IDENT_RE
        .find_iter(text)
        .filter(|m| m.len() >= 4)
        .map(|m| {
            let mut parts = split_word(m.as_str());
            // Single letters are too noisy for the term index, but must
            // still distinguish complete names such as resizeImageX.
            parts.retain(|s| s.len() >= 2);
            parts
        })
        .filter(|parts| parts.len() > 1)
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

fn literal_words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
}

pub(crate) fn extract_terms(text: &str) -> Vec<String> {
    literal_words(text)
        .chain(identifier_parts(text).flatten())
        .map(normalize)
        .collect()
}

pub(crate) fn query_terms(query: &str) -> Vec<String> {
    let (groups, keep) = query_groups(query);
    groups
        .into_iter()
        .flatten()
        .filter(|word| keep(word))
        .map(normalize)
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
    fn complete_names_preserve_word_forms_and_multiplicity() {
        let words = ["image".to_string(), "resize".to_string()];
        for name in ["resizeImage", "ImageResize", "resize_image"] {
            assert!(matches_identifier(name, &words));
        }
        for name in [
            "ResizedImage",
            "resizeImageX",
            "resizeImageWorker",
            "imageResizeImage",
        ] {
            assert!(!matches_identifier(name, &words));
        }
        assert!(!matches_identifier(
            "set_terminal",
            &["settings".into(), "terminal".into()]
        ));
    }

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
    fn keeps_identifiers_and_appends_their_parts_in_order() {
        assert_eq!(
            extract_terms("getUserProfile set_user_profile"),
            [
                "getuserprofil",
                "set_user_profile",
                "get",
                "user",
                "profil",
                "set",
                "user",
                "profil"
            ]
        );
        assert_eq!(
            extract_terms("HTTPSConnection"),
            ["httpsconnect", "https", "connect"]
        );
    }

    #[test]
    fn splits_identifiers_in_source_without_duplicating_plain_words() {
        assert_eq!(
            extract_terms("pub fn handleSearch(query: &str)"),
            [
                "pub",
                "fn",
                "handlesearch",
                "queri",
                "str",
                "handl",
                "search"
            ]
        );
    }

    #[test]
    fn query_and_catalog_share_normalization() {
        assert_eq!(
            query_terms("how is error handling"),
            extract_terms("error handling")
        );
        assert_eq!(query_terms("error handling"), ["error", "handl"]);
    }

    #[test]
    fn extract_terms_short() {
        let terms = extract_terms("fn db io");
        assert!(terms.contains(&"fn".to_string()));
        assert!(terms.contains(&"db".to_string()));
        assert!(terms.contains(&"io".to_string()));
    }
}
