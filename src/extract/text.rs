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
        filename(file),
        "file",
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
        filename(file),
        kind,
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
    let mut append_section = |bytes, line, title: Option<&str>| {
        let (name, kind) = title.map_or((filename(file), "text"), |name| (name, "section"));
        append_passages(&mut blocks, file, source, bytes, line, name, kind);
    };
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
                None if marker == b'~' || !tail.contains('`') => fence = Some((marker, width)),
                Some((open, min_width))
                    if marker == open && width >= min_width && tail.trim().is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
        } else if fence.is_none()
            && let Some(heading) = markdown_heading(markup)
        {
            append_section(section_byte..start, section_line, title);
            (section_byte, section_line, title) = (start, line, Some(heading));
        }
    }
    append_section(section_byte..source.len(), section_line, title);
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
    name: &str,
    kind: &str,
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
        let (passage, rest) = remaining.split_at(end);
        let newlines = passage.bytes().filter(|&ch| ch == b'\n').count();
        if !passage.trim().is_empty() {
            blocks.push(Block {
                // Several passages can start on the same physical line.
                id: format!("{file}:byte:{offset}"),
                file: file.to_string(),
                block_type: kind.to_string(),
                name: name.to_string(),
                start_line: line,
                start_byte: offset,
                end_line: line + newlines - usize::from(passage.ends_with('\n')),
                content: passage.to_string(),
                skeleton: passage.to_string(),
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
        assert!(passages.windows(2).all(|pair| pair[0].id != pair[1].id));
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
