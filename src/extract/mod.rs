pub mod languages;
pub mod queries;
pub mod text;

use std::cmp::Reverse;
use std::path::Path;

use anyhow::Result;
use tree_sitter::{Language, Node, Parser, Query, StreamingIterator};

use crate::types::Block;

use languages::get_language;
use queries::get_query_source;
use text::TEXT_EXTENSIONS;

/// Extracts code blocks from source files using tree-sitter.
pub struct Extractor {
    /// Cached parsers per extension.
    parsers: std::collections::HashMap<String, (Parser, Language, Option<Query>)>,
}

impl Default for Extractor {
    fn default() -> Self {
        Self::new()
    }
}

impl Extractor {
    pub fn new() -> Self {
        Self {
            parsers: std::collections::HashMap::new(),
        }
    }

    /// Extract blocks from a file.
    pub fn extract(&mut self, file_path: &str, content: &str) -> Result<Vec<Block>> {
        let ext = Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_lowercase()))
            .unwrap_or_default();

        let rel_path = file_path;

        // Text/doc files: use chunk-based extraction
        if TEXT_EXTENSIONS.contains(&ext.as_str()) {
            return Ok(text::extract_text_blocks(file_path, content));
        }

        // Ensure parser is initialized for this extension
        if !self.parsers.contains_key(&ext)
            && let Some(language) = get_language(&ext)
        {
            let mut parser = Parser::new();
            parser.set_language(&language)?;
            let query = get_query_source(&ext).and_then(|qs| Query::new(&language, qs).ok());
            self.parsers.insert(ext.clone(), (parser, language, query));
        }

        let Some((parser, _, Some(query))) = self.parsers.get_mut(&ext) else {
            return Ok(text::fallback_passages(rel_path, content));
        };

        let content_bytes = content.as_bytes();
        let Some(tree) = parser.parse(content_bytes, None) else {
            return Ok(text::fallback_passages(rel_path, content));
        };

        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), content_bytes);

        let mut captures = Vec::new();
        while let Some(m) = matches.next() {
            for capture in m.captures {
                let node = capture.node;
                let kind = query.capture_names()[capture.index as usize];
                if !kind.starts_with('_')
                    && node.start_byte() < node.end_byte()
                    && !is_decorated_inner_definition(&node)
                {
                    let (span, symbol) =
                        arrow_binding(node).unwrap_or_else(|| (declaration_span(node), node));
                    captures.push((span, symbol, kind));
                }
            }
        }

        if captures.is_empty() {
            return Ok(text::fallback_passages(rel_path, content));
        }

        // Visit parents before children and deduplicate repeated query matches.
        captures.sort_by_key(|(span, ..)| (span.start_byte(), Reverse(span.end_byte())));
        captures.dedup_by_key(|(span, ..)| (span.start_byte(), span.end_byte()));

        let mut blocks = Vec::new();
        let (mut covered, mut covered_line) = (0, 0);
        for (i, &(declaration, node, capture_name)) in captures.iter().enumerate() {
            let (head, docs) = match ext.as_str() {
                ".rs" => rust_prefix(declaration),
                ".js" | ".jsx" | ".mjs" | ".ts" | ".tsx" => {
                    (declaration, attached_jsdoc(declaration, content))
                }
                _ => (declaration, None),
            };
            let start = head.start_byte();
            let start_line = head.start_position().row;
            for boundary in docs.into_iter().chain([head]) {
                if boundary.start_byte() > covered {
                    text::append_gap(
                        &mut blocks,
                        rel_path,
                        content,
                        covered..boundary.start_byte(),
                        covered_line,
                    );
                    covered = boundary.start_byte();
                    covered_line = boundary.start_position().row;
                }
            }

            let semantic_node = decorated_inner_definition(&node).unwrap_or(node);
            let kind = decorated_block_type(&semantic_node).unwrap_or(capture_name);
            let is_container = CONTAINER_TYPES.contains(&kind);

            // Keep the declaration searchable without repeating the members' bodies.
            // Only shorten when a real nested capture follows inside the body.
            let header = is_container
                .then(|| body_node(semantic_node))
                .flatten()
                .and_then(|body| {
                    if body.start_byte() <= start {
                        return None;
                    }
                    let brace = usize::from(content[body.byte_range()].starts_with('{'));
                    let header_end = body.start_byte() + brace;
                    let rest = &captures[i + 1..];
                    let first_in_body =
                        rest.partition_point(|(next, ..)| next.start_byte() < header_end);
                    rest.get(first_in_body)
                        .filter(|(next, ..)| next.end_byte() <= body.end_byte())
                        .map(|_| content[start..header_end].trim_end())
                });
            let (end, end_row) = if let Some(header) = header {
                (
                    start + header.len(),
                    start_line + header.bytes().filter(|&ch| ch == b'\n').count(),
                )
            } else {
                (declaration.end_byte(), declaration.end_position().row)
            };
            let node_text = &content[start..end];
            blocks.push(Block {
                start_byte: start,
                file: rel_path.to_string(),
                block_type: kind.to_string(),
                name: extract_name(&semantic_node, content_bytes),
                start_line,
                end_line: end_row - usize::from(node_text.ends_with('\n')),
                content: node_text.to_string(),
            });
            // A nested capture must not move the coverage frontier backwards.
            if end > covered {
                (covered, covered_line) = (end, end_row);
            }
        }
        text::append_gap(
            &mut blocks,
            rel_path,
            content,
            covered..content.len(),
            covered_line,
        );
        Ok(blocks)
    }
}

/// Give the declaration's JSDoc its own citation, apart from imports or
/// constants. A trailing comment on the previous statement isn't a prefix.
fn attached_jsdoc<'tree>(declaration: Node<'tree>, content: &str) -> Option<Node<'tree>> {
    let doc = declaration.prev_named_sibling()?;
    let line_start = doc.start_byte() - doc.start_position().column;
    (doc.kind() == "comment"
        && doc.end_position().row + 1 == declaration.start_position().row
        && content[doc.byte_range()].starts_with("/**")
        && content[line_start..doc.start_byte()].trim().is_empty()
        && content[doc.end_byte()..declaration.start_byte()]
            .trim()
            .is_empty())
    .then_some(doc)
}

/// Rust's outer attributes and doc comments are siblings of the item.
/// Keep attributes with the declaration, but give docs their own citation
/// instead of mixing them with an impl header, imports or constants.
fn rust_prefix(mut head: Node<'_>) -> (Node<'_>, Option<Node<'_>>) {
    while let Some(attr) = head
        .prev_named_sibling()
        .filter(|n| n.kind() == "attribute_item")
    {
        head = attr;
    }
    let mut docs = None;
    while let Some(prev) = docs.unwrap_or(head).prev_named_sibling() {
        if !matches!(prev.kind(), "line_comment" | "block_comment")
            || prev.child_by_field_name("outer").is_none()
        {
            break;
        }
        docs = Some(prev);
    }
    (head, docs)
}

/// An arrow has no name of its own. Use its direct binding, keeping the
/// declaration (and export) unless it would swallow sibling declarators.
fn arrow_binding(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if node.kind() != "arrow_function" {
        return None;
    }
    let binding = node.parent()?;
    if binding.child_by_field_name("value")? != node {
        return None;
    }
    let mut span = binding;
    match binding.kind() {
        "variable_declarator" => {
            let statement = binding.parent()?;
            if matches!(
                statement.kind(),
                "lexical_declaration" | "variable_declaration"
            ) && statement.named_child_count() == 1
            {
                span = declaration_span(statement);
            }
        }
        "field_definition" | "public_field_definition" | "pair" => {}
        _ => return None,
    }
    Some((span, binding))
}

/// Keep JS/TS wrappers with the definition they describe. A standalone
/// `register("label", () => { ... });` otherwise leaves the searchable
/// label in a different passage from the behavior it names.
fn declaration_span(node: Node<'_>) -> Node<'_> {
    let Some(parent) = node.parent() else {
        return node;
    };
    if parent.kind() == "export_statement" {
        return parent;
    }
    if node.kind() == "arrow_function"
        && parent.kind() == "arguments"
        && parent.named_child_count() == 2
        && parent
            .named_child(0)
            .is_some_and(|arg| arg.kind() == "string")
        && let Some(call) = parent.parent()
        && call.kind() == "call_expression"
        && let Some(statement) = call.parent()
        && statement.kind() == "expression_statement"
    {
        return statement;
    }
    node
}

const CONTAINER_TYPES: &[&str] = &[
    "class",
    "struct",
    "module",
    "impl",
    "trait",
    "enum",
    "interface",
    "block",
];

fn is_decorated_inner_definition(node: &tree_sitter::Node) -> bool {
    matches!(node.kind(), "function_definition" | "class_definition")
        && node
            .parent()
            .is_some_and(|parent| parent.kind() == "decorated_definition")
}

fn decorated_inner_definition<'a>(node: &tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    if node.kind() != "decorated_definition" {
        return None;
    }

    (0..node.child_count()).find_map(|i| {
        let child = node.child(i as u32)?;
        matches!(child.kind(), "function_definition" | "class_definition").then_some(child)
    })
}

fn decorated_block_type(node: &tree_sitter::Node) -> Option<&'static str> {
    match node.kind() {
        "function_definition" => Some("function"),
        "class_definition" => Some("class"),
        _ => None,
    }
}

/// Extract the name identifier from a tree-sitter node.
fn extract_name(node: &tree_sitter::Node, source: &[u8]) -> String {
    // Unbound callbacks don't define symbols named after their parameters.
    if node.kind() == "arrow_function" {
        return String::new();
    }
    // An object property's key belongs to the function, but a computed
    // key is an expression, not a declaration of the variable it reads.
    if node.kind() == "pair" {
        let Some(key) = node.child_by_field_name("key") else {
            return String::new();
        };
        let name = match key.kind() {
            "property_identifier" => Some(key),
            "string" if key.named_child_count() == 1 && !key.has_error() => {
                key.named_child(0).filter(|n| n.kind() == "string_fragment")
            }
            _ => None,
        };
        return name
            .and_then(|n| n.utf8_text(source).ok())
            .unwrap_or_default()
            .to_string();
    }
    let field = if node.kind() == "field_definition" {
        "property"
    } else {
        "name"
    };
    if let Some(name) = node.child_by_field_name(field)
        && !name.is_missing()
        && let Ok(text) = name.utf8_text(source)
    {
        return text.to_string();
    }

    let name_types = [
        "identifier",
        "name",
        "field_identifier",
        "type_identifier",
        "constant",
        "simple_identifier",
        "word",
    ];

    // Search direct children
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i as u32)
            && name_types.contains(&child.kind())
            && let Ok(text) = child.utf8_text(source)
        {
            return text.to_string();
        }
    }

    // Search one level deeper
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i as u32) {
            for j in 0..child.child_count() {
                if let Some(grandchild) = child.child(j as u32)
                    && name_types.contains(&grandchild.kind())
                    && let Ok(text) = grandchild.utf8_text(source)
                {
                    return text.to_string();
                }
            }
        }
    }

    String::new()
}

fn body_node(node: Node<'_>) -> Option<Node<'_>> {
    if let Some(body) = node.child_by_field_name("body") {
        return Some(body);
    }

    // Some grammars leave the body unlabelled.

    let body_types = [
        "block",
        "statement_block",
        "class_body",
        "declaration_list",
        "compound_statement",
        "field_declaration_list",
        "interface_body",
        "body_statement",
        "do_block",
        "enum_body_item",
        "struct_body_item",
        "body",
    ];
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| body_types.contains(&child.kind()))
}

#[cfg(test)]
mod tests {
    use crate::extract::Extractor;

    #[test]
    fn same_line_arrows_have_distinct_byte_range_keys() {
        let source = "const callbacks = [() => 1, () => 2];";
        let mut extractor = Extractor::new();
        for file in ["same.js", "same.ts"] {
            let blocks = extractor.extract(file, source).unwrap();
            let arrows: Vec<_> = blocks
                .iter()
                .filter(|b| b.block_type == "function")
                .collect();
            assert_eq!(arrows.len(), 2);
            for (arrow, expected) in arrows.into_iter().zip(["() => 1", "() => 2"]) {
                let start = source.find(expected).unwrap();
                assert_eq!(arrow.start_byte, start);
                assert!(arrow.name.is_empty());
                assert_eq!((arrow.start_line, arrow.end_line), (0, 0));
                assert_eq!(arrow.content, expected);
            }
        }
    }

    #[test]
    fn arrows_take_their_binding_not_the_parameter_or_a_sibling() {
        let source = "export const flatten = items => items.map(item => item.value);\nconst left = x => x, right = y => y;\nclass Box { resize = n => n * 2; }";
        let mut extractor = Extractor::new();
        for file in ["list.js", "list.ts", "list.tsx"] {
            let blocks = extractor.extract(file, source).unwrap();
            let functions: Vec<_> = blocks
                .iter()
                .filter(|b| b.block_type == "function")
                .map(|b| (b.name.as_str(), b.content.as_str()))
                .collect();
            assert_eq!(
                functions,
                [
                    ("flatten", source.lines().next().unwrap()),
                    ("", "item => item.value"),
                    ("left", "left = x => x"),
                    ("right", "right = y => y"),
                    ("resize", "resize = n => n * 2"),
                ],
                "{file}"
            );
        }
    }

    #[test]
    fn object_arrows_keep_their_own_keys_and_nested_callbacks() {
        let source = "const actions = {\n  sendMail: items => items.map(x => x.id),\n  'log-out': () => clear(),\n  [dynamic]: value => value,\n};";
        let mut extractor = Extractor::new();
        for file in ["actions.js", "actions.ts", "actions.tsx"] {
            let blocks = extractor.extract(file, source).unwrap();
            let functions: Vec<_> = blocks
                .iter()
                .filter(|b| b.block_type == "function")
                .map(|b| (b.name.as_str(), b.content.as_str(), b.start_line))
                .collect();
            assert_eq!(
                functions,
                [
                    ("sendMail", "sendMail: items => items.map(x => x.id)", 1),
                    ("", "x => x.id", 1),
                    ("log-out", "'log-out': () => clear()", 2),
                    ("", "[dynamic]: value => value", 3),
                ],
                "{file}"
            );
            assert!(
                !blocks
                    .iter()
                    .any(|b| b.block_type == "file" && b.content.contains("sendMail"))
            );
            for block in blocks {
                assert!(source[block.start_byte..].starts_with(&block.content));
            }
        }
    }

    #[test]
    fn labeled_callback_statements_keep_the_label_body_and_nested_arrow() {
        let first = "bus.on(\n  'shutdown', async () => {\n    jobs.map(() => cancel());\n  }\n);";
        let second = "check(\"empty\", () => verify());";
        let source = format!("{first} {second}");
        let mut extractor = Extractor::new();
        for file in ["events.js", "events.ts", "events.tsx"] {
            let blocks = extractor.extract(file, &source).unwrap();
            assert_eq!(blocks.len(), 3);
            assert_eq!(blocks[0].content, first);
            assert_eq!(blocks[0].start_byte, 0);
            assert!(blocks[0].name.is_empty());
            assert_eq!((blocks[0].start_line, blocks[0].end_line), (0, 4));
            assert_eq!(blocks[1].content, "() => cancel()");
            assert_eq!(blocks[2].content, second);
            assert_eq!(blocks[2].start_line, 4);
        }
    }

    #[test]
    fn multiple_callbacks_do_not_claim_the_same_statement() {
        let source = "register('ready', () => start(), () => stop());";
        let blocks = Extractor::new().extract("events.ts", source).unwrap();
        let callbacks: Vec<_> = blocks
            .iter()
            .filter(|b| b.block_type == "function")
            .map(|b| b.content.as_str())
            .collect();
        assert_eq!(callbacks, ["() => start()", "() => stop()"]);
    }

    #[test]
    fn export_prefixes_stay_with_their_declarations() {
        let source = "/** Show a fallback. */\nexport function show() {}\nexport default\nclass View { render() {} }";
        let mut extractor = Extractor::new();
        for file in ["view.js", "view.ts", "view.tsx"] {
            let blocks = extractor.extract(file, source).unwrap();
            assert_eq!(blocks.len(), 4);
            assert_eq!(blocks[0].content, "/** Show a fallback. */");
            assert_eq!(blocks[0].end_line, 0);
            assert_eq!(blocks[1].name, "show");
            assert_eq!(blocks[1].content, "export function show() {}");
            assert_eq!(blocks[2].name, "View");
            assert_eq!(blocks[2].content, "export default\nclass View {");
            assert_eq!((blocks[2].start_line, blocks[2].end_line), (2, 3));
            assert_eq!(blocks[3].name, "render");
        }
        let source = "export interface Settings { label: string }";
        let blocks = extractor.extract("settings.ts", source).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].name, "Settings");
        assert_eq!(blocks[0].content, source);
    }

    #[test]
    fn named_class_keeps_its_header_and_indexes_members_without_repeating_bodies() {
        let source = "class JobRunner {\n  limit = 10;\n  run() { return this.limit; }\n}\n";
        let mut extractor = Extractor::new();
        for file in ["jobs.js", "jobs.ts"] {
            let blocks = extractor.extract(file, source).unwrap();
            assert_eq!(blocks.len(), 3);
            assert_eq!(blocks[0].name, "JobRunner");
            assert_eq!(blocks[0].block_type, "class");
            assert_eq!(blocks[0].content, "class JobRunner {");
            assert_eq!((blocks[0].start_line, blocks[0].end_line), (0, 0));
            assert_eq!(blocks[1].content, "limit = 10;");
            assert_eq!((blocks[1].start_line, blocks[1].end_line), (1, 1));
            assert_eq!(blocks[2].name, "run");
            assert_eq!(blocks[2].content, "run() { return this.limit; }");
        }
    }

    #[test]
    fn jsdoc_must_be_a_standalone_prefix() {
        for prefix in [
            "const x = 1; /** trailing */\n",
            "const x = 1;\n/** detached */\n\n",
            "const x = 1;\n/* ordinary */\n",
        ] {
            let source = format!("{prefix}export function run() {{}}");
            let blocks = Extractor::new().extract("task.js", &source).unwrap();
            assert_eq!(blocks.len(), 2, "{prefix}");
            assert_eq!(blocks[0].content, prefix.trim_end());
        }
    }

    #[test]
    fn rust_docs_and_attributes_keep_separate_source_ranges() {
        let source = concat!(
            "//! Module docs.\r\nimpl View {\r\n    const LIMIT: usize = 8;\r\n",
            "    /// Grow until full.\r\n    /// Then scroll.\r\n",
            "    #[cfg(feature = \"ui\")]\r\n    #[inline]\r\n    fn grow() {}\r\n",
            "    /** Restore the view. */\r\n    fn restore() {}\r\n}",
        );
        let blocks = Extractor::new().extract("view.rs", source).unwrap();
        let spans: Vec<_> = blocks
            .iter()
            .map(|b| {
                assert_eq!(
                    &source[b.start_byte..b.start_byte + b.content.len()],
                    b.content
                );
                (b.name.as_str(), b.start_line, b.end_line)
            })
            .collect();
        assert_eq!(
            spans,
            [
                ("", 0, 2),
                ("", 3, 4),
                ("grow", 5, 7),
                ("", 8, 8),
                ("restore", 9, 9)
            ]
        );
        assert!(blocks[1].content.starts_with("/// Grow"));
        assert!(blocks[2].content.starts_with("#[cfg"));
    }

    #[test]
    fn rust_passages_cover_code_before_between_and_after_ast_blocks() {
        let source = "\n  pub const KEEPALIVE_DEFAULT: u32 = 120;\r\n\nfn default_value() {\n    fn nested() {}\n}\n\nconst FLAG: bool = true;\nfn other() {} const TAIL: u32 = 1;\n";
        let blocks = Extractor::new().extract("config.rs", source).unwrap();
        let passages: Vec<_> = blocks
            .iter()
            .filter(|block| block.block_type == "file")
            .map(|block| (block.start_line, block.end_line, block.content.as_str()))
            .collect();
        assert_eq!(
            passages,
            [
                (1, 1, "pub const KEEPALIVE_DEFAULT: u32 = 120;"),
                (7, 7, "const FLAG: bool = true;"),
                (8, 8, "const TAIL: u32 = 1;"),
            ]
        );
        assert!(blocks.iter().any(|block| block.name == "default_value"));
    }

    #[test]
    fn decorated_python_function_uses_inner_name() {
        let mut extractor = Extractor::new();
        let blocks = extractor
            .extract(
                "queue.py",
                r#"
from celery import Celery

app = Celery("myapp")

@task
def send_async_email(email_address: str, subject: str):
    print(subject)
"#,
            )
            .unwrap();

        let matching: Vec<_> = blocks
            .iter()
            .filter(|block| block.name == "send_async_email")
            .collect();

        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].start_line, 5);
        assert_eq!(matching[0].block_type, "function");
    }

    #[test]
    fn decorated_python_class_uses_inner_name_and_type() {
        let mut extractor = Extractor::new();
        let blocks = extractor
            .extract(
                "models.py",
                r#"
def dataclass(cls):
    return cls

@dataclass
class DecoratedThing:
    def method(self):
        pass
"#,
            )
            .unwrap();

        let matching: Vec<_> = blocks
            .iter()
            .filter(|block| block.name == "DecoratedThing")
            .collect();

        assert_eq!(matching.len(), 1);
        assert_eq!((matching[0].start_line, matching[0].end_line), (4, 5));
        assert_eq!(matching[0].block_type, "class");
        assert_eq!(matching[0].content, "@dataclass\nclass DecoratedThing:");
        assert!(blocks.iter().any(|block| block.name == "method"));
    }
}
