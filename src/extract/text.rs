//! Bounded text passages with coordinates in the original source.

use std::ops::Range;
use std::path::Path;

use crate::types::Block;

/// File extensions treated as text/documentation.
pub const TEXT_EXTENSIONS: &[&str] = &[".md", ".mdx", ".markdown", ".txt", ".rst", ".adoc"];

const MAX_PASSAGE_BYTES: usize = 1600;
const MAX_HEADING_BYTES: usize = 160;

pub fn extract_text_blocks(file: &str, source: &str) -> Vec<Block> {
    let ext = Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if matches!(ext.to_ascii_lowercase().as_str(), "md" | "mdx" | "markdown") {
        markdown_passages(file, source)
    } else {
        plain_passages(file, source, "text")
    }
}

pub(super) fn fallback_passages(file: &str, source: &str) -> Vec<Block> {
    plain_passages(file, source, "file")
}

pub(super) fn append_gap(
    blocks: &mut Vec<Block>,
    file: &str,
    source: &str,
    bytes: Range<usize>,
    line: usize,
) {
    let gap = &source[bytes.clone()];
    let trimmed = gap.trim_start();
    let leading = gap.len() - trimmed.len();
    let trimmed = trimmed.trim_end();
    // A leftover closing brace or separator isn't a useful search result on its own.
    if trimmed
        .trim_matches(|ch: char| ch.is_whitespace() || "{}()[];,".contains(ch))
        .is_empty()
    {
        return;
    }
    let start = bytes.start + leading;
    let line = line + gap[..leading].bytes().filter(|&ch| ch == b'\n').count();
    append_passages(
        blocks,
        file,
        source,
        start..start + trimmed.len(),
        line,
        (filename(file), "file"),
        &[],
    );
}

fn plain_passages(file: &str, source: &str, kind: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    append_passages(
        &mut blocks,
        file,
        source,
        0..source.len(),
        0,
        (filename(file), kind),
        &[],
    );
    blocks
}

fn filename(file: &str) -> &str {
    Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("text")
}

fn markdown_passages(file: &str, source: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut examples = Vec::new();
    let mut append_section = |bytes, line, title: Option<&str>, examples: &[Range<usize>]| {
        let label = title.map_or((filename(file), "text"), |name| (name, "section"));
        append_passages(&mut blocks, file, source, bytes, line, label, examples);
    };
    let mut paragraph = None;
    let mut after_blank = true;
    let (mut section_byte, mut section_line, mut title) = (0, 0, None);
    let mut fence = None;
    let mut offset = 0;
    for (line, raw) in source.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += raw.len();
        let markup = raw.trim_start_matches(' ');
        if raw.len() - markup.len() > 3 {
            continue;
        }
        if let Some((marker, width, tail)) = fence_marker(markup) {
            match fence {
                None if marker == b'~' || !tail.contains('`') => {
                    fence = Some((marker, width, start))
                }
                Some((open, min_width, opening))
                    if marker == open && width >= min_width && tail.trim().is_empty() =>
                {
                    // Keep a complete example with its lead-in when possible.
                    // Oversized fences still use ordinary bounded passages.
                    if offset - opening <= MAX_PASSAGE_BYTES {
                        let from = paragraph
                            .filter(|&p| offset - p <= MAX_PASSAGE_BYTES)
                            .unwrap_or(opening);
                        examples.push(from..offset);
                    }
                    paragraph = None;
                    after_blank = true;
                    fence = None;
                }
                _ => {}
            }
        } else if fence.is_none()
            && let Some(heading) = markdown_heading(markup)
        {
            append_section(section_byte..start, section_line, title, &examples);
            examples.clear();
            paragraph = None;
            after_blank = true;
            (section_byte, section_line, title) = (start, line, Some(heading));
        } else if fence.is_none() {
            if markup.trim().is_empty() {
                after_blank = true;
            } else if after_blank {
                paragraph = Some(start);
                after_blank = false;
            }
        }
    }
    append_section(section_byte..source.len(), section_line, title, &examples);
    blocks
}

fn fence_marker(line: &str) -> Option<(u8, usize, &str)> {
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = line.bytes().take_while(|&ch| ch == marker).count();
    (width >= 3).then(|| (marker, width, &line[width..]))
}

/// Keep the cell values in order without pooling repeated table markup.
/// Only the document encoder sees this projection, never FTS or previews.
pub(crate) fn append_section_text(text: &mut String, content: &str) {
    // A passage may include an example of a table rather than a table.
    if content
        .lines()
        .any(|line| fence_marker(line.trim_start()).is_some())
    {
        text.push_str(content);
        return;
    }
    for raw in content.split_inclusive('\n') {
        let line = raw.trim();
        if !line.starts_with('|') || !line.ends_with('|') || line.ends_with("\\|") || line == "|" {
            text.push_str(raw);
            continue;
        }
        if line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
            && line.contains("---")
        {
            continue;
        }
        let mut start = 1;
        let row_start = text.len();
        for (end, _) in line.match_indices('|').skip(1) {
            if line[..end].ends_with('\\') {
                continue;
            }
            let cell = line[start..end].trim().trim_matches('`');
            start = end + 1;
            if !cell.is_empty() {
                if text.len() != row_start {
                    text.push(' ');
                }
                text.push_str(cell);
            }
        }
        text.push('\n');
    }
}

fn markdown_heading(line: &str) -> Option<&str> {
    let level = line.bytes().take_while(|&ch| ch == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let title = line[level..].strip_prefix([' ', '\t'])?.trim();
    (!title.is_empty()).then(|| &title[..title.floor_char_boundary(MAX_HEADING_BYTES)])
}

fn append_passages(
    blocks: &mut Vec<Block>,
    file: &str,
    source: &str,
    bytes: Range<usize>,
    mut line: usize,
    (name, kind): (&str, &str),
    examples: &[Range<usize>],
) {
    let mut offset = bytes.start;
    let mut remaining = &source[bytes];
    while !remaining.is_empty() {
        let cap = remaining.floor_char_boundary(MAX_PASSAGE_BYTES);
        let window = &remaining[..cap];
        let end = if cap == remaining.len() {
            cap
        } else if let Some(newline) = window.rfind('\n') {
            newline + 1
        } else {
            // Minified config or a long line of prose: prefer a word boundary,
            // but never let an unbroken run defeat the size cap.
            window
                .rmatch_indices(char::is_whitespace)
                .next()
                .map_or(cap, |(i, separator)| i + separator.len())
        };
        // Ranges are ordered and disjoint. Back up only when the normal
        // cut would divide an example that fits in the next passage.
        let cut = offset + end;
        let next = examples.partition_point(|example| example.end <= cut);
        let end = match examples.get(next) {
            Some(example) if offset < example.start && example.start < cut => {
                example.start - offset
            }
            _ => end,
        };
        let (passage, rest) = remaining.split_at(end);
        let newlines = passage.bytes().filter(|&ch| ch == b'\n').count();
        if !passage.trim().is_empty() {
            blocks.push(Block {
                // Several passages can start on the same physical line.
                start_byte: offset,
                file: file.to_string(),
                block_type: kind.to_string(),
                name: name.to_string(),
                start_line: line,
                end_line: line + newlines - usize::from(passage.ends_with('\n')),
                content: passage.to_string(),
            });
        }
        remaining = rest;
        offset += end;
        line += newlines;
    }
}

#[cfg(test)]
mod tests {
    use crate::extract::text::{MAX_PASSAGE_BYTES, extract_text_blocks, fallback_passages};

    #[test]
    fn unbroken_unicode_line_keeps_all_bytes_and_uses_distinct_ids() {
        let source = format!("\n{}\n", "→".repeat(MAX_PASSAGE_BYTES));
        let passages = fallback_passages("data", &source);
        assert!(passages.len() > 1);
        assert!(
            passages
                .windows(2)
                .all(|pair| pair[0].start_byte < pair[1].start_byte)
        );
        assert!(passages.iter().all(|passage| {
            passage.content.len() <= MAX_PASSAGE_BYTES
                && passage.end_line == 1
                && passage.start_line == 1
        }));
        assert_eq!(
            passages
                .iter()
                .map(|block| block.content.as_str())
                .collect::<String>(),
            &source[1..]
        );
    }

    #[test]
    fn table_embeddings_preserve_escaped_pipes_and_leave_examples_alone() {
        use crate::types::block_text;

        let row = "| `color` | `red\\|blue` | - |\r\n";
        let source =
            format!("# Options\r\n| Name | Value | Default |\r\n|:---|---:|---|\r\n{row}{row}");
        assert_eq!(
            block_text("section", "Options", &source),
            "section Options\n# Options\r\nName Value Default\ncolor red\\|blue -\ncolor red\\|blue -\n"
        );
        let example = format!("```markdown\n{source}```\n");
        assert_eq!(
            block_text("section", "Example", &example),
            format!("section Example\n{example}")
        );
        assert_eq!(block_text("file", "data", row), format!("file data\n{row}"));
    }

    #[test]
    fn markdown_moves_the_lead_in_and_complete_example_to_the_next_passage() {
        let prefix = format!(
            "# Guide\r\n\r\n{}\r\n\r\n",
            "x".repeat(MAX_PASSAGE_BYTES - 65)
        );
        let example =
            "Cancel nested work:\r\n\r\n````md\r\n```\r\n# Not a heading\r\n```\r\n````\r\n";
        let source = format!("{prefix}{example}## Next\r\n");
        let blocks = extract_text_blocks("guide.md", &source);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].content, prefix);
        assert_eq!(blocks[1].content, example);
        assert_eq!(blocks[1].name, "Guide");
        assert_eq!(blocks[1].start_byte, prefix.len());
        assert_eq!((blocks[1].start_line, blocks[1].end_line), (4, 10));
        assert_eq!(blocks[2].start_line, 11);
    }

    #[test]
    fn markdown_keeps_fitting_fences_even_with_oversized_prose_or_code() {
        let long = "界".repeat(MAX_PASSAGE_BYTES);
        let small = "~~~sh\necho hello\n~~~\n";
        let source = format!("{long}\n{small}~~~\n{long}\n~~~\n{small}");
        let blocks = extract_text_blocks("guide.mdx", &source);
        assert!(blocks.iter().all(|b| b.content.len() <= MAX_PASSAGE_BYTES));
        assert_eq!(
            blocks.iter().filter(|b| b.content.contains(small)).count(),
            2
        );
        assert_eq!(
            blocks
                .iter()
                .map(|b| b.content.as_str())
                .collect::<String>(),
            source
        );
    }

    #[test]
    fn markdown_keeps_headings_and_fences_as_source_not_synthetic_text() {
        let source = "# Use\r\n\r\n````sh\r\n# A comment\r\n```\r\n# Still fenced\r\n````\r\n\r\n## Install\r\napt install og\r\n## End\r\n";
        let blocks = extract_text_blocks("guide.MD", source);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].name, "Use");
        assert_eq!((blocks[0].start_line, blocks[0].end_line), (0, 7));
        assert_eq!(blocks[1].name, "Install");
        assert_eq!((blocks[1].start_line, blocks[1].end_line), (8, 9));
        assert_eq!(blocks[1].content, "## Install\r\napt install og\r\n");
        assert_eq!(blocks[2].content, "## End\r\n");
        assert_eq!(
            blocks
                .into_iter()
                .map(|block| block.content)
                .collect::<String>(),
            source
        );
    }
}
