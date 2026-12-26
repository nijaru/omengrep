//! Choose a query-centered window for terminal previews.
use std::collections::HashMap;

use crate::synonyms::{QueryTerms, singular, stem};
use crate::tokenize;
use crate::types::SearchResult;

/// Each query word gets one bit, shared by its spelling variants. Repeated
/// identifiers and broad synonym groups cannot win by frequency alone.
pub(crate) struct Focus {
    phrase: String,
    http_status: Option<String>,
    words: HashMap<String, u64>,
    aliases: HashMap<String, u64>,
    stems: HashMap<String, u64>,
}

#[derive(Default)]
struct Line {
    words: u64,
    aliases: u64,
    body: bool,
    comment: bool,
    action: bool,
}

impl Focus {
    pub fn new(query: &str) -> Self {
        let phrase = query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let terms = QueryTerms::new(query);
        let mut words = HashMap::new();
        let mut aliases = HashMap::new();
        let mut stems = HashMap::new();
        for term in tokenize::extract_terms(&terms.semantic) {
            if words.len() >= 64 {
                break;
            }
            if term.len() < 2 || (terms.is_task() && crate::synonyms::is_filler(&term)) {
                continue;
            }
            let key = singular(&term).unwrap_or_else(|| term.clone());
            let mask = 1u64 << words.len();
            let mask = *words.entry(key).or_insert(mask);
            if let Some(forms) = terms.forms().find(|forms| forms[0] == term) {
                for alias in &forms[1..] {
                    aliases.entry(alias.clone()).or_insert(mask);
                }
            }
            if terms.is_task()
                && let Some(root) = stem(&term)
            {
                stems.entry(root.into_owned()).or_insert(mask);
            }
            if term.len() > 4 && term.is_ascii() {
                for suffix in ["ly", "ed", "ing"] {
                    if let Some(base) = term.strip_suffix(suffix)
                        && base.len() >= 3
                    {
                        aliases.entry(base.to_owned()).or_insert(mask);
                    }
                }
            }
        }
        Self {
            phrase,
            http_status: terms.http_status,
            words,
            aliases,
            stems,
        }
    }

    pub fn preview_start(&self, lines: &[&str], hit: &SearchResult, limit: usize) -> usize {
        if lines.len() <= limit || limit == 0 {
            return 0;
        }
        let anchor = self.anchor(lines, hit, limit);
        anchor.saturating_sub(limit / 2).min(lines.len() - limit)
    }

    fn anchor(&self, lines: &[&str], hit: &SearchResult, width: usize) -> usize {
        if lines.is_empty() || self.phrase.is_empty() {
            return 0;
        }
        let code = matches!(hit.block_type.as_str(), "function" | "method" | "class");
        let python = code && hit.file.ends_with(".py");
        let mut quote = None;
        let mut signature = code;
        let mut signals = Vec::with_capacity(lines.len());
        let mut seen = 0u64;
        let mut repeated = 0u64;
        for (idx, line) in lines.iter().enumerate() {
            let lower = line.to_lowercase();
            if lower.contains(&self.phrase)
                || self.http_status.as_ref().is_some_and(|code| {
                    lower
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|word| word == code)
                })
            {
                return idx;
            }
            let text = line.trim();
            let delimiter = if python {
                ["\"\"\"", "'''"].into_iter().find(|q| text.starts_with(q))
            } else {
                None
            };
            let body = !signature && quote.is_none() && delimiter.is_none();
            if let Some(q) = quote {
                if text.contains(q) {
                    quote = None;
                }
            } else if let Some(q) = delimiter
                && !text[q.len()..].contains(q)
            {
                quote = Some(q);
            }
            if signature
                && (text.contains('{') || text.ends_with(':') || !text.ends_with(['(', ',']))
            {
                signature = false;
            }
            let comment = code && (text.starts_with("//") || (python && text.starts_with('#')));
            let mut signal = Line {
                body,
                comment,
                action: body && !comment && !text.is_empty(),
                ..Line::default()
            };
            for term in tokenize::extract_terms(line) {
                let base = singular(&term);
                if let Some(mask) = self.words.get(base.as_ref().unwrap_or(&term)) {
                    signal.words |= mask;
                } else if let Some(mask) = self.aliases.get(&term).or_else(|| {
                    if self.stems.is_empty() {
                        return None;
                    }
                    self.stems.get(stem(&term)?.as_ref())
                }) {
                    signal.aliases |= mask;
                }
            }
            // Break ties in favor of a specific setting over a repeated
            // subject, such as a service name throughout a manifest.
            repeated |= seen & signal.words;
            seen |= signal.words;
            signals.push(signal);
        }
        // Rank compact neighborhoods rather than isolated lines. A nearby
        // comment can explain a branch; a docstring alone is weaker than
        // corroboration in the implementation.
        let width = width.clamp(1, 5).min(lines.len());
        let mut best = (0, 0, 0, 0, 0, 0);
        let mut anchor = 0;
        for (start, region) in signals.windows(width).enumerate() {
            let center = &region[width / 2];
            let mut words = 0u64;
            let mut body = 0u64;
            let mut aliases = 0u64;
            for line in region {
                words |= line.words;
                if line.body {
                    body |= line.words | line.aliases;
                }
                aliases |= line.aliases;
            }
            // Prefer the explanation followed by the action over the
            // same words at the very end of a preview. A lone match in
            // a comment is not corroboration.
            // At the end of a block the last full window may need a
            // little context before the first matching comment.
            let explanation = region.iter().position(|line| line.words != 0).filter(|&i| {
                region[i].comment
                    && body.count_ones() >= 2
                    && region[i + 1..].iter().any(|line| line.action)
            });
            // A body match is worth six for a literal, five for an alias.
            // An explanation can break a tie with one extra literal.
            let score = (
                2 * words.count_ones()
                    + 4 * body.count_ones()
                    + (aliases & !words).count_ones()
                    + 6 * u32::from(explanation.is_some()),
                explanation.map_or(0, |i| region[i].words.count_ones()),
                explanation.map_or(0, |i| width - i),
                (words & !repeated).count_ones(),
                center.words.count_ones(),
                center.aliases.count_ones(),
            );
            if score > best {
                best = score;
                anchor = start + width / 2;
            }
        }
        anchor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_pairs_explanation_with_final_action_instead_of_docstring() {
        let content = "def run():\n    \"\"\"Retries pending tasks after shutdown.\"\"\"\n    setup()\n    prepare()\n    poll()\n    wait()\n    # Retry each task\n    # before leaving\n    # the loop.\n    dispatch()";
        let result = SearchResult {
            block_id: 1,
            file: "worker.py".into(),
            block_type: "function".into(),
            name: "run".into(),
            line: 1,
            end_line: 10,
            content: Some(content.into()),
            score: 1.0,
        };
        let lines = content.lines().collect::<Vec<_>>();
        let focus = Focus::new("retry tasks after shutdown");
        assert_eq!(focus.preview_start(&lines, &result, 5), 5);
        assert_eq!(focus.preview_start(&lines, &result, 1), 6);
        let exact = Focus::new("pending tasks");
        assert_eq!(exact.preview_start(&lines, &result, 1), 1);
    }
}
