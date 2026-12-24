use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use kdiff4_protocol::MatchStage;
use serde::Deserialize;
use serde_json::json;

use super::AiService;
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


/// Uses the local AI model to pair remaining free entities of the same `EntityKind` across two documents.
pub(crate) fn pair_unmatched_entities(
    ai: &AiService,
    endpoint: &str,
    language: &str,
    left: &[Entity],
    free_left: &[bool],
    right: &[Entity],
    free_right: &[bool],
    cancel: &AtomicBool,
) -> Vec<(usize, usize, MatchStage)> {
    let left_indices: Vec<usize> = left.iter().enumerate().filter(|(index, _)| free_left.get(*index).copied().unwrap_or(false)).map(|(index, _)| index).take(MAX_UNMATCHED_PER_SIDE).collect();
    let right_indices: Vec<usize> = right.iter().enumerate().filter(|(index, _)| free_right.get(*index).copied().unwrap_or(false)).map(|(index, _)| index).take(MAX_UNMATCHED_PER_SIDE).collect();
    if left_indices.is_empty() || right_indices.is_empty() {
        return Vec::new();
    }
    let has_shared_kind = left_indices.iter().any(|li| right_indices.iter().any(|ri| left[*li].kind == right[*ri].kind));
    if !has_shared_kind {
        return Vec::new();
    }
    let user = build_prompt(language, left, &left_indices, right, &right_indices);
    let schema = json!({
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
    });
    let raw = match ai.chat_json(endpoint, SYSTEM_PROMPT, &user, "entity_alignment", schema, cancel) {
        Ok(content) => content,
        Err(error) => {
            log::warn!("ai align: request failed: {error}");
            return Vec::new();
        }
    };
    validate_pairs(&raw, left, free_left, right, free_right)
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
pub(crate) fn validate_pairs(raw: &str, left: &[Entity], free_left: &[bool], right: &[Entity], free_right: &[bool]) -> Vec<(usize, usize, MatchStage)> {
    let cleaned = strip_code_fences(raw);
    let parsed: PairListResponse = match serde_json::from_str(&cleaned) {
        Ok(parsed) => parsed,
        Err(error) => {
            log::warn!("ai align: invalid JSON response: {error}");
            return Vec::new();
        }
    };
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
    accepted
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
        assert_eq!(pairs, vec![(0, 0, MatchStage::Ai)]);
    }

    #[test]
    fn handles_fenced_json_response() {
        let left = vec![entity(EntityKind::Function, "a", &["x"])];
        let right = vec![entity(EntityKind::Function, "b", &["x"])];
        let raw = "```json\n{\"pairs\":[{\"left\":0,\"right\":0}]}\n```";
        assert_eq!(validate_pairs(raw, &left, &[true], &right, &[true]), vec![(0, 0, MatchStage::Ai)]);
    }
}
