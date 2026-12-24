use std::ops::Range;

use kdiff4_protocol::{EntityKind, Extractor};
use tree_sitter::Node;

use crate::parsed::{self, GrammarId, ParsedTree};

/// A block spans at least this many lines, from its header to its closing line; smaller ones are not aligned.
const MIN_BLOCK_LINES: usize = 3;

const C_TYPE_KINDS: &[&str] = &["class_specifier", "struct_specifier", "union_specifier", "enum_specifier"];
const C_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "for_range_loop", "while_statement", "do_statement", "switch_statement", "case_statement", "try_statement"];
const C_WRAPPERS: &[&str] = &["template_declaration", "declaration", "type_definition", "field_declaration"];

const RUST_TYPE_KINDS: &[&str] = &["struct_item", "enum_item", "union_item", "trait_item", "impl_item"];
const RUST_BLOCK_KINDS: &[&str] = &["if_expression", "for_expression", "while_expression", "loop_expression", "match_expression", "match_arm", "unsafe_block", "async_block", "try_block", "const_block"];

const PYTHON_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "while_statement", "with_statement", "try_statement", "match_statement", "case_clause"];

const JS_TYPE_KINDS: &[&str] = &["class_declaration", "abstract_class_declaration", "class", "interface_declaration", "enum_declaration"];
const JS_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "for_in_statement", "while_statement", "do_statement", "switch_statement", "switch_case", "switch_default", "try_statement", "with_statement"];

const GO_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "expression_switch_statement", "type_switch_statement", "select_statement", "expression_case", "type_case", "communication_case", "default_case"];

const JAVA_TYPE_KINDS: &[&str] = &["class_declaration", "interface_declaration", "enum_declaration", "record_declaration", "annotation_type_declaration"];
const JAVA_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "enhanced_for_statement", "while_statement", "do_statement", "switch_expression", "switch_block_statement_group", "switch_rule", "try_statement", "try_with_resources_statement", "synchronized_statement"];

const CSHARP_TYPE_KINDS: &[&str] = &["class_declaration", "struct_declaration", "interface_declaration", "record_declaration", "enum_declaration"];
const CSHARP_BLOCK_KINDS: &[&str] = &["if_statement", "for_statement", "foreach_statement", "while_statement", "do_statement", "switch_statement", "switch_section", "try_statement", "using_statement", "lock_statement", "fixed_statement", "checked_statement", "unsafe_statement"];


/// Language family for AST walking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    CFamily,
    Rust,
    Python,
    JavaScript,
    Go,
    Java,
    CSharp,
}


/// A function, method, type or block found in one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub kind: EntityKind,
    /// Qualified with the namespaces and types around it; a block is named by its header.
    pub name: String,
    /// The text before the body without comments, with whitespace only between two words.
    pub signature: String,
    /// From the comments right above it to the line of its closing brace.
    pub lines: Range<usize>,
    /// The line its signature ends on, where folding it leaves the text visible.
    pub header: usize,
    /// The trimmed lines of its body that hold a letter or a digit.
    pub body: Vec<String>,
    /// The members of a type and the blocks of a function or block: ordered by position, not overlapping and inside `lines`.
    pub children: Vec<Entity>,
}


/// Whether `extractor` can parse `language`, a name the language selector shows.
pub fn supports(extractor: Extractor, language: &str) -> bool {
    match extractor {
        Extractor::TreeSitter => parsed::supports(language),
    }
}


/// The entities of `kinds` in one document, ordered by position and not overlapping. `None` when `extractor` can't parse `language`.
pub fn extract(extractor: Extractor, language: &str, text: &str, lines: &[Range<usize>], kinds: &[EntityKind]) -> Option<Vec<Entity>> {
    match extractor {
        Extractor::TreeSitter => {
            let parsed = parsed::parse(language, text)?;
            Some(extract_from_tree(&parsed, text, lines, kinds, false))
        }
    }
}


/// Extracts the entities of `kinds` from a pre-parsed tree-sitter syntax tree. When `spans_only` is true, leading comments, normalized names/signatures and body lines are skipped while keeping `lines`, `header` and child structure identical.
pub fn extract_from_tree(parsed: &ParsedTree, text: &str, lines: &[Range<usize>], kinds: &[EntityKind], spans_only: bool) -> Vec<Entity> {
    let walker = Walker {
        lang: lang_for_grammar(parsed.grammar),
        text,
        lines,
        kinds,
        spans_only,
    };
    tidy(walker.visit_children(parsed.tree.root_node(), "", false))
}


fn lang_for_grammar(grammar: GrammarId) -> Lang {
    match grammar {
        GrammarId::C | GrammarId::Cpp => Lang::CFamily,
        GrammarId::Rust => Lang::Rust,
        GrammarId::Python => Lang::Python,
        GrammarId::JavaScript | GrammarId::TypeScript | GrammarId::Tsx => Lang::JavaScript,
        GrammarId::Go => Lang::Go,
        GrammarId::Java => Lang::Java,
        GrammarId::CSharp => Lang::CSharp,
    }
}


struct Walker<'a> {
    lang: Lang,
    text: &'a str,
    lines: &'a [Range<usize>],
    kinds: &'a [EntityKind],
    spans_only: bool,
}


impl Walker<'_> {
    fn visit_children(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        let mut current_scope = scope.to_string();
        let mut entities = Vec::new();
        for child in children {
            if self.lang == Lang::CSharp && child.kind() == "file_scoped_namespace_declaration" {
                if !self.spans_only {
                    let name = child
                        .child_by_field_name("name")
                        .map(|name| self.normalized(name.start_byte(), name.end_byte(), &[]))
                        .unwrap_or_default();
                    current_scope = qualify(scope, &name);
                }
                entities.extend(self.visit_children(child, &current_scope, false));
                continue;
            }
            entities.extend(self.visit(child, &current_scope, in_type));
        }
        entities
    }


    fn visit(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        if self.is_skipped_leaf(node.kind()) {
            return Vec::new();
        }
        match self.lang {
            Lang::CFamily => self.visit_c(node, scope, in_type),
            Lang::Rust => self.visit_rust(node, scope, in_type),
            Lang::Python => self.visit_python(node, scope, in_type),
            Lang::JavaScript => self.visit_js(node, scope, in_type),
            Lang::Go => self.visit_go(node, scope, in_type),
            Lang::Java => self.visit_java(node, scope, in_type),
            Lang::CSharp => self.visit_csharp(node, scope, in_type),
        }
    }


    fn visit_c(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "function_definition" => self.c_function(node, scope, in_type),
            kind if C_TYPE_KINDS.contains(&kind) => self.c_type_entity(node, scope),
            "namespace_definition" => {
                let next_scope = self.child_scope(node, scope);
                match node.child_by_field_name("body") {
                    Some(body) => self.visit_children(body, &next_scope, false),
                    None => Vec::new(),
                }
            }
            "compound_statement" => Vec::new(),
            _ => self.visit_children(node, scope, in_type),
        }
    }


    fn visit_rust(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "function_item" => self.named_function(node, scope, in_type),
            "macro_definition" => self.rust_macro(node, scope),
            kind if RUST_TYPE_KINDS.contains(&kind) => self.rust_type_entity(node, scope),
            "mod_item" => {
                let next_scope = self.child_scope(node, scope);
                match node.child_by_field_name("body") {
                    Some(body) => self.visit_children(body, &next_scope, false),
                    None => Vec::new(),
                }
            }
            "block" => Vec::new(),
            _ => self.visit_children(node, scope, in_type),
        }
    }


    fn visit_python(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "function_definition" => self.named_function(node, scope, in_type),
            "class_definition" => self.standard_type_entity(node, scope, true),
            _ => self.visit_children(node, scope, in_type),
        }
    }


    fn visit_js(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "function_declaration" | "generator_function_declaration" => self.named_function(node, scope, in_type),
            "method_definition" => self.named_function(node, scope, true),
            "field_definition" | "public_field_definition" if in_type => self.js_class_field_function(node, scope),
            "lexical_declaration" | "variable_declaration" => self.js_variable_function(node, scope, in_type),
            kind if JS_TYPE_KINDS.contains(&kind) => self.standard_type_entity(node, scope, !matches!(kind, "interface_declaration" | "enum_declaration")),
            "internal_module" | "module" => {
                let next_scope = self.child_scope(node, scope);
                match node.child_by_field_name("body") {
                    Some(body) => self.visit_children(body, &next_scope, false),
                    None => Vec::new(),
                }
            }
            "statement_block" => Vec::new(),
            _ => self.visit_children(node, scope, in_type),
        }
    }


    fn visit_go(&self, node: Node, scope: &str, _in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "function_declaration" => self.named_function(node, scope, false),
            "method_declaration" => self.go_method(node, scope),
            "type_spec" => self.go_type_entity(node, scope),
            "block" => Vec::new(),
            _ => self.visit_children(node, scope, false),
        }
    }


    fn visit_java(&self, node: Node, scope: &str, _in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" => self.named_function(node, scope, true),
            kind if JAVA_TYPE_KINDS.contains(&kind) => self.standard_type_entity(node, scope, kind != "annotation_type_declaration"),
            "block" | "constructor_body" => Vec::new(),
            _ => self.visit_children(node, scope, false),
        }
    }


    fn visit_csharp(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        match node.kind() {
            "method_declaration" | "constructor_declaration" | "destructor_declaration" => self.csharp_method(node, scope),
            "operator_declaration" | "conversion_operator_declaration" => self.csharp_operator(node, scope),
            "local_function_statement" => self.named_function(node, scope, in_type),
            kind if CSHARP_TYPE_KINDS.contains(&kind) => self.standard_type_entity(node, scope, kind != "enum_declaration"),
            "namespace_declaration" => {
                let next_scope = self.child_scope(node, scope);
                match node.child_by_field_name("body") {
                    Some(body) => self.visit_children(body, &next_scope, false),
                    None => Vec::new(),
                }
            }
            "block" => Vec::new(),
            _ => self.visit_children(node, scope, in_type),
        }
    }


    fn c_function(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let Some(name) = c_function_name(node) else {
            return Vec::new();
        };
        let (kind, qualified) = if self.spans_only && self.kinds.contains(&EntityKind::Function) && self.kinds.contains(&EntityKind::Method) {
            (if in_type { EntityKind::Method } else { EntityKind::Function }, None)
        } else {
            let name = self.normalized(name.start_byte(), name.end_byte(), &[]);
            let kind = if in_type || name.contains("::") { EntityKind::Method } else { EntityKind::Function };
            if !self.kinds.contains(&kind) {
                return Vec::new();
            }
            let qualified = (!self.spans_only).then(|| qualify(scope, &name));
            (kind, qualified)
        };
        let outer = self.outermost(node);
        let mut cursor = node.walk();
        let initializers = node.children(&mut cursor).find(|child| child.kind() == "field_initializer_list");
        let end = initializers.map_or(body.start_byte(), |initializers| initializers.start_byte());
        let children = self.blocks_in(body, qualified.as_deref().unwrap_or(""));
        vec![self.entity(kind, qualified, outer, end, body.start_byte(), children)]
    }


    fn named_function(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let Some(name) = node.child_by_field_name("name") else {
            return Vec::new();
        };
        let kind = if in_type { EntityKind::Method } else { EntityKind::Function };
        if !self.kinds.contains(&kind) {
            return Vec::new();
        }
        let outer = self.outermost(node);
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        let children = self.blocks_in(body, qualified.as_deref().unwrap_or(""));
        vec![self.entity(kind, qualified, outer, body.start_byte(), body.start_byte(), children)]
    }


    fn rust_macro(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Function) {
            return Vec::new();
        }
        let Some(name) = node.child_by_field_name("name") else {
            return Vec::new();
        };
        let mut cursor = node.walk();
        let body_start = node
            .children(&mut cursor)
            .find(|child| matches!(child.kind(), "{" | "(" | "["))
            .map(|open| open.start_byte())
            .unwrap_or_else(|| name.end_byte());
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        vec![self.entity(EntityKind::Function, qualified, node, body_start, body_start, Vec::new())]
    }


    fn rust_type_entity(&self, node: Node, scope: &str) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let (type_name, member_scope, has_members) = if node.kind() == "impl_item" {
            let Some(ty) = node.child_by_field_name("type") else {
                return Vec::new();
            };
            if self.spans_only {
                (None, String::new(), true)
            } else {
                let ty = self.normalized(ty.start_byte(), ty.end_byte(), &[]);
                let trait_name = node
                    .child_by_field_name("trait")
                    .map(|tr| self.normalized(tr.start_byte(), tr.end_byte(), &[]));
                match trait_name {
                    Some(tr) => (Some(qualify(scope, &format!("impl {tr} for {ty}"))), qualify(scope, &format!("{ty}::{tr}")), true),
                    None => (Some(qualify(scope, &format!("impl {ty}"))), qualify(scope, &ty), true),
                }
            }
        } else {
            let Some(name) = node.child_by_field_name("name") else {
                return Vec::new();
            };
            let has_members = node.kind() == "trait_item";
            if self.spans_only {
                (None, String::new(), has_members)
            } else {
                let name = self.normalized(name.start_byte(), name.end_byte(), &[]);
                let qualified = qualify(scope, &name);
                (Some(qualified.clone()), qualified, has_members)
            }
        };
        let members = if has_members { self.visit_children(body, &member_scope, true) } else { Vec::new() };
        if !self.kinds.contains(&EntityKind::Type) {
            return members;
        }
        vec![self.entity(EntityKind::Type, type_name, node, body.start_byte(), body.start_byte(), members)]
    }


    fn js_class_field_function(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Method) {
            return Vec::new();
        }
        let Some(name) = node.child_by_field_name("property").or_else(|| node.child_by_field_name("name")) else {
            return Vec::new();
        };
        let Some(value) = node.child_by_field_name("value") else {
            return Vec::new();
        };
        if !matches!(value.kind(), "arrow_function" | "function_expression" | "generator_function") {
            return Vec::new();
        }
        let Some(body) = value.child_by_field_name("body").filter(|body| body.kind() == "statement_block") else {
            return Vec::new();
        };
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        let children = self.blocks_in(body, qualified.as_deref().unwrap_or(""));
        vec![self.entity(EntityKind::Method, qualified, node, body.start_byte(), body.start_byte(), children)]
    }


    fn js_variable_function(&self, node: Node, scope: &str, in_type: bool) -> Vec<Entity> {
        let kind = if in_type { EntityKind::Method } else { EntityKind::Function };
        if !self.kinds.contains(&kind) {
            return Vec::new();
        }
        let mut cursor = node.walk();
        let declarators: Vec<Node> = node.named_children(&mut cursor).filter(|child| child.kind() == "variable_declarator").collect();
        if declarators.len() != 1 {
            return Vec::new();
        }
        let declarator = declarators[0];
        let Some(name) = declarator.child_by_field_name("name").filter(|name| name.kind() == "identifier") else {
            return Vec::new();
        };
        let Some(value) = declarator.child_by_field_name("value") else {
            return Vec::new();
        };
        if !matches!(value.kind(), "arrow_function" | "function_expression" | "generator_function") {
            return Vec::new();
        }
        let Some(body) = value.child_by_field_name("body").filter(|body| body.kind() == "statement_block") else {
            return Vec::new();
        };
        let outer = self.outermost(node);
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        let children = self.blocks_in(body, qualified.as_deref().unwrap_or(""));
        vec![self.entity(kind, qualified, outer, body.start_byte(), body.start_byte(), children)]
    }


    fn go_method(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Method) {
            return Vec::new();
        }
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let Some(name) = node.child_by_field_name("name") else {
            return Vec::new();
        };
        let qualified = if self.spans_only {
            None
        } else {
            let receiver = node
                .child_by_field_name("receiver")
                .and_then(|recv| self.go_receiver_type(recv))
                .unwrap_or_default();
            let name = self.normalized(name.start_byte(), name.end_byte(), &[]);
            Some(qualify(&qualify(scope, &receiver), &name))
        };
        let children = self.blocks_in(body, qualified.as_deref().unwrap_or(""));
        vec![self.entity(EntityKind::Method, qualified, node, body.start_byte(), body.start_byte(), children)]
    }


    fn go_receiver_type(&self, receiver: Node) -> Option<String> {
        let mut cursor = receiver.walk();
        let param = receiver.named_children(&mut cursor).find(|child| child.kind() == "parameter_declaration")?;
        let mut ty = param.child_by_field_name("type")?;
        loop {
            match ty.kind() {
                "pointer_type" => ty = ty.named_child(0)?,
                "generic_type" => ty = ty.child_by_field_name("type")?,
                _ => return Some(self.normalized(ty.start_byte(), ty.end_byte(), &[])),
            }
        }
    }


    fn go_type_entity(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Type) {
            return Vec::new();
        }
        let Some(name) = node.child_by_field_name("name") else {
            return Vec::new();
        };
        let Some(ty) = node.child_by_field_name("type") else {
            return Vec::new();
        };
        if !matches!(ty.kind(), "struct_type" | "interface_type") {
            return Vec::new();
        }
        let Some(body_start) = open_brace_byte(ty) else {
            return Vec::new();
        };
        let outer = self.outermost(node);
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        vec![self.entity(EntityKind::Type, qualified, outer, body_start, body_start, Vec::new())]
    }


    fn csharp_method(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Method) {
            return Vec::new();
        }
        let Some(name) = node.child_by_field_name("name") else {
            return Vec::new();
        };
        let body = node.child_by_field_name("body").or_else(|| child_of_kind(node, "arrow_expression_clause"));
        let Some(body) = body else {
            return Vec::new();
        };
        let qualified = self.qualified_opt(scope, name.start_byte(), name.end_byte());
        let children = if body.kind() == "block" { self.blocks_in(body, qualified.as_deref().unwrap_or("")) } else { Vec::new() };
        vec![self.entity(EntityKind::Method, qualified, node, body.start_byte(), body.start_byte(), children)]
    }


    fn csharp_operator(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Method) {
            return Vec::new();
        }
        let body = node.child_by_field_name("body").or_else(|| child_of_kind(node, "arrow_expression_clause"));
        let Some(body) = body else {
            return Vec::new();
        };
        let Some(token) = node.child_by_field_name("operator").or_else(|| node.child_by_field_name("type")) else {
            return Vec::new();
        };
        let qualified = if self.spans_only {
            None
        } else {
            let label = format!("operator {}", self.normalized(token.start_byte(), token.end_byte(), &[]));
            Some(qualify(scope, &label))
        };
        let children = if body.kind() == "block" { self.blocks_in(body, qualified.as_deref().unwrap_or("")) } else { Vec::new() };
        vec![self.entity(EntityKind::Method, qualified, node, body.start_byte(), body.start_byte(), children)]
    }


    /// The type itself when `types` is on, holding the entities of its members; otherwise the entities of its members. Enums count as a whole only.
    fn c_type_entity(&self, node: Node, scope: &str) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let outer = self.outermost(node);
        let name_node = node
            .child_by_field_name("name")
            .or_else(|| (outer.kind() == "type_definition").then(|| outer.child_by_field_name("declarator")).flatten());
        let has_name = name_node.is_some();
        let qualified = if self.spans_only {
            None
        } else {
            let name = name_node.map(|name| self.normalized(name.start_byte(), name.end_byte(), &[]));
            Some(qualify(scope, name.as_deref().unwrap_or("")))
        };
        let members = if node.kind() == "enum_specifier" { Vec::new() } else { self.visit_children(body, qualified.as_deref().unwrap_or(""), true) };
        if !has_name || !self.kinds.contains(&EntityKind::Type) {
            return members;
        }
        vec![self.entity(EntityKind::Type, qualified, outer, body.start_byte(), body.start_byte(), members)]
    }


    fn standard_type_entity(&self, node: Node, scope: &str, collect_members: bool) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let outer = self.outermost(node);
        let name_node = node.child_by_field_name("name");
        let has_name = name_node.is_some();
        let qualified = if self.spans_only {
            None
        } else {
            let name = name_node.map(|name| self.normalized(name.start_byte(), name.end_byte(), &[]));
            Some(qualify(scope, name.as_deref().unwrap_or("")))
        };
        let members = if collect_members { self.visit_children(body, qualified.as_deref().unwrap_or(""), true) } else { Vec::new() };
        if !has_name || !self.kinds.contains(&EntityKind::Type) {
            return members;
        }
        vec![self.entity(EntityKind::Type, qualified, outer, body.start_byte(), body.start_byte(), members)]
    }


    /// The blocks, nested functions and local types inside `node`, which is the body of a function, a block or a lambda. Nothing when blocks are off.
    fn blocks_in(&self, node: Node, scope: &str) -> Vec<Entity> {
        if !self.kinds.contains(&EntityKind::Block) {
            return Vec::new();
        }
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        children.into_iter().flat_map(|child| self.block_or_inside(child, scope)).collect()
    }


    fn block_or_inside(&self, node: Node, scope: &str) -> Vec<Entity> {
        if self.is_skipped_leaf(node.kind()) {
            return Vec::new();
        }
        if self.is_nested_function(node.kind()) {
            return self.nested_function(node, scope);
        }
        if self.is_lambda(node) {
            return self.lambda(node, scope);
        }
        if self.is_type_kind(node.kind()) {
            return match self.lang {
                Lang::CFamily => self.c_type_entity(node, scope),
                Lang::Rust => self.rust_type_entity(node, scope),
                Lang::Go => self.go_type_entity(node, scope),
                _ => self.standard_type_entity(node, scope, true),
            };
        }
        if self.is_block_kind(node.kind()) {
            return self.block(node, scope);
        }
        self.blocks_in(node, scope)
    }


    fn block(&self, node: Node, scope: &str) -> Vec<Entity> {
        let Some((header_end, body_start)) = self.block_header(node) else {
            return self.blocks_in(node, scope);
        };
        let children = match node.kind() {
            "if_statement" | "if_expression" => self.if_children(node, scope),
            _ => self.blocks_in(node, scope),
        };
        let Some(mut entity) = self.block_entity(node, header_end, body_start, children.clone()) else {
            return children;
        };
        if !self.spans_only && node.kind() == "do_statement" {
            let condition = node
                .child_by_field_name("condition")
                .map(|condition| self.normalized(condition.start_byte(), condition.end_byte(), &[]))
                .unwrap_or_default();
            entity.signature = format!("do while {condition}");
            entity.name = entity.signature.clone();
        }
        vec![entity]
    }


    /// The blocks in the branches of an `if` and of the `else if` / `elif` and `else` after it, which are not blocks of their own.
    fn if_children(&self, node: Node, scope: &str) -> Vec<Entity> {
        let mut children = Vec::new();
        if let Some(consequence) = node.child_by_field_name("consequence") {
            children.extend(self.block_or_inside(consequence, scope));
        }
        let mut cursor = node.walk();
        let alternatives: Vec<Node> = node.children_by_field_name("alternative", &mut cursor).collect();
        for alternative in alternatives {
            match alternative.kind() {
                "else_clause" => {
                    let mut branch_cursor = alternative.walk();
                    let branches: Vec<Node> = alternative.named_children(&mut branch_cursor).collect();
                    for branch in branches {
                        if matches!(branch.kind(), "if_statement" | "if_expression") {
                            children.extend(self.if_children(branch, scope));
                        } else {
                            children.extend(self.block_or_inside(branch, scope));
                        }
                    }
                }
                "elif_clause" => {
                    if let Some(consequence) = alternative.child_by_field_name("consequence") {
                        children.extend(self.block_or_inside(consequence, scope));
                    }
                }
                "if_statement" | "if_expression" => children.extend(self.if_children(alternative, scope)),
                _ => children.extend(self.block_or_inside(alternative, scope)),
            }
        }
        children
    }


    fn nested_function(&self, node: Node, scope: &str) -> Vec<Entity> {
        let Some(body) = node.child_by_field_name("body") else {
            return Vec::new();
        };
        let children = self.blocks_in(body, scope);
        match self.block_entity(node, body.start_byte(), body.start_byte(), children.clone()) {
            Some(entity) => vec![entity],
            None => children,
        }
    }


    /// A lambda is a block as the statement that holds it, when that statement starts its line and the lambda is not in the header of another block.
    fn lambda(&self, node: Node, scope: &str) -> Vec<Entity> {
        let body = node.child_by_field_name("body").or_else(|| child_of_kind(node, "block"));
        let Some(body) = body else {
            return Vec::new();
        };
        let inside = self.blocks_in(body, scope);
        let mut statement = node;
        loop {
            let Some(parent) = statement.parent() else {
                return inside;
            };
            if self.is_statement_of(parent, statement) {
                break;
            }
            if self.is_block_kind(parent.kind()) {
                return inside;
            }
            statement = parent;
        }
        if !self.starts_line(statement) {
            return inside;
        }
        match self.block_entity(statement, body.start_byte(), body.start_byte(), inside.clone()) {
            Some(entity) => vec![entity],
            None => inside,
        }
    }


    /// A block made of `node` with its wrapper, or `None` when it spans fewer than `MIN_BLOCK_LINES` lines.
    fn block_entity(&self, node: Node, header_end: usize, body_start: usize, children: Vec<Entity>) -> Option<Entity> {
        let entity = self.entity(EntityKind::Block, None, self.outermost(node), header_end, body_start, children);
        (entity.lines.len() >= MIN_BLOCK_LINES).then_some(entity)
    }


    /// An entity of `outer`, named `name` or, without one, by its signature, the text of `outer` up to `signature_end`.
    fn entity(&self, kind: EntityKind, name: Option<String>, outer: Node, signature_end: usize, body_start: usize, children: Vec<Entity>) -> Entity {
        let start = self.first_line(outer);
        let end = self.line_of(outer.end_byte().saturating_sub(1)) + 1;
        let header = self.header_line(outer.start_byte(), signature_end).clamp(start, end.saturating_sub(1));
        if self.spans_only {
            return Entity {
                kind,
                name: String::new(),
                signature: String::new(),
                lines: start..end,
                header,
                body: Vec::new(),
                children: tidy(children),
            };
        }
        let comments = self.comments_before(outer, signature_end);
        let signature = self.normalized(outer.start_byte(), signature_end, &comments);
        let body_start = self.line_of(body_start);
        let body = (body_start..end)
            .filter_map(|line| self.lines.get(line).and_then(|range| self.text.get(range.clone())))
            .map(str::trim)
            .filter(|line| line.chars().any(char::is_alphanumeric))
            .map(str::to_string)
            .collect();
        Entity {
            kind,
            name: name.unwrap_or_else(|| signature.clone()),
            signature,
            lines: start..end,
            header,
            body,
            children: tidy(children),
        }
    }


    fn child_scope(&self, node: Node, scope: &str) -> String {
        if self.spans_only {
            String::new()
        } else {
            let name = node.child_by_field_name("name").map(|name| self.normalized(name.start_byte(), name.end_byte(), &[])).unwrap_or_default();
            qualify(scope, &name)
        }
    }


    fn qualified_opt(&self, scope: &str, start: usize, end: usize) -> Option<String> {
        if self.spans_only {
            None
        } else {
            Some(qualify(scope, &self.normalized(start, end, &[])))
        }
    }


    /// The line `outer` starts on, moved up over the comments (and Rust outer attributes) right above it: each must start its line and end on the line before the next.
    fn first_line(&self, outer: Node) -> usize {
        let mut first = self.line_of(outer.start_byte());
        let mut current = outer;
        while let Some(previous) = current.prev_named_sibling() {
            if !self.is_leading_attachment(previous.kind()) || self.line_of(previous.end_byte().saturating_sub(1)) + 1 != first || !self.starts_line(previous) {
                break;
            }
            first = self.line_of(previous.start_byte());
            current = previous;
        }
        first
    }


    fn starts_line(&self, node: Node) -> bool {
        let line = self.line_of(node.start_byte());
        let start = self.lines.get(line).map_or(0, |range| range.start.clone());
        self.text.get(start..node.start_byte()).is_some_and(|before| before.trim().is_empty())
    }


    /// The line of the last character before `signature_end` that is not whitespace, but not above the line of `start`.
    fn header_line(&self, start: usize, signature_end: usize) -> usize {
        let before = self.text.get(start..signature_end).unwrap_or("");
        let last = before.trim_end().len();
        self.line_of(start + last.saturating_sub(1))
    }


    fn line_of(&self, byte: usize) -> usize {
        self.lines.partition_point(|range| range.start <= byte).saturating_sub(1)
    }


    /// The text of `start..end` without the byte ranges `skipped`, with whitespace kept only as one space between two word characters.
    fn normalized(&self, start: usize, end: usize, skipped: &[Range<usize>]) -> String {
        let mut result = String::new();
        let mut gap = false;
        for (offset, character) in self.text.get(start..end).unwrap_or("").char_indices() {
            let position = start + offset;
            if character.is_whitespace() || skipped.iter().any(|range| range.contains(&position)) {
                gap = true;
                continue;
            }
            if gap && result.chars().last().is_some_and(is_word) && is_word(character) {
                result.push(' ');
            }
            gap = false;
            result.push(character);
        }
        result
    }


    fn is_comment_kind(&self, kind: &str) -> bool {
        match self.lang {
            Lang::Rust | Lang::Java => matches!(kind, "line_comment" | "block_comment"),
            Lang::JavaScript => matches!(kind, "comment" | "html_comment"),
            Lang::CFamily | Lang::Python | Lang::Go | Lang::CSharp => kind == "comment",
        }
    }


    fn is_leading_attachment(&self, kind: &str) -> bool {
        self.is_comment_kind(kind) || (self.lang == Lang::Rust && kind == "attribute_item")
    }


    fn is_skipped_leaf(&self, kind: &str) -> bool {
        self.is_comment_kind(kind)
            || matches!(
                kind,
                "string_literal" | "raw_string_literal" | "interpreted_string_literal" | "string" | "template_string" | "verbatim_string_literal" | "number_literal" | "char_literal"
            )
    }


    fn is_type_kind(&self, kind: &str) -> bool {
        match self.lang {
            Lang::CFamily => C_TYPE_KINDS.contains(&kind),
            Lang::Rust => RUST_TYPE_KINDS.contains(&kind),
            Lang::Python => kind == "class_definition",
            Lang::JavaScript => JS_TYPE_KINDS.contains(&kind),
            Lang::Go => kind == "type_spec",
            Lang::Java => JAVA_TYPE_KINDS.contains(&kind),
            Lang::CSharp => CSHARP_TYPE_KINDS.contains(&kind),
        }
    }


    fn is_block_kind(&self, kind: &str) -> bool {
        match self.lang {
            Lang::CFamily => C_BLOCK_KINDS.contains(&kind),
            Lang::Rust => RUST_BLOCK_KINDS.contains(&kind),
            Lang::Python => PYTHON_BLOCK_KINDS.contains(&kind),
            Lang::JavaScript => JS_BLOCK_KINDS.contains(&kind),
            Lang::Go => GO_BLOCK_KINDS.contains(&kind),
            Lang::Java => JAVA_BLOCK_KINDS.contains(&kind),
            Lang::CSharp => CSHARP_BLOCK_KINDS.contains(&kind),
        }
    }


    fn is_nested_function(&self, kind: &str) -> bool {
        match self.lang {
            Lang::CFamily | Lang::Python => kind == "function_definition",
            Lang::Rust => kind == "function_item",
            Lang::JavaScript => matches!(kind, "function_declaration" | "generator_function_declaration"),
            Lang::CSharp => kind == "local_function_statement",
            Lang::Go | Lang::Java => false,
        }
    }


    fn is_lambda(&self, node: Node) -> bool {
        match self.lang {
            Lang::CFamily => node.kind() == "lambda_expression",
            Lang::Rust => node.kind() == "closure_expression",
            Lang::Python => false,
            Lang::JavaScript => matches!(node.kind(), "arrow_function" | "function_expression" | "generator_function")
                && node.child_by_field_name("body").is_some_and(|body| body.kind() == "statement_block"),
            Lang::Go => node.kind() == "func_literal",
            Lang::Java => node.kind() == "lambda_expression" && node.child_by_field_name("body").is_some_and(|body| body.kind() == "block"),
            Lang::CSharp => {
                (node.kind() == "lambda_expression" && node.child_by_field_name("body").is_some_and(|body| body.kind() == "block"))
                    || (node.kind() == "anonymous_method_expression" && child_of_kind(node, "block").is_some())
            }
        }
    }


    fn outermost<'a>(&self, node: Node<'a>) -> Node<'a> {
        let mut outer = node;
        while let Some(parent) = outer.parent() {
            let wrap = match self.lang {
                Lang::CFamily => C_WRAPPERS.contains(&parent.kind()),
                Lang::Python => parent.kind() == "decorated_definition",
                Lang::JavaScript => parent.kind() == "export_statement",
                Lang::Go => {
                    parent.kind() == "type_declaration" && {
                        let mut cursor = parent.walk();
                        parent.named_children(&mut cursor).filter(|child| child.kind() == "type_spec").count() == 1
                    }
                }
                Lang::Rust | Lang::Java | Lang::CSharp => false,
            };
            if !wrap {
                break;
            }
            outer = parent;
        }
        outer
    }


    /// Where the header of a block ends and its body starts, in bytes.
    fn block_header(&self, node: Node) -> Option<(usize, usize)> {
        match node.kind() {
            "if_statement" | "if_expression" => node.child_by_field_name("consequence").map(|body| (body.start_byte(), body.start_byte())),
            "case_statement" | "switch_case" | "switch_default" | "expression_case" | "type_case" | "communication_case" | "default_case" | "switch_section" | "switch_block_statement_group" => {
                let colon = child_of_kind(node, ":")?;
                Some((colon.start_byte(), colon.end_byte()))
            }
            "case_clause" => {
                let body = node.child_by_field_name("consequence")?;
                Some((body.start_byte(), body.start_byte()))
            }
            "match_arm" => {
                let arrow = child_of_kind(node, "=>")?;
                let body = node.child_by_field_name("value").map_or(arrow.end_byte(), |value| value.start_byte());
                Some((arrow.start_byte(), body))
            }
            "switch_rule" => {
                let arrow = child_of_kind(node, "->")?;
                Some((arrow.start_byte(), arrow.end_byte()))
            }
            "expression_switch_statement" | "type_switch_statement" | "select_statement" => {
                let brace = open_brace_byte(node)?;
                Some((brace, brace))
            }
            "unsafe_block" | "async_block" | "try_block" | "const_block" | "lock_statement" | "fixed_statement" | "checked_statement" | "unsafe_statement" => {
                let block = node.child_by_field_name("body").or_else(|| child_of_kind(node, "block"))?;
                Some((block.start_byte(), block.start_byte()))
            }
            _ => node
                .child_by_field_name("body")
                .or_else(|| child_of_kind(node, "block"))
                .map(|body| (body.start_byte(), body.start_byte())),
        }
    }


    /// Whether `child` is a statement of `parent` rather than a part of its header.
    fn is_statement_of(&self, parent: Node, child: Node) -> bool {
        let is_field = |name: &str| parent.child_by_field_name(name).is_some_and(|field| field.id() == child.id());
        match parent.kind() {
            "compound_statement" | "else_clause" | "block" | "statement_block" | "statement_list" | "constructor_body" | "switch_section" | "switch_block_statement_group" | "program" | "source_file" => true,
            "case_statement" | "switch_case" | "switch_default" | "expression_case" | "type_case" | "communication_case" | "default_case" => !is_field("value"),
            "match_arm" => is_field("value"),
            _ => is_field("body") || is_field("consequence"),
        }
    }


    /// The byte ranges of the comments in `node` that start before `end`.
    fn comments_before(&self, node: Node, end: usize) -> Vec<Range<usize>> {
        let mut comments = Vec::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.start_byte() >= end {
                break;
            }
            if self.is_comment_kind(child.kind()) {
                comments.push(child.start_byte()..child.end_byte());
            } else if child.child_count() > 0 {
                comments.extend(self.comments_before(child, end));
            }
        }
        comments
    }
}


/// Orders `entities` by position and drops the empty ones and those that overlap the one before.
fn tidy(mut entities: Vec<Entity>) -> Vec<Entity> {
    entities.sort_by_key(|entity| (entity.lines.start.clone(), entity.lines.end.clone()));
    let mut kept: Vec<Entity> = Vec::with_capacity(entities.len());
    for entity in entities {
        if entity.lines.is_empty() || kept.last().is_some_and(|last| last.lines.end > entity.lines.start) {
            continue;
        }
        kept.push(entity);
    }
    kept
}


fn child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|child| child.kind() == kind)
}


fn open_brace_byte(node: Node) -> Option<usize> {
    if let Some(brace) = child_of_kind(node, "{") {
        return Some(brace.start_byte());
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(brace) = child_of_kind(child, "{") {
            return Some(brace.start_byte());
        }
    }
    None
}


fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}


fn qualify(scope: &str, name: &str) -> String {
    match (scope.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (false, true) => scope.to_string(),
        (false, false) => format!("{scope}::{name}"),
    }
}


/// The name in the function declarator of a C/C++ function definition, under any pointer or reference declarators.
fn c_function_name(node: Node) -> Option<Node> {
    let mut declarator = node.child_by_field_name("declarator")?;
    while declarator.kind() != "function_declarator" {
        declarator = declarator.child_by_field_name("declarator").or_else(|| declarator.named_child(0))?;
    }
    declarator.child_by_field_name("declarator")
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::split_lines;

    const ALL: &[EntityKind] = &[EntityKind::Function, EntityKind::Method, EntityKind::Type];
    const WITHOUT_TYPES: &[EntityKind] = &[EntityKind::Function, EntityKind::Method];
    const WITH_BLOCKS: &[EntityKind] = &[EntityKind::Function, EntityKind::Method, EntityKind::Block];
    const ALL_WITH_BLOCKS: &[EntityKind] = &[EntityKind::Function, EntityKind::Method, EntityKind::Type, EntityKind::Block];

    fn entities(language: &str, text: &str, kinds: &[EntityKind]) -> Vec<(EntityKind, String, Range<usize>)> {
        let lines = split_lines(text);
        extract(Extractor::TreeSitter, language, text, &lines, kinds)
            .expect("Test: the language is supported")
            .into_iter()
            .map(|entity| (entity.kind, entity.name, entity.lines))
            .collect()
    }

    /// The entities with their children, one per line: kind, name and lines, indented by depth.
    fn tree(language: &str, text: &str, kinds: &[EntityKind]) -> Vec<String> {
        fn render(entities: &[Entity], depth: usize, output: &mut Vec<String>) {
            for entity in entities {
                output.push(format!("{}{:?} {} {}..{}", "  ".repeat(depth), entity.kind, entity.name, entity.lines.start, entity.lines.end));
                render(&entity.children, depth + 1, output);
            }
        }
        let lines = split_lines(text);
        let mut output = Vec::new();
        render(&extract(Extractor::TreeSitter, language, text, &lines, kinds).expect("Test: the language is supported"), 0, &mut output);
        output
    }

    fn signatures(language: &str, text: &str) -> Vec<String> {
        let lines = split_lines(text);
        extract(Extractor::TreeSitter, language, text, &lines, ALL)
            .expect("Test: the language is supported")
            .into_iter()
            .map(|entity| entity.signature)
            .collect()
    }


    #[test]
    fn supported_and_unsupported_languages() {
        for language in ["C", "C++", "CUDA", "Rust", "Python", "JavaScript", "TypeScript", "Go", "Java", "C#"] {
            assert!(supports(Extractor::TreeSitter, language), "{language} should be supported");
        }
        assert!(!supports(Extractor::TreeSitter, "Plain text"));
        assert!(!supports(Extractor::TreeSitter, "YAML"));
        assert_eq!(extract(Extractor::TreeSitter, "YAML", "a: 1\n", &split_lines("a: 1\n"), ALL), None);
    }


    #[test]
    fn functions_take_namespaces_and_the_comments_right_above_them() {
        let text = "namespace config {\n\n// Trims.\n// Both ends.\nstd::string trim(const std::string &text)\n{\n    return text;\n}\n\n/// Not attached.\n\nint f() { return 0; }\n}\n";
        assert_eq!(
            entities("C++", text, ALL),
            vec![(EntityKind::Function, "config::trim".to_string(), 2..8), (EntityKind::Function, "config::f".to_string(), 11..12)]
        );
    }


    #[test]
    fn a_comment_after_code_on_its_line_stays_with_that_code() {
        let text = "int a() { return 1; } // a\nint b() { return 2; }\n";
        assert_eq!(entities("C++", text, ALL), vec![(EntityKind::Function, "a".to_string(), 0..1), (EntityKind::Function, "b".to_string(), 1..2)]);
    }


    #[test]
    fn templates_qualified_names_and_class_members_are_methods() {
        let text = "template<class T>\nT &Box<T>::get() const\n{\n    return value;\n}\nstruct S {\n    void m()\n    {\n    }\n    S() : x(1) {}\n    int x;\n};\n";
        assert_eq!(
            entities("C++", text, WITHOUT_TYPES),
            vec![
                (EntityKind::Method, "Box<T>::get".to_string(), 0..5),
                (EntityKind::Method, "S::m".to_string(), 6..9),
                (EntityKind::Method, "S::S".to_string(), 9..10)
            ]
        );
    }


    #[test]
    fn a_type_holds_its_members_when_types_are_on_and_leaves_them_at_its_level_otherwise() {
        let text = "struct S {
    int x;
    void m() {}
};
enum class E {
    A,
};
struct P {
    int y;
};
";
        assert_eq!(entities("C++", text, WITHOUT_TYPES), vec![(EntityKind::Method, "S::m".to_string(), 2..3)]);
        assert_eq!(
            entities("C++", text, ALL),
            vec![(EntityKind::Type, "S".to_string(), 0..4), (EntityKind::Type, "E".to_string(), 4..7), (EntityKind::Type, "P".to_string(), 7..10)]
        );
        assert_eq!(tree("C++", text, ALL), ["Type S 0..4", "  Method S::m 2..3", "Type E 4..7", "Type P 7..10"]);
        assert_eq!(tree("C++", text, &[EntityKind::Function, EntityKind::Type]), ["Type S 0..4", "Type E 4..7", "Type P 7..10"]);
    }


    #[test]
    fn kinds_that_are_off_are_not_extracted() {
        let text = "void f() {}\nstruct S { void m() {} };\nenum E { A };\n";
        assert_eq!(entities("C++", text, &[EntityKind::Function]), vec![(EntityKind::Function, "f".to_string(), 0..1)]);
    }


    #[test]
    fn c_typedefs_name_anonymous_structs_and_declarations_are_skipped() {
        let text = "typedef struct {\n    int a;\n} T;\nstatic int *g(void);\nstatic int *g(void)\n{\n    return 0;\n}\n";
        assert_eq!(entities("C", text, ALL), vec![(EntityKind::Type, "T".to_string(), 0..3), (EntityKind::Function, "g".to_string(), 4..8)]);
    }


    #[test]
    fn a_c_header_with_classes_falls_back_to_cpp() {
        let text = "class Widget {\npublic:\n    int size() const { return 1; }\n};\n";
        assert_eq!(entities("C", text, WITHOUT_TYPES), vec![(EntityKind::Method, "Widget::size".to_string(), 2..3)]);
    }


    #[test]
    fn signatures_drop_comments_initializers_and_formatting() {
        let text = "std::string  &  join(const std::vector<std::string>& parts, /* sep */ char c)\n{\n}\nS::S(int a) : x(a)\n{\n}\n";
        assert_eq!(signatures("C++", text), vec!["std::string&join(const std::vector<std::string>&parts,char c)".to_string(), "S::S(int a)".to_string()]);
    }


    #[test]
    fn bodies_keep_lines_with_words() {
        let text = "int f()\n{\n    int x = 1;\n\n    return x;\n}\n";
        let lines = split_lines(text);
        let entity = extract(Extractor::TreeSitter, "C++", text, &lines, ALL).expect("Test: the language is supported").remove(0);
        assert_eq!(entity.body, vec!["int x = 1;".to_string(), "return x;".to_string()]);
    }


    #[test]
    fn crlf_lines_map_to_the_right_lines() {
        let text = "int a()\r\n{\r\n}\r\n\r\nint b()\r\n{\r\n}\r\n";
        assert_eq!(entities("C++", text, ALL), vec![(EntityKind::Function, "a".to_string(), 0..3), (EntityKind::Function, "b".to_string(), 4..7)]);
    }


    const BODY: &str = "void f(int n)
{
    // Prepare.
    if (n > 0)
    {
        run();
    }
    else if (n < 0)
    {
        undo();
    }
    else
    {
        idle();
    }
    for (int i = 0; i < n; ++i)
    {
        step(i);
    }
    while (n--)
    {
        wait();
    }
    do
    {
        again();
    } while (n > 1);
    switch (n)
    {
        case 1:
            one();
            break;
        default:
            other();
            break;
    }
    try
    {
        risky();
    }
    catch (...)
    {
        recover();
    }
    auto done = [&](int x)
    {
        return x + n;
    };
    if (n) return;
}
";

    #[test]
    fn blocks_are_found_inside_functions() {
        assert_eq!(
            tree("C++", BODY, WITH_BLOCKS),
            [
                "Function f 0..50",
                "  Block if(n>0) 2..15",
                "  Block for(int i=0;i<n;++i) 15..19",
                "  Block while(n--) 19..23",
                "  Block do while (n>1) 23..27",
                "  Block switch(n) 27..36",
                "    Block case 1 29..32",
                "    Block default 32..35",
                "  Block try 36..44",
                "  Block auto done=[&](int x) 44..48"
            ]
        );
    }


    #[test]
    fn blocks_are_off_without_the_block_kind_and_small_ones_are_skipped() {
        assert_eq!(tree("C++", BODY, WITHOUT_TYPES), ["Function f 0..50"]);
        let small = "void f()
{
    if (a)
        b();
    for (;;) { c(); }
    while (d)
    {
        e();
    }
}
";
        assert_eq!(tree("C++", small, WITH_BLOCKS), ["Function f 0..10", "  Block while(d) 5..9"]);
    }


    #[test]
    fn an_if_chain_is_one_block_and_its_branches_hold_the_blocks_inside() {
        let text = "void f(int n)
{
    if (n > 0)
    {
        for (;;)
        {
            a();
        }
    }
    else
    {
        while (n)
        {
            b();
        }
    }
}
";
        assert_eq!(
            tree("C++", text, WITH_BLOCKS),
            ["Function f 0..17", "  Block if(n>0) 2..16", "    Block for(;;) 4..8", "    Block while(n) 11..15"]
        );
    }


    #[test]
    fn a_lambda_in_a_call_is_a_block_only_when_its_statement_starts_the_line() {
        let text = "void f()
{
    run(1,
        [](int x)
        {
            return x;
        });
    int y = call([&]
    {
        return 1;
    });
}
";
        assert_eq!(tree("C++", text, WITH_BLOCKS), ["Function f 0..12", "  Block run(1,[](int x) 2..7", "  Block int y=call([&] 7..11"]);
        let mid = "void g()
{
    int a = 1; auto h = []
    {
        return 2;
    };
}
";
        assert_eq!(tree("C++", mid, WITH_BLOCKS), ["Function g 0..7"]);
    }


    #[test]
    fn local_types_and_their_methods_are_inside_the_function() {
        let text = "void f()
{
    struct Local
    {
        int get()
        {
            return 1;
        }
    };
}
";
        assert_eq!(tree("C++", text, ALL_WITH_BLOCKS), ["Function f 0..10", "  Type f::Local 2..9", "    Method f::Local::get 4..8"]);
        assert_eq!(tree("C++", text, WITH_BLOCKS), ["Function f 0..10", "  Method f::Local::get 4..8"]);
    }


    #[test]
    fn rust_extracts_modules_types_impls_methods_attributes_and_blocks() {
        let text = "\
mod net {
    /// Holds state.
    #[derive(Debug)]
    struct Client {
        id: u32,
    }

    impl Client {
        #[inline]
        fn send(&self, n: i32) {
            if n > 0 {
                go(n);
            } else {
                stop();
            }
            match n {
                0 => {
                    zero();
                }
                _ => other(),
            }
        }
    }

    impl Display for Client {
        fn fmt(&self) {}
    }

    fn helper() {}
}
";
        assert_eq!(
            tree("Rust", text, ALL_WITH_BLOCKS),
            [
                "Type net::Client 1..6",
                "Type net::impl Client 7..23",
                "  Method net::Client::send 8..22",
                "    Block if n>0 10..15",
                "    Block match n 15..21",
                "      Block 0 16..19",
                "Type net::impl Display for Client 24..27",
                "  Method net::Client::Display::fmt 25..26",
                "Function net::helper 28..29"
            ]
        );
        assert_eq!(
            entities("Rust", text, WITHOUT_TYPES),
            vec![
                (EntityKind::Method, "net::Client::send".to_string(), 8..22),
                (EntityKind::Method, "net::Client::Display::fmt".to_string(), 25..26),
                (EntityKind::Function, "net::helper".to_string(), 28..29)
            ]
        );
    }


    #[test]
    fn python_extracts_decorated_classes_methods_functions_and_blocks() {
        let text = "\
# Top comment.
@dataclass
class Greeter:
    @staticmethod
    def greet(name: str) -> str:
        if name:
            a = 1
            return name
        elif name == '':
            return 'empty'
        else:
            return 'anon'

def helper():
    for i in range(3):
        step(i)
        done(i)
";
        assert_eq!(
            tree("Python", text, ALL_WITH_BLOCKS),
            [
                "Type Greeter 0..12",
                "  Method Greeter::greet 3..12",
                "    Block if name: 5..12",
                "Function helper 13..17",
                "  Block for i in range(3): 14..17"
            ]
        );
        assert_eq!(
            entities("Python", text, WITHOUT_TYPES),
            vec![(EntityKind::Method, "Greeter::greet".to_string(), 3..12), (EntityKind::Function, "helper".to_string(), 13..17)]
        );
    }


    #[test]
    fn javascript_and_typescript_extract_classes_methods_arrows_and_tsx_fallback() {
        let ts = "\
namespace api {
    export interface Item {
        id: string;
    }

    export class Store {
        get(id: string): Item | null {
            if (id) {
                return lookup(id);
            }
            return null;
        }
    }

    export const load = async (id: string) => {
        return fetch(id);
    };
}
";
        assert_eq!(
            tree("TypeScript", ts, ALL_WITH_BLOCKS),
            [
                "Type api::Item 1..4",
                "Type api::Store 5..13",
                "  Method api::Store::get 6..12",
                "    Block if(id) 7..10",
                "Function api::load 14..17"
            ]
        );
        let tsx = "\
export function Badge({ label }: { label: string }) {
    return <span>{label}</span>;
}
";
        assert_eq!(entities("TypeScript", tsx, WITHOUT_TYPES), vec![(EntityKind::Function, "Badge".to_string(), 0..3)]);
        let js = "\
function run(items) {
    for (const item of items) {
        handle(item);
    }
}
";
        assert_eq!(tree("JavaScript", js, WITH_BLOCKS), ["Function run 0..5", "  Block for(const item of items) 1..4"]);
    }


    #[test]
    fn go_extracts_structs_interfaces_methods_functions_and_switch_blocks() {
        let text = "\
package app

// Server handles traffic.
type Server struct {
    port int
}

func (s *Server) Handle(code int) {
    switch code {
    case 200:
        ok()
        return
    default:
        fail()
        return
    }
}

func main() {
    run()
}
";
        assert_eq!(
            tree("Go", text, ALL_WITH_BLOCKS),
            [
                "Type Server 2..6",
                "Method Server::Handle 7..17",
                "  Block switch code 8..16",
                "    Block case 200 9..12",
                "    Block default 12..15",
                "Function main 18..21"
            ]
        );
    }


    #[test]
    fn java_extracts_classes_records_constructors_methods_and_blocks() {
        let text = "\
class Service {
    Service(int id) {
        this.id = id;
    }

    // Runs work.
    void run(int n) {
        try {
            work(n);
        } catch (Exception e) {
            fail(e);
        }
    }
}
record Point(int x, int y) {
    int sum() {
        return x + y;
    }
}
";
        assert_eq!(
            tree("Java", text, ALL_WITH_BLOCKS),
            [
                "Type Service 0..14",
                "  Method Service::Service 1..4",
                "  Method Service::run 5..13",
                "    Block try 7..12",
                "Type Point 14..19",
                "  Method Point::sum 15..18"
            ]
        );
    }


    #[test]
    fn csharp_extracts_file_scoped_namespaces_types_methods_and_blocks() {
        let text = "\
namespace Demo.Core;

public class Worker
{
    public Worker()
    {
        Init();
    }

    // Processes items.
    public void Run(int[] items)
    {
        foreach (var item in items)
        {
            Handle(item);
        }
    }
}
";
        assert_eq!(
            tree("C#", text, ALL_WITH_BLOCKS),
            [
                "Type Demo.Core::Worker 2..18",
                "  Method Demo.Core::Worker::Worker 4..8",
                "  Method Demo.Core::Worker::Run 9..17",
                "    Block foreach(var item in items) 12..16"
            ]
        );
    }


    #[test]
    fn spans_only_matches_full_extraction_structure_and_ranges() {
        fn shape(entities: &[Entity]) -> Vec<(usize, Range<usize>, usize)> {
            let mut out = Vec::new();
            fn walk(entities: &[Entity], depth: usize, out: &mut Vec<(usize, Range<usize>, usize)>) {
                for entity in entities {
                    out.push((depth, entity.lines.clone(), entity.header.clone()));
                    walk(&entity.children, depth + 1, out);
                }
            }
            walk(entities, 0, &mut out);
            out
        }

        let samples = [
            (
                "Rust",
                "mod m {\n    /// Doc.\n    struct S {}\n    impl S {\n        fn f(&self) {\n            if true {\n                a();\n                b();\n            }\n        }\n    }\n}\n",
            ),
            (
                "C++",
                "namespace n {\nstruct S {\n    // comment\n    void m(int x) : a(x) {\n        do {\n            work();\n        } while (x > 0);\n    }\n};\nvoid S::ext() {\n    for (int i = 0; i < 3; ++i) {\n        step(i);\n    }\n}\n}\n",
            ),
            (
                "Python",
                "# doc\n@dec\nclass C:\n    def f(self, x):\n        if x:\n            a()\n            b()\n        return x\n",
            ),
            (
                "JavaScript",
                "class A {\n    run(items) {\n        for (const x of items) {\n            step(x);\n        }\n    }\n}\nconst helper = () => {\n    return 1;\n};\n",
            ),
            (
                "TypeScript",
                "export interface I { id: string; }\nexport function Badge({ label }: { label: string }) {\n    if (label) {\n        return <span>{label}</span>;\n    }\n    return <div />;\n}\n",
            ),
            (
                "Go",
                "package p\ntype S struct {\n    x int\n}\nfunc (s *S) Run(n int) {\n    switch n {\n    case 1:\n        a()\n        return\n    default:\n        b()\n        return\n    }\n}\n",
            ),
            (
                "Java",
                "class Service {\n    Service() {\n        init();\n    }\n    void run() {\n        try {\n            go();\n        } catch (Exception e) {\n            log(e);\n        }\n    }\n}\n",
            ),
            (
                "C#",
                "namespace Demo.Core;\npublic class Worker\n{\n    public static Worker operator +(Worker a, Worker b)\n    {\n        return a;\n    }\n    public void Run(int[] items)\n    {\n        foreach (var item in items)\n        {\n            Handle(item);\n        }\n    }\n}\n",
            ),
        ];

        for (language, text) in samples {
            let lines = split_lines(text);
            let parsed = parsed::parse(language, text).unwrap_or_else(|| panic!("{language} should parse"));
            let full = extract_from_tree(&parsed, text, &lines, ALL_WITH_BLOCKS, false);
            let fast = extract_from_tree(&parsed, text, &lines, ALL_WITH_BLOCKS, true);
            assert_eq!(shape(&fast), shape(&full), "spans_only mismatch for {language}");
            for entity in &fast {
                assert!(entity.name.is_empty());
                assert!(entity.signature.is_empty());
                assert!(entity.body.is_empty());
            }
        }
    }
}
