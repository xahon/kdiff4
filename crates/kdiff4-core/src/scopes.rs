//! Sticky header scopes: the enclosing declarations and control-flow blocks of a document, from tree-sitter where it parses the language, and from indentation otherwise.

use std::ops::Range;

use tree_sitter::Node;

use crate::parsed::{self, GrammarId, ParsedTree};

const C_TYPE_KINDS: &[&str] = &["class_specifier", "struct_specifier", "union_specifier", "enum_specifier"];
const C_BLOCK_KINDS: &[&str] = &["for_statement", "for_range_loop", "while_statement", "do_statement", "switch_statement", "case_statement"];

const RUST_TYPE_KINDS: &[&str] = &["struct_item", "enum_item", "union_item", "trait_item", "impl_item"];
const RUST_BLOCK_KINDS: &[&str] = &["for_expression", "while_expression", "loop_expression", "match_expression", "unsafe_block", "async_block", "try_block", "const_block"];

const PYTHON_BLOCK_KINDS: &[&str] = &["for_statement", "while_statement", "with_statement", "match_statement", "case_clause"];
const PYTHON_TRY_CLAUSES: &[&str] = &["except_clause", "except_group_clause", "else_clause", "finally_clause"];

const JS_TYPE_KINDS: &[&str] = &["class_declaration", "abstract_class_declaration", "class", "interface_declaration", "enum_declaration"];
const JS_BLOCK_KINDS: &[&str] = &["for_statement", "for_in_statement", "while_statement", "do_statement", "switch_statement", "switch_case", "switch_default", "with_statement"];

const GO_BLOCK_KINDS: &[&str] = &["for_statement", "expression_switch_statement", "type_switch_statement", "select_statement", "expression_case", "type_case", "communication_case", "default_case"];

const JAVA_TYPE_KINDS: &[&str] = &["class_declaration", "interface_declaration", "enum_declaration", "record_declaration", "annotation_type_declaration"];
const JAVA_BLOCK_KINDS: &[&str] = &["for_statement", "enhanced_for_statement", "while_statement", "do_statement", "switch_expression", "switch_block_statement_group", "switch_rule", "synchronized_statement"];

const CSHARP_TYPE_KINDS: &[&str] = &["class_declaration", "struct_declaration", "interface_declaration", "record_declaration", "enum_declaration"];
const CSHARP_BLOCK_KINDS: &[&str] = &["for_statement", "foreach_statement", "while_statement", "do_statement", "switch_statement", "switch_section", "using_statement", "lock_statement", "fixed_statement", "checked_statement", "unsafe_statement"];


/// Language family for sticky-scope AST walking.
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


/// The sticky header scope ranges of one document of `language` (a name the language selector shows), sorted by start. Each range starts at its opening declaration line (never leading comments, attributes, or decorators) and ends one past its closing line. Of scopes sharing a start line only the longest is kept.
pub fn scopes(language: &str, text: &str, lines: &[Range<usize>]) -> Vec<Range<usize>> {
    if parsed::supports(language) {
        return match parsed::parse(language, text) {
            Some(tree) => scopes_with_tree(&tree, text, lines),
            None => Vec::new(),
        };
    }
    scopes_indent(text, lines)
}


/// The sticky header scope ranges of one document using a pre-parsed tree-sitter syntax tree.
pub(crate) fn scopes_with_tree(parsed: &ParsedTree, text: &str, lines: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut walker = Walker {
        lang: lang_for_grammar(parsed.grammar),
        text,
        lines,
        out: Vec::new(),
    };
    walker.visit_children(parsed.tree.root_node());
    finalize_scopes(walker.out, lines.len())
}


/// The sticky header scope ranges computed from indentation only, matching folding.
pub(crate) fn scopes_indent(text: &str, lines: &[Range<usize>]) -> Vec<Range<usize>> {
    crate::folding::fold_ranges_indent(text, lines)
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


fn finalize_scopes(mut ranges: Vec<Range<usize>>, line_count: usize) -> Vec<Range<usize>> {
    ranges.retain(|range| range.end <= line_count && range.len() >= 2);
    ranges.sort_by_key(|range| (range.start.clone(), std::cmp::Reverse(range.end.clone())));
    let mut kept: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if kept.last().is_some_and(|last| last.start == range.start) {
            continue;
        }
        kept.push(range);
    }
    kept
}


struct Walker<'a> {
    lang: Lang,
    text: &'a str,
    lines: &'a [Range<usize>],
    out: Vec<Range<usize>>,
}


impl Walker<'_> {
    fn visit_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child);
        }
    }


    fn visit(&mut self, node: Node) {
        if self.is_skipped_leaf(node.kind()) {
            return;
        }
        match self.lang {
            Lang::CFamily => self.visit_c(node),
            Lang::Rust => self.visit_rust(node),
            Lang::Python => self.visit_python(node),
            Lang::JavaScript => self.visit_js(node),
            Lang::Go => self.visit_go(node),
            Lang::Java => self.visit_java(node),
            Lang::CSharp => self.visit_csharp(node),
        }
    }


    fn emit_bytes(&mut self, start_byte: usize, end_byte: usize) {
        if self.lines.is_empty() || end_byte <= start_byte {
            return;
        }
        let start = self.line_of(start_byte);
        let end = self.line_of(end_byte.saturating_sub(1)) + 1;
        if end > start + 1 {
            self.out.push(start..end);
        }
    }


    fn emit_node(&mut self, node: Node) {
        self.emit_bytes(node.start_byte(), node.end_byte());
    }


    fn line_of(&self, byte: usize) -> usize {
        self.lines.partition_point(|range| range.start <= byte).saturating_sub(1)
    }


    fn is_comment_kind(&self, kind: &str) -> bool {
        match self.lang {
            Lang::Rust | Lang::Java => matches!(kind, "line_comment" | "block_comment"),
            Lang::JavaScript => matches!(kind, "comment" | "html_comment"),
            Lang::CFamily | Lang::Python | Lang::Go | Lang::CSharp => kind == "comment",
        }
    }


    fn is_skipped_leaf(&self, kind: &str) -> bool {
        self.is_comment_kind(kind)
            || matches!(
                kind,
                "string_literal" | "raw_string_literal" | "interpreted_string_literal" | "string" | "template_string" | "verbatim_string_literal" | "number_literal" | "char_literal"
            )
    }


    fn visit_c(&mut self, node: Node) {
        let kind = node.kind();
        if kind == "namespace_definition" || kind == "function_definition" || kind == "lambda_expression" || C_TYPE_KINDS.contains(&kind) {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_if_else_clause(node, "if_statement");
            return;
        } else if kind == "try_statement" {
            self.visit_try_catch(node);
            return;
        } else if C_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_rust(&mut self, node: Node) {
        let kind = node.kind();
        if kind == "mod_item" || kind == "function_item" || RUST_TYPE_KINDS.contains(&kind) {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "macro_definition" {
            self.emit_node(node);
            self.visit_children(node);
            return;
        } else if kind == "closure_expression" {
            if let Some(body) = node.child_by_field_name("body")
                && body.kind() == "block"
            {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_expression" {
            self.visit_if_else_clause(node, "if_expression");
            return;
        } else if kind == "match_arm" {
            self.emit_node(node);
            if let Some(value) = node.child_by_field_name("value") {
                self.visit(value);
                return;
            }
        } else if RUST_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_python(&mut self, node: Node) {
        let kind = node.kind();
        if matches!(kind, "class_definition" | "function_definition") {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_python_if(node);
            return;
        } else if kind == "try_statement" {
            self.visit_python_try(node);
            return;
        } else if PYTHON_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_js(&mut self, node: Node) {
        let kind = node.kind();
        if matches!(kind, "internal_module" | "module" | "function_declaration" | "generator_function_declaration" | "method_definition") || JS_TYPE_KINDS.contains(&kind) {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if matches!(kind, "arrow_function" | "function_expression" | "generator_function") {
            if let Some(body) = node.child_by_field_name("body")
                && body.kind() == "statement_block"
            {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_if_else_clause(node, "if_statement");
            return;
        } else if kind == "try_statement" {
            self.visit_js_try(node);
            return;
        } else if JS_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_go(&mut self, node: Node) {
        let kind = node.kind();
        if kind == "type_spec" {
            if let Some(ty) = node.child_by_field_name("type")
                && matches!(ty.kind(), "struct_type" | "interface_type")
            {
                self.emit_node(node);
                self.visit_children(ty);
                return;
            }
        } else if matches!(kind, "function_declaration" | "method_declaration" | "func_literal") {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_if_else_keyword(node);
            return;
        } else if GO_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_java(&mut self, node: Node) {
        let kind = node.kind();
        if matches!(kind, "method_declaration" | "constructor_declaration" | "compact_constructor_declaration") || JAVA_TYPE_KINDS.contains(&kind) {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "lambda_expression" {
            if let Some(body) = node.child_by_field_name("body")
                && body.kind() == "block"
            {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_if_else_keyword(node);
            return;
        } else if matches!(kind, "try_statement" | "try_with_resources_statement") {
            self.visit_try_catch(node);
            return;
        } else if JAVA_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    fn visit_csharp(&mut self, node: Node) {
        let kind = node.kind();
        if kind == "namespace_declaration" || CSHARP_TYPE_KINDS.contains(&kind) {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if matches!(kind, "method_declaration" | "constructor_declaration" | "destructor_declaration" | "operator_declaration" | "conversion_operator_declaration" | "local_function_statement") {
            if let Some(body) = node.child_by_field_name("body").or_else(|| child_of_kind(node, "block")) {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "property_declaration" {
            if let Some(accessors) = node.child_by_field_name("accessors").or_else(|| child_of_kind(node, "accessor_list")) {
                self.emit_node(node);
                self.visit_children(accessors);
                return;
            }
        } else if kind == "accessor_declaration" {
            if let Some(body) = node.child_by_field_name("body") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "lambda_expression" {
            if let Some(body) = node.child_by_field_name("body")
                && body.kind() == "block"
            {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "anonymous_method_expression" {
            if let Some(body) = child_of_kind(node, "block") {
                self.emit_node(node);
                self.visit_children(body);
                return;
            }
        } else if kind == "if_statement" {
            self.visit_if_else_keyword(node);
            return;
        } else if kind == "try_statement" {
            self.visit_try_catch(node);
            return;
        } else if CSHARP_BLOCK_KINDS.contains(&kind) {
            self.emit_node(node);
        }
        self.visit_children(node);
    }


    /// Splits `if` / `else if` / `else` chains where the alternative is wrapped in an `else_clause` (C/C++, Rust, JS/TS).
    fn visit_if_else_clause(&mut self, node: Node, if_kind: &str) {
        self.visit_if_else_clause_from(node, node.start_byte(), if_kind);
    }


    fn visit_if_else_clause_from(&mut self, node: Node, start_byte: usize, if_kind: &str) {
        let Some(consequence) = node.child_by_field_name("consequence") else {
            self.emit_bytes(start_byte, node.end_byte());
            self.visit_children(node);
            return;
        };
        self.emit_bytes(start_byte, consequence.end_byte());
        self.visit_children(consequence);
        let mut cursor = node.walk();
        for alternative in node.children_by_field_name("alternative", &mut cursor) {
            if alternative.kind() == "else_clause" {
                if let Some(inner_if) = alternative.named_child(0).filter(|child| child.kind() == if_kind) {
                    self.visit_if_else_clause_from(inner_if, alternative.start_byte(), if_kind);
                } else {
                    self.emit_node(alternative);
                    self.visit_children(alternative);
                }
            } else if alternative.kind() == if_kind {
                self.visit_if_else_clause(alternative, if_kind);
            } else {
                self.visit(alternative);
            }
        }
    }


    /// Splits `if` / `else if` / `else` chains where `else` is an unnamed keyword token directly before `alternative` (Go, Java, C#).
    fn visit_if_else_keyword(&mut self, node: Node) {
        self.visit_if_else_keyword_from(node, node.start_byte());
    }


    fn visit_if_else_keyword_from(&mut self, node: Node, start_byte: usize) {
        let Some(consequence) = node.child_by_field_name("consequence") else {
            self.emit_bytes(start_byte, node.end_byte());
            self.visit_children(node);
            return;
        };
        self.emit_bytes(start_byte, consequence.end_byte());
        self.visit_children(consequence);
        if let Some(alternative) = node.child_by_field_name("alternative") {
            let else_start = find_keyword_before(node, alternative.start_byte(), "else", self.text).unwrap_or_else(|| alternative.start_byte());
            if alternative.kind() == "if_statement" {
                self.visit_if_else_keyword_from(alternative, else_start);
            } else {
                self.emit_bytes(else_start, alternative.end_byte());
                self.visit_children(alternative);
            }
        }
    }


    /// Splits Python `if` / `elif` / `else` chains so each branch pins its own header line.
    fn visit_python_if(&mut self, node: Node) {
        let Some(consequence) = node.child_by_field_name("consequence") else {
            self.emit_node(node);
            self.visit_children(node);
            return;
        };
        self.emit_bytes(node.start_byte(), consequence.end_byte());
        self.visit_children(consequence);
        let mut cursor = node.walk();
        for alternative in node.children_by_field_name("alternative", &mut cursor) {
            if matches!(alternative.kind(), "elif_clause" | "else_clause") {
                self.emit_node(alternative);
                if let Some(body) = alternative.child_by_field_name("consequence").or_else(|| alternative.child_by_field_name("body")) {
                    self.visit_children(body);
                } else {
                    self.visit_children(alternative);
                }
            } else {
                self.visit(alternative);
            }
        }
    }


    /// Splits Python `try` / `except` / `else` / `finally` clauses.
    fn visit_python_try(&mut self, node: Node) {
        if let Some(body) = node.child_by_field_name("body") {
            self.emit_bytes(node.start_byte(), body.end_byte());
            self.visit_children(body);
        } else {
            self.emit_node(node);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if PYTHON_TRY_CLAUSES.contains(&child.kind()) {
                self.emit_node(child);
                if let Some(body) = child.child_by_field_name("body") {
                    self.visit_children(body);
                } else {
                    self.visit_children(child);
                }
            } else if node.child_by_field_name("body").is_none_or(|body| body.id() != child.id()) {
                self.visit(child);
            }
        }
    }


    /// Splits JS/TS `try` / `catch` / `finally` clauses.
    fn visit_js_try(&mut self, node: Node) {
        if let Some(body) = node.child_by_field_name("body") {
            self.emit_bytes(node.start_byte(), body.end_byte());
            self.visit_children(body);
        } else {
            self.emit_node(node);
        }
        if let Some(handler) = node.child_by_field_name("handler") {
            self.emit_node(handler);
            if let Some(body) = handler.child_by_field_name("body") {
                self.visit_children(body);
            } else {
                self.visit_children(handler);
            }
        }
        if let Some(finalizer) = node.child_by_field_name("finalizer") {
            self.emit_node(finalizer);
            if let Some(body) = finalizer.child_by_field_name("body") {
                self.visit_children(body);
            } else {
                self.visit_children(finalizer);
            }
        }
    }


    /// Splits C++/Java/C# `try` / `catch` / `finally` clauses.
    fn visit_try_catch(&mut self, node: Node) {
        let body = node.child_by_field_name("body");
        if let Some(body) = body {
            self.emit_bytes(node.start_byte(), body.end_byte());
            self.visit_children(body);
        } else {
            self.emit_node(node);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if matches!(child.kind(), "catch_clause" | "finally_clause") {
                self.emit_node(child);
                if let Some(clause_body) = child.child_by_field_name("body").or_else(|| child_of_kind(child, "block")) {
                    self.visit_children(clause_body);
                } else {
                    self.visit_children(child);
                }
            } else if body.is_none_or(|b| b.id() != child.id()) {
                self.visit(child);
            }
        }
    }
}


fn child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|child| child.kind() == kind)
}


fn find_keyword_before(parent: Node, before_byte: usize, keyword: &str, text: &str) -> Option<usize> {
    let mut found = None;
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.start_byte() >= before_byte {
            break;
        }
        if !child.is_named() && text.get(child.start_byte()..child.end_byte()) == Some(keyword) {
            found = Some(child.start_byte());
        }
    }
    found
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::split_lines;


    fn found(language: &str, text: &str) -> Vec<Range<usize>> {
        let lines = split_lines(text);
        scopes(language, text, &lines)
    }


    #[test]
    fn cpp_scopes_include_namespace_type_method_and_split_branches_without_comments() {
        let text = "\
namespace app {
// doc comment
template<class T>
struct Box {
    // method comment
    int run(int a,
            int b) {
        if (a > 0) {
            a--;
            a--;
        } else if (b > 0) {
            b--;
            b--;
        } else {
            return 0;
        }
        try {
            work();
        } catch (...) {
            fail();
        }
        return a + b;
    }
};
}
";
        let ranges = found("C++", text);
        assert_eq!(
            ranges,
            vec![
                0..25,   // namespace app
                3..24,   // struct Box (skips comment and template<class T>)
                5..23,   // int run(int a, ... (skips method comment, starts at opening line)
                7..11,   // if (a > 0)
                10..14,  // else if (b > 0)
                13..16,  // else
                16..19,  // try
                18..21,  // catch (...)
            ]
        );
    }


    #[test]
    fn c_and_cuda_use_tree_sitter_scopes() {
        let c = "// comment\nint add(int a, int b) {\n    for (int i = 0; i < b; i++) {\n        a++;\n    }\n    return a;\n}\n";
        assert_eq!(found("C", c), vec![1..7, 2..5]);
        let cuda = "__global__ void kernel(int n) {\n    if (n > 0) {\n        n--;\n    }\n}\n";
        assert_eq!(found("CUDA", cuda), vec![0..5, 1..4]);
    }


    #[test]
    fn rust_scopes_skip_attributes_and_split_if_else_and_match_arms() {
        let text = "\
/// Module doc.
mod net {
    #[derive(Debug)]
    struct Client {
        id: u32,
    }
    impl Client {
        #[inline]
        fn send(&self, n: i32) {
            if n > 0 {
                go(n);
            } else if n < 0 {
                back();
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
}
";
        assert_eq!(
            found("Rust", text),
            vec![
                1..25,   // mod net
                3..6,    // struct Client (skips #[derive])
                6..24,   // impl Client
                8..23,   // fn send (skips #[inline])
                9..12,   // if n > 0
                11..14,  // else if n < 0
                13..16,  // else
                16..22,  // match n
                17..20,  // 0 => {
            ]
        );
    }


    #[test]
    fn python_scopes_skip_decorators_and_split_elif_else_and_try_clauses() {
        let text = "\
# comment
@dataclass
class Greeter:
    @staticmethod
    def greet(name: str):
        if name:
            a = 1
            return a
        elif name == '':
            return 0
        else:
            return -1
    def load():
        try:
            open_file()
        except OSError:
            fallback()
        else:
            ok()
        finally:
            close()
";
        assert_eq!(
            found("Python", text),
            vec![
                2..21,   // class Greeter (skips comment & @dataclass)
                4..12,   // def greet (skips @staticmethod)
                5..8,    // if name:
                8..10,   // elif name == '':
                10..12,  // else:
                12..21,  // def load():
                13..15,  // try:
                15..17,  // except OSError:
                17..19,  // else:
                19..21,  // finally:
            ]
        );
    }


    #[test]
    fn javascript_and_typescript_scopes_cover_modules_classes_arrows_and_try_catch() {
        let ts = "\
namespace api {
    export class Store {
        get(id: string) {
            try {
                return fetch(id);
            } catch (e) {
                return null;
            } finally {
                done();
            }
        }
    }
    export const run = async (id: string) => {
        if (id) {
            go();
        } else {
            stop();
        }
    };
}
";
        assert_eq!(
            found("TypeScript", ts),
            vec![
                0..20,   // namespace api
                1..12,   // export class Store
                2..11,   // get(id: string)
                3..6,    // try
                5..8,    // catch
                7..10,   // finally
                12..19,  // arrow function
                13..16,  // if (id)
                15..18,  // else
            ]
        );

        let js = "function f(x) {\n    if (x) {\n        a();\n    } else {\n        b();\n    }\n}\n";
        assert_eq!(found("JavaScript", js), vec![0..7, 1..4, 3..6]);
    }


    #[test]
    fn go_java_and_csharp_scopes_split_else_and_try_clauses() {
        let go = "\
package app

type Server struct {
    port int
}

func (s *Server) Handle(x int) {
    if x > 0 {
        a()
    } else if x < 0 {
        b()
    } else {
        c()
    }
}
";
        assert_eq!(found("Go", go), vec![2..5, 6..15, 7..10, 9..12, 11..14]);

        let java = "\
class Service {
    void run(int x) {
        if (x > 0) {
            a();
        } else {
            b();
        }
        try {
            work();
        } catch (Exception e) {
            fail();
        } finally {
            done();
        }
    }
}
";
        assert_eq!(found("Java", java), vec![0..16, 1..15, 2..5, 4..7, 7..10, 9..12, 11..14]);

        let csharp = "\
namespace Demo
{
    public class Worker
    {
        public int Value
        {
            get
            {
                return 1;
            }
        }
        public void Run()
        {
            if (true)
            {
                a();
            }
            else
            {
                b();
            }
            try
            {
                work();
            }
            catch (Exception)
            {
                fail();
            }
            finally
            {
                done();
            }
        }
    }
}
";
        assert_eq!(
            found("C#", csharp),
            vec![
                0..36,   // namespace Demo
                2..35,   // class Worker
                4..11,   // property Value
                6..10,   // get
                11..34,  // method Run
                13..17,  // if (true)
                17..21,  // else
                21..25,  // try
                25..29,  // catch
                29..33,  // finally
            ]
        );
    }


    #[test]
    fn non_tree_sitter_languages_fall_back_to_indentation() {
        let yaml = "server:\n  host: localhost\n  port: 8080\n";
        assert_eq!(found("YAML", yaml), vec![0..3]);
        let kotlin = "class S {\n    fun f() {\n        g()\n    }\n}\n";
        assert_eq!(found("Kotlin", kotlin), vec![0..5, 1..4]);
        let ruby = "def f\n  a = 1\n  b = 2\nend\n";
        assert_eq!(found("Ruby", ruby), vec![0..3]);
        assert!(found("Plain text", "alpha\nbeta\ngamma\n").is_empty());
    }


    #[test]
    fn duplicate_start_lines_keep_the_longest_scope() {
        let text = "void f() { if (x) {\n    y();\n    z();\n} }\n";
        assert_eq!(found("C++", text), vec![0..4]);
    }
}
