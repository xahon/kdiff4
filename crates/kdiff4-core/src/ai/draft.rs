use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, Interner};

/// How many lines around a region have to agree between D and the draft before the draft's text for the region is used.
const ANCHOR_LINES: usize = 8;
/// How often a side has to replace a name with the same new one for this to count as a rename. Replacing it once can be a different call or value as well.
const MIN_RENAMED_USES: usize = 2;


/// A 3-way merge of whole documents that ignores indentation when it matches lines, and merges lines changed on both sides word by word. Unlike the regular merge it finds small edits inside a block that the other side moved into or out of a scope, but it knows nothing of what the text means. It serves the local AI as a draft.
pub(super) struct Draft {
    lines: Vec<String>,
    /// The ranges of `lines` that stand for changes the draft can't merge, sorted.
    failed: Vec<Range<usize>>,
    /// For B and C, where in `lines` each line of the document begins. An entry is the range of possible positions, since lines only the other side has can be on either side of the border, or `None` where the document's lines were merged as a block.
    borders: [Vec<Option<(usize, usize)>>; 2],
    /// The new names of what B or C renamed everywhere.
    renames: HashMap<String, String>,
}


impl Draft {
    /// Merges the changes from `a` to `b` and from `a` to `c`.
    pub(super) fn new(a: &str, b: &str, c: &str) -> Self {
        let mut draft = Merger::new(document_lines(a), document_lines(b), document_lines(c)).run();
        draft.renames = renames(a, b);
        for (old, new) in renames(a, c) {
            if draft.renames.get(&old).is_some_and(|known| *known != new) {
                draft.renames.remove(&old);
            } else {
                draft.renames.insert(old, new);
            }
        }
        draft
    }

    /// Merges `a`, `b`, and `c` as standalone hunks, returning `None` if any part cannot be merged mechanically.
    pub(super) fn hunk_text(a: &str, b: &str, c: &str) -> Option<String> {
        let draft = Draft::new(a, b, c);
        draft.failed.is_empty().then(|| draft.lines.iter().map(|line| format!("{line}\n")).collect())
    }

    /// The draft's text for a region whose lines are `hunk_b` in B and `hunk_c` in C. `before` and `after` are the settled text of D next to the region. `None` if the draft has no answer there or doesn't fit the text around it.
    pub(super) fn region_text(&self, hunk_b: &Range<usize>, hunk_c: &Range<usize>, before: &str, after: &str) -> Option<String> {
        let before = document_lines(before);
        let after = document_lines(after);
        let range = self.region_lines(0, hunk_b, &before, &after).or_else(|| self.region_lines(1, hunk_c, &before, &after))?;
        if self.failed.iter().any(|failed| failed.start < range.end && range.start < failed.end) {
            return None;
        }
        Some(self.lines[range].iter().map(|line| format!("{}\n", self.renamed(line))).collect())
    }

    /// `line` with the new names, for a line that the side without the rename added.
    fn renamed(&self, line: &str) -> String {
        line.split_inclusive(|ch| word_kind(ch) != WordKind::Name)
            .map(|part| {
                let name = part.trim_end_matches(|ch| word_kind(ch) != WordKind::Name);
                self.renames.get(name).map_or_else(|| part.to_string(), |new| format!("{new}{}", &part[name.len()..]))
            })
            .collect()
    }

    fn region_lines(&self, side: usize, hunk: &Range<usize>, before: &[&str], after: &[&str]) -> Option<Range<usize>> {
        let border = |line: usize| self.borders[side].get(line).copied().flatten();
        let (first_start, last_start) = border(hunk.start)?;
        let (first_end, last_end) = border(hunk.end)?;
        let before = &before[before.len().saturating_sub(ANCHOR_LINES)..];
        let after = &after[..after.len().min(ANCHOR_LINES)];
        let start = only((first_start..=last_start).filter(|&start| ends_with(&self.lines[..start], before)))?;
        let end = only((first_end..=last_end).filter(|&end| starts_with(&self.lines[end..], after)))?;
        (start <= end).then_some(start..end)
    }
}


/// The names of `a` that `side` replaced with a new name everywhere, with the new name.
fn renames(a: &str, side: &str) -> HashMap<String, String> {
    let (base_lines, side_lines) = (document_lines(a), document_lines(side));
    let base: Vec<&str> = words(&base_lines, &(0..base_lines.len())).iter().map(|word| word.text).collect();
    let other: Vec<&str> = words(&side_lines, &(0..side_lines.len())).iter().map(|word| word.text).collect();
    let base_names: HashSet<&str> = base.iter().copied().collect();
    let other_names: HashSet<&str> = other.iter().copied().collect();
    let is_name = |word: &str| word.starts_with(|ch: char| ch.is_alphabetic() || ch == '_');
    let mut found: HashMap<&str, Vec<&str>> = HashMap::new();
    for edit in edits(&base, &other, false) {
        if edit.base.len() == 1 && edit.side.len() == 1 {
            found.entry(base[edit.base.start]).or_default().push(other[edit.side.start]);
        }
    }
    found
        .into_iter()
        .filter(|(old, news)| {
            let new = news[0];
            news.len() >= MIN_RENAMED_USES && news.iter().all(|other| *other == new) && is_name(old) && is_name(new) && !other_names.contains(old) && !base_names.contains(new)
        })
        .map(|(old, news)| (old.to_string(), news[0].to_string()))
        .collect()
}


fn only(mut items: impl Iterator<Item = usize>) -> Option<usize> {
    let item = items.next()?;
    items.next().is_none().then_some(item)
}


fn starts_with(lines: &[String], wanted: &[&str]) -> bool {
    lines.len() >= wanted.len() && lines.iter().zip(wanted).all(|(line, wanted)| line == wanted)
}


fn ends_with(lines: &[String], wanted: &[&str]) -> bool {
    lines.len() >= wanted.len() && lines[lines.len() - wanted.len()..].iter().zip(wanted).all(|(line, wanted)| line == wanted)
}


fn document_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}


/// A change from `base` lines or words of A to `side` ones of B or C.
#[derive(Debug, Clone)]
struct Edit {
    base: Range<usize>,
    side: Range<usize>,
}


/// Changes of B and C that touch the same part of A.
struct Group {
    base: Range<usize>,
    sides: [Range<usize>; 2],
    changed: [bool; 2],
}


fn edits<T: Eq + Hash + Copy>(base: &[T], side: &[T], postprocess: bool) -> Vec<Edit> {
    let mut interner = Interner::new(base.len() + side.len());
    let before = base.iter().map(|item| interner.intern(*item)).collect();
    let after = side.iter().map(|item| interner.intern(*item)).collect();
    let input = InternedInput { before, after, interner };
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    if postprocess {
        diff.postprocess_no_heuristic(&input);
    }
    diff.hunks()
        .map(|hunk| Edit {
            base: hunk.before.start as usize..hunk.before.end as usize,
            side: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect()
}


/// Splits every edit that keeps the number of lines into edits of one line, so that only the lines the other side changed as well have to be merged with it.
fn split_by_line(edits: Vec<Edit>) -> Vec<Edit> {
    edits
        .into_iter()
        .flat_map(|edit| {
            if edit.base.len() == edit.side.len() {
                edit.base.zip(edit.side).map(|(base, side)| Edit { base: base..base + 1, side: side..side + 1 }).collect()
            } else {
                vec![edit]
            }
        })
        .collect()
}


/// Whether two line-level edits overlap or touch in a way where an insertion can interact with a non-empty replacement.
fn edits_overlap(first: &Edit, second: &Edit) -> bool {
    match (first.base.is_empty(), second.base.is_empty()) {
        (true, true) => first.base.start == second.base.start,
        (false, false) => first.base.start < second.base.end && second.base.start < first.base.end,
        (true, false) => (second.base.start < first.base.start && first.base.start < second.base.end)
            || ((first.base.start == second.base.start || first.base.start == second.base.end) && !second.side.is_empty()),
        (false, true) => (first.base.start < second.base.start && second.base.start < first.base.end)
            || ((second.base.start == first.base.start || second.base.start == first.base.end) && !first.side.is_empty()),
    }
}


/// Groups the edits of both sides using `joins` to decide whether `edit` belongs in the current group.
fn group_edits(edits: [Vec<Edit>; 2], joins: impl Fn(&Range<usize>, &[(usize, Edit)], usize, &Edit) -> bool) -> Vec<Group> {
    let mut all: Vec<(usize, Edit)> = edits.into_iter().enumerate().flat_map(|(side, edits)| edits.into_iter().map(move |edit| (side, edit))).collect();
    all.sort_by_key(|(side, edit)| (edit.base.start, edit.base.end, *side));
    let mut groups: Vec<(Range<usize>, Vec<(usize, Edit)>)> = Vec::new();
    for (side, edit) in all {
        if let Some((base, members)) = groups.last_mut()
            && joins(base, members, side, &edit)
        {
            base.end = base.end.max(edit.base.end);
            members.push((side, edit));
            continue;
        }
        groups.push((edit.base.clone(), vec![(side, edit)]));
    }
    let mut shifts = [0isize; 2];
    groups
        .into_iter()
        .map(|(base, members)| {
            let starts = shifts.map(|shift| base.start.strict_add_signed(shift));
            let mut changed = [false; 2];
            for (side, edit) in members {
                changed[side] = true;
                shifts[side] += edit.side.len() as isize - edit.base.len() as isize;
            }
            let ends = shifts.map(|shift| base.end.strict_add_signed(shift));
            Group { base, sides: [starts[0]..ends[0], starts[1]..ends[1]], changed }
        })
        .collect()
}


struct Merger<'a> {
    base: Vec<&'a str>,
    sides: [Vec<&'a str>; 2],
    /// For every line of A, the line of B and of C it is matched with.
    matches: Vec<[Option<usize>; 2]>,
    draft: Draft,
}


impl<'a> Merger<'a> {
    fn new(base: Vec<&'a str>, b: Vec<&'a str>, c: Vec<&'a str>) -> Self {
        let borders = [vec![None; b.len() + 1], vec![None; c.len() + 1]];
        let matches = vec![[None; 2]; base.len()];
        Self { base, sides: [b, c], matches, draft: Draft { lines: Vec::new(), failed: Vec::new(), borders, renames: HashMap::new() } }
    }

    fn run(mut self) -> Draft {
        let trimmed = |lines: &[&'a str]| lines.iter().map(|line| line.trim()).collect::<Vec<_>>();
        let base = trimmed(&self.base);
        let side_edits = [0, 1].map(|side| split_by_line(edits(&base, &trimmed(&self.sides[side]), true)));
        for (side, edits) in side_edits.iter().enumerate() {
            self.match_lines(side, edits);
        }
        let mut from = 0;
        let mut starts = [0usize; 2];
        for group in group_edits(side_edits, |_, members, _, edit| members.iter().any(|(_, member)| edits_overlap(member, edit))) {
            self.keep_lines(from..group.base.start, starts);
            self.merge_group(&group);
            from = group.base.end;
            starts = [group.sides[0].end, group.sides[1].end];
        }
        self.keep_lines(from..self.base.len(), starts);
        self.finish_borders();
        self.draft
    }

    fn match_lines(&mut self, side: usize, edits: &[Edit]) {
        let mut base = 0;
        let mut other = 0;
        for edit in edits {
            for line in base..edit.base.start {
                self.matches[line][side] = Some(other + line - base);
            }
            base = edit.base.end;
            other = edit.side.end;
        }
        for line in base..self.base.len() {
            self.matches[line][side] = Some(other + line - base);
        }
    }

    /// Copies lines all three documents have. They can differ in their indentation.
    fn keep_lines(&mut self, base: Range<usize>, starts: [usize; 2]) {
        for (offset, line) in base.enumerate() {
            let (b, c) = (starts[0] + offset, starts[1] + offset);
            let indent = merge_indent(indent_of(self.base[line]), indent_of(self.sides[0][b]), indent_of(self.sides[1][c]));
            let text = with_indent(&indent, self.sides[0][b].trim_start());
            self.push(vec![text], [b..b + 1, c..c + 1]);
        }
    }

    fn merge_group(&mut self, group: &Group) {
        let lines = match group.changed {
            [true, false] => Some(self.one_side(group, 0)),
            [false, true] => Some(self.one_side(group, 1)),
            _ => self.both_sides(group),
        };
        match lines {
            Some(lines) => self.push(lines, group.sides.clone()),
            None => {
                let from = self.draft.lines.len();
                self.push(vec![String::new()], group.sides.clone());
                self.draft.failed.push(from..self.draft.lines.len());
            }
        }
    }

    fn one_side(&self, group: &Group, side: usize) -> Vec<String> {
        group.sides[side].clone().map(|line| self.shifted_line(group, side, self.sides[side][line])).collect()
    }

    fn both_sides(&self, group: &Group) -> Option<Vec<String>> {
        for side in [0, 1] {
            if group.sides[side].is_empty() && self.moves_scope_at(side, group) {
                return Some(Vec::new());
            }
        }
        if let Some(lines) = self.merge_shared_lines(group) {
            return Some(lines);
        }
        self.merge_words(group)
    }

    /// Merges a group by anchoring on shared alphanumeric trimmed lines between B and C, then merging each gap separately.
    fn merge_shared_lines(&self, group: &Group) -> Option<Vec<String>> {
        let trimmed = |lines: &[&'a str]| lines.iter().map(|line| line.trim()).collect::<Vec<_>>();
        let (b_range, c_range) = (group.sides[0].clone(), group.sides[1].clone());
        let b_trim = trimmed(&self.sides[0][b_range.clone()]);
        let c_trim = trimmed(&self.sides[1][c_range.clone()]);
        if b_trim == c_trim {
            return Some(b_range.zip(c_range).map(|(b, c)| self.shared_line(group, b, c)).collect());
        }
        let mut runs: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let (mut b_pos, mut c_pos) = (0usize, 0usize);
        let push_run = |runs: &mut Vec<(Range<usize>, Range<usize>)>, b_start: usize, b_end: usize, c_start: usize, c_end: usize| {
            if b_start < b_end && b_trim[b_start..b_end].iter().any(|line| line.contains(char::is_alphanumeric)) {
                runs.push((b_range.start + b_start..b_range.start + b_end, c_range.start + c_start..c_range.start + c_end));
            }
        };
        for edit in edits(&b_trim, &c_trim, true) {
            push_run(&mut runs, b_pos, edit.base.start, c_pos, edit.side.start);
            b_pos = edit.base.end;
            c_pos = edit.side.end;
        }
        push_run(&mut runs, b_pos, b_trim.len(), c_pos, c_trim.len());
        if runs.is_empty() {
            return None;
        }
        let mut b_gaps = Vec::with_capacity(runs.len() + 1);
        let mut c_gaps = Vec::with_capacity(runs.len() + 1);
        let (mut b_from, mut c_from) = (b_range.start, c_range.start);
        for (b_run, c_run) in &runs {
            b_gaps.push(b_from..b_run.start);
            c_gaps.push(c_from..c_run.start);
            b_from = b_run.end;
            c_from = c_run.end;
        }
        b_gaps.push(b_from..b_range.end);
        c_gaps.push(c_from..c_range.end);
        let gap_count = runs.len() + 1;
        let gap_of = |gaps: &[Range<usize>], line: usize| gaps.iter().position(|gap| gap.contains(&line));
        let mut assigned: Vec<Option<usize>> = Vec::with_capacity(group.base.len());
        let mut last_known = 0usize;
        for line in group.base.clone() {
            let from_b = self.matches[line][0].map(|b_line| gap_of(&b_gaps, b_line));
            let from_c = self.matches[line][1].map(|c_line| gap_of(&c_gaps, c_line));
            let gap = match (from_b, from_c) {
                (Some(None), _) | (_, Some(None)) => return None,
                (Some(Some(b_gap)), Some(Some(c_gap))) if b_gap != c_gap => return None,
                (Some(Some(gap)), _) | (_, Some(Some(gap))) => {
                    if gap < last_known {
                        return None;
                    }
                    last_known = gap;
                    Some(gap)
                }
                (None, None) => None,
            };
            assigned.push(gap);
        }
        let mut idx = 0usize;
        let mut min_gap = 0usize;
        while idx < assigned.len() {
            if let Some(gap) = assigned[idx] {
                min_gap = gap;
                idx += 1;
                continue;
            }
            let start = idx;
            while idx < assigned.len() && assigned[idx].is_none() {
                idx += 1;
            }
            let max_gap = if idx < assigned.len() { assigned[idx].unwrap_or(gap_count - 1) } else { gap_count - 1 };
            let chosen = if min_gap == max_gap {
                min_gap
            } else {
                only((min_gap..=max_gap).filter(|&gap| !b_gaps[gap].is_empty() && !c_gaps[gap].is_empty()))
                    .or_else(|| only((min_gap..=max_gap).filter(|&gap| !b_gaps[gap].is_empty() || !c_gaps[gap].is_empty())))?
            };
            for slot in &mut assigned[start..idx] {
                *slot = Some(chosen);
            }
            min_gap = chosen;
        }
        let mut a_gaps = Vec::with_capacity(gap_count);
        let mut a_pos = group.base.start;
        let mut assigned_pos = 0usize;
        for gap in 0..gap_count {
            let start = a_pos;
            while assigned_pos < assigned.len() && assigned[assigned_pos] == Some(gap) {
                assigned_pos += 1;
                a_pos += 1;
            }
            a_gaps.push(start..a_pos);
        }
        let mut out = Vec::new();
        for gap in 0..gap_count {
            let sub = Group { base: a_gaps[gap].clone(), sides: [b_gaps[gap].clone(), c_gaps[gap].clone()], changed: [true, true] };
            let a_trim = trimmed(&self.base[sub.base.clone()]);
            let sub_b = trimmed(&self.sides[0][sub.sides[0].clone()]);
            let sub_c = trimmed(&self.sides[1][sub.sides[1].clone()]);
            if sub_b == a_trim && sub_c == a_trim {
                for (offset, line) in sub.base.clone().enumerate() {
                    let (b, c) = (sub.sides[0].start + offset, sub.sides[1].start + offset);
                    let indent = merge_indent(indent_of(self.base[line]), indent_of(self.sides[0][b]), indent_of(self.sides[1][c]));
                    out.push(with_indent(&indent, self.sides[0][b].trim_start()));
                }
            } else if sub_c == a_trim {
                out.extend(self.one_side(&sub, 0));
            } else if sub_b == a_trim {
                out.extend(self.one_side(&sub, 1));
            } else if [0, 1].into_iter().any(|side| sub.sides[side].is_empty() && self.moves_scope_at(side, &sub)) {
                // Scope wrapper removed by one side while the other edited it.
            } else {
                out.extend(self.merge_words(&sub)?);
            }
            if let Some((b_run, c_run)) = runs.get(gap) {
                out.extend(b_run.clone().zip(c_run.clone()).map(|(b, c)| self.shared_line(group, b, c)));
            }
        }
        Some(out)
    }

    fn shared_line(&self, group: &Group, b: usize, c: usize) -> String {
        let (b_line, c_line) = (self.sides[0][b], self.sides[1][c]);
        let (b_indent, c_indent) = (indent_of(b_line), indent_of(c_line));
        if b_indent == c_indent {
            return b_line.to_string();
        }
        let base_indent = group.base.clone().find(|&line| !self.base[line].trim().is_empty()).or_else(|| self.neighbor(group, 0, b_indent)).map(|line| indent_of(self.base[line]));
        match base_indent {
            Some(base) => with_indent(&merge_indent(base, b_indent, c_indent), b_line.trim_start()),
            None => self.shifted_line(group, 0, b_line),
        }
    }

    /// Whether `side`, which removes the lines of `group`, also changes the indentation of the line after or before them, so that it takes a block out of its scope.
    fn moves_scope_at(&self, side: usize, group: &Group) -> bool {
        let is_moved = |line: usize| {
            self.matches[line][side].is_some_and(|other| indent_of(self.base[line]).len() > indent_of(self.sides[side][other]).len()) && !self.base[line].trim().is_empty()
        };
        self.matches.get(group.base.end).is_some_and(|_| is_moved(group.base.end)) || (group.base.start > 0 && is_moved(group.base.start - 1))
    }

    fn merge_words(&self, group: &Group) -> Option<Vec<String>> {
        let a_trim: Vec<&str> = self.base[group.base.clone()].iter().map(|line| line.trim()).collect();
        let kept_with_additions = |side: usize| {
            let lines: Vec<&str> = self.sides[side][group.sides[side].clone()].iter().map(|line| line.trim()).collect();
            lines.len() > a_trim.len() && (lines.starts_with(&a_trim) || lines.ends_with(&a_trim))
        };
        if [0, 1].into_iter().any(|side| kept_with_additions(side) && group.sides[1 - side].len() > group.base.len()) {
            return None;
        }
        let base = words(&self.base, &group.base);
        let sides = [0, 1].map(|side| words(&self.sides[side], &group.sides[side]));
        let texts = |words: &[Word<'a>]| words.iter().map(|word| word.text).collect::<Vec<_>>();
        let base_texts = texts(&base);
        let side_texts = [0, 1].map(|side| texts(&sides[side]));
        let side_edits = [0, 1].map(|side| edits(&base_texts, &side_texts[side], true));
        let is_line_insertion = |side: usize, edit: &Edit| {
            edit.base.is_empty() && (edit.base.start == 0 || base_texts[edit.base.start - 1] == "\n") && side_texts[side][edit.side.clone()].last() == Some(&"\n")
        };
        let is_inline = |side: usize, edit: &Edit| {
            !edit.base.is_empty() && !base_texts[edit.base.clone()].contains(&"\n") && !side_texts[side][edit.side.clone()].contains(&"\n")
        };
        let joins_words = |base: &Range<usize>, members: &[(usize, Edit)], side: usize, edit: &Edit| match edit.base.start.cmp(&base.end) {
            Ordering::Less => true,
            Ordering::Equal => {
                let separated = (is_line_insertion(side, edit) && members.iter().all(|(other, member)| member.base.end < edit.base.start || is_inline(*other, member)))
                    || (is_inline(side, edit) && members.iter().all(|(other, member)| member.base.end < edit.base.start || is_line_insertion(*other, member)));
                !separated
            }
            Ordering::Greater => false,
        };
        let mut merged: Vec<(Option<usize>, Word<'a>)> = Vec::new();
        let mut from = 0;
        for change in group_edits(side_edits, joins_words) {
            merged.extend(base[from..change.base.start].iter().map(|word| (None, *word)));
            let [b, c] = [0, 1].map(|side| &sides[side][change.sides[side].clone()]);
            let side = match change.changed {
                [true, false] => 0,
                [false, true] => 1,
                _ if texts(b) == texts(c) => 0,
                _ => return None,
            };
            merged.extend([b, c][side].iter().map(|word| (Some(side), *word)));
            from = change.base.end;
        }
        merged.extend(base[from..].iter().map(|word| (None, *word)));

        let mut lines = Vec::new();
        for line in merged.split_inclusive(|(_, word)| word.text == "\n") {
            let text: String = line.iter().map(|(_, word)| word.text).collect();
            let (side, first) = line[0];
            let indent = match side {
                Some(side) => indent_of(&self.shifted_line(group, side, self.sides[side][first.line])).to_string(),
                None => self.base_indent(first.line),
            };
            lines.push(with_indent(&indent, text.trim_end()));
        }
        Some(lines)
    }

    /// The indentation of a line of A in the merge.
    fn base_indent(&self, line: usize) -> String {
        let indent = indent_of(self.base[line]);
        let [b, c] = [0, 1].map(|side| match self.matches[line][side] {
            Some(other) => indent_of(self.sides[side][other]).to_string(),
            None => self.shift(line, side).map_or_else(|| indent.to_string(), |(from, to)| shift_indent(indent, from, to)),
        });
        merge_indent(indent, &b, &c)
    }

    /// `text`, a line only `side` has, with the indentation the other side gave the lines around it.
    fn shifted_line(&self, group: &Group, side: usize, text: &str) -> String {
        let indent = indent_of(text);
        let other = 1 - side;
        let inside = group.base.clone().find(|&line| self.matches[line][other].is_some() && !self.base[line].trim().is_empty());
        let shift = match inside {
            Some(line) => self.shift(line, other),
            None => self.neighbor(group, side, indent).and_then(|line| self.shift(line, other)),
        };
        match shift {
            Some((from, to)) => with_indent(&shift_indent(indent, from, to), text.trim_start()),
            None => text.to_string(),
        }
    }

    /// The line of A next to `group` that `side` gives the same indentation as `indent`, or else the one before the group.
    fn neighbor(&self, group: &Group, side: usize, indent: &str) -> Option<usize> {
        let is_usable = |line: &usize| self.matches[*line].iter().all(Option::is_some) && !self.base[*line].trim().is_empty();
        let previous = (0..group.base.start).rev().find(is_usable);
        let next = (group.base.end..self.base.len()).find(is_usable);
        let has_indent = |line: &usize| self.matches[*line][side].is_some_and(|own| indent_of(self.sides[side][own]) == indent);
        previous.filter(has_indent).or_else(|| next.filter(has_indent)).or(previous).or(next)
    }

    /// The indentation of a line in A, and in `side`.
    fn shift(&self, line: usize, side: usize) -> Option<(&'a str, &'a str)> {
        let nearest = (line..self.base.len()).chain((0..line).rev()).find(|&line| self.matches[line][side].is_some() && !self.base[line].trim().is_empty())?;
        self.matches[nearest][side].map(|other| (indent_of(self.base[nearest]), indent_of(self.sides[side][other])))
    }

    /// Adds lines that stand for the given lines of B and C.
    fn push(&mut self, lines: Vec<String>, sides: [Range<usize>; 2]) {
        let from = self.draft.lines.len();
        let to = from + lines.len();
        for (range, borders) in sides.into_iter().zip(&mut self.draft.borders) {
            if range.is_empty() {
                continue;
            }
            set_last(&mut borders[range.start], from);
            set_first(&mut borders[range.end], to);
            if range.len() == lines.len() {
                for offset in 1..range.len() {
                    borders[range.start + offset] = Some((from + offset, from + offset));
                }
            }
        }
        self.draft.lines.extend(lines);
    }

    fn finish_borders(&mut self) {
        let end = self.draft.lines.len();
        for borders in &mut self.draft.borders {
            let last = borders.len() - 1;
            set_first(&mut borders[0], 0);
            set_last(&mut borders[last], end);
        }
    }
}


fn set_first(border: &mut Option<(usize, usize)>, position: usize) {
    *border = Some((position, border.map_or(position, |(_, last)| last)));
}


fn set_last(border: &mut Option<(usize, usize)>, position: usize) {
    *border = Some((border.map_or(position, |(first, _)| first), position));
}


#[derive(Clone, Copy)]
struct Word<'a> {
    text: &'a str,
    line: usize,
}


/// Splits lines into names and numbers, spaces, and single other characters. Leaves the indentation out and ends every line with a line break.
fn words<'a>(lines: &[&'a str], range: &Range<usize>) -> Vec<Word<'a>> {
    let mut words = Vec::new();
    for line in range.clone() {
        let mut rest = lines[line].trim();
        while let Some(first) = rest.chars().next() {
            let kind = word_kind(first);
            let end = match kind {
                WordKind::Other => first.len_utf8(),
                _ => rest.find(|ch| word_kind(ch) != kind).unwrap_or(rest.len()),
            };
            let (text, tail) = rest.split_at(end);
            words.push(Word { text, line });
            rest = tail;
        }
        words.push(Word { text: "\n", line });
    }
    words
}


#[derive(PartialEq, Eq, Clone, Copy)]
enum WordKind {
    Name,
    Space,
    Other,
}


fn word_kind(ch: char) -> WordKind {
    if ch.is_alphanumeric() || ch == '_' {
        WordKind::Name
    } else if ch.is_whitespace() {
        WordKind::Space
    } else {
        WordKind::Other
    }
}


/// The words of one line: names and numbers, spaces, and single other characters.
pub(super) fn line_words(line: &str) -> Vec<&str> {
    words(&[line], &(0..1)).iter().map(|word| word.text).collect()
}


/// The names and numbers in `text`.
pub(super) fn names(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch| word_kind(ch) != WordKind::Name).filter(|name| !name.is_empty())
}


pub(super) fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}


fn with_indent(indent: &str, text: &str) -> String {
    if text.is_empty() { String::new() } else { format!("{indent}{text}") }
}


fn merge_indent(base: &str, b: &str, c: &str) -> String {
    if b == base {
        c.to_string()
    } else if c == base || b == c {
        b.to_string()
    } else {
        shift_indent(c, base, b)
    }
}


/// Applies to `indent` what turned the indentation `from` into `to`.
fn shift_indent(indent: &str, from: &str, to: &str) -> String {
    if let Some(added) = to.strip_prefix(from) {
        format!("{added}{indent}")
    } else if let Some(removed) = from.strip_prefix(to) {
        indent.strip_prefix(removed).unwrap_or(indent).to_string()
    } else {
        indent.to_string()
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const LOOP: &str = "void run()\n{\n\tfor (Item& item : items)\n\t{\n\t\tif (item.size > 10)\n\t\t{\n\t\t\tprocess(item);\n\t\t\t++count;\n\t\t}\n\t}\n\tfinish();\n}\n";
    const LOOP_EDITED: &str = "void run()\n{\n\tfor (Item& item : items)\n\t{\n\t\tif (item.size > 20)\n\t\t{\n\t\t\tprocess(item, flags);\n\t\t\t++count;\n\t\t}\n\t}\n\tfinish();\n}\n";
    const LOOP_IN_SCOPE: &str = "void run()\n{\n\tif (enabled)\n\t{\n\t\tfor (Item& item : items)\n\t\t{\n\t\t\tif (item.size > 10)\n\t\t\t{\n\t\t\t\tprocess(item);\n\t\t\t\t++count;\n\t\t\t}\n\t\t}\n\t}\n\tfinish();\n}\n";
    const LOOP_IN_SCOPE_EDITED: &str = "void run()\n{\n\tif (enabled)\n\t{\n\t\tfor (Item& item : items)\n\t\t{\n\t\t\tif (item.size > 20)\n\t\t\t{\n\t\t\t\tprocess(item, flags);\n\t\t\t\t++count;\n\t\t\t}\n\t\t}\n\t}\n\tfinish();\n}\n";


    /// The whole draft, or `None` if a part of it failed.
    fn merge(a: &str, b: &str, c: &str) -> Option<String> {
        Draft::hunk_text(a, b, c)
    }

    #[test]
    fn different_words_of_one_line_are_combined() {
        assert_eq!(merge("\ttestFunc(a);\n", "\ttestFunc(b);\n", "\ttestFuncHandler(a);\n").as_deref(), Some("\ttestFuncHandler(b);\n"));
    }

    #[test]
    fn different_changes_of_one_word_fail() {
        assert_eq!(merge("wait(10);\n", "wait(20);\n", "wait(30);\n"), None);
        assert_eq!(merge("one\n", "one\ntwo\n", "one\nthree\n"), None);
    }

    #[test]
    fn the_same_change_on_both_sides_is_taken_once() {
        assert_eq!(merge("wait(10);\n", "wait(20);\n", "wait(20);\n").as_deref(), Some("wait(20);\n"));
    }

    #[test]
    fn edits_follow_a_block_into_a_new_scope() {
        assert_eq!(merge(LOOP, LOOP_IN_SCOPE, LOOP_EDITED).as_deref(), Some(LOOP_IN_SCOPE_EDITED));
        assert_eq!(merge(LOOP, LOOP_EDITED, LOOP_IN_SCOPE).as_deref(), Some(LOOP_IN_SCOPE_EDITED));
    }

    #[test]
    fn edits_follow_a_block_out_of_a_scope() {
        assert_eq!(merge(LOOP_IN_SCOPE, LOOP, LOOP_IN_SCOPE_EDITED).as_deref(), Some(LOOP_EDITED));
        assert_eq!(merge(LOOP_IN_SCOPE, LOOP_IN_SCOPE_EDITED, LOOP).as_deref(), Some(LOOP_EDITED));
    }

    #[test]
    fn a_removed_scope_wins_over_a_change_of_its_condition() {
        let a = "    if size > 10:\n        process(item)\n        done()\n";
        let b = "    process(item)\n    done()\n";
        let c = "    if size > 20:\n        process(item, flags)\n        done()\n";
        assert_eq!(merge(a, b, c).as_deref(), Some("    process(item, flags)\n    done()\n"));
        assert_eq!(merge(a, c, b).as_deref(), Some("    process(item, flags)\n    done()\n"));
    }

    #[test]
    fn a_plainly_removed_line_that_the_other_side_changed_fails() {
        assert_eq!(merge("one\ntwo\nthree\n", "one\nthree\n", "one\ntwo changed\nthree\n"), None);
    }

    #[test]
    fn lines_added_to_a_moved_block_get_its_indentation() {
        let a = "start\n  one\n  two\nend\n";
        let b = "start\n  if x\n    one\n    two\nend\n";
        let c = "start\n  one\n  added\n  two\nend\n";
        assert_eq!(merge(a, b, c).as_deref(), Some("start\n  if x\n    one\n    added\n    two\nend\n"));
    }

    #[test]
    fn a_region_gets_the_lines_that_fit_the_text_around_it() {
        let draft = Draft::new(LOOP, LOOP_IN_SCOPE, LOOP_EDITED);
        let text = |hunk_b: Range<usize>, hunk_c: Range<usize>, before: &str, after: &str| draft.region_text(&hunk_b, &hunk_c, before, after);
        let head = "void run()\n{\n\tif (enabled)\n\t{\n";
        let tail = "\t\t}\n\t}\n\tfinish();\n}\n";
        assert_eq!(text(4..5, 4..5, head, "\t\t{\n").as_deref(), Some("\t\tfor (Item& item : items)\n"));
        let rest = "\t\t\tif (item.size > 20)\n\t\t\t{\n\t\t\t\tprocess(item, flags);\n\t\t\t\t++count;\n\t\t\t}\n";
        assert_eq!(text(6..11, 6..8, "\t\t{\n", tail).as_deref(), Some(rest));
        assert_eq!(text(4..5, 4..5, "void run()\n{\n", "\t\t{\n"), None);
    }

    #[test]
    fn lines_added_by_one_side_use_the_new_names_of_the_other() {
        let a = "File* f = open(path);\nread(f);\nfinish();\n";
        let b = "File* file = open(path);\nread(file);\nfinish();\n";
        let c = "File* f = open(path);\nif (f == nullptr || f->off(\"f\"))\n\treturn;\nread(f);\nfinish();\n";
        let expected = "File* file = open(path);\nif (file == nullptr || file->off(\"file\"))\n\treturn;\nread(file);\n";
        assert_eq!(Draft::new(a, b, c).region_text(&(0..2), &(0..4), "", "finish();\n").as_deref(), Some(expected));
        assert_eq!(Draft::new(a, c, b).region_text(&(0..4), &(0..2), "", "finish();\n").as_deref(), Some(expected));
    }

    #[test]
    fn only_a_name_replaced_everywhere_is_renamed() {
        let found = |a: &str, side: &str| renames(a, side).into_iter().collect::<Vec<_>>();
        assert_eq!(found("f(x);\ng(x);\n", "f(y);\ng(y);\n"), [("x".to_string(), "y".to_string())]);
        assert_eq!(found("f(x);\n", "f(y);\n"), []);
        assert_eq!(found("f(x);\ng(x);\nh(x);\n", "f(y);\ng(y);\nh(x);\n"), []);
        assert_eq!(found("f(x);\ng(x);\n", "f(y);\ng(z);\n"), []);
        assert_eq!(found("f(x);\ng(x);\nh(y);\n", "f(y);\ng(y);\nh(y);\n"), []);
        assert_eq!(found("f(1);\ng(1);\n", "f(2);\ng(2);\n"), []);
    }

    #[test]
    fn a_region_with_a_failed_change_has_no_text() {
        let draft = Draft::new("one\ntwo(1)\nthree\nfour\n", "one\ntwo(2)\nthree\nfour b\n", "one\ntwo(3)\nthree\nfour\n");
        assert_eq!(draft.region_text(&(1..2), &(1..2), "one\n", "three\n"), None);
        assert_eq!(draft.region_text(&(3..4), &(3..4), "three\n", "").as_deref(), Some("four b\n"));
    }

    #[test]
    fn empty_documents_are_merged() {
        assert_eq!(merge("", "", "").as_deref(), Some(""));
        assert_eq!(merge("", "one\n", "").as_deref(), Some("one\n"));
        assert_eq!(merge("one\n", "", "one\n").as_deref(), Some(""));
        assert_eq!(merge("\n\n", "\n", "\n\n").as_deref(), Some("\n"));
    }

    #[test]
    fn a_shared_added_line_next_to_an_edit_is_kept_once() {
        let a = "sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n";
        let b = "sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\nmemFs->EraseFile(sceneResPath);\n";
        let c = "sceneResPath = levelPrefabInfo.tag.GetURISubpath();\nmemFs->EraseFile(sceneResPath);\n";
        assert_eq!(merge(a, b, c).as_deref(), Some(b));
        assert_eq!(merge(a, c, b).as_deref(), Some(b));
    }

    #[test]
    fn shared_additions_with_surrounding_or_competing_edits_merge_cleanly() {
        assert_eq!(merge("L0\n", "X\nL0_b\n", "X\nL0\n").as_deref(), Some("X\nL0_b\n"));
        assert_eq!(merge("L0\n", "L0_b\nX\nY\n", "L0\nX\n").as_deref(), Some("L0_b\nX\nY\n"));
        assert_eq!(merge("L0\n", "L0_b\nX\n", "L0\nX\nZ\n").as_deref(), Some("L0_b\nX\nZ\n"));
        assert_eq!(merge("testFunc(a);\n", "testFunc(b);\nX;\n", "testFuncHandler(a);\nX;\n").as_deref(), Some("testFuncHandler(b);\nX;\n"));
        assert_eq!(merge("foo\n", "bar\n", "Z\nfoo\n").as_deref(), Some("Z\nbar\n"));
        assert_eq!(merge("f(1);\n", "f(2);\nreturn 10;\n", "f(1);\nreturn 20;\n"), None);
        assert_eq!(merge("f(1);\n", "f(2);\nEraseFile(p);\n", "f(1);\nEraseFile(p, true);\n"), None);
    }

    #[test]
    fn a_lone_closing_brace_does_not_act_as_a_shared_anchor() {
        let a = "x();\n";
        let b = "if (b) {\n    x2();\n}\nafter();\n";
        let c = "x();\n}\n";
        assert_eq!(merge(a, b, c), None);
    }
}
