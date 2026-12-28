//! Center the preview on the most distinct query terms.
use std::collections::HashMap;

use crate::tokenize::{extract_terms, identifier_words, matches_identifier, query_terms};

pub(crate) struct Focus {
    phrase: Option<String>,
    identifier: Option<Vec<String>>,
    words: HashMap<String, u64>,
}

impl Focus {
    pub fn new(query: &str) -> Self {
        let mut focus = Self::from_terms(query_terms(query));
        focus.phrase = Some(query.trim().to_lowercase());
        focus.identifier = identifier_words(&query.split_whitespace().collect::<Vec<_>>());
        focus
    }

    pub fn from_terms(terms: Vec<String>) -> Self {
        let mut words = HashMap::new();
        for term in terms.into_iter().take(64) {
            let bit = 1 << words.len();
            words.entry(term).or_insert(bit);
        }
        Self {
            phrase: None,
            identifier: None,
            words,
        }
    }

    pub fn preview_start(&self, lines: &[&str], limit: usize, name: &str) -> usize {
        if lines.len() <= limit || limit == 0 || (self.phrase.is_none() && self.words.is_empty()) {
            return 0;
        }
        let centered = |i: usize| i.saturating_sub(limit / 2).min(lines.len() - limit);
        // A complete name match points at the declaration, not a denser
        // cluster of similarly named types in its parameters or body.
        if let Some(words) = &self.identifier
            && matches_identifier(name, words)
            && let Some(i) = lines.iter().position(|line| {
                line.split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| word == name)
            })
        {
            return centered(i);
        }
        let mut seen = 0;
        let mut repeated = 0;
        let mut masks = Vec::with_capacity(lines.len());
        for (i, line) in lines.iter().enumerate() {
            if let Some(phrase) = &self.phrase
                && line.to_lowercase().contains(phrase)
            {
                return centered(i);
            }
            let mask = extract_terms(line)
                .iter()
                .filter_map(|t| self.words.get(t))
                .fold(0u64, |mask, bit| mask | bit);
            repeated |= seen & mask;
            seen |= mask;
            masks.push(mask);
        }
        // For similarity, center on one expression with shared vocabulary.
        // Neighboring boilerplate can outvote it across a wider window.
        let width = if self.phrase.is_some() {
            limit.min(5)
        } else {
            1
        };
        // Count corroboration once per term, so a repeated label can't
        // outweigh several distinct matches. For otherwise equal centers,
        // prefer rare terms and leave room after the first matching line.
        let mut best = (0, 0, 0, 0, 0);
        let mut start = 0;
        for (i, window) in masks.windows(width).enumerate() {
            let mut matched = 0u64;
            let mut supported = 0u64;
            for &mask in window {
                supported |= matched & mask;
                matched |= mask;
            }
            let score = (
                matched.count_ones(),
                supported.count_ones(),
                window[width / 2].count_ones(),
                (matched & !repeated).count_ones(),
                window[0].count_ones(),
            );
            if score > best {
                best = score;
                start = centered(i + width / 2);
            }
        }
        start
    }
}

/// Prefer the window showing the most distinct filters, moving as little
/// as possible from the query preview. Match against the original block
/// (not individual lines) to preserve anchors, multiline matches and CRLF.
pub(super) fn filtered_start(
    content: &str,
    lines: usize,
    limit: usize,
    preferred: usize,
    regexes: &[regex::Regex],
) -> usize {
    if regexes.is_empty() || limit == 0 || lines <= limit {
        return preferred;
    }
    let newlines: Vec<_> = content.match_indices('\n').map(|(i, _)| i).collect();
    let line_of = |byte| newlines.partition_point(|&i| i < byte);
    let mut counts = vec![0usize; lines - limit + 1];
    for re in regexes {
        // Each occurrence contributes to every window containing it, but
        // overlapping ranges of starts count only once per pattern.
        let mut counted_until = 0;
        for m in re.find_iter(content).filter(|m| !m.is_empty()) {
            let start = (line_of(m.end() - 1) + 1)
                .saturating_sub(limit)
                .max(counted_until);
            let end = (line_of(m.start()) + 1).min(counts.len());
            if start < end {
                for count in &mut counts[start..end] {
                    *count += 1;
                }
                counted_until = end;
            }
        }
    }
    (0..counts.len())
        .max_by_key(|&i| (counts[i], std::cmp::Reverse(i.abs_diff(preferred))))
        .unwrap_or(preferred)
}

#[cfg(test)]
mod tests {
    use super::{Focus, filtered_start};
    use regex::Regex;

    #[test]
    fn filter_windows_count_each_pattern_once_and_preserve_query_ties() {
        let content = "a a a a\na\nx\nx\na\nb\nx";
        let filters = [Regex::new("a").unwrap(), Regex::new("b").unwrap()];
        assert_eq!(filtered_start(content, 7, 3, 0, &filters), 3);
        assert_eq!(filtered_start(content, 7, 3, 4, &filters), 4);
        assert_eq!(filtered_start(content, 7, 0, 0, &filters), 0);
    }

    #[test]
    fn only_complete_visible_matches_move_the_preview() {
        let content = "α\r\nβ\r\nγ\r\nδ";
        let filters = [Regex::new(r"γ\r\nδ$").unwrap()];
        assert_eq!(filtered_start(content, 4, 2, 0, &filters), 2);
        assert_eq!(filtered_start(content, 4, 1, 0, &filters), 0);
        for pattern in ["^δ", "$", "name_only"] {
            assert_eq!(
                filtered_start(content, 4, 1, 1, &[Regex::new(pattern).unwrap()]),
                1
            );
        }
    }

    #[test]
    fn longer_attribute_names_do_not_hide_the_declaration() {
        let lines = [
            "#[resize_image_hook]",
            "fn resize_image() {",
            "    run();",
            "}",
        ];
        let focus = Focus::new("image resize");
        assert_eq!(focus.preview_start(&lines, 1, "resize_image"), 1);
    }

    #[test]
    fn preview_keeps_the_check_and_its_consequence_together() {
        let lines = [
            "fn valid(input: &str) -> bool {",
            "    // Some inputs are empty.",
            "    if input.is_empty() {",
            "        return true;",
            "    }",
            "",
            "    // Reject expired tokens.",
            "    if token.is_expired() {",
            "        return false;",
            "    }",
            "}",
        ];
        let focus = Focus::new("why are some tokens invalid");
        assert_eq!(focus.preview_start(&lines, 3, "valid"), 6);
        // An exact phrase still wins over a denser neighborhood.
        let literal = Focus::new("some inputs");
        assert_eq!(literal.preview_start(&lines, 3, "valid"), 0);
    }
}
