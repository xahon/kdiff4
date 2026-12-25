use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use kdiff4_protocol::MatchStage;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AiError, AiService};
use crate::heuristics::extract::Entity;

const MAX_UNMATCHED_PER_SIDE: usize = 40;
const MAX_BODY_LINES: usize = 12;
const SYSTEM_PROMPT: &str = "You are a code alignment engine. Match entities from LEFT and RIGHT that represent the same logical entity (including renamed functions, refactored signatures, or moved methods/blocks). Only pair entities with the EXACT same kind (function with function, method with method, type with type, block with block). Each index may appear at most once per side. Omit entities that have no clear counterpart. Return ONLY valid JSON matching the schema.";


#[derive(Deserialize)]
struct PairListResponse {
    pairs: Vec<PairEntry>,
}


#[derive(Deserialize)]
struct PairEntry {
    left: usize,
    right: usize,
}


/// Pairs the entities the other stages leave unmatched with the local AI model, and remembers what it could not do.
pub(crate) struct AiPairing<'a> {
    ai: &'a AiService,
    endpoint: &'a str,
    language: &'a str,
    cancel: &'a AtomicBool,
    failure: RefCell<Option<AiError>>,
    left_out: Cell<usize>,
}


impl<'a> AiPairing<'a> {
    pub(crate) fn new(ai: &'a AiService, endpoint: &'a str, language: &'a str, cancel: &'a AtomicBool) -> AiPairing<'a> {
        AiPairing { ai, endpoint, language, cancel, failure: RefCell::new(None), left_out: Cell::new(0) }
    }

    /// Pairs free entities of the same `EntityKind` across two documents. After a failure that would repeat, the model is not asked again.
    pub(crate) fn pair(&self, left: &[Entity], free_left: &[bool], right: &[Entity], free_right: &[bool]) -> Vec<(usize, usize, MatchStage)> {
        if matches!(*self.failure.borrow(), Some(AiError::Unavailable(_) | AiError::DownloadNeeded(_) | AiError::Canceled)) {
            return Vec::new();
        }
        let left_indices = self.candidates(left, free_left, right, free_right);
        let right_indices = self.candidates(right, free_right, left, free_left);
        if left_indices.is_empty() || right_indices.is_empty() {
            return Vec::new();
        }
        let user = build_prompt(self.language, left, &left_indices, right, &right_indices);
        let answer = self
            .ai
            .chat_json(self.endpoint, SYSTEM_PROMPT, &[&user], "entity_alignment", pairs_schema(), self.cancel)
            .and_then(|raw| validate_pairs(&raw, left, free_left, right, free_right));
        answer.unwrap_or_else(|error| {
            log::warn!("ai align: {error}");
            *self.failure.borrow_mut() = Some(error);
            Vec::new()
        })
    }

    /// The free entities that have a free entity of their kind on the other side, at most `MAX_UNMATCHED_PER_SIDE`.
    fn candidates(&self, own: &[Entity], free_own: &[bool], other: &[Entity], free_other: &[bool]) -> Vec<usize> {
        let is_free = |free: &[bool], index: usize| free.get(index).copied().unwrap_or(false);
        let mut found: Vec<usize> = (0..own.len())
            .filter(|index| is_free(free_own, *index) && other.iter().enumerate().any(|(other_index, entity)| is_free(free_other, other_index) && entity.kind == own[*index].kind))
            .collect();
        self.left_out.set(self.left_out.get() + found.len().saturating_sub(MAX_UNMATCHED_PER_SIDE));
        found.truncate(MAX_UNMATCHED_PER_SIDE);
        found
    }

    /// What the user should know about the pairs AI did not find.
    pub(crate) fn notice(&self) -> Option<String> {
        if let Some(error) = self.failure.borrow().as_ref() {
            return Some(format!("AI did not check every entity: {error}"));
        }
        let left_out = self.left_out.get();
        (left_out > 0).then(|| format!("AI did not check {left_out} entities: it is asked about at most {MAX_UNMATCHED_PER_SIDE} at a time."))
    }
}


fn pairs_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pairs": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "left": { "type": "integer" },
                        "right": { "type": "integer" }
                    },
                    "required": ["left", "right"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["pairs"],
        "additionalProperties": false
    })
}


fn build_prompt(language: &str, left: &[Entity], left_indices: &[usize], right: &[Entity], right_indices: &[usize]) -> String {
    let mut prompt = format!("Language: {language}\n\nMatch corresponding entities by index.\n\nLEFT:\n");
    for index in left_indices {
        format_entity(&mut prompt, *index, &left[*index]);
    }
    prompt.push_str("\nRIGHT:\n");
    for index in right_indices {
        format_entity(&mut prompt, *index, &right[*index]);
    }
    prompt
}


fn format_entity(out: &mut String, index: usize, entity: &Entity) {
    out.push_str(&format!(
        "[{}] kind={:?} name={} signature={}\n",
        index, entity.kind, entity.name, entity.signature
    ));
    if !entity.body.is_empty() {
        out.push_str("  body:\n");
        for line in entity.body.iter().take(MAX_BODY_LINES) {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
}


/// Strictly validates AI-returned pairs: in bounds, both still free, identical `EntityKind`, and 1-to-1.
pub(crate) fn validate_pairs(raw: &str, left: &[Entity], free_left: &[bool], right: &[Entity], free_right: &[bool]) -> Result<Vec<(usize, usize, MatchStage)>, AiError> {
    let cleaned = strip_code_fences(raw);
    let parsed: PairListResponse = serde_json::from_str(&cleaned).map_err(|error| AiError::BadAnswer(format!("the model did not answer with a list of pairs: {error}")))?;
    let mut used_left = HashSet::new();
    let mut used_right = HashSet::new();
    let mut accepted = Vec::new();
    for pair in parsed.pairs {
        let Some(left_entity) = left.get(pair.left) else { continue };
        let Some(right_entity) = right.get(pair.right) else { continue };
        if !free_left.get(pair.left).copied().unwrap_or(false) || !free_right.get(pair.right).copied().unwrap_or(false) {
            continue;
        }
        if left_entity.kind != right_entity.kind {
            continue;
        }
        if !used_left.insert(pair.left) || !used_right.insert(pair.right) {
            continue;
        }
        accepted.push((pair.left, pair.right, MatchStage::Ai));
    }
    Ok(accepted)
}


fn strip_code_fences(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map_or(rest, |idx| &rest[idx + 1..]);
        let body = after_lang.strip_suffix("```").unwrap_or(after_lang);
        body.trim().to_string()
    } else {
        trimmed.to_string()
    }
}


#[cfg(test)]
mod tests {
    use kdiff4_protocol::EntityKind;

    use super::*;

    fn entity(kind: EntityKind, name: &str, body: &[&str]) -> Entity {
        Entity {
            kind,
            name: name.to_string(),
            signature: format!("fn {name}()"),
            lines: 0..3,
            header: 0,
            body: body.iter().map(|line| line.to_string()).collect(),
            children: Vec::new(),
        }
    }

    #[test]
    fn validates_pairs_enforcing_kind_bounds_free_and_uniqueness() {
        let left = vec![
            entity(EntityKind::Function, "old_name", &["return x + 1"]),
            entity(EntityKind::Function, "already_paired", &["return 0"]),
            entity(EntityKind::Type, "Widget", &["int x;"]),
        ];
        let right = vec![
            entity(EntityKind::Function, "new_name", &["return x + 1"]),
            entity(EntityKind::Method, "Widget::draw", &["int x;"]),
            entity(EntityKind::Function, "extra", &["return 2"]),
        ];
        let free_left = [true, false, true];
        let free_right = [true, true, true];
        let raw = r#"{
            "pairs": [
                {"left": 0, "right": 0},
                {"left": 0, "right": 2},
                {"left": 1, "right": 2},
                {"left": 2, "right": 1},
                {"left": 99, "right": 0}
            ]
        }"#;
        let pairs = validate_pairs(raw, &left, &free_left, &right, &free_right);
        assert_eq!(pairs, Ok(vec![(0, 0, MatchStage::Ai)]));
    }

    #[test]
    fn handles_fenced_json_response() {
        let left = vec![entity(EntityKind::Function, "a", &["x"])];
        let right = vec![entity(EntityKind::Function, "b", &["x"])];
        let raw = "```json\n{\"pairs\":[{\"left\":0,\"right\":0}]}\n```";
        assert_eq!(validate_pairs(raw, &left, &[true], &right, &[true]), Ok(vec![(0, 0, MatchStage::Ai)]));
    }

    #[test]
    fn a_model_that_can_not_be_reached_is_asked_once_and_reported() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("Test: free port");
        let endpoint = format!("http://{}", listener.local_addr().expect("Test: address"));
        drop(listener);
        let ai = AiService::with_mock_endpoint(endpoint.clone()).expect("Test: loopback mock");
        let cancel = AtomicBool::new(false);
        let pairing = AiPairing::new(&ai, &endpoint, "Rust", &cancel);
        let entities = vec![entity(EntityKind::Function, "a", &["x"])];
        assert_eq!(pairing.notice(), None);
        for _ in 0..2 {
            assert_eq!(pairing.pair(&entities, &[true], &entities, &[true]), Vec::new());
        }
        assert!(pairing.notice().is_some_and(|notice| notice.starts_with("AI did not check every entity: local AI request failed")));
    }

    #[test]
    fn only_entities_with_a_possible_partner_are_asked_about_and_the_rest_is_counted() {
        let ai = AiService::with_mock_endpoint("http://127.0.0.1:1".to_string()).expect("Test: loopback mock");
        let cancel = AtomicBool::new(false);
        let pairing = AiPairing::new(&ai, "http://127.0.0.1:1", "Rust", &cancel);
        let mut left: Vec<Entity> = (0..MAX_UNMATCHED_PER_SIDE + 3).map(|index| entity(EntityKind::Function, &format!("f{index}"), &["x"])).collect();
        left.insert(0, entity(EntityKind::Type, "T", &["x"]));
        let right = vec![entity(EntityKind::Function, "g", &["x"])];
        let found = pairing.candidates(&left, &vec![true; left.len()], &right, &[true]);
        assert_eq!(found, (1..=MAX_UNMATCHED_PER_SIDE).collect::<Vec<_>>());
        assert_eq!(pairing.notice().as_deref(), Some("AI did not check 3 entities: it is asked about at most 40 at a time."));
    }
}
