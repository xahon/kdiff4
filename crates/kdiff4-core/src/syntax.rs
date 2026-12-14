//! Syntax highlighting: tree-sitter highlight queries for parsed languages, and a lightweight lexer for the rest.

use std::ops::Range;
use std::sync::OnceLock;

use kdiff4_protocol::{LineSyntaxSpans, SyntaxKind, SyntaxSpan};
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator, Tree};

/// Files larger than this skip tree-sitter highlighting and use the fast line lexer instead.
const MAX_TREE_SITTER_BYTES: usize = 2 * 1024 * 1024;
/// Lines longer than this are left unhighlighted so minified lines never stall layout.
const MAX_LINE_BYTES: usize = 16_384;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrammarId {
    C,
    Cpp,
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Java,
    CSharp,
}


struct CompiledQuery {
    query: Query,
    kinds: Vec<Option<SyntaxKind>>,
}


/// Highlights `text` (whose lines are `lines`) according to `language`, a name the language selector shows.
pub fn highlight(language: &str, text: &str, lines: &[Range<usize>]) -> LineSyntaxSpans {
    if lines.is_empty() || language.eq_ignore_ascii_case("Plain text") {
        return LineSyntaxSpans { lines: vec![Vec::new(); lines.len()] };
    }
    if text.len() <= MAX_TREE_SITTER_BYTES
        && let Some(spans) = highlight_tree_sitter(language, text, lines)
    {
        return spans;
    }
    highlight_fallback(language, text, lines)
}


fn grammar_ids(language: &str) -> &'static [GrammarId] {
    match language {
        "C" => &[GrammarId::C, GrammarId::Cpp],
        "C++" | "CUDA" => &[GrammarId::Cpp],
        "Rust" => &[GrammarId::Rust],
        "Python" => &[GrammarId::Python],
        "JavaScript" => &[GrammarId::JavaScript],
        "TypeScript" => &[GrammarId::TypeScript, GrammarId::Tsx],
        "Go" => &[GrammarId::Go],
        "Java" => &[GrammarId::Java],
        "C#" => &[GrammarId::CSharp],
        _ => &[],
    }
}


fn grammar_language(id: GrammarId) -> Language {
    match id {
        GrammarId::C => tree_sitter_c::LANGUAGE.into(),
        GrammarId::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        GrammarId::Rust => tree_sitter_rust::LANGUAGE.into(),
        GrammarId::Python => tree_sitter_python::LANGUAGE.into(),
        GrammarId::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        GrammarId::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        GrammarId::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        GrammarId::Go => tree_sitter_go::LANGUAGE.into(),
        GrammarId::Java => tree_sitter_java::LANGUAGE.into(),
        GrammarId::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
    }
}


fn query_source(id: GrammarId) -> String {
    match id {
        GrammarId::C => tree_sitter_c::HIGHLIGHT_QUERY.to_string(),
        GrammarId::Cpp => format!("{}\n{}", tree_sitter_c::HIGHLIGHT_QUERY, tree_sitter_cpp::HIGHLIGHT_QUERY),
        GrammarId::Rust => format!("{}\n(integer_literal) @number\n(float_literal) @number\n", tree_sitter_rust::HIGHLIGHTS_QUERY),
        GrammarId::Python => tree_sitter_python::HIGHLIGHTS_QUERY.to_string(),
        GrammarId::JavaScript => format!("{}\n{}", tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_javascript::JSX_HIGHLIGHT_QUERY),
        GrammarId::TypeScript => format!("{}\n{}", tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_typescript::HIGHLIGHTS_QUERY),
        GrammarId::Tsx => format!(
            "{}\n{}\n{}",
            tree_sitter_javascript::HIGHLIGHT_QUERY,
            tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
            tree_sitter_typescript::HIGHLIGHTS_QUERY
        ),
        GrammarId::Go => tree_sitter_go::HIGHLIGHTS_QUERY.to_string(),
        GrammarId::Java => tree_sitter_java::HIGHLIGHTS_QUERY.to_string(),
        GrammarId::CSharp => tree_sitter_c_sharp::HIGHLIGHTS_QUERY.to_string(),
    }
}


fn compiled_query(id: GrammarId) -> Option<&'static CompiledQuery> {
    static C: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static CPP: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static RUST: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static PYTHON: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static JS: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static TS: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static TSX: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static GO: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static JAVA: OnceLock<Option<CompiledQuery>> = OnceLock::new();
    static CSHARP: OnceLock<Option<CompiledQuery>> = OnceLock::new();

    let cell = match id {
        GrammarId::C => &C,
        GrammarId::Cpp => &CPP,
        GrammarId::Rust => &RUST,
        GrammarId::Python => &PYTHON,
        GrammarId::JavaScript => &JS,
        GrammarId::TypeScript => &TS,
        GrammarId::Tsx => &TSX,
        GrammarId::Go => &GO,
        GrammarId::Java => &JAVA,
        GrammarId::CSharp => &CSHARP,
    };
    cell.get_or_init(|| compile_query(id)).as_ref()
}


fn compile_query(id: GrammarId) -> Option<CompiledQuery> {
    let language = grammar_language(id);
    let source = query_source(id);
    match Query::new(&language, &source) {
        Ok(query) => {
            let kinds = query.capture_names().iter().map(|name| capture_kind(name)).collect();
            Some(CompiledQuery { query, kinds })
        }
        Err(error) => {
            log::warn!("syntax: failed to compile highlight query for {id:?}: {error}");
            None
        }
    }
}


fn capture_kind(name: &str) -> Option<SyntaxKind> {
    match name {
        "comment" | "comment.documentation" => Some(SyntaxKind::Comment),
        "keyword" => Some(SyntaxKind::Keyword),
        "type" | "type.builtin" | "constructor" | "tag" => Some(SyntaxKind::Type),
        "function" | "function.builtin" | "function.method" | "function.special" => Some(SyntaxKind::Function),
        "function.macro" | "attribute" | "label" | "module" => Some(SyntaxKind::Attribute),
        "string" | "string.special" | "string.escape" | "escape" => Some(SyntaxKind::String),
        "number" | "float" => Some(SyntaxKind::Number),
        "constant" | "constant.builtin" | "variable.builtin" => Some(SyntaxKind::Constant),
        "property" | "property.definition" => Some(SyntaxKind::Property),
        _ if name.starts_with("comment.") => Some(SyntaxKind::Comment),
        _ if name.starts_with("keyword.") => Some(SyntaxKind::Keyword),
        _ if name.starts_with("type.") => Some(SyntaxKind::Type),
        _ if name.starts_with("function.") => Some(SyntaxKind::Function),
        _ if name.starts_with("string.") => Some(SyntaxKind::String),
        _ if name.starts_with("constant.") => Some(SyntaxKind::Constant),
        _ if name.starts_with("property.") => Some(SyntaxKind::Property),
        _ => None,
    }
}


fn highlight_tree_sitter(language: &str, text: &str, lines: &[Range<usize>]) -> Option<LineSyntaxSpans> {
    let ids = grammar_ids(language);
    if ids.is_empty() {
        return None;
    }
    let mut best: Option<(Tree, GrammarId)> = None;
    for id in ids.iter().cloned() {
        let mut parser = Parser::new();
        if parser.set_language(&grammar_language(id)).is_err() {
            continue;
        }
        let Some(tree) = parser.parse(text, None) else {
            continue;
        };
        let clean = !tree.root_node().has_error();
        if best.as_ref().is_none_or(|(best, _)| error_count(tree.root_node()) < error_count(best.root_node())) {
            best = Some((tree, id));
        }
        if clean {
            break;
        }
    }
    let (tree, id) = best?;
    let compiled = compiled_query(id)?;
    let mut per_line: Vec<Vec<RawSpan>> = vec![Vec::new(); lines.len()];
    let mut cursor = QueryCursor::new();
    let mut captures = cursor.captures(&compiled.query, tree.root_node(), text.as_bytes());
    let mut order = 0usize;
    while let Some((matched, index)) = captures.next() {
        let capture = matched.captures()[*index];
        let Some(kind) = compiled.kinds.get(capture.index as usize).copied().flatten() else {
            continue;
        };
        let start = capture.node.start_byte();
        let end = capture.node.end_byte();
        if start >= end {
            continue;
        }
        order += 1;
        push_document_span(&mut per_line, lines, start, end, kind, order);
    }
    let resolved = per_line
        .into_iter()
        .zip(lines.iter())
        .map(|(raw, line)| {
            let line_text = text.get(line.clone()).unwrap_or("");
            if line_text.len() > MAX_LINE_BYTES {
                Vec::new()
            } else {
                resolve_line_spans(line_text, raw)
            }
        })
        .collect();
    Some(LineSyntaxSpans { lines: resolved })
}


fn error_count(node: Node) -> usize {
    if !node.has_error() {
        return 0;
    }
    let mut cursor = node.walk();
    let own = usize::from(node.is_error() || node.is_missing());
    own + node.children(&mut cursor).map(error_count).sum::<usize>()
}


#[derive(Debug, Clone)]
struct RawSpan {
    start: usize,
    end: usize,
    kind: SyntaxKind,
    order: usize,
}


fn push_document_span(per_line: &mut [Vec<RawSpan>], lines: &[Range<usize>], start: usize, end: usize, kind: SyntaxKind, order: usize) {
    let first = lines.partition_point(|line| line.end <= start);
    for line_index in first..lines.len() {
        let line = &lines[line_index];
        if line.start >= end {
            break;
        }
        if line.len() > MAX_LINE_BYTES {
            continue;
        }
        let local_start = start.saturating_sub(line.start);
        let local_end = end.min(line.end).saturating_sub(line.start);
        if local_start < local_end {
            per_line[line_index].push(RawSpan {
                start: local_start,
                end: local_end,
                kind: kind.clone(),
                order: order.clone(),
            });
        }
    }
}


/// Turns overlapping raw spans on `line` into sorted, non-overlapping spans on valid UTF-8 boundaries. Comments win over non-comments; otherwise narrower spans override broader ones and later captures break ties.
fn resolve_line_spans(line: &str, raw: Vec<RawSpan>) -> Vec<SyntaxSpan> {
    if raw.is_empty() {
        return Vec::new();
    }
    let valid: Vec<RawSpan> = raw
        .into_iter()
        .filter(|span| span.start < span.end && span.end <= line.len() && line.is_char_boundary(span.start) && line.is_char_boundary(span.end))
        .collect();
    if valid.is_empty() {
        return Vec::new();
    }
    let mut points: Vec<usize> = Vec::with_capacity(valid.len() * 2);
    for span in &valid {
        points.push(span.start.clone());
        points.push(span.end.clone());
    }
    points.sort_unstable();
    points.dedup();
    let mut merged: Vec<SyntaxSpan> = Vec::new();
    for pair in points.windows(2) {
        let (a, b) = (pair[0].clone(), pair[1].clone());
        if a >= b {
            continue;
        }
        let best = valid
            .iter()
            .filter(|span| span.start <= a && span.end >= b)
            .max_by_key(|span| (span.kind == SyntaxKind::Comment, std::cmp::Reverse(span.end - span.start), span.order));
        let Some(best) = best else {
            continue;
        };
        match merged.last_mut() {
            Some(last) if last.range.end == a && last.kind == best.kind => last.range.end = b,
            _ => merged.push(SyntaxSpan { range: a..b, kind: best.kind.clone() }),
        }
    }
    merged
}


// --- Lightweight fallback lexer for languages without a tree-sitter grammar ---

#[derive(Clone, Copy)]
struct LexerSpec {
    line_comment: Option<&'static str>,
    alt_line_comment: Option<&'static str>,
    block_comment: Option<(&'static str, &'static str)>,
    strings: &'static [u8],
    keywords: &'static [&'static str],
    constants: &'static [&'static str],
    case_insensitive: bool,
    hash_directive: bool,
    at_attribute: bool,
}


const C_LIKE_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "defer", "do", "else", "enum", "export", "extends", "extern", "final", "finally", "fn",
    "for", "func", "function", "fun", "goto", "if", "impl", "implements", "import", "in", "inline", "interface", "internal", "is", "let", "loop", "match", "mod", "module", "mut", "namespace",
    "new", "object", "operator", "out", "override", "package", "private", "protected", "pub", "public", "record", "ref", "return", "sealed", "sizeof", "static", "struct", "super", "switch",
    "template", "throw", "throws", "trait", "try", "type", "typedef", "typename", "union", "unsafe", "use", "using", "val", "var", "virtual", "void", "volatile", "when", "where", "while",
    "yield",
];
const C_LIKE_CONSTANTS: &[&str] = &["true", "false", "null", "nullptr", "nil", "None", "Some", "Ok", "Err", "self", "Self", "this", "super", "undefined", "NaN"];

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "in", "function", "select", "return", "exit", "local", "export", "readonly", "unset", "shift",
    "break", "continue", "source",
];
const SHELL_CONSTANTS: &[&str] = &["true", "false"];

const POWERSHELL_KEYWORDS: &[&str] = &[
    "if", "else", "elseif", "switch", "for", "foreach", "while", "do", "until", "function", "filter", "param", "begin", "process", "end", "return", "break", "continue", "try", "catch",
    "finally", "throw", "class", "enum", "using", "in",
];
const POWERSHELL_CONSTANTS: &[&str] = &["$true", "$false", "$null"];

const BATCH_KEYWORDS: &[&str] = &["if", "else", "for", "in", "do", "goto", "call", "set", "setlocal", "endlocal", "echo", "exit", "not", "exist", "defined", "errorlevel", "equ", "neq", "lss", "leq", "gtr", "geq"];

const SQL_KEYWORDS: &[&str] = &[
    "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create", "alter", "drop", "table", "index", "view", "join", "inner", "left", "right", "outer", "full",
    "cross", "on", "as", "and", "or", "not", "in", "is", "like", "between", "order", "by", "group", "having", "limit", "offset", "distinct", "union", "all", "case", "when", "then", "else",
    "end", "begin", "commit", "rollback", "transaction", "primary", "foreign", "key", "references", "constraint", "default", "check", "unique", "exists", "with", "recursive", "returning",
];
const SQL_CONSTANTS: &[&str] = &["null", "true", "false"];

const SCRIPT_KEYWORDS: &[&str] = &[
    "and", "begin", "break", "case", "class", "continue", "def", "do", "elif", "else", "elseif", "elsif", "end", "ensure", "for", "from", "fun", "function", "global", "if", "import", "in",
    "include", "lambda", "let", "local", "match", "module", "next", "not", "or", "pass", "raise", "repeat", "require", "rescue", "return", "self", "then", "try", "unless", "until", "use",
    "when", "while", "with", "yield",
];
const SCRIPT_CONSTANTS: &[&str] = &["true", "false", "True", "False", "nil", "null", "None", "NULL", "self"];

const ML_KEYWORDS: &[&str] = &[
    "and", "as", "begin", "case", "class", "data", "deriving", "do", "else", "end", "exception", "for", "fun", "function", "if", "import", "in", "instance", "let", "match", "module", "mutable",
    "newtype", "of", "open", "rec", "sig", "struct", "then", "try", "type", "val", "where", "while", "with",
];

const CMAKE_KEYWORDS: &[&str] = &[
    "cmake_minimum_required", "project", "set", "unset", "option", "if", "elseif", "else", "endif", "foreach", "endforeach", "while", "endwhile", "function", "endfunction", "macro", "endmacro",
    "add_executable", "add_library", "add_subdirectory", "target_link_libraries", "target_include_directories", "target_compile_definitions", "target_compile_options", "find_package", "install",
    "include", "message", "return",
];

const DOCKER_KEYWORDS: &[&str] = &[
    "from", "run", "cmd", "label", "expose", "env", "add", "copy", "entrypoint", "volume", "user", "workdir", "arg", "onbuild", "stopsignal", "healthcheck", "shell", "as",
];

const PROTO_KEYWORDS: &[&str] = &[
    "syntax", "edition", "package", "import", "public", "weak", "option", "message", "enum", "service", "rpc", "returns", "stream", "repeated", "optional", "required", "oneof", "map",
    "reserved", "extensions", "extend", "to", "max",
];

const GRAPHQL_KEYWORDS: &[&str] = &[
    "query", "mutation", "subscription", "fragment", "on", "type", "interface", "union", "enum", "input", "scalar", "schema", "extend", "implements", "directive", "repeatable",
];

const HCL_KEYWORDS: &[&str] = &["resource", "data", "variable", "output", "locals", "module", "provider", "terraform", "for", "in", "if", "dynamic", "content"];


fn highlight_fallback(language: &str, text: &str, lines: &[Range<usize>]) -> LineSyntaxSpans {
    let result = match language {
        "JSON" => highlight_json(text, lines),
        "TOML" => highlight_toml(text, lines),
        "YAML" => highlight_yaml(text, lines),
        "INI" | "Properties" => highlight_ini(text, lines),
        "XML" | "HTML" => highlight_markup(text, lines),
        "Markdown" | "reStructuredText" => highlight_markdown(text, lines),
        "Diff" => highlight_diff(text, lines),
        "CSS" | "SCSS" | "Less" => highlight_css(text, lines),
        _ => highlight_generic(lexer_spec(language), text, lines),
    };
    LineSyntaxSpans { lines: result }
}


fn lexer_spec(language: &str) -> LexerSpec {
    match language {
        "Shell" | "Makefile" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"'`",
            keywords: SHELL_KEYWORDS,
            constants: SHELL_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "PowerShell" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: Some(("<#", "#>")),
            strings: b"\"'",
            keywords: POWERSHELL_KEYWORDS,
            constants: POWERSHELL_CONSTANTS,
            case_insensitive: true,
            hash_directive: false,
            at_attribute: false,
        },
        "Batch" => LexerSpec {
            line_comment: Some("::"),
            alt_line_comment: Some("REM "),
            block_comment: None,
            strings: b"\"",
            keywords: BATCH_KEYWORDS,
            constants: &[],
            case_insensitive: true,
            hash_directive: false,
            at_attribute: false,
        },
        "SQL" => LexerSpec {
            line_comment: Some("--"),
            alt_line_comment: None,
            block_comment: Some(("/*", "*/")),
            strings: b"'\"",
            keywords: SQL_KEYWORDS,
            constants: SQL_CONSTANTS,
            case_insensitive: true,
            hash_directive: false,
            at_attribute: false,
        },
        "Lua" => LexerSpec {
            line_comment: Some("--"),
            alt_line_comment: None,
            block_comment: Some(("--[[", "]]")),
            strings: b"\"'",
            keywords: SCRIPT_KEYWORDS,
            constants: SCRIPT_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "Ruby" | "Perl" | "Python" | "R" | "Julia" | "Elixir" | "Gettext" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"'",
            keywords: SCRIPT_KEYWORDS,
            constants: SCRIPT_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: true,
        },
        "CMake" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"",
            keywords: CMAKE_KEYWORDS,
            constants: &["ON", "OFF", "TRUE", "FALSE", "YES", "NO"],
            case_insensitive: true,
            hash_directive: false,
            at_attribute: false,
        },
        "Dockerfile" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"'",
            keywords: DOCKER_KEYWORDS,
            constants: &[],
            case_insensitive: true,
            hash_directive: false,
            at_attribute: false,
        },
        "HCL" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: Some("//"),
            block_comment: Some(("/*", "*/")),
            strings: b"\"",
            keywords: HCL_KEYWORDS,
            constants: C_LIKE_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "GraphQL" => LexerSpec {
            line_comment: Some("#"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"",
            keywords: GRAPHQL_KEYWORDS,
            constants: C_LIKE_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: true,
        },
        "Protocol Buffers" => LexerSpec {
            line_comment: Some("//"),
            alt_line_comment: None,
            block_comment: Some(("/*", "*/")),
            strings: b"\"'",
            keywords: PROTO_KEYWORDS,
            constants: C_LIKE_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "Haskell" => LexerSpec {
            line_comment: Some("--"),
            alt_line_comment: None,
            block_comment: Some(("{-", "-}")),
            strings: b"\"",
            keywords: ML_KEYWORDS,
            constants: &["True", "False", "Nothing", "Just"],
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "OCaml" | "F#" | "Pascal" => LexerSpec {
            line_comment: Some("//"),
            alt_line_comment: None,
            block_comment: Some(("(*", "*)")),
            strings: b"\"'",
            keywords: ML_KEYWORDS,
            constants: C_LIKE_CONSTANTS,
            case_insensitive: language == "Pascal",
            hash_directive: false,
            at_attribute: false,
        },
        "Lisp" | "Clojure" | "Assembly" => LexerSpec {
            line_comment: Some(";"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"",
            keywords: SCRIPT_KEYWORDS,
            constants: SCRIPT_CONSTANTS,
            case_insensitive: language == "Assembly",
            hash_directive: false,
            at_attribute: false,
        },
        "Erlang" | "LaTeX" => LexerSpec {
            line_comment: Some("%"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"",
            keywords: SCRIPT_KEYWORDS,
            constants: SCRIPT_CONSTANTS,
            case_insensitive: false,
            hash_directive: false,
            at_attribute: false,
        },
        "Fortran" => LexerSpec {
            line_comment: Some("!"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"'",
            keywords: SCRIPT_KEYWORDS,
            constants: &["true", "false"],
            case_insensitive: true,
            hash_directive: true,
            at_attribute: false,
        },
        "Visual Basic" => LexerSpec {
            line_comment: Some("'"),
            alt_line_comment: None,
            block_comment: None,
            strings: b"\"",
            keywords: SCRIPT_KEYWORDS,
            constants: &["True", "False", "Nothing"],
            case_insensitive: true,
            hash_directive: true,
            at_attribute: false,
        },
        _ => LexerSpec {
            line_comment: Some("//"),
            alt_line_comment: (language == "PHP").then_some("#"),
            block_comment: Some(("/*", "*/")),
            strings: b"\"'`",
            keywords: C_LIKE_KEYWORDS,
            constants: C_LIKE_CONSTANTS,
            case_insensitive: false,
            hash_directive: matches!(language, "C" | "C++" | "CUDA" | "Objective-C" | "GLSL" | "HLSL" | "C#"),
            at_attribute: true,
        },
    }
}


fn highlight_generic(spec: LexerSpec, text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut in_block = false;
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        if spec.hash_directive && !in_block {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                let start = line.len() - trimmed.len();
                let end = trimmed
                    .find(|c: char| c.is_whitespace() || c == '(')
                    .map_or(line.len(), |offset| start + offset);
                spans.push(SyntaxSpan { range: start..end, kind: SyntaxKind::Attribute });
                i = end;
            }
        }
        while i < bytes.len() {
            if in_block {
                let Some((_, close)) = spec.block_comment else {
                    in_block = false;
                    continue;
                };
                if let Some(rel) = line[i..].find(close) {
                    let end = i + rel + close.len();
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                    in_block = false;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    break;
                }
                continue;
            }
            if let Some((open, close)) = spec.block_comment
                && line[i..].starts_with(open)
            {
                let after = i + open.len();
                if let Some(rel) = line[after..].find(close) {
                    let end = after + rel + close.len();
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    in_block = true;
                    break;
                }
                continue;
            }
            if starts_line_comment(spec, line, i) {
                spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                break;
            }
            let b = bytes[i];
            if spec.strings.contains(&b) {
                let end = scan_quoted(bytes, i, b);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::String });
                i = end;
                continue;
            }
            if spec.at_attribute && b == b'@' && bytes.get(i + 1).is_some_and(|next| is_ident_start(*next)) {
                let end = scan_ident(bytes, i + 1);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Attribute });
                i = end;
                continue;
            }
            if b.is_ascii_digit() && !bytes.get(i.wrapping_sub(1)).is_some_and(|prev| is_ident_continue(*prev)) {
                let end = scan_number(bytes, i);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                i = end;
                continue;
            }
            if is_ident_start(b) || (b == b'$' && !spec.constants.is_empty() && bytes.get(i + 1).is_some_and(|next| is_ident_start(*next))) {
                let end = scan_ident(bytes, i + 1);
                let word = &line[i..end];
                if let Some(kind) = classify_word(spec, word, bytes, end) {
                    spans.push(SyntaxSpan { range: i..end, kind });
                }
                i = end;
                continue;
            }
            i += char_len_at(line, i);
        }
        out.push(spans);
    }
    out
}


fn starts_line_comment(spec: LexerSpec, line: &str, at: usize) -> bool {
    for prefix in [spec.line_comment, spec.alt_line_comment].into_iter().flatten() {
        let rest = &line[at..];
        if spec.case_insensitive {
            if rest.len() >= prefix.len() && rest.is_char_boundary(prefix.len()) && rest[..prefix.len()].eq_ignore_ascii_case(prefix) {
                return true;
            }
        } else if rest.starts_with(prefix) {
            return true;
        }
    }
    false
}


fn classify_word(spec: LexerSpec, word: &str, bytes: &[u8], end: usize) -> Option<SyntaxKind> {
    if matches_list(word, spec.keywords, spec.case_insensitive) {
        return Some(SyntaxKind::Keyword);
    }
    if matches_list(word, spec.constants, spec.case_insensitive) {
        return Some(SyntaxKind::Constant);
    }
    if bytes.get(end) == Some(&b'(') {
        return Some(SyntaxKind::Function);
    }
    if is_pascal_type(word) {
        return Some(SyntaxKind::Type);
    }
    None
}


fn matches_list(word: &str, list: &[&str], case_insensitive: bool) -> bool {
    if case_insensitive {
        list.iter().any(|entry| entry.eq_ignore_ascii_case(word))
    } else {
        list.contains(&word)
    }
}


fn is_pascal_type(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}


fn highlight_json(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut in_block = false;
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_block {
                if let Some(rel) = line[i..].find("*/") {
                    let end = i + rel + 2;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                    in_block = false;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    break;
                }
                continue;
            }
            if line[i..].starts_with("/*") {
                if let Some(rel) = line[i + 2..].find("*/") {
                    let end = i + 2 + rel + 2;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    in_block = true;
                    break;
                }
                continue;
            }
            if line[i..].starts_with("//") {
                spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                break;
            }
            match bytes[i] {
                b'"' => {
                    let end = scan_quoted(bytes, i, b'"');
                    let after = skip_ws(bytes, end);
                    let kind = if bytes.get(after) == Some(&b':') { SyntaxKind::Property } else { SyntaxKind::String };
                    spans.push(SyntaxSpan { range: i..end, kind });
                    i = end;
                }
                b'-' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                    let end = scan_number(bytes, i + 1);
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                    i = end;
                }
                b if b.is_ascii_digit() => {
                    let end = scan_number(bytes, i);
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                    i = end;
                }
                b if is_ident_start(b) => {
                    let end = scan_ident(bytes, i + 1);
                    if matches!(&line[i..end], "true" | "false" | "null") {
                        spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Constant });
                    }
                    i = end;
                }
                _ => i += char_len_at(line, i),
            }
        }
        out.push(spans);
    }
    out
}


fn highlight_toml(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let start = skip_ws(bytes, 0);
        if start >= bytes.len() {
            out.push(spans);
            continue;
        }
        if bytes[start] == b'#' {
            spans.push(SyntaxSpan { range: start..bytes.len(), kind: SyntaxKind::Comment });
            out.push(spans);
            continue;
        }
        if bytes[start] == b'[' {
            let comment = find_unquoted_byte(bytes, start, b'#').unwrap_or(bytes.len());
            let header_end = line[start..comment].trim_end().len() + start;
            if header_end > start {
                spans.push(SyntaxSpan { range: start..header_end, kind: SyntaxKind::Type });
            }
            if comment < bytes.len() {
                spans.push(SyntaxSpan { range: comment..bytes.len(), kind: SyntaxKind::Comment });
            }
            out.push(spans);
            continue;
        }
        let mut i = start;
        if let Some(eq) = find_unquoted_byte(bytes, start, b'=') {
            let key_end = line[start..eq].trim_end().len() + start;
            if key_end > start {
                spans.push(SyntaxSpan { range: start..key_end, kind: SyntaxKind::Property });
            }
            i = eq + 1;
        }
        scan_config_values(line, i, Some(b'#'), &mut spans);
        out.push(spans);
    }
    out
}


fn highlight_yaml(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = skip_ws(bytes, 0);
        if i >= bytes.len() {
            out.push(spans);
            continue;
        }
        if bytes[i] == b'#' {
            spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
            out.push(spans);
            continue;
        }
        if line[i..].starts_with("---") || line[i..].starts_with("...") {
            spans.push(SyntaxSpan { range: i..i + 3, kind: SyntaxKind::Keyword });
            out.push(spans);
            continue;
        }
        if bytes[i] == b'-' && bytes.get(i + 1).is_none_or(|b| *b == b' ') {
            i = skip_ws(bytes, i + 1);
        }
        if let Some(colon) = find_yaml_colon(bytes, i) {
            let key_end = line[i..colon].trim_end().len() + i;
            if key_end > i {
                spans.push(SyntaxSpan { range: i..key_end, kind: SyntaxKind::Property });
            }
            i = colon + 1;
        }
        scan_config_values(line, i, Some(b'#'), &mut spans);
        out.push(spans);
    }
    out
}


fn highlight_ini(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let start = skip_ws(bytes, 0);
        if start >= bytes.len() {
            out.push(spans);
            continue;
        }
        if matches!(bytes[start], b'#' | b';') {
            spans.push(SyntaxSpan { range: start..bytes.len(), kind: SyntaxKind::Comment });
            out.push(spans);
            continue;
        }
        if bytes[start] == b'[' {
            spans.push(SyntaxSpan { range: start..bytes.len(), kind: SyntaxKind::Type });
            out.push(spans);
            continue;
        }
        if let Some(sep) = find_unquoted_byte(bytes, start, b'=').or_else(|| find_unquoted_byte(bytes, start, b':')) {
            let key_end = line[start..sep].trim_end().len() + start;
            if key_end > start {
                spans.push(SyntaxSpan { range: start..key_end, kind: SyntaxKind::Property });
            }
            scan_config_values(line, sep + 1, Some(b'#'), &mut spans);
        }
        out.push(spans);
    }
    out
}


fn scan_config_values(line: &str, mut i: usize, comment_byte: Option<u8>, spans: &mut Vec<SyntaxSpan>) {
    let bytes = line.as_bytes();
    while i < bytes.len() {
        if comment_byte == Some(bytes[i]) && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
            break;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                let end = scan_quoted(bytes, i, bytes[i]);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::String });
                i = end;
            }
            b'&' | b'*' | b'!' if bytes.get(i + 1).is_some_and(|next| is_ident_start(*next)) => {
                let end = scan_ident(bytes, i + 1);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Attribute });
                i = end;
            }
            b if b.is_ascii_digit() && !bytes.get(i.wrapping_sub(1)).is_some_and(|prev| is_ident_continue(*prev)) => {
                let end = scan_number(bytes, i);
                spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                i = end;
            }
            b if is_ident_start(b) => {
                let end = scan_ident(bytes, i + 1);
                if matches!(&line[i..end], "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "True" | "False" | "None") {
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Constant });
                }
                i = end;
            }
            _ => i += char_len_at(line, i),
        }
    }
}


fn highlight_markup(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut in_comment = false;
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_comment {
                if let Some(rel) = line[i..].find("-->") {
                    let end = i + rel + 3;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                    in_comment = false;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    break;
                }
                continue;
            }
            if line[i..].starts_with("<!--") {
                if let Some(rel) = line[i + 4..].find("-->") {
                    let end = i + 4 + rel + 3;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    in_comment = true;
                    break;
                }
                continue;
            }
            if bytes[i] == b'<' {
                let tag_end = find_unquoted_byte(bytes, i + 1, b'>').map_or(bytes.len(), |pos| pos + 1);
                if line[i..].starts_with("<!") || line[i..].starts_with("<?") {
                    spans.push(SyntaxSpan { range: i..tag_end, kind: SyntaxKind::Attribute });
                } else {
                    let mut cursor = i + 1;
                    if bytes.get(cursor) == Some(&b'/') {
                        cursor += 1;
                    }
                    let name_start = cursor;
                    while cursor < tag_end && is_tag_char(bytes[cursor]) {
                        cursor += 1;
                    }
                    if cursor > name_start {
                        spans.push(SyntaxSpan { range: name_start..cursor, kind: SyntaxKind::Type });
                    }
                    while cursor < tag_end {
                        match bytes[cursor] {
                            b'"' | b'\'' => {
                                let end = scan_quoted(bytes, cursor, bytes[cursor]).min(tag_end);
                                spans.push(SyntaxSpan { range: cursor..end, kind: SyntaxKind::String });
                                cursor = end;
                            }
                            b if is_tag_char(b) => {
                                let attr_start = cursor;
                                while cursor < tag_end && is_tag_char(bytes[cursor]) {
                                    cursor += 1;
                                }
                                let after = skip_ws(bytes, cursor);
                                if bytes.get(after) == Some(&b'=') {
                                    spans.push(SyntaxSpan { range: attr_start..cursor, kind: SyntaxKind::Property });
                                }
                            }
                            _ => cursor += char_len_at(line, cursor),
                        }
                    }
                }
                i = tag_end;
                continue;
            }
            i += char_len_at(line, i);
        }
        out.push(spans);
    }
    out
}


fn highlight_markdown(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut in_fence = false;
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let trimmed = line.trim_start();
        let lead = line.len() - trimmed.len();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push(vec![SyntaxSpan { range: lead..line.len(), kind: SyntaxKind::Attribute }]);
            continue;
        }
        if in_fence {
            out.push(vec![SyntaxSpan { range: 0..line.len(), kind: SyntaxKind::String }]);
            continue;
        }
        if trimmed.starts_with('#') {
            out.push(vec![SyntaxSpan { range: lead..line.len(), kind: SyntaxKind::Keyword }]);
            continue;
        }
        if trimmed.starts_with('>') {
            out.push(vec![SyntaxSpan { range: lead..line.len(), kind: SyntaxKind::Comment }]);
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                if let Some(rel) = line[i + 1..].find('`') {
                    let end = i + 1 + rel + 1;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::String });
                    i = end;
                    continue;
                }
            }
            i += char_len_at(line, i);
        }
        out.push(spans);
    }
    out
}


fn highlight_diff(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    lines
        .iter()
        .map(|range| {
            let line = text.get(range.clone()).unwrap_or("");
            if line.is_empty() || line.len() > MAX_LINE_BYTES {
                return Vec::new();
            }
            let kind = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") || line.starts_with("index ") {
                Some(SyntaxKind::Keyword)
            } else if line.starts_with("@@") {
                Some(SyntaxKind::Attribute)
            } else if line.starts_with('+') {
                Some(SyntaxKind::String)
            } else if line.starts_with('-') {
                Some(SyntaxKind::Constant)
            } else {
                None
            };
            kind.into_iter().map(|kind| SyntaxSpan { range: 0..line.len(), kind }).collect()
        })
        .collect()
}


fn highlight_css(text: &str, lines: &[Range<usize>]) -> Vec<Vec<SyntaxSpan>> {
    let mut in_block = false;
    let mut out = Vec::with_capacity(lines.len());
    for range in lines {
        let line = text.get(range.clone()).unwrap_or("");
        if line.len() > MAX_LINE_BYTES {
            out.push(Vec::new());
            continue;
        }
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_block {
                if let Some(rel) = line[i..].find("*/") {
                    let end = i + rel + 2;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                    in_block = false;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    break;
                }
                continue;
            }
            if line[i..].starts_with("/*") {
                if let Some(rel) = line[i + 2..].find("*/") {
                    let end = i + 2 + rel + 2;
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Comment });
                    i = end;
                } else {
                    spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                    in_block = true;
                    break;
                }
                continue;
            }
            if line[i..].starts_with("//") {
                spans.push(SyntaxSpan { range: i..bytes.len(), kind: SyntaxKind::Comment });
                break;
            }
            match bytes[i] {
                b'"' | b'\'' => {
                    let end = scan_quoted(bytes, i, bytes[i]);
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::String });
                    i = end;
                }
                b'@' if bytes.get(i + 1).is_some_and(|next| is_ident_start(*next)) => {
                    let end = scan_css_ident(bytes, i + 1);
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Keyword });
                    i = end;
                }
                b'#' if bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit) => {
                    let mut end = i + 1;
                    while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                        end += 1;
                    }
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                    i = end;
                }
                b if b.is_ascii_digit() => {
                    let mut end = scan_number(bytes, i);
                    while end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'%') {
                        end += 1;
                    }
                    spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Number });
                    i = end;
                }
                b if is_ident_start(b) || b == b'-' => {
                    let end = scan_css_ident(bytes, i + 1);
                    let after = skip_ws(bytes, end);
                    if bytes.get(after) == Some(&b':') && bytes.get(after + 1) != Some(&b':') {
                        spans.push(SyntaxSpan { range: i..end, kind: SyntaxKind::Property });
                    }
                    i = end;
                }
                _ => i += char_len_at(line, i),
            }
        }
        out.push(spans);
    }
    out
}


fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}


fn find_unquoted_byte(bytes: &[u8], start: usize, needle: u8) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = scan_quoted(bytes, i, bytes[i]),
            b if b == needle => return Some(i),
            _ => i += 1,
        }
    }
    None
}


fn find_yaml_colon(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = scan_quoted(bytes, i, bytes[i]),
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return None,
            b':' if bytes.get(i + 1).is_none_or(|b| *b == b' ' || *b == b'\t') => return Some(i),
            _ => i += 1,
        }
    }
    None
}


fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && quote != b'\'' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}


fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.')) {
        i += 1;
    }
    i
}


fn scan_ident(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}


fn scan_css_ident(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (is_ident_continue(bytes[i]) || bytes[i] == b'-') {
        i += 1;
    }
    i
}


fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}


fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}


fn is_tag_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')
}


fn char_len_at(text: &str, index: usize) -> usize {
    text[index..].chars().next().map_or(1, char::len_utf8)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::split_lines;


    fn tokens(language: &str, text: &str) -> Vec<Vec<(String, SyntaxKind)>> {
        let lines = split_lines(text);
        let highlighted = highlight(language, text, &lines);
        assert_eq!(highlighted.lines.len(), lines.len());
        highlighted
            .lines
            .iter()
            .zip(lines.iter())
            .map(|(spans, range)| {
                let line = &text[range.clone()];
                let mut prev_end = 0;
                spans
                    .iter()
                    .map(|span| {
                        assert!(span.range.start >= prev_end, "overlapping spans in {language}: {spans:?}");
                        assert!(span.range.start < span.range.end && span.range.end <= line.len());
                        assert!(line.is_char_boundary(span.range.start) && line.is_char_boundary(span.range.end));
                        prev_end = span.range.end;
                        (line[span.range.clone()].to_string(), span.kind)
                    })
                    .collect()
            })
            .collect()
    }


    #[test]
    fn every_tree_sitter_highlight_query_compiles() {
        for id in [
            GrammarId::C,
            GrammarId::Cpp,
            GrammarId::Rust,
            GrammarId::Python,
            GrammarId::JavaScript,
            GrammarId::TypeScript,
            GrammarId::Tsx,
            GrammarId::Go,
            GrammarId::Java,
            GrammarId::CSharp,
        ] {
            assert!(compiled_query(id).is_some(), "highlight query for {id:?} failed to compile");
        }
    }


    #[test]
    fn plain_text_produces_no_highlights() {
        let text = "fn main() { /* not highlighted */ }\n";
        assert_eq!(tokens("Plain text", text), vec![Vec::new()]);
    }


    #[test]
    fn rust_highlights_keywords_types_functions_strings_numbers_and_comments() {
        let text = "// comment\n#[inline]\nfn add(x: i32) -> i32 {\n    let s = \"hi\";\n    x + 42\n}\n";
        let result = tokens("Rust", text);
        assert_eq!(result[0], vec![("// comment".to_string(), SyntaxKind::Comment)]);
        assert!(result[1].iter().any(|(text, kind)| text.contains("inline") && *kind == SyntaxKind::Attribute));
        assert!(result[2].iter().any(|(text, kind)| text == "fn" && *kind == SyntaxKind::Keyword));
        assert!(result[2].iter().any(|(text, kind)| text == "add" && *kind == SyntaxKind::Function));
        assert!(result[2].iter().any(|(text, kind)| text == "i32" && *kind == SyntaxKind::Type));
        assert!(result[3].iter().any(|(text, kind)| text == "\"hi\"" && *kind == SyntaxKind::String));
        assert!(result[4].iter().any(|(text, kind)| text == "42" && *kind == SyntaxKind::Number));
    }


    #[test]
    fn tree_sitter_languages_produce_valid_highlights() {
        let samples = [
            ("C", "/* c */\nint main(void) { return 0; }\n"),
            ("C++", "class S { int f() { return 1; } };\n"),
            ("Python", "# hi\ndef f(x):\n    return \"ok\"\n"),
            ("JavaScript", "function f(x) { return `hi ${x}`; }\n"),
            ("TypeScript", "export const f = (x: number): string => \"ok\";\n"),
            ("Go", "package main\nfunc main() { println(\"hi\") }\n"),
            ("Java", "class A { void f() { int n = 1; } }\n"),
            ("C#", "class A { void F() { var s = \"hi\"; } }\n"),
        ];
        for (language, text) in samples {
            let result = tokens(language, text);
            assert!(result.iter().any(|line| !line.is_empty()), "{language} should produce syntax spans");
        }
    }


    #[test]
    fn fallback_lexers_highlight_structured_and_script_languages() {
        let json = "{\"name\": \"kdiff4\", \"count\": 3, \"ok\": true}\n";
        let json_tokens = tokens("JSON", json);
        assert!(json_tokens[0].contains(&("\"name\"".to_string(), SyntaxKind::Property)));
        assert!(json_tokens[0].contains(&("\"kdiff4\"".to_string(), SyntaxKind::String)));
        assert!(json_tokens[0].contains(&("3".to_string(), SyntaxKind::Number)));
        assert!(json_tokens[0].contains(&("true".to_string(), SyntaxKind::Constant)));

        let toml = "[view]\nsyntax = true # on\n";
        let toml_tokens = tokens("TOML", toml);
        assert_eq!(toml_tokens[0], vec![("[view]".to_string(), SyntaxKind::Type)]);
        assert!(toml_tokens[1].contains(&("syntax".to_string(), SyntaxKind::Property)));
        assert!(toml_tokens[1].contains(&("true".to_string(), SyntaxKind::Constant)));
        assert!(toml_tokens[1].contains(&("# on".to_string(), SyntaxKind::Comment)));

        let yaml = "key: \"val\" # c\n";
        let yaml_tokens = tokens("YAML", yaml);
        assert!(yaml_tokens[0].contains(&("key".to_string(), SyntaxKind::Property)));
        assert!(yaml_tokens[0].contains(&("\"val\"".to_string(), SyntaxKind::String)));
        assert!(yaml_tokens[0].contains(&("# c".to_string(), SyntaxKind::Comment)));

        let xml = "<!-- note -->\n<tag attr=\"1\">body</tag>\n";
        let xml_tokens = tokens("XML", xml);
        assert_eq!(xml_tokens[0], vec![("<!-- note -->".to_string(), SyntaxKind::Comment)]);
        assert!(xml_tokens[1].contains(&("tag".to_string(), SyntaxKind::Type)));
        assert!(xml_tokens[1].contains(&("attr".to_string(), SyntaxKind::Property)));
        assert!(xml_tokens[1].contains(&("\"1\"".to_string(), SyntaxKind::String)));

        let sql = "SELECT id FROM users WHERE active = true -- ok\n";
        let sql_tokens = tokens("SQL", sql);
        assert!(sql_tokens[0].contains(&("SELECT".to_string(), SyntaxKind::Keyword)));
        assert!(sql_tokens[0].contains(&("true".to_string(), SyntaxKind::Constant)));
        assert!(sql_tokens[0].contains(&("-- ok".to_string(), SyntaxKind::Comment)));

        let md = "# Title\nUse `code` here\n";
        let md_tokens = tokens("Markdown", md);
        assert_eq!(md_tokens[0], vec![("# Title".to_string(), SyntaxKind::Keyword)]);
        assert_eq!(md_tokens[1], vec![("`code`".to_string(), SyntaxKind::String)]);
    }


    #[test]
    fn multiline_comments_and_multibyte_utf8_stay_on_char_boundaries() {
        let rust = "/* café\n   naïve */\nlet s = \"héllo\";\n";
        let result = tokens("Rust", rust);
        assert_eq!(result[0], vec![("/* café".to_string(), SyntaxKind::Comment)]);
        assert_eq!(result[1], vec![("   naïve */".to_string(), SyntaxKind::Comment)]);
        assert!(result[2].contains(&("\"héllo\"".to_string(), SyntaxKind::String)));
    }
}
