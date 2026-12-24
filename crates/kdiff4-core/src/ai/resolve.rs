use std::ops::Range;
use std::sync::Arc;

use imara_diff::{Algorithm, Diff, InternedInput, Interner};
use kdiff4_protocol::engine::{Job, Region};
use kdiff4_protocol::Labels;
use serde::Deserialize;
use serde_json::json;

use super::{AiError, AiService};
use crate::merge::RegionState;
use crate::parsed;

const MAX_CONTEXT_LINES: usize = 30;
const MAX_CONTEXT_CHARS: usize = 2500;
/// Stands for a hunk without lines in the prompt.
const EMPTY_HUNK: &str = "<empty>";
const SYSTEM_PROMPT: &str = "You are a precise code merge engine inside Kdiff4. Resolve the merge conflict by combining the intentional logical changes from both sides cleanly. Preserve unrelated code, comments, formatting, and indentation. If one side removes or adds a parent scope (such as an if/for/try block) and shifts indentation, apply the other side's inner logical edits at the surviving scope's indentation. Never leave conflict markers (<<<<<<<, =======, >>>>>>>) and never omit code with placeholders like '// ...'. Return ONLY valid JSON matching the schema.";


#[derive(Debug, Clone)]
pub(crate) struct AiConflictTarget {
    pub index: usize,
    /// The region and its state when the work was built. The result is applied only to a region that is still the same.
    pub entry: (Region, RegionState),
    pub hunk_a: String,
    pub hunk_b: String,
    pub hunk_c: Option<String>,
    pub context_before: String,
    pub context_after: String,
    /// The bytes of the region in the output text of the work.
    pub span: Range<usize>,
    /// Precomputed whitespace-insensitive structural delta summary to help local models with offset blocks and intra-line edits.
    pub structural_hint: String,
}


impl AiConflictTarget {
    fn hunks(&self) -> impl Iterator<Item = &str> {
        [Some(self.hunk_a.as_str()), Some(self.hunk_b.as_str()), self.hunk_c.as_deref()].into_iter().flatten()
    }

    fn has_line(&self, wanted: impl Fn(&str) -> bool) -> bool {
        self.hunks().any(|hunk| hunk.lines().any(&wanted))
    }
}


/// The regions to resolve, in the order of D.
#[derive(Debug, Clone)]
pub(crate) struct AiResolveWork {
    pub language: String,
    pub labels: Labels,
    pub three_way: bool,
    pub output: Arc<str>,
    pub targets: Vec<AiConflictTarget>,
}


/// The text the AI wrote for one region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AiResolution {
    pub entry: (Region, RegionState),
    /// The text of the region in D that `text` replaces.
    pub previous: String,
    pub text: String,
}


/// What came out of one `AiResolveWork`: the texts to apply, and one message per region that stays unresolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolveOutcome {
    pub resolved: Vec<AiResolution>,
    pub failures: Vec<String>,
}


#[derive(Deserialize)]
struct ResolveResponse {
    merged_code: String,
}


/// Asks the model for every target of `work`. A target the model can't resolve is reported in `failures` and doesn't cost the others their results; only cancellation drops everything.
pub(crate) fn run(ai: &AiService, endpoint: &str, work: &AiResolveWork, job: &Job<'_>) -> Result<ResolveOutcome, AiError> {
    let total = work.targets.len() as u64;
    let mut outcome = ResolveOutcome::default();
    let mut output = work.output.to_string();
    let mut growth = 0isize;
    job.report(0, total);
    for (position, target) in work.targets.iter().enumerate() {
        if job.is_canceled() {
            return Err(AiError::Canceled);
        }
        let span = target.span.start.strict_add_signed(growth)..target.span.end.strict_add_signed(growth);
        match resolve_one(ai, endpoint, work, target, &output[..span.start], &output[span.end..], job) {
            Ok(text) => {
                growth += text.len() as isize - span.len() as isize;
                let previous = output[span.clone()].to_string();
                output.replace_range(span, &text);
                outcome.resolved.push(AiResolution { entry: target.entry.clone(), previous, text });
            }
            Err(AiError::Canceled) => return Err(AiError::Canceled),
            Err(AiError::BadAnswer(reason)) => {
                log::warn!("ai resolve: region {} stays unresolved: {reason}", target.index);
                outcome.failures.push(reason);
            }
            Err(AiError::Unavailable(reason) | AiError::DownloadNeeded(reason)) => {
                log::error!("ai resolve: stopped at region {}: {reason}", target.index);
                outcome.failures.extend(work.targets[position..].iter().map(|_| reason.clone()));
                break;
            }
        }
        job.report((position + 1) as u64, total);
    }
    Ok(outcome)
}


/// `before` and `after` are D around the region, with the regions resolved so far filled in.
fn resolve_one(ai: &AiService, endpoint: &str, work: &AiResolveWork, target: &AiConflictTarget, before: &str, after: &str, job: &Job<'_>) -> Result<String, AiError> {
    let schema = resolve_schema();
    let prompt = build_prompt(work, target);
    let raw = ai.chat_json(endpoint, SYSTEM_PROMPT, &prompt, "merge_resolution", schema.clone(), job.cancel_flag())?;
    let first = parse_and_normalize(&raw, target)?;
    let Some(allowed) = allowed_error_count(&work.language, before, target, after) else {
        return Ok(first);
    };
    let errors = candidate_error_count(&work.language, before, &first, after).unwrap_or(0);
    if errors <= allowed {
        return Ok(first);
    }
    if job.is_canceled() {
        return Err(AiError::Canceled);
    }
    log::info!("ai resolve: region {} has new syntax errors ({errors} > {allowed}); retrying once", target.index);
    let repair_prompt = build_repair_prompt(work, target, &first, errors, allowed);
    let repair_raw = ai.chat_json(endpoint, SYSTEM_PROMPT, &repair_prompt, "merge_resolution", schema, job.cancel_flag())?;
    let repaired = parse_and_normalize(&repair_raw, target)?;
    if candidate_error_count(&work.language, before, &repaired, after).unwrap_or(0) <= allowed {
        Ok(repaired)
    } else {
        Err(AiError::BadAnswer("the AI's answer has syntax errors".to_string()))
    }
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
        format!("{EMPTY_HUNK}\n")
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


fn parse_and_normalize(raw: &str, target: &AiConflictTarget) -> Result<String, AiError> {
    let parsed: ResolveResponse = serde_json::from_str(raw.trim()).map_err(|error| AiError::BadAnswer(format!("the AI returned invalid JSON: {error}")))?;
    let mut text = parsed.merged_code.replace("\r\n", "\n").replace('\r', "\n");
    if text.trim() == EMPTY_HUNK && !target.has_line(|line| line.trim() == EMPTY_HUNK) {
        text.clear();
    }
    if !target.has_line(is_code_fence) {
        text = without_code_fences(&text).to_string();
    }
    if text.lines().any(|line| is_conflict_marker(line) && !target.has_line(|known| known == line)) {
        return Err(AiError::BadAnswer("the AI's answer still has conflict markers".to_string()));
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}


fn is_conflict_marker(line: &str) -> bool {
    line == "======="
        || ["<<<<<<<", "|||||||", ">>>>>>>"]
            .iter()
            .any(|marker| line.strip_prefix(marker).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')))
}


fn is_code_fence(line: &str) -> bool {
    line.trim_start().starts_with("```")
}


/// The lines between the fences when the whole text is one Markdown code block, otherwise the text as it is.
fn without_code_fences(text: &str) -> &str {
    let Some((first, rest)) = text.trim_start().split_once('\n') else {
        return text;
    };
    if !is_code_fence(first) {
        return text;
    }
    match rest.trim_end().strip_suffix("```") {
        Some(body) if body.is_empty() || body.ends_with('\n') => body,
        _ => text,
    }
}


/// How many syntax errors D may have once the region is resolved: as many as with the best of the hunks. Where both sides have more than the base, the errors are in what each side added, and a merge has them all. `None` when `language` can't be parsed.
fn allowed_error_count(language: &str, before: &str, target: &AiConflictTarget, after: &str) -> Option<usize> {
    let counts = target.hunks().map(|hunk| candidate_error_count(language, before, hunk, after)).collect::<Option<Vec<_>>>()?;
    match counts[..] {
        [a, b, c] if b > a && c > a => Some(b + c - a),
        _ => counts.into_iter().min(),
    }
}


fn candidate_error_count(language: &str, before: &str, middle: &str, after: &str) -> Option<usize> {
    if !parsed::supports(language) {
        return None;
    }
    parsed::error_count_in_text(language, &[before, middle, after].concat())
}


#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use kdiff4_protocol::engine::{MergeStatus, RegionStatus};
    use kdiff4_protocol::{Choice, RegionMerge};

    use super::*;

    fn mock_chat_server(responses: Vec<String>) -> String {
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

    fn target(output: &str, span: Range<usize>, a: &str, b: &str, c: &str) -> AiConflictTarget {
        assert!(output.is_char_boundary(span.end));
        AiConflictTarget {
            index: 0,
            entry: (
                Region { hunks: vec![span.clone(); 3], status: RegionStatus::Merge(MergeStatus::Conflict), rows: Vec::new() },
                RegionState { merge: RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 }, text_len: span.len() },
            ),
            hunk_a: a.to_string(),
            hunk_b: b.to_string(),
            hunk_c: Some(c.to_string()),
            context_before: String::new(),
            context_after: String::new(),
            span,
            structural_hint: analyze_structural_changes(a, b, Some(c)),
        }
    }

    fn rename_target() -> AiConflictTarget {
        target("", 0..0, "    testFunc(a)\n", "    testFunc(b)\n", "    testFuncHandler(a)\n")
    }

    fn work(output: &str, targets: Vec<AiConflictTarget>) -> AiResolveWork {
        AiResolveWork { language: "Rust".to_string(), labels: Labels::default(), three_way: true, output: output.into(), targets }
    }

    fn answer(code: &str) -> String {
        json!({ "merged_code": code, "explanation": "" }).to_string()
    }

    fn run_with(answers: &[&str], work: &AiResolveWork) -> Result<ResolveOutcome, AiError> {
        let endpoint = mock_chat_server(answers.iter().map(|code| answer(code)).collect());
        let ai = AiService::with_mock_endpoint(endpoint.clone()).expect("Test: loopback mock");
        let cancel = AtomicBool::new(false);
        run(&ai, &endpoint, work, &Job::new(&cancel, &|_| {}))
    }

    fn texts(outcome: &ResolveOutcome) -> Vec<&str> {
        outcome.resolved.iter().map(|resolution| resolution.text.as_str()).collect()
    }

    #[test]
    fn resolves_a_rename_on_one_side_and_a_changed_argument_on_the_other() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "    testFunc(a)\n", "    testFunc(b)\n", "    testFuncHandler(a)\n")]);
        let outcome = run_with(&["    testFuncHandler(b)"], &work).expect("Test: resolves");
        assert_eq!(outcome.resolved, [AiResolution { entry: work.targets[0].entry.clone(), previous: String::new(), text: "    testFuncHandler(b)\n".to_string() }]);
        assert!(outcome.failures.is_empty());
    }

    #[test]
    fn asks_once_more_when_the_answer_has_new_syntax_errors() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "foo();\n", "bar();\n", "baz();\n")]);
        let outcome = run_with(&["foo(\n", "foo();\n"], &work).expect("Test: repairs");
        assert_eq!(texts(&outcome), ["foo();\n"]);
    }

    #[test]
    fn a_region_whose_answer_stays_broken_is_not_resolved() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "foo();\n", "bar();\n", "baz();\n")]);
        let outcome = run_with(&["foo(\n", "bar(\n"], &work).expect("Test: finishes");
        assert!(outcome.resolved.is_empty());
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn one_failed_region_keeps_the_results_of_the_others() {
        let output = "fn main() {\n    x();\n}\n";
        let conflict = |at: usize| target(output, at..at, "foo();\n", "bar();\n", "baz();\n");
        let work = work(output, vec![conflict(12), conflict(21)]);
        let markers = "<<<<<<< a\nfoo();\n=======\nbar();\n>>>>>>> b\n";
        let outcome = run_with(&[markers, "bar();\n"], &work).expect("Test: finishes");
        assert_eq!(texts(&outcome), ["bar();\n"]);
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn results_before_a_lost_connection_are_kept() {
        let output = "fn main() {\n    x();\n}\n";
        let conflict = |at: usize| target(output, at..at, "foo();\n", "bar();\n", "baz();\n");
        let work = work(output, vec![conflict(12), conflict(21), conflict(21)]);
        let outcome = run_with(&["bar();\n"], &work).expect("Test: finishes");
        assert_eq!(texts(&outcome), ["bar();\n"]);
        assert_eq!(outcome.failures.len(), 2);
    }

    #[test]
    fn a_region_is_checked_together_with_the_regions_resolved_before_it() {
        let output = "fn main() {\n    x();\n}\n";
        let head = target(output, 12..12, "if y {\n", "if y {\n", "if z {\n");
        let tail = target(output, 21..21, "}\n", "} // y\n", "} // z\n");
        let work = work(output, vec![head, tail]);
        let outcome = run_with(&["if z {\n", "\n", "} // z\n"], &work).expect("Test: resolves");
        assert_eq!(texts(&outcome), ["if z {\n", "} // z\n"]);
    }

    #[test]
    fn syntax_errors_that_both_sides_add_are_allowed() {
        let output = "fn main() {\n}\n";
        let conflict = target(output, 12..12, "", "a(;\n", "b(;\n");
        let one = candidate_error_count("Rust", &output[..12], "a(;\n", &output[12..]).expect("Test: Rust parses");
        assert!(one > 0);
        assert_eq!(allowed_error_count("Rust", &output[..12], &conflict, &output[12..]), Some(2 * one));
    }

    #[test]
    fn keeps_the_indentation_of_the_first_line() {
        assert_eq!(parse_and_normalize(&answer("    testFuncHandler(b)\n"), &rename_target()), Ok("    testFuncHandler(b)\n".to_string()));
    }

    #[test]
    fn unwraps_a_fenced_answer_unless_the_hunks_have_fences() {
        let fenced = "```rust\n    testFuncHandler(b)\n```";
        assert_eq!(parse_and_normalize(&answer(fenced), &rename_target()), Ok("    testFuncHandler(b)\n".to_string()));
        let markdown = target("", 0..0, "```\na\n```\n", "```\nb\n```\n", "```\nc\n```\n");
        assert_eq!(parse_and_normalize(&answer("```\nb c\n```"), &markdown), Ok("```\nb c\n```\n".to_string()));
    }

    #[test]
    fn an_answer_that_repeats_the_empty_hunk_placeholder_is_empty() {
        assert_eq!(parse_and_normalize(&answer("<empty>"), &rename_target()), Ok(String::new()));
    }

    #[test]
    fn rejects_conflict_markers_but_not_lines_that_only_look_like_them() {
        for marker in ["<<<<<<< ours", "=======", "||||||| base", ">>>>>>>"] {
            assert!(matches!(parse_and_normalize(&answer(&format!("a\n{marker}\nb")), &rename_target()), Err(AiError::BadAnswer(_))), "{marker}");
        }
        for line in ["==========", "<<<<<<<<", ">>>>>>>>x"] {
            assert!(parse_and_normalize(&answer(&format!("a\n{line}\nb")), &rename_target()).is_ok(), "{line}");
        }
        let heading = target("", 0..0, "Heading\n=======\n", "Heading\n=======\nb\n", "Heading\n=======\nc\n");
        assert!(parse_and_normalize(&answer("Heading\n=======\nb\nc\n"), &heading).is_ok());
    }
}
