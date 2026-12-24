//! Shared tree-sitter grammar selection, parsing and per-session parse tree cache.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, PoisonError};
#[cfg(test)]
use std::sync::{Arc, Condvar};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use kdiff4_protocol::Document;
use tree_sitter::{Language, Node, Parser, Tree};


/// Tree-sitter grammar identifier shared by syntax highlighting, folding and heuristic extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrammarId {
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


/// A parsed tree-sitter syntax tree paired with the grammar that produced it.
#[derive(Debug, Clone)]
pub(crate) struct ParsedTree {
    pub grammar: GrammarId,
    pub tree: Tree,
}


#[derive(Debug, Clone, PartialEq, Eq)]
struct ParseKey {
    language: String,
    byte_len: usize,
    content_hash: u64,
}


impl ParseKey {
    fn new(language: &str, text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            language: language.to_string(),
            byte_len: text.len(),
            content_hash: hasher.finish(),
        }
    }
}


#[derive(Debug)]
struct CachedParse {
    key: ParseKey,
    parsed: ParsedTree,
}


#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<Document, CachedParse>,
    invalidations: HashMap<Document, u64>,
    clear_generation: u64,
}


#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ParseGate {
    entered: (Mutex<bool>, Condvar),
    release: (Mutex<bool>, Condvar),
}


#[cfg(test)]
impl ParseGate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: (Mutex::new(false), Condvar::new()),
            release: (Mutex::new(false), Condvar::new()),
        })
    }


    pub(crate) fn wait_entered(&self) {
        let (lock, cvar) = &self.entered;
        let mut entered = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*entered {
            entered = cvar.wait(entered).unwrap_or_else(PoisonError::into_inner);
        }
    }


    pub(crate) fn release(&self) {
        let (lock, cvar) = &self.release;
        let mut release = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *release = true;
        cvar.notify_all();
    }


    fn block(&self) {
        {
            let (lock, cvar) = &self.entered;
            let mut entered = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *entered = true;
            cvar.notify_all();
        }
        let (lock, cvar) = &self.release;
        let mut release = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*release {
            release = cvar.wait(release).unwrap_or_else(PoisonError::into_inner);
        }
    }
}


/// Per-session cache of tree-sitter parse trees keyed by document and content signature.
#[derive(Debug, Default)]
pub(crate) struct ParseCache {
    state: Mutex<CacheState>,
    #[cfg(test)]
    parse_count: AtomicUsize,
    #[cfg(test)]
    gate: Mutex<Option<Arc<ParseGate>>>,
}


impl ParseCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }


    /// Returns a cloned cached parse tree for `document` if `(language, byte_len, content_hash)` matches; otherwise parses without holding the cache lock and stores the result if the entry was not invalidated meanwhile.
    pub(crate) fn get_or_parse(&self, document: Document, language: &str, text: &str) -> Option<ParsedTree> {
        if !supports(language) {
            return None;
        }
        let key = ParseKey::new(language, text);
        let (clear_gen, doc_gen) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get(&document)
                && entry.key == key
            {
                return Some(entry.parsed.clone());
            }
            (state.clear_generation.clone(), state.invalidations.get(&document).cloned().unwrap_or(0))
        };
        #[cfg(test)]
        {
            self.parse_count.fetch_add(1, Ordering::Relaxed);
            let gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
            if let Some(gate) = gate {
                gate.block();
            }
        }
        let parsed = parse(language, text)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.clear_generation == clear_gen && state.invalidations.get(&document).cloned().unwrap_or(0) == doc_gen {
            state.entries.insert(document, CachedParse { key, parsed: parsed.clone() });
        }
        Some(parsed)
    }


    pub(crate) fn invalidate(&self, document: Document) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.remove(&document);
        *state.invalidations.entry(document).or_default() += 1;
    }


    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.clear();
        state.invalidations.clear();
        state.clear_generation += 1;
    }


    #[cfg(test)]
    pub(crate) fn parse_count(&self) -> usize {
        self.parse_count.load(Ordering::Relaxed)
    }


    #[cfg(test)]
    pub(crate) fn set_gate(&self, gate: Option<Arc<ParseGate>>) {
        *self.gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }
}


/// The grammars to try for `language`, best first. A C header may hold C++, and a TypeScript file may hold TSX, so each falls back when the first grammar sees errors.
pub(crate) fn grammar_ids(language: &str) -> &'static [GrammarId] {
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


/// Whether a tree-sitter grammar is available for `language`.
pub(crate) fn supports(language: &str) -> bool {
    !grammar_ids(language).is_empty()
}


/// Returns the tree-sitter `Language` for `grammar`.
pub(crate) fn grammar_language(grammar: GrammarId) -> Language {
    match grammar {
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


/// Parses `text` with the best-fitting tree-sitter grammar for `language`. Returns `None` if `language` is unsupported or no grammar could parse `text`.
pub(crate) fn parse(language: &str, text: &str) -> Option<ParsedTree> {
    let ids = grammar_ids(language);
    if ids.is_empty() {
        return None;
    }
    let mut best: Option<(Tree, GrammarId)> = None;
    for id in ids.iter().cloned() {
        let mut parser = Parser::new();
        if parser.set_language(&grammar_language(id)).is_err() {
            log::warn!("parsed: the tree-sitter grammar for {language} ({id:?}) does not fit the tree-sitter library");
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
    best.map(|(tree, grammar)| ParsedTree { grammar, tree })
}


/// Parses `text` for `language` and returns its tree-sitter syntax error count, or `None` if unsupported.
pub(crate) fn error_count_in_text(language: &str, text: &str) -> Option<usize> {
    parse(language, text).map(|parsed| error_count(parsed.tree.root_node()))
}


fn error_count(node: Node) -> usize {
    if !node.has_error() {
        return 0;
    }
    let mut cursor = node.walk();
    let own = usize::from(node.is_error() || node.is_missing());
    own + node.children(&mut cursor).map(error_count).sum::<usize>()
}


#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn cache_hits_return_cloned_tree_without_reparsing() {
        let cache = ParseCache::new();
        let text = "fn add(a: i32, b: i32) -> i32 { a + b }\n";
        let first = cache.get_or_parse(Document::A, "Rust", text).expect("Test: Rust parses");
        let second = cache.get_or_parse(Document::A, "Rust", text).expect("Test: Rust cache hit");
        assert_eq!(cache.parse_count(), 1);
        assert_eq!(first.grammar, second.grammar);
        assert_eq!(first.tree.root_node().kind(), second.tree.root_node().kind());
    }


    #[test]
    fn cache_misses_on_content_or_language_mismatch() {
        let cache = ParseCache::new();
        let text1 = "int f() { return 1; }\n";
        let text2 = "int f() { return 2; }\n";
        let _ = cache.get_or_parse(Document::A, "C", text1).expect("Test: C parses");
        assert_eq!(cache.parse_count(), 1);
        let _ = cache.get_or_parse(Document::A, "C", text2).expect("Test: C reparses on hash mismatch");
        assert_eq!(cache.parse_count(), 2);
        let _ = cache.get_or_parse(Document::A, "C++", text2).expect("Test: C++ reparses on language mismatch");
        assert_eq!(cache.parse_count(), 3);
    }


    #[test]
    fn invalidate_and_clear_drop_cached_entries() {
        let cache = ParseCache::new();
        let text = "fn f() {}\n";
        let _ = cache.get_or_parse(Document::A, "Rust", text).expect("Test: A parses");
        let _ = cache.get_or_parse(Document::B, "Rust", text).expect("Test: B parses");
        assert_eq!(cache.parse_count(), 2);

        cache.invalidate(Document::A);
        let _ = cache.get_or_parse(Document::A, "Rust", text).expect("Test: A reparses");
        let _ = cache.get_or_parse(Document::B, "Rust", text).expect("Test: B stays cached");
        assert_eq!(cache.parse_count(), 3);

        cache.clear();
        let _ = cache.get_or_parse(Document::A, "Rust", text).expect("Test: A reparses after clear");
        let _ = cache.get_or_parse(Document::B, "Rust", text).expect("Test: B reparses after clear");
        assert_eq!(cache.parse_count(), 5);
    }


    #[test]
    fn fallback_selects_cpp_for_c_classes_and_tsx_for_jsx_in_typescript() {
        let cpp_header = "class Widget {\npublic:\n    int size() const { return 1; }\n};\n";
        let parsed_c = parse("C", cpp_header).expect("Test: C fallback parses");
        assert_eq!(parsed_c.grammar, GrammarId::Cpp);

        let tsx = "export function Badge({ label }: { label: string }) {\n    return <span>{label}</span>;\n}\n";
        let parsed_ts = parse("TypeScript", tsx).expect("Test: TypeScript fallback parses");
        assert_eq!(parsed_ts.grammar, GrammarId::Tsx);

        let plain_c = "int add(int a, int b) { return a + b; }\n";
        let parsed_plain_c = parse("C", plain_c).expect("Test: plain C parses");
        assert_eq!(parsed_plain_c.grammar, GrammarId::C);
    }


    #[test]
    fn unsupported_language_returns_none_without_incrementing_parse_count() {
        let cache = ParseCache::new();
        assert!(!supports("Plain text"));
        assert!(cache.get_or_parse(Document::A, "Plain text", "hello\n").is_none());
        assert_eq!(cache.parse_count(), 0);
    }


    #[test]
    fn invalidate_during_parse_prevents_stale_reinsertion() {
        let cache = Arc::new(ParseCache::new());
        let gate = ParseGate::new();
        cache.set_gate(Some(gate.clone()));
        let worker_cache = cache.clone();
        let handle = std::thread::spawn(move || {
            worker_cache.get_or_parse(Document::D, "Rust", "fn old() {}\n")
        });
        gate.wait_entered();
        cache.invalidate(Document::D);
        gate.release();
        let _ = handle.join().expect("Test: worker finished");
        cache.set_gate(None);
        assert_eq!(cache.parse_count(), 1);
        let _ = cache.get_or_parse(Document::D, "Rust", "fn old() {}\n").expect("Test: reparses after invalidation");
        assert_eq!(cache.parse_count(), 2);
    }
}
