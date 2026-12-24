use std::sync::atomic::AtomicBool;

use imara_diff::{Algorithm, Diff, InternedInput, Interner};
use kdiff4_protocol::engine::Job;
use kdiff4_protocol::Labels;
use serde::Deserialize;
use serde_json::json;

use super::AiService;
use crate::parsed;

const MAX_CONTEXT_LINES: usize = 30;
const MAX_CONTEXT_CHARS: usize = 2500;
const SYSTEM_PROMPT: &str = "You are a precise code merge engine inside Kdiff4. Resolve the merge conflict by combining the intentional logical changes from both sides cleanly. Preserve unrelated code, comments, formatting, and indentation. If one side removes or adds a parent scope (such as an if/for/try block) and shifts indentation, apply the other side's inner logical edits at the surviving scope's indentation. Never leave conflict markers (<<<<<<<, =======, >>>>>>>) and never omit code with placeholders like '// ...'. Return ONLY valid JSON matching the schema.";


#[derive(Debug, Clone)]
pub(crate) struct AiConflictTarget {
    pub region: usize,
    pub hunk_a: String,
    pub hunk_b: String,
    pub hunk_c: Option<String>,
    pub context_before: String,
    pub context_after: String,
    /// Full D text before and after this region's current span, used for tree-sitter syntax verification.
    pub output_before: String,
    pub output_after: String,
    /// Baseline tree-sitter parse error count of the closest valid source document (A, B, or C).
    pub baseline_errors: Option<usize>,
    /// Precomputed whitespace-insensitive structural delta summary to help local models with offset blocks and intra-line edits.
    pub structural_hint: String,
}


#[derive(Debug, Clone)]
pub(crate) struct AiResolveWork {
    pub language: String,
    pub labels: Labels,
    pub three_way: bool,
    pub targets: Vec<AiConflictTarget>,
}


#[derive(Deserialize)]
struct ResolveResponse {
    merged_code: String,
    #[serde(default)]
    #[allow(dead_code)]
    explanation: String,
}


/// Runs local AI conflict resolution for every target in `work`, returning `(region_index, merged_text)` pairs.
pub(crate) fn run(ai: &AiService, endpoint: &str, work: &AiResolveWork, job: &Job<'_>) -> Result<Vec<(usize, String)>, String> {
    let total = work.targets.len() as u64;
    let mut results = Vec::with_capacity(work.targets.len());
    job.report(0, total);
    for (index, target) in work.targets.iter().enumerate() {
        if job.is_canceled() {
            return Err("canceled".to_string());
        }
        let merged = resolve_one(ai, endpoint, work, target, job.cancel_flag())?;
        results.push((target.region.clone(), merged));
        job.report((index + 1) as u64, total);
    }
    Ok(results)
}


fn resolve_one(ai: &AiService, endpoint: &str, work: &AiResolveWork, target: &AiConflictTarget, cancel: &AtomicBool) -> Result<String, String> {
    let schema = resolve_schema();
    let user = build_prompt(work, target);
    let raw = ai.chat_json(endpoint, SYSTEM_PROMPT, &user, "merge_resolution", schema.clone(), cancel)?;
    let first = parse_and_normalize(&raw)?;
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("canceled".to_string());
    }
    if let Some(baseline) = target.baseline_errors
        && let Some(errors) = candidate_error_count(&work.language, &target.output_before, &first, &target.output_after)
        && errors > baseline
    {
        log::info!("ai resolve: region {} introduced syntax errors ({errors} > {baseline}); retrying once", target.region);
        let repair_prompt = build_repair_prompt(work, target, &first, errors, baseline);
        if let Ok(repair_raw) = ai.chat_json(endpoint, SYSTEM_PROMPT, &repair_prompt, "merge_resolution", schema, cancel)
            && let Ok(repaired) = parse_and_normalize(&repair_raw)
        {
            let repaired_errors = candidate_error_count(&work.language, &target.output_before, &repaired, &target.output_after).unwrap_or(errors);
            if repaired_errors < errors {
                return Ok(repaired);
            }
        }
    }
    Ok(first)
}


fn resolve_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "merged_code": { "type": "string" },
            "explanation": { "type": "string" }
        },
        "required": ["merged_code", "explanation"],
        "additionalProperties": false
    })
}


pub(crate) fn build_prompt(work: &AiResolveWork, target: &AiConflictTarget) -> String {
    let mut prompt = String::new();
    prompt.push_str(&format!("Language: {}\n", work.language));
    if work.three_way {
        prompt.push_str("Task: Resolve this 3-way merge conflict by combining intentional changes from both sides relative to Base.\n\n");
    } else {
        prompt.push_str("Task: Resolve this 2-way merge conflict (no common base) by combining non-overlapping changes sensibly.\n\n");
    }
    if !target.context_before.is_empty() {
        prompt.push_str("CONTEXT BEFORE:\n");
        prompt.push_str(&target.context_before);
        if !target.context_before.ends_with('\n') {
            prompt.push('\n');
        }
        prompt.push('\n');
    }
    let label_a = work.labels.a.as_deref().unwrap_or(if work.three_way { "Base" } else { "Left" });
    let label_b = work.labels.b.as_deref().unwrap_or(if work.three_way { "Local" } else { "Right" });
    prompt.push_str(&format!("A ({label_a}):\n"));
    prompt.push_str(&ensure_block_display(&target.hunk_a));
    prompt.push_str(&format!("\nB ({label_b}):\n"));
    prompt.push_str(&ensure_block_display(&target.hunk_b));
    if let Some(hunk_c) = target.hunk_c.as_deref() {
        let label_c = work.labels.c.as_deref().unwrap_or("Remote");
        prompt.push_str(&format!("\nC ({label_c}):\n"));
        prompt.push_str(&ensure_block_display(hunk_c));
    }
    if !target.structural_hint.is_empty() {
        prompt.push_str("\nSTRUCTURAL ANALYSIS:\n");
        prompt.push_str(&target.structural_hint);
        if !target.structural_hint.ends_with('\n') {
            prompt.push('\n');
        }
    }
    if !target.context_after.is_empty() {
        prompt.push_str("\nCONTEXT AFTER:\n");
        prompt.push_str(&target.context_after);
        if !target.context_after.ends_with('\n') {
            prompt.push('\n');
        }
    }
    prompt.push_str("\nReturn JSON with `merged_code` containing ONLY the replacement lines for the conflict region (no context lines, no markdown fences, no conflict markers) and a one-sentence `explanation`.");
    prompt
}


fn build_repair_prompt(work: &AiResolveWork, target: &AiConflictTarget, broken: &str, errors: usize, baseline: usize) -> String {
    let mut prompt = build_prompt(work, target);
    prompt.push_str(&format!(
        "\n\nPREVIOUS ATTEMPT HAD SYNTAX ERRORS (tree-sitter errors: {errors}, expected at most {baseline}):\n{broken}\nFix the syntax error (check matching braces, parentheses, semicolons, and indentation) and return valid JSON."
    ));
    prompt
}


fn ensure_block_display(text: &str) -> String {
    if text.is_empty() {
        "<empty>\n".to_string()
    } else if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}


pub(crate) fn extract_context(lines: &[&str], start: usize, end: usize, enclosing: Option<(usize, usize)>) -> (String, String) {
    let (scope_start, scope_end) = match enclosing {
        Some((s, e)) => (s.min(start), e.max(end).min(lines.len())),
        None => (start.saturating_sub(MAX_CONTEXT_LINES), (end + MAX_CONTEXT_LINES).min(lines.len())),
    };
    let before = join_lines_clamped_tail(lines.get(scope_start..start.min(lines.len())).unwrap_or(&[]), MAX_CONTEXT_CHARS);
    let after = join_lines_clamped_head(lines.get(end.min(lines.len())..scope_end).unwrap_or(&[]), MAX_CONTEXT_CHARS);
    (before, after)
}


fn join_lines_clamped_tail(lines: &[&str], max_chars: usize) -> String {
    let mut kept = Vec::new();
    let mut chars = 0usize;
    for line in lines.iter().rev() {
        let len = line.chars().count() + 1;
        if chars + len > max_chars && !kept.is_empty() {
            break;
        }
        chars += len;
        kept.push(*line);
    }
    kept.reverse();
    if kept.is_empty() { String::new() } else { format!("{}\n", kept.join("\n")) }
}


fn join_lines_clamped_head(lines: &[&str], max_chars: usize) -> String {
    let mut kept = Vec::new();
    let mut chars = 0usize;
    for line in lines {
        let len = line.chars().count() + 1;
        if chars + len > max_chars && !kept.is_empty() {
            break;
        }
        chars += len;
        kept.push(*line);
    }
    if kept.is_empty() { String::new() } else { format!("{}\n", kept.join("\n")) }
}


/// Produces a compact whitespace-insensitive diff summary between A->B and A->C (when 3-way), explicitly detecting uniform indentation shifts caused by added/removed parent scopes.
pub(crate) fn analyze_structural_changes(hunk_a: &str, hunk_b: &str, hunk_c: Option<&str>) -> String {
    let mut notes = Vec::new();
    if let Some(c) = hunk_c {
        notes.extend(summarize_side("B vs A", hunk_a, hunk_b));
        notes.extend(summarize_side("C vs A", hunk_a, c));
    } else {
        notes.extend(summarize_side("B vs A (2-way)", hunk_a, hunk_b));
    }
    notes.join("\n")
}


fn summarize_side(label: &str, base: &str, other: &str) -> Vec<String> {
    let base_lines: Vec<&str> = split_content_lines(base);
    let other_lines: Vec<&str> = split_content_lines(other);
    let base_trimmed: Vec<&str> = base_lines.iter().map(|line| line.trim_start()).collect();
    let other_trimmed: Vec<&str> = other_lines.iter().map(|line| line.trim_start()).collect();
    let mut interner = Interner::new(base_trimmed.len() + other_trimmed.len());
    let before = base_trimmed.iter().map(|line| interner.intern(*line)).collect();
    let after = other_trimmed.iter().map(|line| interner.intern(*line)).collect();
    let input = InternedInput { before, after, interner };
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut notes = Vec::new();
    let mut indent_deltas = Vec::new();
    let mut base_pos = 0usize;
    let mut other_pos = 0usize;
    for hunk in diff.hunks() {
        let before = hunk.before;
        let after = hunk.after;
        while base_pos < before.start as usize && other_pos < after.start as usize {
            let b_indent = leading_cols(base_lines[base_pos]);
            let o_indent = leading_cols(other_lines[other_pos]);
            if b_indent != o_indent {
                indent_deltas.push(o_indent as isize - b_indent as isize);
            }
            base_pos += 1;
            other_pos += 1;
        }
        let removed: Vec<&str> = base_trimmed[before.start as usize..before.end as usize].iter().copied().collect();
        let added: Vec<&str> = other_trimmed[after.start as usize..after.end as usize].iter().copied().collect();
        if !removed.is_empty() && added.is_empty() {
            let preview = preview_lines(&removed);
            notes.push(format!("- {label}: removed {} line(s): {preview}", removed.len()));
        } else if removed.is_empty() && !added.is_empty() {
            let preview = preview_lines(&added);
            notes.push(format!("- {label}: added {} line(s): {preview}", added.len()));
        } else if !removed.is_empty() || !added.is_empty() {
            notes.push(format!(
                "- {label}: changed {} -> {} line(s): {} => {}",
                removed.len(),
                added.len(),
                preview_lines(&removed),
                preview_lines(&added)
            ));
        }
        base_pos = before.end as usize;
        other_pos = after.end as usize;
    }
    while base_pos < base_lines.len() && other_pos < other_lines.len() {
        let b_indent = leading_cols(base_lines[base_pos]);
        let o_indent = leading_cols(other_lines[other_pos]);
        if b_indent != o_indent {
            indent_deltas.push(o_indent as isize - b_indent as isize);
        }
        base_pos += 1;
        other_pos += 1;
    }
    if let Some(&first_delta) = indent_deltas.first()
        && indent_deltas.iter().all(|&delta| delta == first_delta)
    {
        let direction = if first_delta < 0 { "dedented" } else { "indented" };
        notes.push(format!(
            "- {label}: {} matched inner line(s) are uniformly {direction} by {} column(s) (parent scope shift).",
            indent_deltas.len(),
            first_delta.unsigned_abs()
        ));
    }
    notes
}


fn split_content_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}


fn leading_cols(line: &str) -> usize {
    let mut cols = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => cols += 1,
            '\t' => cols += 4,
            _ => break,
        }
    }
    cols
}


fn preview_lines(lines: &[&str]) -> String {
    let max_shown = 4usize;
    let joined: Vec<String> = lines.iter().take(max_shown).map(|line| format!("{:?}", line.trim())).collect();
    if lines.len() > max_shown {
        format!("{} (+{} more)", joined.join(", "), lines.len() - max_shown)
    } else {
        joined.join(", ")
    }
}


pub(crate) fn parse_and_normalize(raw: &str) -> Result<String, String> {
    let cleaned = strip_code_fences(raw);
    let parsed: ResolveResponse = serde_json::from_str(&cleaned)
        .map_err(|error| format!("local AI returned invalid JSON: {error}"))?;
    let mut text = strip_code_fences(&parsed.merged_code).replace("\r\n", "\n").replace('\r', "\n");
    if contains_conflict_markers(&text) {
        return Err("local AI output still contained conflict markers".to_string());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}


fn contains_conflict_markers(text: &str) -> bool {
    text.lines().any(|line| line.starts_with("<<<<<<<") || line.starts_with("=======") || line.starts_with(">>>>>>>"))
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


fn candidate_error_count(language: &str, before: &str, middle: &str, after: &str) -> Option<usize> {
    if !parsed::supports(language) {
        return None;
    }
    let mut candidate = String::with_capacity(before.len() + middle.len() + after.len());
    candidate.push_str(before);
    candidate.push_str(middle);
    candidate.push_str(after);
    Some(parsed::error_count_in_text(language, &candidate)?)
}


#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use super::*;

    fn mock_chat_server(responses: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("Test: bind mock AI");
        let addr = listener.local_addr().expect("Test: mock addr");
        thread::spawn(move || {
            for response_body in responses {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut header_buf = Vec::new();
                let mut byte = [0u8; 1];
                while !header_buf.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    header_buf.push(byte[0]);
                }
                let header_text = String::from_utf8_lossy(&header_buf);
                let content_len = header_text
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut req_body = vec![0u8; content_len];
                let _ = stream.read_exact(&mut req_body);
                let payload = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({ "choices": [{ "delta": { "content": response_body } }] })
                );
                let _ = stream.write_all(payload.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn structural_analysis_detects_offset_block_dedent_and_inner_edit() {
        let a = "if (enabled) {\n    foo();\n    bar(1);\n}\n";
        let b = "foo();\nbar(1);\n";
        let c = "if (enabled) {\n    foo();\n    bar(2);\n}\n";
        let hint = analyze_structural_changes(a, b, Some(c));
        assert!(hint.contains("removed"), "expected removed wrapper note: {hint}");
        assert!(hint.contains("dedented by 4 column(s)"), "expected dedent note: {hint}");
        assert!(hint.contains("bar(1)") && hint.contains("bar(2)"), "expected C inner edit note: {hint}");
    }

    #[test]
    fn resolves_simple_three_way_conflict_via_sse() {
        let endpoint = mock_chat_server(vec![r#"{"merged_code":"testFuncHandler(b)","explanation":"Combined rename and arg change."}"#]);
        let ai = AiService::with_mock_endpoint(endpoint.clone()).expect("Test: loopback mock");
        let work = AiResolveWork {
            language: "Rust".to_string(),
            labels: Labels::default(),
            three_way: true,
            targets: vec![AiConflictTarget {
                region: 2,
                hunk_a: "testFunc(a)\n".to_string(),
                hunk_b: "testFunc(b)\n".to_string(),
                hunk_c: Some("testFuncHandler(a)\n".to_string()),
                context_before: String::new(),
                context_after: String::new(),
                output_before: "fn main() {\n".to_string(),
                output_after: "}\n".to_string(),
                baseline_errors: Some(0),
                structural_hint: analyze_structural_changes("testFunc(a)\n", "testFunc(b)\n", Some("testFuncHandler(a)\n")),
            }],
        };
        let cancel = AtomicBool::new(false);
        let progress = |_p| {};
        let job = Job::new(&cancel, &progress);
        let resolved = run(&ai, &endpoint, &work, &job).expect("Test: resolve succeeds");
        assert_eq!(resolved, vec![(2, "testFuncHandler(b)\n".to_string())]);
    }

    #[test]
    fn retries_once_when_tree_sitter_detects_new_syntax_error() {
        let endpoint = mock_chat_server(vec![
            r#"{"merged_code":"foo(\n","explanation":"Broken missing paren."}"#,
            r#"{"merged_code":"foo();\n","explanation":"Fixed missing paren and semicolon."}"#,
        ]);
        let ai = AiService::with_mock_endpoint(endpoint.clone()).expect("Test: loopback mock");
        let work = AiResolveWork {
            language: "Rust".to_string(),
            labels: Labels::default(),
            three_way: true,
            targets: vec![AiConflictTarget {
                region: 0,
                hunk_a: "foo();\n".to_string(),
                hunk_b: "bar();\n".to_string(),
                hunk_c: Some("baz();\n".to_string()),
                context_before: String::new(),
                context_after: String::new(),
                output_before: "fn main() {\n".to_string(),
                output_after: "}\n".to_string(),
                baseline_errors: Some(0),
                structural_hint: String::new(),
            }],
        };
        let cancel = AtomicBool::new(false);
        let progress = |_p| {};
        let job = Job::new(&cancel, &progress);
        let resolved = run(&ai, &endpoint, &work, &job).expect("Test: repair succeeds");
        assert_eq!(resolved, vec![(0, "foo();\n".to_string())]);
    }

    #[test]
    fn rejects_conflict_markers_in_ai_output() {
        let bad = r#"{"merged_code":"<<<<<<<\na\n=======\nb\n>>>>>>>","explanation":"oops"}"#;
        assert!(parse_and_normalize(bad).is_err());
    }
}
