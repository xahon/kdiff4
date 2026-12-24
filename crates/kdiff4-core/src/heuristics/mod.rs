//! Heuristics Alignment: finds the functions, methods, types and blocks of the source documents and pairs them across the documents, so they can be aligned as manual alignments.

pub(crate) mod extract;
pub(crate) mod matching;

use std::ops::Range;

use kdiff4_protocol::{EntityKind, Extractor, HeuristicOptions, MatchStage};

use crate::error::CoreError;
use crate::parsed::{self, ParsedTree};


/// One alignment Heuristics Alignment found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposed {
    pub kind: EntityKind,
    /// Per document, the qualified name of its entity, or `None` where it has an anchor.
    pub names: Vec<Option<String>>,
    pub parts: Vec<Range<usize>>,
    pub stage: MatchStage,
    /// The index in the list of the alignment whose entities hold these.
    pub parent: Option<usize>,
}


/// The text of one source document and the byte ranges of its lines.
pub struct DocumentLines<'a> {
    pub text: &'a str,
    pub lines: &'a [Range<usize>],
}


/// The alignments Heuristics Alignment finds in `documents` of `language`, depth-first by position in the first document, and how many entities each document has at any depth. With `within`, one range of lines per document, only the entities inside those ranges are paired; when each document has a single one there, its children are paired instead, and so on down. Blocks are always looked for then.
#[allow(dead_code)]
pub fn propose(language: &str, documents: &[DocumentLines<'_>], options: &HeuristicOptions, within: Option<&[Range<usize>]>) -> Result<(Vec<Proposed>, Vec<usize>), CoreError> {
    propose_with_trees(language, documents, &[], options, within)
}


/// An error if the extractor of `options` can't parse `language`.
pub(crate) fn check_language(options: &HeuristicOptions, language: &str) -> Result<(), CoreError> {
    if extract::supports(options.extractor.clone(), language) {
        Ok(())
    } else {
        Err(CoreError::UnsupportedLanguage { language: language.to_string() })
    }
}


/// Like `propose`, reusing pre-parsed tree-sitter syntax trees from `trees` when provided for matching indices.
pub(crate) fn propose_with_trees(
    language: &str,
    documents: &[DocumentLines<'_>],
    trees: &[Option<ParsedTree>],
    options: &HeuristicOptions,
    within: Option<&[Range<usize>]>,
) -> Result<(Vec<Proposed>, Vec<usize>), CoreError> {
    propose_with_trees_and_ai(language, documents, trees, options, within, None)
}


/// Like `propose_with_trees`, optionally calling `ai_pair` on entities left unmatched after the deterministic stages.
pub(crate) fn propose_with_trees_and_ai(
    language: &str,
    documents: &[DocumentLines<'_>],
    trees: &[Option<ParsedTree>],
    options: &HeuristicOptions,
    within: Option<&[Range<usize>]>,
    ai_pair: Option<&matching::AiPairer<'_>>,
) -> Result<(Vec<Proposed>, Vec<usize>), CoreError> {
    check_language(options, language)?;
    let kinds: Vec<EntityKind> = [
        (options.functions, EntityKind::Function),
        (options.methods, EntityKind::Method),
        (options.types, EntityKind::Type),
        (options.blocks || within.is_some(), EntityKind::Block),
    ]
    .into_iter()
    .filter(|(wanted, _)| *wanted)
    .map(|(_, kind)| kind)
    .collect();
    let mut entities: Vec<Vec<extract::Entity>> = documents
        .iter()
        .enumerate()
        .map(|(index, document)| {
            if options.extractor == Extractor::TreeSitter
                && let Some(Some(tree)) = trees.get(index)
            {
                return extract::extract_from_tree(tree, document.text, document.lines, &kinds, false);
            }
            extract::extract(options.extractor.clone(), language, document.text, document.lines, &kinds).unwrap_or_default()
        })
        .collect();
    if let Some(parts) = within {
        entities = scoped(entities, parts);
    }
    let found = entities.iter().map(|entities| count(entities)).collect();
    let proposed = matching::align_with_ai(&entities, options, ai_pair)
        .into_iter()
        .map(|aligned| Proposed {
            kind: aligned.kind,
            names: aligned.names,
            parts: aligned.parts,
            stage: aligned.stage,
            parent: aligned.parent,
        })
        .collect();
    Ok((proposed, found))
}


/// The functions, methods, types and blocks of one document of `language` at every depth, each as the lines from its header to its closing line, sorted by start. `None` when the tree-sitter extractor can't parse `language`.
#[allow(dead_code)]
pub fn entity_spans(language: &str, document: &DocumentLines<'_>) -> Option<Vec<Range<usize>>> {
    let parsed = parsed::parse(language, document.text)?;
    Some(entity_spans_with_tree(&parsed, document))
}


/// Like `entity_spans`, walking a pre-parsed tree-sitter syntax tree with `spans_only` enabled.
pub(crate) fn entity_spans_with_tree(parsed: &ParsedTree, document: &DocumentLines<'_>) -> Vec<Range<usize>> {
    let kinds = [EntityKind::Function, EntityKind::Method, EntityKind::Type, EntityKind::Block];
    let entities = extract::extract_from_tree(parsed, document.text, document.lines, &kinds, true);
    let mut spans = Vec::new();
    collect_spans(&entities, &mut spans);
    spans.sort_by_key(|span: &Range<usize>| (span.start.clone(), std::cmp::Reverse(span.end.clone())));
    spans
}


/// The lines of the innermost function or method of one document of `language` that holds `line`, from its leading comments to its closing line; `None` when no function holds it.
pub fn function_at(language: &str, document: &DocumentLines<'_>, line: usize) -> Result<Option<Range<usize>>, CoreError> {
    if !extract::supports(Extractor::TreeSitter, language) {
        return Err(CoreError::UnsupportedLanguage { language: language.to_string() });
    }
    Ok(parsed::parse(language, document.text).and_then(|parsed| function_at_with_tree(&parsed, document, line)))
}


/// Like `function_at`, walking a pre-parsed tree-sitter syntax tree with `spans_only` enabled.
pub(crate) fn function_at_with_tree(parsed: &ParsedTree, document: &DocumentLines<'_>, line: usize) -> Option<Range<usize>> {
    let kinds = [EntityKind::Function, EntityKind::Method];
    let entities = extract::extract_from_tree(parsed, document.text, document.lines, &kinds, true);
    innermost(&entities, line)
}


fn innermost(entities: &[extract::Entity], line: usize) -> Option<Range<usize>> {
    let entity = entities.iter().find(|entity| entity.lines.contains(&line))?;
    innermost(&entity.children, line).or_else(|| Some(entity.lines.clone()))
}


fn collect_spans(entities: &[extract::Entity], spans: &mut Vec<Range<usize>>) {
    for entity in entities {
        spans.push(entity.header.clone()..entity.lines.end.clone());
        collect_spans(&entity.children, spans);
    }
}


fn count(entities: &[extract::Entity]) -> usize {
    entities.iter().map(|entity| 1 + count(&entity.children)).sum()
}


/// The outermost entities inside `parts` per document, replaced by their children while every document has exactly one. A single block without children stays, since nothing is inside it to pair.
fn scoped(entities: Vec<Vec<extract::Entity>>, parts: &[Range<usize>]) -> Vec<Vec<extract::Entity>> {
    let mut candidates: Vec<Vec<extract::Entity>> = entities.iter().zip(parts.iter()).map(|(entities, part)| inside(entities, part)).collect();
    while candidates.iter().all(|candidates| candidates.len() == 1) && !candidates.iter().all(|candidates| candidates[0].kind == EntityKind::Block && candidates[0].children.is_empty()) {
        candidates = candidates.into_iter().map(|mut candidates| candidates.remove(0).children).collect();
    }
    candidates
}


fn inside(entities: &[extract::Entity], part: &Range<usize>) -> Vec<extract::Entity> {
    entities
        .iter()
        .flat_map(|entity| {
            if part.start <= entity.lines.start && entity.lines.end <= part.end {
                vec![entity.clone()]
            } else if entity.lines.start < part.end && part.start < entity.lines.end {
                inside(&entity.children, part)
            } else {
                Vec::new()
            }
        })
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::split_lines;

    const CODE: &str = "int top() { return 0; }

// Does things.
struct S {
    int f(int a)
    {
        return a;
    }
};
";

    fn function(language: &str, text: &str, line: usize) -> Result<Option<Range<usize>>, CoreError> {
        let lines = split_lines(text);
        function_at(language, &DocumentLines { text, lines: &lines }, line)
    }


    #[test]
    fn the_signature_body_and_closing_line_give_the_whole_method() {
        for line in 4..8 {
            assert_eq!(function("C++", CODE, line).unwrap(), Some(4..8), "line {line}");
        }
        assert_eq!(function("C++", CODE, 0).unwrap(), Some(0..1));
    }


    #[test]
    fn lines_outside_every_function_give_none() {
        for line in [1, 2, 3, 8, 9] {
            assert_eq!(function("C++", CODE, line).unwrap(), None, "line {line}");
        }
    }


    #[test]
    fn the_leading_comments_belong_to_the_function() {
        let text = "// Adds.
// Really.
int add(int a, int b) {
    return a + b;
}
";
        assert_eq!(function("C", text, 0).unwrap(), Some(0..5));
        assert_eq!(function("C", text, 4).unwrap(), Some(0..5));
    }


    #[test]
    fn function_at_works_for_rust_and_python() {
        let rust = "/// Adds.\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        assert_eq!(function("Rust", rust, 0).unwrap(), Some(0..4));
        assert_eq!(function("Rust", rust, 2).unwrap(), Some(0..4));
        let python = "@staticmethod\ndef greet():\n    return 'hi'\n";
        assert_eq!(function("Python", python, 0).unwrap(), Some(0..3));
        assert_eq!(function("Python", python, 2).unwrap(), Some(0..3));
    }


    #[test]
    fn a_language_the_extractor_cannot_parse_is_rejected() {
        assert!(matches!(function("Plain Text", "x
", 0), Err(CoreError::UnsupportedLanguage { .. })));
    }
}
