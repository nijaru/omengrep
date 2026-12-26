//! Local syntax observations. No symbol resolution or cross-file state.

pub(super) fn collect(
    file_path: &str,
    content: &str,
    tree: &tree_sitter::Tree,
) -> Vec<crate::relations::Relation> {
    let mut collector = RelationCollector {
        file: file_path,
        source: content,
        relations: Vec::new(),
        seen: Default::default(),
    };
    collector.visit(tree.root_node());
    collector
        .relations
        .sort_by_key(|r| (r.start_byte, r.end_byte, r.kind.as_str()));
    collector.relations
}

const CALL_KINDS: &[&str] = &[
    "call",
    "call_expression",
    "invocation_expression",
    "method_invocation",
    "function_call",
    "macro_invocation",
];

const IDENTIFIER_KINDS: &[&str] = &[
    "identifier",
    "field_identifier",
    "property_identifier",
    "type_identifier",
    "constant",
    "simple_identifier",
    "name",
    "word",
];

/// Identifiers that name a scope/keyword, not a user symbol.
const SKIP_IDENTS: &[&str] = &["self", "this", "super", "crate"];

struct RelationCollector<'a> {
    file: &'a str,
    source: &'a str,
    relations: Vec<crate::relations::Relation>,
    seen: std::collections::HashSet<(usize, usize, &'static str)>,
}

impl RelationCollector<'_> {
    fn push(&mut self, node: &tree_sitter::Node<'_>, kind: crate::relations::RelationKind) {
        if !self
            .seen
            .insert((node.start_byte(), node.end_byte(), kind.as_str()))
        {
            return;
        }
        if let Some(relation) =
            crate::relations::Relation::from_node(self.file, node, self.source, kind)
        {
            self.relations.push(relation);
        }
    }

    fn push_text(&mut self, node: &tree_sitter::Node<'_>, text: &str) {
        // Used for Go import paths, whose name lives in a string literal.
        if !text.is_empty()
            && self
                .seen
                .insert((node.start_byte(), node.end_byte(), "import"))
        {
            let start = node.start_position();
            let end = node.end_position();
            self.relations.push(crate::relations::Relation {
                file: self.file.to_string(),
                name: text.to_string(),
                kind: crate::relations::RelationKind::Import,
                start_line: start.row,
                end_line: end.row,
                start_column: start.column,
                end_column: end.column,
                start_byte: node.start_byte(),
                end_byte: node.end_byte(),
            });
        }
    }

    fn visit(&mut self, node: tree_sitter::Node<'_>) {
        use crate::relations::RelationKind;
        let mut cursor = node.walk();
        loop {
            let current = cursor.node();
            if is_import_root(&current) {
                self.collect_import(&current);
            } else {
                if CALL_KINDS.contains(&current.kind())
                    && let Some(callee) = callee_leaf(current)
                {
                    self.push(&callee, RelationKind::Call);
                }
                if IDENTIFIER_KINDS.contains(&current.kind())
                    && !is_declaration_name(&cursor)
                    && !self
                        .seen
                        .contains(&(current.start_byte(), current.end_byte(), "call"))
                    && !SKIP_IDENTS
                        .contains(&current.utf8_text(self.source.as_bytes()).unwrap_or(""))
                {
                    self.push(&current, RelationKind::Reference);
                }
                if cursor.goto_first_child() {
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
    }

    fn collect_import(&mut self, node: &tree_sitter::Node<'_>) {
        if node.kind() == "use_declaration" {
            self.collect_rust_use(node);
        } else if node.kind() == "import_declaration" {
            self.collect_go_import(node);
        } else if node.kind() == "import_statement" || node.kind() == "import_from_statement" {
            self.collect_python_or_js_import(node);
        } else {
            self.collect_generic_import(node);
        }
    }

    fn collect_rust_use(&mut self, node: &tree_sitter::Node<'_>) {
        let Some(argument) = node.child_by_field_name("argument") else {
            return;
        };
        self.rust_use_node(&argument);
    }

    fn rust_use_node(&mut self, node: &tree_sitter::Node<'_>) {
        match node.kind() {
            "scoped_identifier" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.push(&name, crate::relations::RelationKind::Import);
                }
            }
            "scoped_use_list" => {
                if let Some(list) = node.child_by_field_name("list") {
                    self.rust_use_node(&list);
                }
            }
            "use_list" => {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    self.rust_use_node(&child);
                }
            }
            "use_as_clause" => {
                if let Some(path) = node.child_by_field_name("path") {
                    self.push(&path, crate::relations::RelationKind::Import);
                }
            }
            "identifier" => self.push(node, crate::relations::RelationKind::Import),
            _ => {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    self.rust_use_node(&child);
                }
            }
        }
    }

    fn collect_go_import(&mut self, node: &tree_sitter::Node<'_>) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "import_spec_list" {
                self.collect_go_import(&child);
            } else if child.kind() != "import_spec" {
                continue;
            } else {
                let mut inner = child.walk();
                for spec in child.children(&mut inner) {
                    match spec.kind() {
                        "identifier" => {
                            self.push(&spec, crate::relations::RelationKind::Import);
                        }
                        "interpreted_string_literal" | "raw_string_literal" => {
                            let text = spec.utf8_text(self.source.as_bytes()).unwrap_or("");
                            let unquoted = text.trim_matches(|c| c == '"' || c == '`');
                            self.push_text(&spec, unquoted);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn collect_python_or_js_import(&mut self, node: &tree_sitter::Node<'_>) {
        // JavaScript/TypeScript: the clause is an unlabelled child.
        let clause = {
            let mut cursor = node.walk();
            node.children(&mut cursor)
                .find(|c| c.kind() == "import_clause")
        };
        if let Some(clause) = clause {
            // JavaScript/TypeScript.
            let mut cursor = clause.walk();
            for child in clause.children(&mut cursor) {
                match child.kind() {
                    "identifier" => {
                        self.push(&child, crate::relations::RelationKind::Import);
                    }
                    "namespace_import" => {
                        let mut inner = child.walk();
                        for spec in child.children(&mut inner) {
                            if spec.kind() == "identifier" {
                                self.push(&spec, crate::relations::RelationKind::Import);
                            }
                        }
                    }
                    "named_imports" => {
                        let mut inner = child.walk();
                        for spec in child.children(&mut inner) {
                            if spec.kind() == "import_specifier"
                                && let Some(name) = spec.child_by_field_name("name")
                            {
                                self.push(&name, crate::relations::RelationKind::Import);
                            }
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        // Python: `name` fields hold dotted_name / aliased_import / star;
        // `module_name` (the `from` target) is not a binding.
        let mut cursor = node.walk();
        for (index, child) in node.children(&mut cursor).enumerate() {
            if node.field_name_for_child(index as u32) != Some("name") {
                continue;
            }
            match child.kind() {
                "dotted_name" => {
                    let mut inner = child.walk();
                    if let Some(first) = child
                        .children(&mut inner)
                        .find(|c| IDENTIFIER_KINDS.contains(&c.kind()))
                    {
                        self.push(&first, crate::relations::RelationKind::Import);
                    }
                }
                "aliased_import" => {
                    if let Some(name) = child.child_by_field_name("name") {
                        let mut inner = name.walk();
                        if let Some(first) = name
                            .children(&mut inner)
                            .find(|c| IDENTIFIER_KINDS.contains(&c.kind()))
                        {
                            self.push(&first, crate::relations::RelationKind::Import);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_generic_import(&mut self, node: &tree_sitter::Node<'_>) {
        // Best-effort for other grammars: record identifier leaves under
        // the declaration, skipping aliases and qualified-path prefixes.
        let mut cursor = node.walk();
        for (index, child) in node.children(&mut cursor).enumerate() {
            if matches!(
                child.kind(),
                "qualified_identifier" | "scoped_identifier" | "dotted_name" | "scoped"
            ) {
                if let Some(leaf) = callee_leaf(child) {
                    self.push(&leaf, crate::relations::RelationKind::Import);
                }
                continue;
            }
            if IDENTIFIER_KINDS.contains(&child.kind())
                && node.field_name_for_child(index as u32) != Some("alias")
                && !SKIP_IDENTS.contains(&child.utf8_text(self.source.as_bytes()).unwrap_or(""))
            {
                self.push(&child, crate::relations::RelationKind::Import);
                continue;
            }
            self.collect_generic_import(&child);
        }
    }
}

fn is_declaration_name(cursor: &tree_sitter::TreeCursor<'_>) -> bool {
    cursor.field_name() == Some("name")
        && cursor.node().parent().is_some_and(|parent| {
            let kind = parent.kind();
            kind.ends_with("_declaration")
                || kind.ends_with("_definition")
                || kind.ends_with("_item")
                || matches!(
                    kind,
                    "variable_declarator"
                        | "function_expression"
                        | "method"
                        | "class"
                        | "function"
                        | "parameter"
                        | "type_spec"
                        | "short_var_declaration"
                )
        })
}

fn is_import_root(node: &tree_sitter::Node<'_>) -> bool {
    // `import` alone is the keyword child; roots carry a suffix or are
    // Rust's `use_declaration`.
    (node.kind().contains("import") && node.kind() != "import") || node.kind() == "use_declaration"
}

fn callee_field<'a>(call: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    for field in ["function", "operand", "callee", "name", "macro"] {
        if let Some(node) = call.child_by_field_name(field) {
            return Some(node);
        }
    }
    call.named_child(0)
}

fn callee_leaf<'a>(call: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    callee_field(call).and_then(leaf_identifier)
}

fn leaf_identifier<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    if IDENTIFIER_KINDS.contains(&node.kind()) {
        return Some(node);
    }
    // Computed calls (handlers[index](), factory()()) have no named
    // callee. Visit their children normally, never guess from the last leaf.
    let field = match node.kind() {
        "scoped_identifier" | "qualified_name" | "member_access_expression" => "name",
        "field_expression" | "selector_expression" => "field",
        "member_expression" => "property",
        "attribute" => "attribute",
        "generic_function" => "function",
        "parenthesized_expression" if node.named_child_count() == 1 => {
            return leaf_identifier(node.named_child(0)?);
        }
        _ => return None,
    };
    leaf_identifier(node.child_by_field_name(field)?)
}
