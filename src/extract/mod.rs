pub mod languages;
mod occurrences;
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
        self.extract_inner(file_path, content, None)
    }

    pub(crate) fn extract_indexed(
        &mut self,
        file_path: &str,
        content: &str,
    ) -> Result<(Vec<Block>, Vec<crate::relations::Relation>)> {
        let mut relations = Vec::new();
        let blocks = self.extract_inner(file_path, content, Some(&mut relations))?;
        Ok((blocks, relations))
    }

    fn extract_inner(
        &mut self,
        file_path: &str,
        content: &str,
        relations: Option<&mut Vec<crate::relations::Relation>>,
    ) -> Result<Vec<Block>> {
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

        if let Some(out) = relations {
            *out = occurrences::collect(file_path, content, &tree);
        }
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
                    captures.push((node, kind));
                }
            }
        }

        if captures.is_empty() {
            return Ok(text::fallback_passages(rel_path, content));
        }

        // Visit parents before children and deduplicate repeated query matches.
        captures.sort_by_key(|(node, _)| (node.start_byte(), Reverse(node.end_byte())));
        captures.dedup_by_key(|(node, _)| (node.start_byte(), node.end_byte()));

        let mut blocks = Vec::new();
        let (mut covered, mut covered_line) = (0, 0);
        for (i, &(node, capture_name)) in captures.iter().enumerate() {
            let start = node.start_byte();
            let start_line = node.start_position().row;
            if start > covered {
                text::append_gap(&mut blocks, rel_path, content, covered..start, covered_line);
            }

            let semantic_node = decorated_inner_definition(&node).unwrap_or(node);
            let kind = decorated_block_type(&semantic_node).unwrap_or(capture_name);
            let is_container = CONTAINER_TYPES.contains(&kind);
            let body = body_node(semantic_node, is_container);
            let skeleton = body.map(|body| extract_skeleton(node, body, content));

            // Keep the declaration searchable without repeating the members' bodies.
            // Only shorten when a real nested capture follows inside the body.
            let header = body.and_then(|body| {
                if !is_container || body.start_byte() <= start {
                    return None;
                }
                let brace = usize::from(content[body.byte_range()].starts_with('{'));
                let header_end = body.start_byte() + brace;
                let rest = &captures[i + 1..];
                let first_in_body =
                    rest.partition_point(|(next, _)| next.start_byte() < header_end);
                rest.get(first_in_body)
                    .filter(|(next, _)| next.end_byte() <= body.end_byte())
                    .map(|_| content[start..header_end].trim_end())
            });
            let (end, end_row) = if let Some(header) = header {
                (
                    start + header.len(),
                    start_line + header.bytes().filter(|&ch| ch == b'\n').count(),
                )
            } else {
                (node.end_byte(), node.end_position().row)
            };
            let node_text = &content[start..end];
            blocks.push(Block {
                id: format!("{rel_path}:ast:{start}:{}", node.end_byte()),
                file: rel_path.to_string(),
                block_type: kind.to_string(),
                name: extract_name(&semantic_node, content_bytes),
                start_line,
                start_byte: start,
                end_line: end_row - usize::from(node_text.ends_with('\n')),
                content: node_text.to_string(),
                skeleton: skeleton.unwrap_or_else(|| node_text.to_string()),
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

    #[cfg(test)]
    fn extract_relations(
        &mut self,
        file: &str,
        content: &str,
    ) -> Result<Vec<crate::relations::Relation>> {
        Ok(self.extract_indexed(file, content)?.1)
    }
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
    if let Some(name) = node.child_by_field_name("name")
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

    "anonymous".to_string()
}

fn body_node(node: Node<'_>, is_container: bool) -> Option<Node<'_>> {
    if is_container && let Some(body) = node.child_by_field_name("body") {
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

/// Extract a skeleton representation of a block by omitting its body node.
fn extract_skeleton(node: Node<'_>, body: Node<'_>, source: &str) -> String {
    let body_text = &source[body.byte_range()];
    let placeholder = if body_text.starts_with('{') && body_text.ends_with('}') {
        "{ ... }"
    } else if body_text.starts_with(':') {
        ": ..."
    } else {
        "..."
    };
    format!(
        "{}{placeholder}{}",
        &source[node.start_byte()..body.start_byte()],
        &source[body.end_byte()..node.end_byte()],
    )
}

#[cfg(test)]
mod tests {
    use crate::extract::Extractor;
    use crate::relations::RelationKind;

    fn names(rels: &[crate::relations::Relation], kind: RelationKind) -> Vec<(&str, usize)> {
        rels.iter()
            .filter(|r| r.kind == kind)
            .map(|r| (r.name.as_str(), r.start_line))
            .collect()
    }

    #[test]
    fn same_line_arrows_have_distinct_byte_range_keys() {
        let source = "const one = () => 1; const two = () => 2;";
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
                let end = start + expected.len();
                assert_eq!(arrow.id, format!("{file}:ast:{start}:{end}"));
                assert_eq!(arrow.name, "anonymous");
                assert_eq!((arrow.start_line, arrow.end_line), (0, 0));
                assert_eq!(arrow.content, expected);
            }
        }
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
            assert_eq!(blocks[0].skeleton, "class JobRunner { ... }");
            assert_eq!((blocks[0].start_line, blocks[0].end_line), (0, 0));
            assert_eq!(blocks[1].content, "limit = 10;");
            assert_eq!((blocks[1].start_line, blocks[1].end_line), (1, 1));
            assert_eq!(blocks[2].name, "run");
            assert_eq!(blocks[2].content, "run() { return this.limit; }");
        }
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

    #[test]
    fn rust_relations_record_calls_imports_and_locations_without_resolving() {
        let source = "use std::collections::HashMap;\nuse crate::foo::{Bar, Baz as Qux};\n\nfn main() {\n    let x = parse_config();\n    helper::run();\n    self.method();\n}\n";
        let rels = Extractor::new()
            .extract_relations("main.rs", source)
            .unwrap();
        assert_eq!(
            names(&rels, RelationKind::Import),
            [("HashMap", 0), ("Bar", 1), ("Baz", 1)]
        );
        assert_eq!(
            names(&rels, RelationKind::Call),
            [("parse_config", 4), ("run", 5), ("method", 6)]
        );
        // The call name span covers exactly the leaf identifier.
        let call = rels.iter().find(|r| r.name == "parse_config").unwrap();
        assert_eq!(&source[call.start_byte..call.end_byte], "parse_config");
        assert_eq!(call.start_column, 12);
        // Definitions and the `self` receiver are not references.
        assert!(
            !rels
                .iter()
                .any(|r| r.kind == RelationKind::Reference && r.name == "main")
        );
        assert!(!rels.iter().any(|r| r.name == "self"));
    }

    #[test]
    fn python_and_javascript_relations_record_import_bindings_not_modules() {
        let py = Extractor::new().extract_relations(
            "app.py",
            "import os.path\nfrom foo import bar, baz as qux\n\ndef f():\n    parse_config()\n    obj.method()\n",
        ).unwrap();
        assert_eq!(
            names(&py, RelationKind::Import),
            [("os", 0), ("bar", 1), ("baz", 1)]
        );
        assert_eq!(
            names(&py, RelationKind::Call),
            [("parse_config", 4), ("method", 5)]
        );

        let js = Extractor::new().extract_relations(
            "app.js",
            "import {alpha, beta as b} from 'mod';\nimport def from 'defmod';\nfunction f() { parseConfig(); }\n",
        ).unwrap();
        assert_eq!(
            names(&js, RelationKind::Import),
            [("alpha", 0), ("beta", 0), ("def", 1)]
        );
        assert_eq!(names(&js, RelationKind::Call), [("parseConfig", 2)]);
    }

    #[test]
    fn go_relations_record_import_paths_and_selector_calls() {
        let rels = Extractor::new().extract_relations(
            "main.go",
            "package main\nimport (\"fmt\"; \"os\")\nfunc f() { parseConfig(); fmt.Println(1) }\n",
        ).unwrap();
        assert_eq!(names(&rels, RelationKind::Import), [("fmt", 1), ("os", 1)]);
        assert_eq!(
            names(&rels, RelationKind::Call),
            [("parseConfig", 2), ("Println", 2)]
        );
    }

    #[test]
    fn computed_calls_do_not_call_the_subscript() {
        for (file, source) in [
            ("a.py", "handlers[index](payload)"),
            ("a.js", "handlers[index](payload);"),
            ("a.rs", "fn main(){ handlers[index](payload); }"),
        ] {
            let rels = Extractor::new().extract_relations(file, source).unwrap();
            assert!(
                names(&rels, RelationKind::Call).is_empty(),
                "{file}: {rels:?}"
            );
            assert!(names(&rels, RelationKind::Reference).contains(&("index", 0)));
        }
    }

    #[test]
    fn qualified_values_are_references_but_declarations_are_not() {
        let rels = Extractor::new()
            .extract_relations(
                "a.rs",
                "fn refresh() {}\nfn run(){ let f=crate::refresh; crate::refresh(); }",
            )
            .unwrap();
        assert_eq!(
            names(&rels, RelationKind::Reference)
                .into_iter()
                .filter(|(name, _)| *name == "refresh")
                .collect::<Vec<_>>(),
            [("refresh", 1)]
        );
        assert_eq!(names(&rels, RelationKind::Call), [("refresh", 1)]);
    }

    #[test]
    fn text_and_unknown_files_yield_no_relations() {
        assert!(
            Extractor::new()
                .extract_relations("notes.md", "parse_config()\n")
                .unwrap()
                .is_empty()
        );
        assert!(
            Extractor::new()
                .extract_relations("data.xyz", "parse_config()\n")
                .unwrap()
                .is_empty()
        );
    }
}
