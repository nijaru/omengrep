//! Center the preview on the most distinct query terms.
use std::collections::HashMap;

use crate::tokenize::{extract_terms, query_terms};

pub(crate) struct Focus {
    phrase: String,
    words: HashMap<String, u64>,
}

impl Focus {
    pub fn new(query: &str) -> Self {
        let mut words = HashMap::new();
        for term in query_terms(query).into_iter().take(64) {
            let bit = 1 << words.len();
            words.entry(term).or_insert(bit);
        }
        Self {
            phrase: query.trim().to_lowercase(),
            words,
        }
    }

    pub fn preview_start(&self, lines: &[&str], limit: usize) -> usize {
        if lines.len() <= limit || limit == 0 || self.phrase.is_empty() {
            return 0;
        }
        let centered = |i: usize| i.saturating_sub(limit / 2).min(lines.len() - limit);
        let mut seen = 0;
        let mut repeated = 0;
        let mut masks = Vec::with_capacity(lines.len());
        for (i, line) in lines.iter().enumerate() {
            if line.to_lowercase().contains(&self.phrase) {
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
        // Count corroboration once per term, so a repeated label can't
        // outweigh several distinct matches. For otherwise equal centers,
        // prefer rare terms and leave room after the first matching line.
        let width = limit.min(5);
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

#[cfg(test)]
mod tests {
    use super::Focus;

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
        assert_eq!(focus.preview_start(&lines, 3), 6);
        // An exact phrase still wins over a denser neighborhood.
        let literal = Focus::new("some inputs");
        assert_eq!(literal.preview_start(&lines, 3), 0);
    }
}
