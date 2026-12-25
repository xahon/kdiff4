use std::cmp::Reverse;
use std::ops::Range;
use std::sync::Arc;

use imara_diff::{Algorithm, Diff, InternedInput, Interner};
use kdiff4_protocol::engine::{Job, Region};
use kdiff4_protocol::Labels;
use serde::Deserialize;
use serde_json::json;

use super::draft::{indent_of, line_words, names, Draft};
use super::examples::{EXAMPLES, SYSTEM_PROMPT};
use super::{AiError, AiService};
use crate::merge::RegionState;
use crate::parsed;

const MAX_LINES_BEFORE: usize = 15;
const MAX_LINES_AFTER: usize = 10;
const MAX_CONTEXT_CHARS: usize = 2500;
const MAX_SUMMARY_CHARS: usize = 200;
const TAB_COLUMNS: usize = 4;
/// How far a conflict can be widened: regions on each side, and lines of D in all.
pub(crate) const MAX_WIDENING_REGIONS: usize = 12;
const MAX_WIDENED_LINES: usize = 80;
/// Stands for a hunk without lines in the prompt.
const EMPTY_HUNK: &str = "<empty>";


#[derive(Debug, Clone)]
pub(crate) struct AiConflictTarget {
    pub index: usize,
    /// The region and its state when the work was built, with those of the neighbors the conflict was widened by. The result is applied only to regions that are still the same.
    pub entries: Vec<(Region, RegionState)>,
    /// The automatically merged regions right before and after the region, nearest first, that it can be widened by.
    pub neighbors: [Vec<(Region, RegionState)>; 2],
    pub hunk_a: String,
    pub hunk_b: String,
    pub hunk_c: Option<String>,
    /// The bytes of the region in the output text of the work.
    pub span: Range<usize>,
    /// How many bytes of the output text right before and after the region are settled, up to the next unresolved region.
    pub settled_before: usize,
    pub settled_after: usize,
    /// Precomputed whitespace-insensitive structural delta summary to help local models with offset blocks and intra-line edits.
    pub structural_hint: String,
}


impl AiConflictTarget {
    fn hunks(&self) -> impl Iterator<Item = &str> {
        [Some(self.hunk_a.as_str()), Some(self.hunk_b.as_str()), self.hunk_c.as_deref()].into_iter().flatten()
    }

    /// The target together with `before` and `after` of its neighbors, which become part of what the AI's answer replaces.
    fn widened(&self, before: usize, after: usize, sources: &[Vec<&str>]) -> AiConflictTarget {
        let [previous, next] = [(0, before), (1, after)].map(|(side, count)| &self.neighbors[side][..count]);
        let entries: Vec<_> = previous.iter().rev().chain(&self.entries).chain(next).cloned().collect();
        let [added_before, added_after] = [previous, next].map(|added| added.iter().map(|(_, state)| state.text_len).sum::<usize>());
        let hunk = |document: usize| -> String { sources[document][joined_hunk(&entries, document)].concat() };
        let (hunk_a, hunk_b, hunk_c) = (hunk(0), hunk(1), hunk(2));
        AiConflictTarget {
            index: self.index,
            structural_hint: analyze_structural_changes(&hunk_a, &hunk_b, Some(&hunk_c)),
            hunk_a,
            hunk_b,
            hunk_c: Some(hunk_c),
            span: self.span.start - added_before..self.span.end + added_after,
            settled_before: self.settled_before - added_before,
            settled_after: self.settled_after - added_after,
            neighbors: [self.neighbors[0][before..].to_vec(), self.neighbors[1][after..].to_vec()],
            entries,
        }
    }

    fn has_line(&self, wanted: impl Fn(&str) -> bool) -> bool {
        self.hunks().any(|hunk| hunk.lines().any(&wanted))
    }
}


fn joined_hunk(entries: &[(Region, RegionState)], document: usize) -> Range<usize> {
    match (entries.first(), entries.last()) {
        (Some((first, _)), Some((last, _))) => first.hunks[document].start..last.hunks[document].end,
        _ => 0..0,
    }
}


/// The regions to resolve, in the order of D.
#[derive(Debug, Clone)]
pub(crate) struct AiResolveWork {
    pub language: String,
    pub labels: Labels,
    pub three_way: bool,
    /// The lines of A, B and C, each with a line break.
    pub sources: Vec<String>,
    pub output: Arc<str>,
    pub targets: Vec<AiConflictTarget>,
}


/// The text the AI wrote for one region, or for one that was widened by its neighbors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AiResolution {
    pub entries: Vec<(Region, RegionState)>,
    /// The text of the regions in D that `text` replaces.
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
    merged_lines: Vec<String>,
}


/// What the model is asked about one region.
struct Question<'a> {
    work: &'a AiResolveWork,
    target: &'a AiConflictTarget,
    /// D around the region, with the regions resolved so far filled in and the drafts in the ones that follow.
    before: &'a str,
    after: &'a str,
    draft: Option<&'a str>,
}


/// Asks the model for every target of `work`. A target the model can't resolve is reported in `failures` and doesn't cost the others their results; only cancellation drops everything.
pub(crate) fn run(ai: &AiService, endpoint: &str, work: &AiResolveWork, job: &Job<'_>) -> Result<ResolveOutcome, AiError> {
    let total = work.targets.len() as u64;
    let mut outcome = ResolveOutcome::default();
    job.report(0, total);
    let (targets, drafts): (Vec<AiConflictTarget>, Vec<Option<String>>) = with_drafts(work).into_iter().unzip();
    let mut output = String::with_capacity(work.output.len());
    let mut spans = Vec::with_capacity(targets.len());
    let mut copied = 0;
    for (target, draft) in targets.iter().zip(&drafts) {
        output.push_str(&work.output[copied..target.span.start]);
        let start = output.len();
        output.push_str(draft.as_deref().unwrap_or(&work.output[target.span.clone()]));
        spans.push(start..output.len());
        copied = target.span.end;
    }
    output.push_str(&work.output[copied..]);
    let mut growth = 0isize;
    for (position, target) in targets.iter().enumerate() {
        if job.is_canceled() {
            return Err(AiError::Canceled);
        }
        let span = spans[position].start.strict_add_signed(growth)..spans[position].end.strict_add_signed(growth);
        let previous = &work.output[target.span.clone()];
        let question = Question { work, target, before: &output[..span.start], after: &output[span.end..], draft: drafts[position].as_deref() };
        let text = match resolve_one(ai, endpoint, &question, job) {
            Ok(text) => {
                outcome.resolved.push(AiResolution { entries: target.entries.clone(), previous: previous.to_string(), text: text.clone() });
                text
            }
            Err(AiError::Canceled) => return Err(AiError::Canceled),
            Err(AiError::BadAnswer(reason)) => {
                log::warn!("ai resolve: region {} stays unresolved: {reason}", target.index);
                outcome.failures.push(reason);
                previous.to_string()
            }
            Err(AiError::Unavailable(reason) | AiError::DownloadNeeded(reason)) => {
                log::error!("ai resolve: stopped at region {}: {reason}", target.index);
                outcome.failures.extend(targets[position..].iter().map(|_| reason.clone()));
                break;
            }
        };
        growth += text.len() as isize - span.len() as isize;
        output.replace_range(span, &text);
        job.report((position + 1) as u64, total);
    }
    Ok(outcome)
}


/// The targets with what a mechanical merge makes of them, where it finds something that fits the text around the region.
///
/// The line-based merge can settle a part of a moved block next to the conflict with the lines of one side, and then no text for the region alone gives a correct D. Such a target is widened by as few of its automatically merged neighbors as it takes for the draft to fit.
fn with_drafts(work: &AiResolveWork) -> Vec<(AiConflictTarget, Option<String>)> {
    let [a, b, c] = work.sources.as_slice() else {
        return work.targets.iter().map(|target| (target.clone(), None)).collect();
    };
    let draft = Draft::new(a, b, c);
    let sources: Vec<Vec<&str>> = work.sources.iter().map(|source| source.split_inclusive('\n').collect()).collect();
    let mut taken = 0;
    let mut taken_region = 0;
    let mut prepared = Vec::with_capacity(work.targets.len());
    for target in &work.targets {
        let mut target = target.clone();
        target.settled_before = target.settled_before.min(target.span.start - taken);
        target.neighbors[0].truncate(target.index.saturating_sub(taken_region));
        let found = widenings(&target, &work.output).into_iter().find_map(|(before, after)| {
            let widened = if (before, after) == (0, 0) { target.clone() } else { target.widened(before, after, &sources) };
            let text = region_draft(&draft, &widened, &work.output)?;
            Some((widened, Some(text), after))
        });
        let (widened, draft_text, after_taken) = found.unwrap_or((target, None, 0));
        taken = widened.span.end;
        taken_region = widened.index + 1 + after_taken;
        prepared.push((widened, draft_text));
    }
    prepared
}


/// By how many neighbors before and after it `target` can be widened, smallest widening first.
fn widenings(target: &AiConflictTarget, output: &str) -> Vec<(usize, usize)> {
    let sizes = |side: usize, settled: usize| -> Vec<usize> {
        let mut size = 0;
        let added = target.neighbors[side].iter().map(|(_, state)| {
            size += state.text_len;
            size
        });
        std::iter::once(0).chain(added).take_while(|size| *size <= settled).collect()
    };
    let (before, after) = (sizes(0, target.settled_before), sizes(1, target.settled_after));
    let lines = |before: usize, after: usize| output[target.span.start - before..target.span.end + after].lines().count();
    let mut found: Vec<(usize, usize)> = (0..before.len()).flat_map(|previous| (0..after.len()).map(move |next| (previous, next))).collect();
    found.retain(|&(previous, next)| (previous, next) == (0, 0) || lines(before[previous], after[next]) <= MAX_WIDENED_LINES);
    found.sort_by_key(|&(previous, next)| (previous + next, before[previous] + after[next]));
    found
}


fn region_draft(draft: &Draft, target: &AiConflictTarget, output: &str) -> Option<String> {
    let before = &output[target.span.start - target.settled_before..target.span.start];
    let after = &output[target.span.end..target.span.end + target.settled_after];
    draft.region_text(&joined_hunk(&target.entries, 1), &joined_hunk(&target.entries, 2), before, after)
}


/// Asks for the merge of one region, and once more if the answer has a flaw. If the second answer has one too, the draft is the result, or the region has none.
fn resolve_one(ai: &AiService, endpoint: &str, question: &Question<'_>, job: &Job<'_>) -> Result<String, AiError> {
    let prompt = build_prompt(question);
    let mut turns: Vec<&str> = EXAMPLES.to_vec();
    turns.push(&prompt);
    let ask = |turns: &[&str]| ai.chat_json(endpoint, SYSTEM_PROMPT, turns, "merge_resolution", resolve_schema(), job.cancel_flag());
    let raw = ask(&turns)?;
    let first = tidy_answer(&parse_answer(&raw, question.target)?, question);
    let allowed = allowed_error_count(question);
    let Some(flaw) = find_flaw(&first, question, allowed) else {
        return Ok(first);
    };
    if job.is_canceled() {
        return Err(AiError::Canceled);
    }
    log::info!("ai resolve: asking again about region {}: {flaw}", question.target.index);
    let correction = format!("Your answer {flaw}. Write the merge again, with everything B changed in A and everything C changed in A.\n");
    turns.extend([raw.as_str(), correction.as_str()]);
    let second = tidy_answer(&parse_answer(&ask(&turns)?, question.target)?, question);
    let Some(flaw) = find_flaw(&second, question, allowed) else {
        return Ok(second);
    };
    match question.draft {
        Some(draft) if !has_new_errors(draft, question, allowed) => {
            log::info!("ai resolve: region {} gets the draft: the answer {flaw}", question.target.index);
            Ok(draft.to_string())
        }
        _ => Err(AiError::BadAnswer(format!("the AI's answer {flaw}"))),
    }
}


/// What is wrong with a merge, as the end of a sentence that starts with "the answer".
fn find_flaw(text: &str, question: &Question<'_>, allowed_errors: Option<usize>) -> Option<String> {
    if has_new_errors(text, question, allowed_errors) {
        return Some("has syntax errors".to_string());
    }
    let target = question.target;
    let hunk_c = target.hunk_c.as_deref()?;
    let is_draft = question.draft.is_some_and(|draft| is_same_code(text, draft));
    if is_draft {
        return None;
    }
    let sides = [("B", target.hunk_b.as_str()), ("C", hunk_c)];
    for (index, (name, _)) in sides.iter().enumerate() {
        let other = sides[1 - index].1;
        if is_same_code(text, other)
            && !is_same_code(sides[index].1, other)
            && !side_changes_are_in(&target.hunk_a, sides[index].1, other)
            && !Draft::hunk_text(&target.hunk_a, &target.hunk_b, hunk_c).is_some_and(|merged| is_same_code(&merged, other))
        {
            return Some(format!("leaves out what {name} changed"));
        }
    }
    let has_name = |code: &str, wanted: &str| names(code).any(|name| name == wanted);
    let is_missing = |name: &&str| {
        !has_name(&target.hunk_a, name) && !has_name(text, name) && question.draft.is_none_or(|draft| has_name(draft, name)) && !is_removed_elsewhere(name, question.work)
    };
    if let Some(missing) = sides.into_iter().map(|(_, code)| code).chain(question.draft).flat_map(names).find(is_missing) {
        return Some(format!("leaves out a change (`{missing}` is missing)"));
    }
    let has_line = |code: &str, wanted: &str| code_lines(code).any(|line| line == wanted);
    let is_lost = |line: &&str| {
        line.contains(char::is_alphanumeric) && sides.iter().all(|(_, code)| has_line(code, line)) && !has_line(text, line) && question.draft.is_none_or(|draft| has_line(draft, line))
    };
    if let Some(lost) = code_lines(&target.hunk_a).find(is_lost) {
        return Some(format!("leaves out the line `{lost}` that both B and C keep"));
    }
    let Some(draft) = question.draft else {
        return contradiction(text, question).map(|(b, c)| format!("has both `{b}` and `{c}`, which replace the same line"));
    };
    let is_left_out = |line: &&str| {
        line.contains(char::is_alphanumeric) && sides.iter().any(|(_, code)| has_line(code, line)) && !has_line(text, line) && !names(line).any(|name| is_removed_elsewhere(name, question.work))
    };
    if let Some(left_out) = code_lines(draft).find(is_left_out) {
        return Some(format!("leaves out the line `{left_out}`"));
    }
    let is_old_name = |name: &&str| !has_name(draft, name) && is_removed_elsewhere(name, question.work);
    if let Some(old) = names(text).find(is_old_name) {
        return Some(format!("still has the name `{old}` that one side replaced"));
    }
    for (label, code) in sides {
        let is_outdated = |line: &&str| line.contains(char::is_alphanumeric) && !has_line(code, line) && has_line(text, line) && !has_line(draft, line);
        if let Some(outdated) = code_lines(&target.hunk_a).find(is_outdated) {
            return Some(format!("still has the line `{outdated}` that {label} replaced or removed"));
        }
    }
    None
}


/// Whether every line addition and removal from `base` to `side` is already present in `other`, preserving order.
fn side_changes_are_in(base: &str, side: &str, other: &str) -> bool {
    let (a, s, o): (Vec<&str>, Vec<&str>, Vec<&str>) = (code_lines(base).collect(), code_lines(side).collect(), code_lines(other).collect());
    let mut interner = Interner::new(a.len() + s.len());
    let before = a.iter().map(|line| interner.intern(*line)).collect();
    let after = s.iter().map(|line| interner.intern(*line)).collect();
    let input = InternedInput { before, after, interner };
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);
    let mut is_added = vec![false; s.len()];
    let mut removed = Vec::new();
    for hunk in diff.hunks() {
        for flag in &mut is_added[hunk.after.start as usize..hunk.after.end as usize] {
            *flag = true;
        }
        removed.extend_from_slice(&a[hunk.before.start as usize..hunk.before.end as usize]);
    }
    let mut pos = 0usize;
    for (index, line) in s.iter().enumerate() {
        if !is_added[index] && !o.contains(line) {
            continue;
        }
        let Some(found) = o[pos..].iter().position(|candidate| candidate == line) else {
            return false;
        };
        pos += found + 1;
    }
    let count = |lines: &[&str], target: &str| lines.iter().filter(|&&line| line == target).count();
    removed.into_iter().all(|line| count(&o, line) <= count(&s, line))
}


/// A line of B and one of C in `text` that replace the same line of A and give the same part of it a different value, so that only one of them can be right.
fn contradiction<'a>(text: &str, question: &Question<'a>) -> Option<(&'a str, &'a str)> {
    let target = question.target;
    let hunk_c = target.hunk_c.as_deref()?;
    let is_in = |code: &str, wanted: &str| code_lines(code).any(|line| line == wanted);
    let new_lines = |code: &'a str| code_lines(code).filter(|line| is_in(text, line) && !is_in(&target.hunk_a, line)).collect::<Vec<_>>();
    let replaced: Vec<Vec<&str>> = code_lines(&target.hunk_a).filter(|line| !is_in(&target.hunk_b, line) && !is_in(hunk_c, line)).map(line_words).collect();
    let lines_c = new_lines(hunk_c);
    new_lines(&target.hunk_b).into_iter().find_map(|line_b| {
        let words_b = line_words(line_b);
        let contradicts = |line_c: &&&str| {
            let words_c = line_words(line_c);
            replaced.iter().any(|words_a| {
                let is_same_shape = words_a.len() == words_b.len() && words_a.len() == words_c.len();
                let mut differing = (0..words_a.len()).filter(|&at| words_a[at] != words_b[at] || words_a[at] != words_c[at]);
                let first = if is_same_shape { differing.next() } else { None };
                first.is_some_and(|at| words_a[at] != words_b[at] && words_a[at] != words_c[at] && words_b[at] != words_c[at]) && differing.next().is_none()
            })
        };
        lines_c.iter().find(contradicts).map(|line_c| (line_b, *line_c))
    })
}


/// Whether A has `name` and one of the sides has it nowhere, as after a rename. A merge is right to replace it then.
fn is_removed_elsewhere(name: &str, work: &AiResolveWork) -> bool {
    let has_name = |source: &String| names(source).any(|known| known == name);
    match work.sources.as_slice() {
        [a, sides @ ..] => has_name(a) && !sides.iter().all(has_name),
        [] => false,
    }
}


/// Whether two texts differ in indentation and blank lines at most.
fn is_same_code(left: &str, right: &str) -> bool {
    code_lines(left).eq(code_lines(right))
}


fn code_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty())
}


fn resolve_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "changes_b": { "type": "string", "maxLength": MAX_SUMMARY_CHARS },
            "changes_c": { "type": "string", "maxLength": MAX_SUMMARY_CHARS },
            "merged_lines": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["changes_b", "changes_c", "merged_lines"],
        "additionalProperties": false
    })
}


fn build_prompt(question: &Question<'_>) -> String {
    let Question { work, target, before, after, draft } = question;
    let mut prompt = format!("Language: {}\n", work.language);
    let mut add = |title: &str, text: &str| prompt.push_str(&format!("\n{title}:\n{}", ensure_block_display(text)));
    let (before, after) = (context_before(before), context_after(after));
    if !before.is_empty() {
        add("Lines before the conflict", &before);
    }
    let title = |name: &str, label: &Option<String>| label.as_ref().map_or_else(|| name.to_string(), |label| format!("{name} ({label})"));
    add(&title(if work.three_way { "A, the base" } else { "A" }, &work.labels.a), &target.hunk_a);
    add(&title("B", &work.labels.b), &target.hunk_b);
    if let Some(hunk_c) = &target.hunk_c {
        add(&title("C", &work.labels.c), hunk_c);
    }
    if let Some(draft) = draft {
        add("Draft", draft);
    } else if !target.structural_hint.is_empty() {
        add("What changed", &target.structural_hint);
    }
    if !after.is_empty() {
        add("Lines after the conflict", &after);
    }
    if !work.three_way {
        prompt.push_str("\nThere is no base: A and B are two versions of the same text. Combine what each of them adds. Leave changes_c empty.\n");
    }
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


fn context_before(before: &str) -> String {
    let lines: Vec<&str> = before.lines().collect();
    join_lines_clamped_tail(&lines[lines.len().saturating_sub(MAX_LINES_BEFORE)..], MAX_CONTEXT_CHARS)
}


fn context_after(after: &str) -> String {
    let lines: Vec<&str> = after.lines().take(MAX_LINES_AFTER).collect();
    join_lines_clamped_head(&lines, MAX_CONTEXT_CHARS)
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
            '\t' => cols += TAB_COLUMNS,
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


fn parse_answer(raw: &str, target: &AiConflictTarget) -> Result<String, AiError> {
    let parsed: ResolveResponse = serde_json::from_str(raw.trim()).map_err(|error| AiError::BadAnswer(format!("the AI returned invalid JSON: {error}")))?;
    let lines: Vec<&str> = parsed.merged_lines.iter().map(|line| line.trim_end_matches(['\r', '\n'])).collect();
    let mut text = lines.join("\n").replace("\r\n", "\n").replace('\r', "\n");
    if text.trim() == EMPTY_HUNK && !target.has_line(|line| line.trim() == EMPTY_HUNK) {
        text.clear();
    }
    if !target.has_line(is_code_fence) {
        text = without_code_fences(&text).to_string();
    }
    if text.lines().any(|line| is_conflict_marker(line) && !target.has_line(|known| known == line)) {
        return Err(AiError::BadAnswer("the AI's answer still has conflict markers".to_string()));
    }
    if (!text.is_empty() || lines == [""]) && !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}


/// Undoes what small models do to the text around the merge itself: removes the lines around the region that the answer repeats, and gives the answer the indentation of the hunks.
fn tidy_answer(answer: &str, question: &Question<'_>) -> String {
    let text = without_repeated_context(answer, question);
    match question.draft {
        Some(draft) if is_same_code(&text, draft) => draft.to_string(),
        _ => with_indentation(&text, question),
    }
}


fn without_repeated_context(answer: &str, question: &Question<'_>) -> String {
    let mut lines: Vec<&str> = answer.lines().collect();
    let is_own = |line: &str| question.target.has_line(|known| known.trim() == line) || question.draft.is_some_and(|draft| draft.lines().any(|known| known.trim() == line));
    let is_equal = |answer: &[&str], context: &[&str]| answer.iter().zip(context).all(|(line, known)| line.trim() == known.trim());
    let is_foreign = |answer: &[&str]| answer.iter().any(|line| !line.trim().is_empty() && !is_own(line.trim()));
    let before: Vec<&str> = question.before.lines().collect();
    let count = (1..=lines.len().min(before.len()).min(MAX_LINES_BEFORE)).rev().find(|&count| is_equal(&lines[..count], &before[before.len() - count..]) && is_foreign(&lines[..count]));
    lines.drain(..count.unwrap_or(0));
    let repeats_before = count.is_some();
    let after: Vec<&str> = question.after.lines().take(MAX_LINES_AFTER).collect();
    let count = (1..=lines.len().min(after.len())).rev().find(|&count| {
        let end = &lines[lines.len() - count..];
        is_equal(end, &after[..count]) && (repeats_before || is_foreign(end))
    });
    lines.truncate(lines.len() - count.unwrap_or(0));
    lines.iter().map(|line| format!("{line}\n")).collect()
}


/// Moves the whole answer so that as many of its lines as possible have the indentation they have in the draft or a hunk, and writes the indentation with tabs or spaces as the hunks do.
fn with_indentation(answer: &str, question: &Question<'_>) -> String {
    let known: Vec<&str> = question.draft.into_iter().chain(question.target.hunks()).flat_map(str::lines).filter(|line| !line.trim().is_empty()).collect();
    let mut votes: Vec<(isize, usize)> = Vec::new();
    for line in answer.lines().filter(|line| !line.trim().is_empty()) {
        let mut shifts: Vec<isize> = known.iter().filter(|known| known.trim() == line.trim()).map(|known| leading_cols(known) as isize - leading_cols(line) as isize).collect();
        shifts.sort_unstable();
        shifts.dedup();
        for shift in shifts {
            match votes.iter_mut().find(|(voted, _)| *voted == shift) {
                Some((_, count)) => *count += 1,
                None => votes.push((shift, 1)),
            }
        }
    }
    let first_answer = answer.lines().find(|line| !line.trim().is_empty());
    let shift = match votes.iter().max_by_key(|(shift, count)| (*count, Reverse(shift.unsigned_abs()))) {
        Some((shift, _)) => *shift,
        None => known.first().zip(first_answer).map_or(0, |(known, line)| leading_cols(known) as isize - leading_cols(line) as isize),
    };
    let uses_tabs = known.iter().any(|line| line.starts_with('\t'));
    let uses_spaces = known.iter().any(|line| line.starts_with(' '));
    let mut text = String::with_capacity(answer.len());
    for line in answer.lines() {
        let code = line.trim_start();
        if !code.is_empty() {
            let columns = leading_cols(line).saturating_add_signed(shift);
            match known.iter().find(|known| known.trim() == line.trim() && leading_cols(known) == columns) {
                Some(known) => text.push_str(indent_of(known)),
                None if uses_tabs => {
                    text.extend(std::iter::repeat_n('\t', columns / TAB_COLUMNS));
                    text.extend(std::iter::repeat_n(' ', columns % TAB_COLUMNS));
                }
                None if uses_spaces || shift != 0 => text.extend(std::iter::repeat_n(' ', columns)),
                None => text.push_str(indent_of(line)),
            }
            text.push_str(code);
        }
        text.push('\n');
    }
    text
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


/// How many syntax errors D may have once the region is resolved: as many as with the best of the hunks. Where both sides have more than the base, the errors are in what each side added, and a merge has them all. `None` when the language can't be parsed.
fn allowed_error_count(question: &Question<'_>) -> Option<usize> {
    let counts = question.target.hunks().map(|hunk| candidate_error_count(question, hunk)).collect::<Option<Vec<_>>>()?;
    match counts[..] {
        [a, b, c] if b > a && c > a => Some(b + c - a),
        _ => counts.into_iter().min(),
    }
}


fn has_new_errors(text: &str, question: &Question<'_>, allowed: Option<usize>) -> bool {
    allowed.is_some_and(|allowed| candidate_error_count(question, text).unwrap_or(0) > allowed)
}


fn candidate_error_count(question: &Question<'_>, text: &str) -> Option<usize> {
    let language = question.work.language.as_str();
    if !parsed::supports(language) {
        return None;
    }
    parsed::error_count_in_text(language, &[question.before, text, question.after].concat())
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
            entries: vec![(
                Region { hunks: vec![span.clone(); 3], status: RegionStatus::Merge(MergeStatus::Conflict), rows: Vec::new() },
                RegionState { merge: RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 }, text_len: span.len() },
            )],
            neighbors: [Vec::new(), Vec::new()],
            hunk_a: a.to_string(),
            hunk_b: b.to_string(),
            hunk_c: Some(c.to_string()),
            span,
            settled_before: 0,
            settled_after: 0,
            structural_hint: analyze_structural_changes(a, b, Some(c)),
        }
    }

    fn rename_target() -> AiConflictTarget {
        target("", 0..0, "    testFunc(a)\n", "    testFunc(b)\n", "    testFuncHandler(a)\n")
    }

    fn work(output: &str, targets: Vec<AiConflictTarget>) -> AiResolveWork {
        AiResolveWork { language: "Rust".to_string(), labels: Labels::default(), three_way: true, sources: Vec::new(), output: output.into(), targets }
    }

    fn question(work: &AiResolveWork) -> Question<'_> {
        let target = &work.targets[0];
        Question { work, target, before: &work.output[..target.span.start], after: &work.output[target.span.end..], draft: None }
    }

    fn answer(code: &str) -> String {
        json!({ "changes_b": "", "changes_c": "", "merged_lines": [code] }).to_string()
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
        assert_eq!(outcome.resolved, [AiResolution { entries: work.targets[0].entries.clone(), previous: String::new(), text: "    testFuncHandler(b)\n".to_string() }]);
        assert!(outcome.failures.is_empty());
    }

    #[test]
    fn asks_once_more_when_the_answer_has_new_syntax_errors() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "foo();\n", "bar();\n", "baz();\n")]);
        let outcome = run_with(&["foo(\n", "bar(baz);\n"], &work).expect("Test: repairs");
        assert_eq!(texts(&outcome), ["bar(baz);\n"]);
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
        let outcome = run_with(&[markers, "bar(baz);\n"], &work).expect("Test: finishes");
        assert_eq!(texts(&outcome), ["bar(baz);\n"]);
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn results_before_a_lost_connection_are_kept() {
        let output = "fn main() {\n    x();\n}\n";
        let conflict = |at: usize| target(output, at..at, "foo();\n", "bar();\n", "baz();\n");
        let work = work(output, vec![conflict(12), conflict(21), conflict(21)]);
        let outcome = run_with(&["bar(baz);\n"], &work).expect("Test: finishes");
        assert_eq!(texts(&outcome), ["bar(baz);\n"]);
        assert_eq!(outcome.failures.len(), 2);
    }

    #[test]
    fn a_region_is_checked_together_with_the_regions_resolved_before_it() {
        let output = "fn main() {\n    x();\n}\n";
        let head = target(output, 12..12, "if x {\n", "if x && y {\n", "if x && z {\n");
        let tail = target(output, 21..21, "}\n", "} // y\n", "} // z\n");
        let work = work(output, vec![head, tail]);
        let outcome = run_with(&["if x && y && z {\n", "// y z\n", "} // y z\n"], &work).expect("Test: resolves");
        assert_eq!(texts(&outcome), ["if x && y && z {\n", "} // y z\n"]);
    }

    #[test]
    fn syntax_errors_that_both_sides_add_are_allowed() {
        let output = "fn main() {\n}\n";
        let conflict = target(output, 12..12, "", "a(;\n", "b(;\n");
        let work = work(output, vec![conflict]);
        let question = question(&work);
        let one = candidate_error_count(&question, "a(;\n").expect("Test: Rust parses");
        assert!(one > 0);
        assert_eq!(allowed_error_count(&question), Some(2 * one));
    }

    #[test]
    fn keeps_the_indentation_of_the_first_line() {
        assert_eq!(parse_answer(&answer("    testFuncHandler(b)\n"), &rename_target()), Ok("    testFuncHandler(b)\n".to_string()));
    }

    #[test]
    fn unwraps_a_fenced_answer_unless_the_hunks_have_fences() {
        let fenced = "```rust\n    testFuncHandler(b)\n```";
        assert_eq!(parse_answer(&answer(fenced), &rename_target()), Ok("    testFuncHandler(b)\n".to_string()));
        let markdown = target("", 0..0, "```\na\n```\n", "```\nb\n```\n", "```\nc\n```\n");
        assert_eq!(parse_answer(&answer("```\nb c\n```"), &markdown), Ok("```\nb c\n```\n".to_string()));
    }

    #[test]
    fn an_answer_that_repeats_the_empty_hunk_placeholder_is_empty() {
        assert_eq!(parse_answer(&answer("<empty>"), &rename_target()), Ok(String::new()));
    }

    #[test]
    fn rejects_conflict_markers_but_not_lines_that_only_look_like_them() {
        for marker in ["<<<<<<< ours", "=======", "||||||| base", ">>>>>>>"] {
            assert!(matches!(parse_answer(&answer(&format!("a\n{marker}\nb")), &rename_target()), Err(AiError::BadAnswer(_))), "{marker}");
        }
        for line in ["==========", "<<<<<<<<", ">>>>>>>>x"] {
            assert!(parse_answer(&answer(&format!("a\n{line}\nb")), &rename_target()).is_ok(), "{line}");
        }
        let heading = target("", 0..0, "Heading\n=======\n", "Heading\n=======\nb\n", "Heading\n=======\nc\n");
        assert!(parse_answer(&answer("Heading\n=======\nb\nc\n"), &heading).is_ok());
    }

    const SCOPE: [&str; 3] = [
        "fn run() {\n    if on {\n        send(a);\n        done();\n    }\n}\n",
        "fn run() {\n    send(a);\n    done();\n}\n",
        "fn run() {\n    if on {\n        send(a, 1);\n        done();\n    }\n}\n",
    ];

    /// The whole body of `SCOPE` as one conflict.
    fn scope_work() -> AiResolveWork {
        let output = "fn run() {\n}\n";
        let mut target = target(output, 11..11, "    if on {\n        send(a);\n        done();\n    }\n", "    send(a);\n    done();\n", "    if on {\n        send(a, 1);\n        done();\n    }\n");
        target.entries[0].0.hunks = vec![1..5, 1..3, 1..5];
        (target.settled_before, target.settled_after) = (11, 2);
        AiResolveWork { sources: SCOPE.map(str::to_string).to_vec(), ..work(output, vec![target]) }
    }

    #[test]
    fn an_answer_without_indentation_gets_the_one_of_the_draft() {
        let outcome = run_with(&["send(a, 1);\ndone();\n"], &scope_work()).expect("Test: resolves");
        assert_eq!(texts(&outcome), ["    send(a, 1);\n    done();\n"]);
    }

    #[test]
    fn lines_from_around_the_region_are_removed_from_the_answer() {
        let outcome = run_with(&["fn run() {\n    send(a, 1);\n    done();\n}\n"], &scope_work()).expect("Test: resolves");
        assert_eq!(texts(&outcome), ["    send(a, 1);\n    done();\n"]);
    }

    #[test]
    fn answers_that_lose_a_change_twice_are_replaced_by_the_draft() {
        let outcome = run_with(&["send(a);\ndone();\n", "if on {\n    send(a, 1);\n    done();\n}\n"], &scope_work()).expect("Test: resolves");
        assert_eq!(texts(&outcome), ["    send(a, 1);\n    done();\n"]);
    }

    #[test]
    fn a_contradiction_stays_unresolved_when_the_answers_take_one_side() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "    f(1);\n", "    f(2);\n", "    f(3);\n")]);
        let outcome = run_with(&["    f(2);", "    f(3);"], &work).expect("Test: finishes");
        assert!(outcome.resolved.is_empty());
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn an_answer_may_not_keep_a_line_a_side_replaced_or_miss_what_it_added() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "f(1);\ng();\n", "f(1);\ng();\nh();\n", "f(2);\ng();\n")]);
        let question = Question { draft: Some("f(2);\ng();\nh();\n"), ..question(&work) };
        let flaw = |text: &str| find_flaw(text, &question, None);
        assert_eq!(flaw("f(2);\ng();\nh();\n"), None);
        assert!(flaw("f(1);\nf(2);\ng();\nh();\n").is_some_and(|flaw| flaw.contains("`f(1);`")));
        assert!(flaw("f(2);\ng();\nk();\n").is_some_and(|flaw| flaw.contains("`h`")));
    }

    #[test]
    fn an_answer_may_not_lose_a_line_both_sides_keep() {
        let output = "def read(path):\n    return parse(data)\n";
        let a = "    f = open(path)\n    data = f.read()\n    f.close()\n";
        let b = "    with open(path) as f:\n        data = f.read()\n";
        let c = "    f = open(path, encoding=\"utf-8\")\n    data = f.read()\n    f.close()\n";
        let work = work(output, vec![target(output, 16..16, a, b, c)]);
        let flaw = |text: &str| find_flaw(text, &question(&work), None);
        assert!(flaw("    with open(path, encoding=\"utf-8\") as f:\n").is_some_and(|flaw| flaw.contains("`data = f.read()`")));
        assert_eq!(flaw("    with open(path, encoding=\"utf-8\") as f:\n        data = f.read()\n"), None);
    }

    #[test]
    fn an_answer_may_not_lose_a_line_one_side_changed() {
        let output = "fn main() {\n}\n";
        let work = work(output, vec![target(output, 12..12, "f(1);\nreturn a;\n", "f(1);\nreturn b;\n", "f(1, 2);\nreturn a;\n")]);
        let question = Question { draft: Some("f(1, 2);\nreturn b;\n"), ..question(&work) };
        assert!(find_flaw("f(1, 2);\ng(b);\n", &question, None).is_some_and(|flaw| flaw.contains("`return b;`")));
        assert_eq!(find_flaw("f(1, 2);\n\nreturn b;\n", &question, None), None);
    }

    #[test]
    fn an_answer_may_not_have_both_of_two_contradicting_lines() {
        let output = "fn main() {\n}\n";
        let flaw = |a: &str, b: &str, c: &str, text: &str| {
            let work = work(output, vec![target(output, 12..12, a, b, c)]);
            find_flaw(text, &question(&work), None)
        };
        let both = flaw("return 10;\n", "return 20;\n", "return 30;\n", "return 20;\nreturn 30;\n");
        assert_eq!(both.as_deref(), Some("has both `return 20;` and `return 30;`, which replace the same line"));
        assert!(flaw("set(FAST);\ngo();\n", "set(SAFE);\ngo();\n", "set(TURBO);\ngo();\n", "set(SAFE);\nset(TURBO);\ngo();\n").is_some());
        assert_eq!(flaw("", "use b;\n", "use c;\n", "use b;\nuse c;\n"), None);
        assert_eq!(flaw("use a;\n", "use a;\nuse b;\n", "use a;\nuse c;\n", "use a;\nuse b;\nuse c;\n"), None);
    }

    #[test]
    fn an_answer_may_not_keep_a_name_a_side_replaced() {
        let output = "fn main() {\n}\n";
        let (a, b, c) = ("open(f);\nread(f);\n", "open(file);\nread(file);\n", "open(f);\ncheck(f);\nread(f);\n");
        let mut work = work(output, vec![target(output, 12..12, a, b, c)]);
        work.sources = [a, b, c].map(str::to_string).to_vec();
        let merged = "open(file);\ncheck(file);\nread(file);\n";
        let question = Question { draft: Some(merged), ..question(&work) };
        assert!(find_flaw("open(file);\ncheck(f);\nread(file);\n", &question, None).is_some_and(|flaw| flaw.contains("`f`")));
        assert_eq!(find_flaw(merged, &question, None), None);
    }

    #[test]
    fn a_name_the_other_side_renamed_may_be_missing() {
        let output = "fn main() {\n}\n";
        let conflict = target(output, 12..12, "f(1);\n", "f(2);\n", "f(1);\ng(cfg);\n");
        let mut work = work(output, vec![conflict]);
        assert!(find_flaw("f(2);\ng(config);\n", &question(&work), None).is_some());
        work.sources = ["let cfg;\nf(1);\n", "let config;\nf(2);\n", "let cfg;\nf(1);\ng(cfg);\n"].map(str::to_string).to_vec();
        assert_eq!(find_flaw("f(2);\ng(config);\n", &question(&work), None), None);
    }

    #[test]
    fn the_prompt_has_the_draft_and_the_text_of_d_around_the_region() {
        let mut work = scope_work();
        let (target, draft) = with_drafts(&work).remove(0);
        assert_eq!(draft.as_deref(), Some("    send(a, 1);\n    done();\n"));
        work.targets = vec![target];
        let prompt = build_prompt(&Question { draft: draft.as_deref(), ..question(&work) });
        assert!(prompt.contains("Lines before the conflict:\nfn run() {\n") && prompt.contains("Lines after the conflict:\n}\n"), "{prompt}");
        assert!(prompt.contains("Draft:\n    send(a, 1);\n    done();\n"), "{prompt}");
    }

    #[test]
    fn two_conflicts_do_not_claim_the_same_zero_byte_neighbor() {
        let output = "fn run() {\n}\n";
        let a = "fn run() {\n    f(x, y);\n    keep();\n}\n";
        let b = "fn run() {\n    f(\n      x2, y);\n    keep();\n}\n";
        let c = "fn run() {\n    f(x, y2\n    );\n    keep();\n}\n";
        let deleted = (
            Region { hunks: vec![2..2, 2..3, 2..3], status: RegionStatus::Merge(MergeStatus::Unchanged), rows: Vec::new() },
            RegionState { merge: RegionMerge { choice: Choice::Hunks(vec![kdiff4_protocol::Document::A]), edited: false, ai_resolved: false, output_lines: 0 }, text_len: 0 },
        );
        let mut first = target(output, 11..11, "    f(x, y);\n", "    f(\n", "    f(x, y2\n");
        first.index = 1;
        first.entries[0].0.hunks = vec![1..2, 1..2, 1..2];
        first.neighbors = [Vec::new(), vec![deleted.clone()]];
        first.settled_before = 11;
        let mut second = target(output, 11..11, "    keep();\n", "    keep();\n", "    keep();\n");
        second.index = 3;
        second.entries[0].0.hunks = vec![2..3, 3..4, 3..4];
        second.neighbors = [vec![deleted], Vec::new()];
        second.settled_after = 2;
        let work = AiResolveWork { sources: [a, b, c].map(str::to_string).to_vec(), ..work(output, vec![first, second]) };
        let prepared = with_drafts(&work);
        assert_eq!(prepared[0].0.entries.len(), 2);
        assert_eq!(prepared[1].0.entries.len(), 1);
    }

    #[test]
    fn a_superset_side_is_accepted_without_a_draft() {
        let output = "void run() {\n}\n";
        let a = "sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n";
        let b = "sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\nmemFs->EraseFile(sceneResPath);\n";
        let c = "sceneResPath = levelPrefabInfo.tag.GetURISubpath();\nmemFs->EraseFile(sceneResPath);\n";
        let w = work(output, vec![target(output, 13..13, a, b, c)]);
        let q = question(&w);
        assert_eq!(find_flaw(b, &q, None), None);
        assert!(find_flaw(c, &q, None).is_some());

        let w2 = work(output, vec![target(output, 13..13, "foo(a, b);\n", "foo(a2, b2);\n", "foo(a2, b);\n")]);
        assert_eq!(find_flaw("foo(a2, b2);\n", &question(&w2), None), None);
    }

    #[test]
    fn taking_one_side_still_fails_for_reorders_and_opposite_side_additions() {
        let output = "void run() {\n}\n";
        let reordered = work(output, vec![target(output, 13..13, "a();\nb();\n", "a();\nb();\nc();\n", "b();\na();\n")]);
        assert!(find_flaw("a();\nb();\nc();\n", &question(&reordered), None).is_some());

        let opposite = work(output, vec![target(output, 13..13, "setup();\nrun();\n", "log();\nsetup();\nrun2();\n", "setup();\nrun();\nlog();\n")]);
        assert!(find_flaw("log();\nsetup();\nrun2();\n", &question(&opposite), None).is_some());
    }

    #[test]
    fn resolves_superset_conflict_on_first_try_with_exact_draft() {
        let a = "void run() {\n    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n}\n";
        let b = "void run() {\n    sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\n    memFs->EraseFile(sceneResPath);\n}\n";
        let c = "void run() {\n    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n    memFs->EraseFile(sceneResPath);\n}\n";
        let output = "void run() {\n}\n";
        let hunk_a = "    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n";
        let hunk_b = "    sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\n    memFs->EraseFile(sceneResPath);\n";
        let hunk_c = "    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n    memFs->EraseFile(sceneResPath);\n";
        let mut t = target(output, 13..13, hunk_a, hunk_b, hunk_c);
        t.entries[0].0.hunks = vec![1..2, 1..3, 1..3];
        (t.settled_before, t.settled_after) = (13, 2);
        let w = AiResolveWork { language: "C++".to_string(), sources: [a, b, c].map(str::to_string).to_vec(), ..work(output, vec![t]) };
        let prepared = with_drafts(&w);
        assert_eq!(prepared[0].1.as_deref(), Some(hunk_b));
        let outcome = run_with(&[hunk_b], &w).expect("Test: resolves on first attempt");
        assert_eq!(texts(&outcome), [hunk_b]);
        assert!(outcome.failures.is_empty());
    }
}
