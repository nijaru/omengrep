//! Evidence selection over ranked search results.
//!
//! [`select`] turns full-block [`SearchResult`]s into bounded, citable
//! snippets for a token budget: each returned result keeps its rank
//! metadata but its `content`, `line`, and `end_line` describe only the
//! window around the best query match in that block. The first content
//! line is assumed to be `line`, as it is in the full search result.
//!
//! Selection is deterministic and input-order based:
//! - Prefer distinct files within each match tier. A positive budget
//!   clips even a single oversized first line around the query. Zero
//!   retains the best line for library callers.
//! - A candidate whose final window overlaps an already selected window
//!   in the same file is skipped; adjacent windows are allowed.
//! - Token cost is approximate, `chars.div_ceil(4)` (the same estimate
//!   `context` uses). Non-first candidates are re-windowed around their
//!   anchor to fit the remaining budget, down to one line; if one line
//!   still does not fit, the candidate is skipped.
//! - Results with no (or empty) content cannot be centred, so they pass
//!   through unchanged and cost nothing, subject only to overlap.

use std::collections::HashSet;

mod focus;
use crate::types::SearchResult;
pub(crate) use focus::Focus;

/// Inclusive first and last call offsets in the original block.
#[derive(Clone, Copy)]
pub(crate) struct CallSites {
    pub first: usize,
    pub last: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Anchor<'a> {
    Query(&'a Focus),
    Call(CallSites),
}

/// Maximum number of lines in one snippet window.
const MAX_SNIPPET_LINES: usize = 30;
/// Minimum lines in a window, when the block has that many and the
/// budget is non-zero.
const MIN_SNIPPET_LINES: usize = 3;
/// Per-snippet token cap floor: small budgets still get a readable window.
const MIN_WINDOW_TOKENS: usize = 24;
/// Per-snippet token cap ceiling: large budgets do not produce one huge
/// snippet at the expense of complementary hits.
const MAX_WINDOW_TOKENS: usize = 200;

/// Select evidence snippets from ranked results.
///
/// `results` is assumed already ranked (best first); the returned
/// snippets preserve that order. `token_budget` is approximate: the
/// first hit is preserved regardless, and every other snippet is
/// charged against the remaining budget as described above.
pub fn select(results: &[SearchResult], query: &str, token_budget: usize) -> Vec<SearchResult> {
    let focus = Focus::new(query);
    let candidates: Vec<_> = results
        .iter()
        .map(|hit| (hit, Anchor::Query(&focus)))
        .collect();
    select_limited(&candidates, token_budget, usize::MAX)
}

pub(crate) fn select_limited(
    results: &[(&SearchResult, Anchor<'_>)],
    token_budget: usize,
    limit: usize,
) -> Vec<SearchResult> {
    if results.is_empty() {
        return Vec::new();
    }

    // Give a new file a two-position advantage, not an unconditional
    // veto over nearby supporting evidence in the same file.
    let mut seen_files = HashSet::new();
    let mut priority: Vec<_> = results
        .iter()
        .enumerate()
        .map(|(idx, (hit, _))| {
            let repeated = !seen_files.insert(hit.file.as_str());
            (hit.tier, idx + if repeated { 2 } else { 0 }, idx)
        })
        .collect();
    priority.sort_unstable();

    let mut chosen: Vec<Option<SearchResult>> = vec![None; results.len()];
    let mut taken = Vec::new();
    let mut remaining = token_budget;

    for (_, _, idx) in priority {
        if taken.len() >= limit {
            break;
        }
        let (result, focus) = results[idx];
        let is_first = idx == 0;

        let content = result.content.as_deref().unwrap_or_default();
        if content.is_empty() {
            if !overlaps(&taken, result) {
                taken.push((result.file.as_str(), extent(result)));
                chosen[idx] = Some(result.clone());
            }
            continue;
        }
        if !is_first && remaining == 0 {
            continue;
        }
        let lines: Vec<_> = content.lines().collect();

        let locate = |width| match focus {
            Anchor::Query(query) => {
                let line = query.anchor(&lines, result, width);
                (line, line)
            }
            Anchor::Call(sites) => {
                let first = content[..sites.first]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count();
                let span = content[sites.first..sites.last]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count();
                (first, first + span)
            }
        };
        let anchor = locate(if token_budget == 0 { 1 } else { 5 });
        let min_lines = if token_budget == 0 {
            1
        } else {
            MIN_SNIPPET_LINES
        };
        let mut trimmed = trim_result(
            result,
            &lines,
            window_range(&lines, anchor, char_budget_for(token_budget), min_lines),
        );
        let mut cost = estimate_tokens(trimmed.content.as_deref().unwrap_or_default());
        if cost > remaining {
            trimmed = trim_result(
                result,
                &lines,
                window_range(&lines, locate(1), remaining.saturating_mul(4), 1),
            );
            cost = estimate_tokens(trimmed.content.as_deref().unwrap_or_default());
            if cost > remaining && token_budget > 0 {
                if !is_first {
                    continue;
                }
                let line = trimmed.content.as_deref().unwrap();
                let cap = remaining.saturating_mul(4);
                let pos = match focus {
                    Anchor::Query(query) => query.first_match(line),
                    Anchor::Call(sites) => {
                        content[..sites.first].rsplit('\n').next().unwrap().len()
                    }
                };
                let skip = line[..pos]
                    .chars()
                    .count()
                    .saturating_sub(cap / 4)
                    .min(line.chars().count().saturating_sub(cap));
                let offset = line.char_indices().nth(skip).unwrap().0;
                trimmed.start_byte = trimmed.start_byte.map(|b| b + offset);
                trimmed.content = Some(line[offset..].chars().take(cap).collect());
                cost = remaining;
            }
        }
        if overlaps(&taken, &trimmed) {
            continue;
        }
        taken.push((result.file.as_str(), extent(&trimmed)));
        remaining = remaining.saturating_sub(cost);
        chosen[idx] = Some(trimmed);
    }

    chosen.into_iter().flatten().collect()
}

/// Approximate token count: ~4 chars per token (same as `context`).
fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Grow a window from `anchor`, alternating one line below and one above,
/// until `char_budget` is exceeded (and `min_lines` reached), the block
/// ends, or [`MAX_SNIPPET_LINES`] is reached. Returns inclusive
/// content-line indices.
fn window_range(
    lines: &[&str],
    anchor: (usize, usize),
    char_budget: usize,
    min_lines: usize,
) -> (usize, usize) {
    let mut start = anchor.0.min(lines.len() - 1);
    let mut end = start;
    let mut chars = lines[start].chars().count();
    let separator =
        |i: usize| lines[i + 1].as_ptr() as usize - lines[i].as_ptr() as usize - lines[i].len();
    // Include the intervening logic when the calls fit together. Otherwise
    // keep the first site visible, even for a one-line budget.
    let last = anchor.1.min(lines.len() - 1);
    if last > start && last - start < MAX_SNIPPET_LINES {
        let span = chars
            + (start..last)
                .map(|i| separator(i) + lines[i + 1].chars().count())
                .sum::<usize>();
        if span <= char_budget {
            end = last;
            chars = span;
        }
    }
    loop {
        let count = end - start + 1;
        if count >= MAX_SNIPPET_LINES || (start == 0 && end + 1 == lines.len()) {
            break;
        }
        if count >= min_lines && chars >= char_budget {
            break;
        }
        let below = end + 1 < lines.len();
        let above = start > 0;
        if !below && !above {
            break;
        }
        let grow_down = below && (!above || (end - start).is_multiple_of(2));
        let next = if grow_down { end + 1 } else { start - 1 };
        // Count the original separator (LF or CRLF) in the source budget.
        let added = separator(if grow_down { end } else { next }) + lines[next].chars().count();
        if count >= min_lines && chars + added > char_budget {
            break;
        }
        chars += added;
        if grow_down {
            end += 1;
        } else {
            start -= 1;
        }
    }
    (start, end)
}

/// Char budget for a window from the total budget: one quarter of it,
/// clamped to a per-snippet range.
fn char_budget_for(token_budget: usize) -> usize {
    if token_budget == 0 {
        0
    } else {
        (token_budget / 4).clamp(MIN_WINDOW_TOKENS, MAX_WINDOW_TOKENS) * 4
    }
}

/// Restrict `result` to `lines[start..=end]`, adjusting `line`/`end_line`
/// by the same offsets. All other fields are preserved.
fn trim_result(result: &SearchResult, lines: &[&str], range: (usize, usize)) -> SearchResult {
    let mut trimmed = result.clone();
    let base = result.line.saturating_sub(1);
    trimmed.line = base + range.0 + 1;
    trimmed.end_line = base + range.1 + 1;
    let original = result.content.as_deref().unwrap();
    // Slices come from str::lines; retain original CRLF widths.
    let start = lines[range.0].as_ptr() as usize - original.as_ptr() as usize;
    let end = lines[range.1].as_ptr() as usize - original.as_ptr() as usize + lines[range.1].len();
    trimmed.start_byte = result.start_byte.map(|b| b + start);
    trimmed.content = Some(original[start..end].to_owned());
    trimmed
}

fn extent(hit: &SearchResult) -> std::ops::Range<usize> {
    if let Some(start) = hit.start_byte {
        start..start + hit.content.as_deref().unwrap_or_default().len()
    } else {
        hit.line..hit.end_line + 1
    }
}

fn overlaps(taken: &[(&str, std::ops::Range<usize>)], candidate: &SearchResult) -> bool {
    let span = extent(candidate);
    taken.iter().any(|(file, prior)| {
        *file == candidate.file && span.start < prior.end && prior.start < span.end
    })
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use super::*;

    fn hit(file: &str, line: usize, end_line: usize, content: &str, score: f32) -> SearchResult {
        SearchResult {
            file: file.to_string(),
            block_type: "function".to_string(),
            name: "hit".to_string(),
            line,
            end_line,
            content: Some(content.to_string()),
            score,
            tier: Default::default(),
            start_byte: None,
        }
    }

    /// Padded filler lines (~40 chars each) so char budgets bind.
    fn padded_line(i: usize) -> String {
        format!("fn filler_{i:02}() {{ filler_value_{i:02} padding }}")
    }

    fn padded_block(match_line: Option<usize>, marker: &str) -> String {
        (1..=30)
            .map(|i| {
                if Some(i) == match_line {
                    marker.to_string()
                } else {
                    padded_line(i)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn projection(results: &[SearchResult]) -> Vec<(&str, usize, usize, Option<&str>, f32)> {
        results
            .iter()
            .map(|r| {
                (
                    r.file.as_str(),
                    r.line,
                    r.end_line,
                    r.content.as_deref(),
                    r.score,
                )
            })
            .collect()
    }

    #[test]
    fn empty_input_returns_empty() {
        assert!(select(&[], "needle", 100).is_empty());
    }

    #[test]
    fn preview_pairs_explanation_with_final_action_instead_of_docstring() {
        let content = "def run():\n    \"\"\"Retries pending tasks after shutdown.\"\"\"\n    setup()\n    prepare()\n    poll()\n    wait()\n    # Retry each task\n    # before leaving\n    # the loop.\n    dispatch()";
        let result = hit("worker.py", 1, 10, content, 1.0);
        let focus = Focus::new("retry tasks after shutdown");
        assert_eq!(focus.preview_start(content, &result, 5), 5);
        assert_eq!(focus.preview_start(content, &result, 1), 6);
        let exact = Focus::new("pending tasks");
        assert_eq!(exact.preview_start(content, &result, 1), 1);
    }

    #[test]
    fn tiny_budget_clips_one_matching_line_with_original_byte_position() {
        let content = format!(
            "fn run() {{\r\n{}needle{}\r\n}}",
            "λ".repeat(90),
            "x".repeat(90)
        );
        let mut result = hit("lib.rs", 21, 23, &content, 1.0);
        result.start_byte = Some(70);
        let out = select(&[result], "needle", 4);
        let excerpt = out[0].content.as_deref().unwrap();
        assert_eq!((out[0].line, out[0].end_line), (22, 22));
        assert_eq!(excerpt.chars().count(), 16);
        assert!(excerpt.contains("needle"));
        assert_eq!(out[0].start_byte, Some(70 + content.find(excerpt).unwrap()));
    }

    #[test]
    fn centers_window_on_query_match_with_accurate_lines() {
        let content = padded_block(Some(20), "fn needle_target() { needle }");
        let out = select(&[hit("a.rs", 1, 30, &content, 1.0)], "needle", 400);
        assert_eq!(out.len(), 1);
        assert!(out[0].line < 20 && out[0].end_line > 20);
        assert!(out[0].end_line - out[0].line + 1 < 30);
        let first = out[0].content.as_ref().unwrap().lines().next().unwrap();
        assert_eq!(first, padded_line(out[0].line));
        let last = out[0].content.as_ref().unwrap().lines().last().unwrap();
        assert_eq!(last, padded_line(out[0].end_line));
    }

    #[test]
    fn line_offset_from_block_start_is_preserved() {
        let content = (1..=10)
            .map(|i| {
                if i == 5 {
                    "fn needle() {}".to_string()
                } else {
                    padded_line(i)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let out = select(&[hit("a.rs", 101, 110, &content, 1.0)], "needle", 40);
        assert_eq!(
            projection(&out),
            [(
                "a.rs",
                104,
                106,
                Some(
                    "fn filler_04() { filler_value_04 padding }\nfn needle() {}\nfn filler_06() { filler_value_06 padding }"
                ),
                1.0
            )]
        );
    }

    #[test]
    fn no_query_match_starts_at_block_start() {
        let content = padded_block(None, "unused");
        let out = select(&[hit("a.rs", 11, 40, &content, 1.0)], "absent", 400);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 11);
        assert!(out[0].end_line < 40);
    }

    #[test]
    fn empty_query_starts_at_block_start() {
        let content = padded_block(None, "unused");
        let out = select(&[hit("a.rs", 7, 36, &content, 1.0)], "", 400);
        assert_eq!(out[0].line, 7);
    }

    #[test]
    fn zero_budget_preserves_first_hit_as_single_best_line() {
        let content = padded_block(Some(5), "needle line five");
        let out = select(&[hit("a.rs", 1, 30, &content, 1.0)], "needle", 0);
        assert_eq!(
            projection(&out),
            [("a.rs", 5, 5, Some("needle line five"), 1.0)]
        );
    }

    #[test]
    fn oversized_line_is_clipped_around_match_at_character_boundaries() {
        let content = format!("{}needle{}", "界".repeat(200), "🌱".repeat(100));
        let out = select(&[hit("a", 1, 1, &content, 1.0)], "needle", 6);
        let excerpt = out[0].content.as_deref().unwrap();
        assert!(excerpt.contains("needle"));
        assert_eq!(excerpt.chars().count(), 24);
    }

    #[test]
    fn first_hit_preserved_when_over_budget() {
        let first = padded_block(Some(10), "fn needle() {}");
        let second = "needle two".to_string();
        let out = select(
            &[
                hit("a.rs", 1, 30, &first, 2.0),
                hit("b.rs", 1, 1, &second, 1.0),
            ],
            "needle",
            4,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file, "a.rs");
    }

    #[test]
    fn non_first_results_respect_remaining_budget() {
        let results: Vec<SearchResult> = ["a.rs", "b.rs", "c.rs"]
            .iter()
            .map(|f| hit(f, 1, 1, "needle xy", 1.0))
            .collect();
        let out = select(&results, "needle", 6);
        // Each one-liner costs ceil(9 / 4) = 3 tokens.
        assert_eq!(
            out.iter().map(|r| r.file.as_str()).collect::<Vec<_>>(),
            ["a.rs", "b.rs"]
        );
    }

    #[test]
    fn complementary_files_preferred_over_second_hit_from_same_file() {
        let results = vec![
            hit("a.rs", 1, 1, "fn needle_one() {}", 3.0),
            hit("a.rs", 11, 11, "fn needle_two() {}", 2.0),
            hit("b.rs", 1, 1, "fn needle_three() {}", 1.0),
        ];
        // Each one-liner costs 5 tokens; budget fits exactly two.
        let out = select(&results, "needle", 10);
        assert_eq!(
            out.iter().map(|r| r.content.as_deref()).collect::<Vec<_>>(),
            [Some("fn needle_one() {}"), Some("fn needle_three() {}")]
        );
    }

    #[test]
    fn overlapping_windows_in_same_file_are_skipped_adjacent_kept() {
        let block = |lines: RangeInclusive<usize>, match_line: usize, marker: &str| {
            lines
                .map(|i| {
                    if i == match_line {
                        marker.to_string()
                    } else {
                        format!("filler {i}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let results = vec![
            hit("a.rs", 1, 20, &block(1..=20, 10, "needle first"), 3.0),
            hit("a.rs", 5, 25, &block(5..=25, 15, "needle second"), 2.0),
            hit("a.rs", 21, 40, &block(21..=40, 30, "needle third"), 1.0),
        ];
        let out = select(&results, "needle", 2000);
        assert_eq!(
            out.iter().map(|r| (r.line, r.end_line)).collect::<Vec<_>>(),
            [(1, 20), (21, 40)]
        );
    }

    #[test]
    fn duplicate_identical_results_are_dropped() {
        let results = vec![
            hit("a.rs", 1, 1, "needle", 2.0),
            hit("a.rs", 1, 1, "needle", 1.0),
        ];
        assert_eq!(select(&results, "needle", 100).len(), 1);
    }

    #[test]
    fn missing_content_passes_through_unchanged() {
        let mut bare = hit("a.rs", 3, 9, "needle", 2.0);
        bare.content = None;
        let out = select(&[bare, hit("b.rs", 1, 1, "needle", 1.0)], "needle", 100);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line, 3);
        assert_eq!(out[0].end_line, 9);
        assert!(out[0].content.is_none());
    }

    #[test]
    fn camel_case_query_centers_on_snake_case_definition() {
        let content = padded_block(Some(12), "fn get_user_profile() { profile }");
        let out = select(&[hit("a.rs", 1, 30, &content, 1.0)], "getUserProfile", 400);
        assert_eq!(out.len(), 1);
        assert!(out[0].line <= 12 && out[0].end_line >= 12);
        assert!(out[0].line > 1);
    }

    #[test]
    fn whole_block_preserves_metadata_when_it_fits() {
        let out = select(
            &[SearchResult {
                file: "a.rs".into(),
                block_type: "method".into(),
                name: "needle_method".into(),
                line: 42,
                end_line: 44,
                content: Some("needle\nsecond line\nthird line".into()),
                score: 0.75,
                tier: Default::default(),
                start_byte: None,
            }],
            "needle",
            2000,
        );
        assert_eq!(
            projection(&out),
            [(
                "a.rs",
                42,
                44,
                Some("needle\nsecond line\nthird line"),
                0.75
            )]
        );
        assert_eq!(out[0].block_type, "method");
        assert_eq!(out[0].name, "needle_method");
    }

    #[test]
    fn selection_is_deterministic() {
        let results = vec![
            hit("a.rs", 1, 1, "fn needle_one() {}", 4.0),
            hit("a.rs", 11, 11, "fn needle_two() {}", 3.0),
            hit("b.rs", 1, 1, "fn needle_three() {}", 2.0),
            hit("c.rs", 1, 1, "fn needle_four() {}", 1.0),
        ];
        assert_eq!(
            projection(&select(&results, "needle", 10)),
            projection(&select(&results, "needle", 10))
        );
    }
}
