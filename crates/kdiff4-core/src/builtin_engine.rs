use std::collections::HashSet;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, IndentHeuristic, IndentLevel, InternedInput, Interner};
use kdiff4_protocol::engine::{
    CharDiff, CharRun, CompareInput, Comparison, ComparisonEngine, ComparisonOptions, DiffAlgorithm, EngineCapabilities, EngineError, HunkChange, Job, MergeStatus, Region,
    RegionStatus, Row, SourceLines,
};

use crate::fine_diff;
use crate::similar_lines;

pub const BUILTIN_ENGINE_ID: &str = "builtin";

/// imara-diff refuses sequences of `i32::MAX` tokens or more.
const MAX_TOKENS: usize = i32::MAX as usize - 1;

/// The default comparison engine, built on `imara-diff`. Manual alignments go through the segmentation helper.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinEngine;

impl ComparisonEngine for BuiltinEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            id: BUILTIN_ENGINE_ID.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            three_way: true,
            manual_alignment: false,
            char_diff: true,
            progress: true,
            algorithms: vec![DiffAlgorithm::Histogram, DiffAlgorithm::Myers],
            try_hard: true,
            align_b_with_c: false,
            pair_similar_lines: true,
        }
    }

    fn compare(&self, input: &CompareInput<'_>, job: &Job<'_>) -> Result<Comparison, EngineError> {
        if input.sources.iter().any(|source| source.len() > MAX_TOKENS) {
            return Err(EngineError::Unsupported(format!("documents with more than {MAX_TOKENS} lines")));
        }
        let algorithm = algorithm(input.options);
        let steps = input.sources.len() as u64;
        let regions = match input.sources.as_slice() {
            [a, b] => self.compare_two_way(algorithm, a, b, input.options.pair_similar_lines, job, steps)?,
            [a, b, c] => self.compare_three_way(algorithm, a, b, c, input.options.pair_similar_lines, job, steps)?,
            sources => return Err(EngineError::InvalidInput(format!("{} source documents, expected 2 or 3", sources.len()))),
        };
        job.report(steps, steps);
        Ok(Comparison { regions })
    }

    fn classify(&self, hunks: &[SourceLines<'_>]) -> Result<RegionStatus, EngineError> {
        match hunks {
            [a, b] => Ok(RegionStatus::Diff(hunk_change(a, b))),
            [a, b, c] => Ok(RegionStatus::Merge(merge_status(a, b, c))),
            _ => Err(EngineError::InvalidInput(format!("{} hunks, expected 2 or 3", hunks.len()))),
        }
    }

    fn char_diff(&self, row: &[Option<&str>], options: &ComparisonOptions) -> Result<CharDiff, EngineError> {
        let limit = options.char_diff_line_limit.min(MAX_TOKENS);
        let lines: Vec<Option<Vec<char>>> = row.iter().map(|line| line.map(|line| line.chars().collect())).collect();
        let mut same: Vec<Vec<Vec<bool>>> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| vec![initial_same_in(&lines, index); line.as_ref().map_or(0, Vec::len)])
            .collect();
        for left in 0..lines.len() {
            for right in left + 1..lines.len() {
                let (Some(left_chars), Some(right_chars)) = (&lines[left], &lines[right]) else {
                    continue;
                };
                if left_chars == right_chars {
                    continue;
                }
                let changed: Vec<(Range<usize>, Range<usize>)> = if left_chars.len() > limit || right_chars.len() > limit {
                    vec![(0..left_chars.len(), 0..right_chars.len())]
                } else if (left, right) == (0, 2) {
                    // kdiff3: diff.cpp, Diff3Line::fineDiff diffs C against A, and the result depends on the direction
                    fine_diff::changed_ranges(right_chars, left_chars)
                        .into_iter()
                        .map(|(right_columns, left_columns)| (left_columns, right_columns))
                        .collect()
                } else {
                    fine_diff::changed_ranges(left_chars, right_chars)
                };
                for (left_columns, right_columns) in changed {
                    for column in left_columns {
                        same[left][column][right] = false;
                    }
                    for column in right_columns {
                        same[right][column][left] = false;
                    }
                }
            }
        }
        let runs = same.into_iter().map(char_runs).collect();
        Ok(CharDiff { runs })
    }
}

impl BuiltinEngine {
    fn compare_two_way(&self, algorithm: Algorithm, a: &SourceLines<'_>, b: &SourceLines<'_>, similar: bool, job: &Job<'_>, steps: u64) -> Result<Vec<Region>, EngineError> {
        job.check_canceled()?;
        let hunks = diff_hunks(algorithm, a, b);
        job.report(1, steps);
        let mut regions = Vec::new();
        let (mut cur_a, mut cur_b) = (0, 0);
        for (ha, hb) in hunks {
            if cur_a < ha.start {
                let len = ha.start - cur_a;
                let rows = (0..len).map(|offset| Row { lines: vec![Some(cur_a + offset), Some(cur_b + offset)] }).collect();
                regions.push(Region {
                    hunks: vec![cur_a..ha.start, cur_b..cur_b + len],
                    status: RegionStatus::Diff(HunkChange::Unchanged),
                    rows,
                });
            }
            let rows = two_way_chunk_rows(a, b, &ha, &hb, similar)
                .into_iter()
                .map(|(line_a, line_b)| Row { lines: vec![line_a, line_b] })
                .collect();
            let status = self.classify(&[a.slice(ha.clone()), b.slice(hb.clone())])?;
            regions.push(Region { hunks: vec![ha.clone(), hb.clone()], status, rows });
            cur_a = ha.end;
            cur_b = hb.end;
        }
        if cur_a < a.len() {
            let len = a.len() - cur_a;
            let rows = (0..len).map(|offset| Row { lines: vec![Some(cur_a + offset), Some(cur_b + offset)] }).collect();
            regions.push(Region {
                hunks: vec![cur_a..a.len(), cur_b..cur_b + len],
                status: RegionStatus::Diff(HunkChange::Unchanged),
                rows,
            });
        }
        Ok(regions)
    }

    fn compare_three_way(&self, algorithm: Algorithm, a: &SourceLines<'_>, b: &SourceLines<'_>, c: &SourceLines<'_>, similar: bool, job: &Job<'_>, steps: u64) -> Result<Vec<Region>, EngineError> {
        job.check_canceled()?;
        let hunks_ab = diff_hunks(algorithm, a, b);
        job.report(1, steps);
        job.check_canceled()?;
        let hunks_ac = diff_hunks(algorithm, a, c);
        job.report(2, steps);
        job.check_canceled()?;
        let segments = three_way_segments(a, b, c, &hunks_ab, &hunks_ac, similar);
        let mut regions = Vec::with_capacity(segments.len());
        for segment in segments {
            match segment {
                ThreeWaySegment::Unchanged { a: ha, b: hb, c: hc } => {
                    let rows = (0..ha.len())
                        .map(|offset| Row {
                            lines: vec![Some(ha.start + offset), Some(hb.start + offset), Some(hc.start + offset)],
                        })
                        .collect();
                    regions.push(Region {
                        hunks: vec![ha, hb, hc],
                        status: RegionStatus::Merge(MergeStatus::Unchanged),
                        rows,
                    });
                }
                ThreeWaySegment::OnlyB { a: ha, b: hb, c: hc } => {
                    let rows = two_way_chunk_rows(a, b, &ha, &hb, similar)
                        .into_iter()
                        .map(|(line_a, line_b)| {
                            let line_c = line_a.clone().map(|line| hc.start + (line - ha.start));
                            Row { lines: vec![line_a, line_b, line_c] }
                        })
                        .collect();
                    let status = self.classify(&[a.slice(ha.clone()), b.slice(hb.clone()), c.slice(hc.clone())])?;
                    regions.push(Region { hunks: vec![ha, hb, hc], status, rows });
                }
                ThreeWaySegment::OnlyC { a: ha, b: hb, c: hc } => {
                    let rows = two_way_chunk_rows(a, c, &ha, &hc, similar)
                        .into_iter()
                        .map(|(line_a, line_c)| {
                            let line_b = line_a.clone().map(|line| hb.start + (line - ha.start));
                            Row { lines: vec![line_a, line_b, line_c] }
                        })
                        .collect();
                    let status = self.classify(&[a.slice(ha.clone()), b.slice(hb.clone()), c.slice(hc.clone())])?;
                    regions.push(Region { hunks: vec![ha, hb, hc], status, rows });
                }
                ThreeWaySegment::Both { a: ha, b: hb, c: hc, ab, ac } => {
                    let rows = three_way_rows_aligned(algorithm, a, b, c, &ha, &hb, &hc, &hunks_ab[ab], &hunks_ac[ac], similar);
                    let status = self.classify(&[a.slice(ha.clone()), b.slice(hb.clone()), c.slice(hc.clone())])?;
                    regions.push(Region { hunks: vec![ha, hb, hc], status, rows });
                }
            }
        }
        Ok(regions)
    }
}


fn algorithm(options: &ComparisonOptions) -> Algorithm {
    match (options.algorithm, options.try_hard) {
        (DiffAlgorithm::Histogram, _) => Algorithm::Histogram,
        (DiffAlgorithm::Myers, false) => Algorithm::Myers,
        (DiffAlgorithm::Myers, true) => Algorithm::MyersMinimal,
    }
}


fn intern_source(interner: &mut Interner<u32>, indents: &mut Vec<IndentLevel>, source: &SourceLines<'_>, target: &mut Vec<imara_diff::Token>) {
    target.reserve(source.len());
    for (line, token) in source.lines.iter().zip(source.tokens.iter()) {
        let id = interner.intern(token.0.clone());
        if id.0 as usize == indents.len() {
            indents.push(IndentLevel::for_line(line.chars(), 4));
        }
        target.push(id);
    }
}


fn diff_hunks(algorithm: Algorithm, before: &SourceLines<'_>, after: &SourceLines<'_>) -> Vec<(Range<usize>, Range<usize>)> {
    let mut input = InternedInput {
        before: Vec::new(),
        after: Vec::new(),
        interner: Interner::new(before.len() + after.len()),
    };
    let mut indents = Vec::with_capacity(before.len() + after.len());
    intern_source(&mut input.interner, &mut indents, before, &mut input.before);
    intern_source(&mut input.interner, &mut indents, after, &mut input.after);
    let mut diff = Diff::compute(algorithm, &input);
    diff.postprocess_with_heuristic(&input, IndentHeuristic::new(|token: imara_diff::Token| indents[token.0 as usize]));
    diff.hunks().map(|hunk| (range(&hunk.before), range(&hunk.after))).collect()
}


fn range(range: &Range<u32>) -> Range<usize> {
    range.start as usize..range.end as usize
}


fn two_way_chunk_rows(left: &SourceLines<'_>, right: &SourceLines<'_>, before: &Range<usize>, after: &Range<usize>, similar: bool) -> Vec<(Option<usize>, Option<usize>)> {
    if similar {
        let chunk = similar_lines::chunk_rows(left.lines.get(before.clone()).unwrap_or(&[]), right.lines.get(after.clone()).unwrap_or(&[]));
        chunk
            .into_iter()
            .map(|(line_before, line_after)| (line_before.map(|line| line + before.start), line_after.map(|line| line + after.start)))
            .collect()
    } else {
        let paired = before.len().min(after.len());
        let mut rows: Vec<(Option<usize>, Option<usize>)> = (0..paired).map(|offset| (Some(before.start + offset), Some(after.start + offset))).collect();
        rows.extend((before.start + paired..before.end).map(|line| (Some(line), None)));
        rows.extend((after.start + paired..after.end).map(|line| (None, Some(line))));
        rows
    }
}


enum ThreeWaySegment {
    Unchanged { a: Range<usize>, b: Range<usize>, c: Range<usize> },
    OnlyB { a: Range<usize>, b: Range<usize>, c: Range<usize> },
    OnlyC { a: Range<usize>, b: Range<usize>, c: Range<usize> },
    Both { a: Range<usize>, b: Range<usize>, c: Range<usize>, ab: Range<usize>, ac: Range<usize> },
}


fn hunks_overlap(a: &SourceLines<'_>, b: &SourceLines<'_>, c: &SourceLines<'_>, hunk_ab: &(Range<usize>, Range<usize>), hunk_ac: &(Range<usize>, Range<usize>), similar: bool) -> bool {
    let (a1, _) = hunk_ab;
    let (a2, _) = hunk_ac;
    match (a1.is_empty(), a2.is_empty()) {
        (true, true) => a1.start == a2.start,
        (false, false) => a1.start < a2.end && a2.start < a1.end,
        (true, false) => insertion_meets_change(a, c, hunk_ac, b, hunk_ab, similar),
        (false, true) => insertion_meets_change(a, b, hunk_ab, c, hunk_ac, similar),
    }
}


fn insertion_meets_change(
    a: &SourceLines<'_>,
    changed: &SourceLines<'_>,
    change: &(Range<usize>, Range<usize>),
    inserted: &SourceLines<'_>,
    insertion: &(Range<usize>, Range<usize>),
    similar: bool,
) -> bool {
    let (before, after) = change;
    let at = insertion.0.start;
    if at < before.start || at > before.end {
        return false;
    }
    if at < before.end {
        return at > before.start || !after.is_empty();
    }
    if after.is_empty() {
        return false;
    }
    let rows = two_way_chunk_rows(a, changed, before, after, similar);
    if rows.last().is_some_and(|(line_a, _)| line_a.is_none()) {
        return true;
    }
    let new_tokens: HashSet<_> = changed.slice(after.clone()).tokens.iter().collect();
    let added = inserted.slice(insertion.1.clone());
    added.lines.iter().zip(added.tokens).any(|(line, token)| !line.trim().is_empty() && new_tokens.contains(token))
}


fn three_way_segments(a: &SourceLines<'_>, b: &SourceLines<'_>, c: &SourceLines<'_>, hunks_ab: &[(Range<usize>, Range<usize>)], hunks_ac: &[(Range<usize>, Range<usize>)], similar: bool) -> Vec<ThreeWaySegment> {
    let overlap = |ib: usize, ic: usize| hunks_overlap(a, b, c, &hunks_ab[ib], &hunks_ac[ic], similar);
    let mut segments = Vec::new();
    let (mut cur_a, mut cur_b, mut cur_c) = (0, 0, 0);
    let (mut ib, mut ic) = (0, 0);
    let push_unchanged = |segments: &mut Vec<ThreeWaySegment>, cur_a: &mut usize, cur_b: &mut usize, cur_c: &mut usize, target_a: usize| {
        if target_a > *cur_a {
            let len = target_a - *cur_a;
            segments.push(ThreeWaySegment::Unchanged {
                a: cur_a.clone()..target_a,
                b: cur_b.clone()..cur_b.clone() + len,
                c: cur_c.clone()..cur_c.clone() + len,
            });
            *cur_a += len;
            *cur_b += len;
            *cur_c += len;
        }
    };
    while ib < hunks_ab.len() || ic < hunks_ac.len() {
        if ib < hunks_ab.len() && ic < hunks_ac.len() && overlap(ib, ic) {
            let (mut end_ib, mut end_ic) = (ib + 1, ic + 1);
            loop {
                if end_ib < hunks_ab.len() && overlap(end_ib, end_ic - 1) {
                    end_ib += 1;
                } else if end_ic < hunks_ac.len() && overlap(end_ib - 1, end_ic) {
                    end_ic += 1;
                } else {
                    break;
                }
            }
            let a_start = hunks_ab[ib].0.start.min(hunks_ac[ic].0.start);
            let a_end = hunks_ab[end_ib - 1].0.end.max(hunks_ac[end_ic - 1].0.end);
            push_unchanged(&mut segments, &mut cur_a, &mut cur_b, &mut cur_c, a_start);
            let b_end = hunks_ab[end_ib - 1].1.end + (a_end - hunks_ab[end_ib - 1].0.end);
            let c_end = hunks_ac[end_ic - 1].1.end + (a_end - hunks_ac[end_ic - 1].0.end);
            segments.push(ThreeWaySegment::Both {
                a: cur_a..a_end,
                b: cur_b..b_end,
                c: cur_c..c_end,
                ab: ib..end_ib,
                ac: ic..end_ic,
            });
            cur_a = a_end;
            cur_b = b_end;
            cur_c = c_end;
            ib = end_ib;
            ic = end_ic;
            continue;
        }
        let take_b = match (ib < hunks_ab.len(), ic < hunks_ac.len()) {
            (true, false) => true,
            (false, true) => false,
            _ => (hunks_ab[ib].0.start, !hunks_ab[ib].0.is_empty()) <= (hunks_ac[ic].0.start, !hunks_ac[ic].0.is_empty()),
        };
        if take_b {
            let (ha, hb) = &hunks_ab[ib];
            push_unchanged(&mut segments, &mut cur_a, &mut cur_b, &mut cur_c, ha.start);
            let c_end = cur_c + ha.len();
            segments.push(ThreeWaySegment::OnlyB {
                a: ha.clone(),
                b: hb.clone(),
                c: cur_c..c_end,
            });
            cur_a = ha.end;
            cur_b = hb.end;
            cur_c = c_end;
            ib += 1;
        } else {
            let (ha, hc) = &hunks_ac[ic];
            push_unchanged(&mut segments, &mut cur_a, &mut cur_b, &mut cur_c, ha.start);
            let b_end = cur_b + ha.len();
            segments.push(ThreeWaySegment::OnlyC {
                a: ha.clone(),
                b: cur_b..b_end,
                c: hc.clone(),
            });
            cur_a = ha.end;
            cur_b = b_end;
            cur_c = hc.end;
            ic += 1;
        }
    }
    push_unchanged(&mut segments, &mut cur_a, &mut cur_b, &mut cur_c, a.len());
    segments
}


fn extract_equal_maps(a_len: usize, other_len: usize, a_base: usize, other_base: usize, hunks: &[(Range<usize>, Range<usize>)]) -> (Vec<Option<usize>>, Vec<Option<usize>>) {
    let mut eq_other = vec![None; a_len];
    let mut eq_a = vec![None; other_len];
    let (mut ia, mut io) = (0, 0);
    for (ha, ho) in hunks {
        let a_start = ha.start - a_base;
        let a_end = ha.end - a_base;
        let o_end = ho.end - other_base;
        while ia < a_start {
            eq_other[ia] = Some(io.clone());
            eq_a[io] = Some(ia.clone());
            ia += 1;
            io += 1;
        }
        ia = a_end;
        io = o_end;
    }
    while ia < a_len {
        eq_other[ia] = Some(io.clone());
        eq_a[io] = Some(ia.clone());
        ia += 1;
        io += 1;
    }
    (eq_other, eq_a)
}


fn equal_pairs(before_len: usize, after_len: usize, hunks: &[(Range<usize>, Range<usize>)]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::with_capacity(before_len.min(after_len));
    let (mut ib, mut ia) = (0, 0);
    for (hb, ha) in hunks {
        while ib < hb.start {
            pairs.push((ib.clone(), ia.clone()));
            ib += 1;
            ia += 1;
        }
        ib = hb.end;
        ia = ha.end;
    }
    while ib < before_len && ia < after_len {
        pairs.push((ib.clone(), ia.clone()));
        ib += 1;
        ia += 1;
    }
    pairs
}


fn a_bounds(eq_a: &[Option<usize>], a_len: usize) -> (Vec<usize>, Vec<usize>) {
    let mut lo = vec![0; eq_a.len()];
    let mut hi = vec![a_len; eq_a.len()];
    let mut last = 0;
    for (idx, mapped) in eq_a.iter().enumerate() {
        if let Some(ia) = mapped {
            lo[idx] = ia.clone();
            last = ia + 1;
        } else {
            lo[idx] = last;
        }
    }
    let mut next = a_len;
    for (idx, mapped) in eq_a.iter().enumerate().rev() {
        if let Some(ia) = mapped {
            hi[idx] = ia.clone();
            next = ia.clone();
        } else {
            hi[idx] = next;
        }
    }
    (lo, hi)
}


fn three_way_rows_aligned(
    algorithm: Algorithm,
    a: &SourceLines<'_>,
    b: &SourceLines<'_>,
    c: &SourceLines<'_>,
    ha: &Range<usize>,
    hb: &Range<usize>,
    hc: &Range<usize>,
    hunks_ab: &[(Range<usize>, Range<usize>)],
    hunks_ac: &[(Range<usize>, Range<usize>)],
    similar: bool,
) -> Vec<Row> {
    let a_seg = a.slice(ha.clone());
    let b_seg = b.slice(hb.clone());
    let c_seg = c.slice(hc.clone());
    let (eq_b, eq_a_of_b) = extract_equal_maps(a_seg.len(), b_seg.len(), ha.start, hb.start, hunks_ab);
    let (eq_c, eq_a_of_c) = extract_equal_maps(a_seg.len(), c_seg.len(), ha.start, hc.start, hunks_ac);
    let bc_hunks = diff_hunks(algorithm, &b_seg, &c_seg);
    let (a_lo_b, a_hi_b) = a_bounds(&eq_a_of_b, a_seg.len());
    let (a_lo_c, a_hi_c) = a_bounds(&eq_a_of_c, a_seg.len());
    let bc_anchors: Vec<(usize, usize, usize)> = equal_pairs(b_seg.len(), c_seg.len(), &bc_hunks)
        .into_iter()
        .filter_map(|(ib, ic)| {
            if eq_a_of_b[ib].is_some() || eq_a_of_c[ic].is_some() {
                return None;
            }
            let lo = a_lo_b[ib].max(a_lo_c[ic]);
            let hi = a_hi_b[ib].min(a_hi_c[ic]);
            (lo <= hi).then_some((lo, ib, ic))
        })
        .collect();
    let mut rows: Vec<[Option<usize>; 3]> = Vec::new();
    let mut bc_idx = 0;
    for ia in 0..=a_seg.len() {
        while bc_idx < bc_anchors.len() && bc_anchors[bc_idx].0 == ia {
            let (_, ib, ic) = bc_anchors[bc_idx];
            rows.push([None, Some(ib), Some(ic)]);
            bc_idx += 1;
        }
        if ia < a_seg.len() && (eq_b[ia].is_some() || eq_c[ia].is_some()) {
            rows.push([Some(ia), eq_b[ia].clone(), eq_c[ia].clone()]);
        }
    }
    let seg_sources = [a_seg, b_seg, c_seg];
    for skip_equal_pair_spans in [true, false] {
        for doc in [0, 2, 1] {
            fill_column(&mut rows, doc, &seg_sources, similar, skip_equal_pair_spans);
        }
    }
    rows.into_iter()
        .map(|row| Row {
            lines: vec![
                row[0].map(|line| line + ha.start),
                row[1].map(|line| line + hb.start),
                row[2].map(|line| line + hc.start),
            ],
        })
        .collect()
}


fn fill_column(rows: &mut Vec<[Option<usize>; 3]>, doc: usize, sources: &[SourceLines<'_>; 3], similar: bool, skip_equal_pair_spans: bool) {
    let doc_len = sources[doc].len();
    let (other_first, other_second) = match doc {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    let mut out: Vec<[Option<usize>; 3]> = Vec::with_capacity(rows.len().max(doc_len));
    let mut prev_row = 0;
    let mut prev_line = 0;
    for row_idx in 0..=rows.len() {
        let (next_row, next_line) = if row_idx < rows.len() {
            let Some(line) = rows[row_idx][doc] else { continue };
            (row_idx, line)
        } else {
            (rows.len(), doc_len)
        };
        fill_span(&mut out, &rows[prev_row..next_row], prev_line..next_line, doc, other_first, other_second, sources, similar, skip_equal_pair_spans);
        if row_idx < rows.len() {
            out.push(rows[row_idx].clone());
            prev_row = row_idx + 1;
            prev_line = next_line + 1;
        }
    }
    *rows = out;
}


fn fill_span(
    out: &mut Vec<[Option<usize>; 3]>,
    span: &[[Option<usize>; 3]],
    missing: Range<usize>,
    doc: usize,
    other_first: usize,
    other_second: usize,
    sources: &[SourceLines<'_>; 3],
    similar: bool,
    skip_equal_pair_spans: bool,
) {
    if missing.is_empty() {
        out.extend_from_slice(span);
        return;
    }
    if span.is_empty() {
        for line in missing {
            let mut row = [None; 3];
            row[doc] = Some(line);
            out.push(row);
        }
        return;
    }
    let row_equal_pair: Vec<bool> = span
        .iter()
        .map(|row| match (row[other_first], row[other_second]) {
            (Some(first), Some(second)) => sources[other_first].tokens[first] == sources[other_second].tokens[second],
            _ => false,
        })
        .collect();
    if skip_equal_pair_spans && row_equal_pair.iter().any(|equal| *equal) {
        out.extend_from_slice(span);
        return;
    }
    let anchors = if similar {
        let missing_lines: Vec<&str> = missing.clone().map(|line| sources[doc].lines[line]).collect();
        let row_texts: Vec<Vec<&str>> = span
            .iter()
            .map(|row| {
                [other_first, other_second]
                    .into_iter()
                    .filter_map(|other| row[other].map(|line| sources[other].lines[line]))
                    .collect()
            })
            .collect();
        similar_lines::best_row_pairs(&missing_lines, &row_texts, &row_equal_pair)
    } else {
        Vec::new()
    };
    let mut next_missing = missing.start;
    let mut next_row = 0;
    for (mi, ri) in anchors {
        let line = missing.start + mi;
        fill_subspan(out, &span[next_row..ri], &row_equal_pair[next_row..ri], next_missing..line, doc);
        let mut row = span[ri].clone();
        row[doc] = Some(line);
        out.push(row);
        next_missing = line + 1;
        next_row = ri + 1;
    }
    fill_subspan(out, &span[next_row..], &row_equal_pair[next_row..], next_missing..missing.end, doc);
}


fn fill_subspan(out: &mut Vec<[Option<usize>; 3]>, span: &[[Option<usize>; 3]], equal_pair: &[bool], missing: Range<usize>, doc: usize) {
    if missing.is_empty() {
        out.extend_from_slice(span);
        return;
    }
    let open_non_equal: Vec<usize> = equal_pair.iter().enumerate().filter_map(|(idx, equal)| (!equal).then_some(idx)).collect();
    if !open_non_equal.is_empty() && open_non_equal.len() < span.len() {
        let paired = missing.len().min(open_non_equal.len());
        let last_target = open_non_equal[paired - 1];
        let mut target_idx = 0;
        for (row_idx, source_row) in span.iter().enumerate() {
            if target_idx < paired && row_idx == open_non_equal[target_idx] {
                let mut row = source_row.clone();
                row[doc] = Some(missing.start + target_idx);
                out.push(row);
                target_idx += 1;
                if row_idx == last_target {
                    for line in missing.start + paired..missing.end {
                        let mut extra = [None; 3];
                        extra[doc] = Some(line);
                        out.push(extra);
                    }
                }
            } else {
                out.push(source_row.clone());
            }
        }
        return;
    }
    let paired = missing.len().min(span.len());
    for offset in 0..paired {
        let mut row = span[offset].clone();
        row[doc] = Some(missing.start + offset);
        out.push(row);
    }
    out.extend_from_slice(&span[paired..]);
    for line in missing.start + paired..missing.end {
        let mut row = [None; 3];
        row[doc] = Some(line);
        out.push(row);
    }
}

fn hunk_change(a: &SourceLines<'_>, b: &SourceLines<'_>) -> HunkChange {
    if a.tokens == b.tokens {
        HunkChange::Unchanged
    } else if a.is_empty() {
        HunkChange::Added
    } else if b.is_empty() {
        HunkChange::Removed
    } else {
        HunkChange::Modified
    }
}

fn merge_status(a: &SourceLines<'_>, b: &SourceLines<'_>, c: &SourceLines<'_>) -> MergeStatus {
    match (a.tokens != b.tokens, a.tokens != c.tokens) {
        (false, false) => MergeStatus::Unchanged,
        (true, false) => MergeStatus::ChangedInB,
        (false, true) => MergeStatus::ChangedInC,
        _ if b.tokens == c.tokens => MergeStatus::ChangedAlike,
        _ if without_whitespace(b) == without_whitespace(c) => MergeStatus::WhitespaceConflict,
        _ => MergeStatus::Conflict,
    }
}

/// All characters of a hunk except whitespace, so hunks that differ only in spaces, tabs, line breaks or blank lines compare equal.
fn without_whitespace(hunk: &SourceLines<'_>) -> String {
    hunk.lines.iter().flat_map(|line| line.chars()).filter(|char| !char.is_whitespace()).collect()
}

/// Per source document of a row, whether it has a line the line at `index` can match: its own line always does, a void never.
fn initial_same_in(lines: &[Option<Vec<char>>], index: usize) -> Vec<bool> {
    lines.iter().enumerate().map(|(other, line)| other == index || line.is_some()).collect()
}

/// Joins consecutive characters with the same flags into runs.
fn char_runs(flags: Vec<Vec<bool>>) -> Vec<CharRun> {
    let mut runs: Vec<CharRun> = Vec::new();
    for (column, same_in) in flags.into_iter().enumerate() {
        match runs.last_mut() {
            Some(run) if run.same_in == same_in => run.columns.end = column + 1,
            _ => runs.push(CharRun {
                columns: column..column + 1,
                same_in,
            }),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use kdiff4_protocol::engine::{ManualAlignment, Progress, Token, run_comparison};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;

    struct Documents {
        lines: Vec<Vec<&'static str>>,
        tokens: Vec<Vec<Token>>,
    }

    impl Documents {
        fn new(documents: &[&[&'static str]]) -> Documents {
            let mut interned: HashMap<&str, Token> = HashMap::new();
            let mut tokens = Vec::new();
            for document in documents {
                let mut document_tokens = Vec::new();
                for line in document.iter() {
                    let next = Token(interned.len() as u32);
                    document_tokens.push(interned.entry(*line).or_insert(next).clone());
                }
                tokens.push(document_tokens);
            }
            let lines = documents.iter().map(|document| document.to_vec()).collect();
            Documents { lines, tokens }
        }

        fn sources(&self) -> Vec<SourceLines<'_>> {
            self.lines.iter().zip(&self.tokens).map(|(lines, tokens)| SourceLines { lines, tokens }).collect()
        }

        fn compare_with(&self, alignments: &[ManualAlignment], options: &ComparisonOptions) -> Result<Comparison, EngineError> {
            let cancel = AtomicBool::new(false);
            let progress = |_: Progress| {};
            run_comparison(
                &BuiltinEngine,
                &CompareInput {
                    sources: self.sources(),
                    alignments,
                    options,
                },
                &Job::new(&cancel, &progress),
            )
        }

        fn compare(&self, alignments: &[ManualAlignment]) -> Comparison {
            self.compare_with(alignments, &ComparisonOptions::default()).unwrap()
        }
    }

    fn summary(comparison: &Comparison) -> Vec<(Vec<Range<usize>>, RegionStatus)> {
        comparison.regions.iter().map(|region| (region.hunks.clone(), region.status.clone())).collect()
    }

    fn rows(comparison: &Comparison) -> Vec<Vec<Option<usize>>> {
        comparison.regions.iter().flat_map(|region| region.rows.iter().map(|row| row.lines.clone())).collect()
    }

    const UNCHANGED_2: RegionStatus = RegionStatus::Diff(HunkChange::Unchanged);
    const UNCHANGED_3: RegionStatus = RegionStatus::Merge(MergeStatus::Unchanged);

    #[test]
    fn identical_documents_are_one_unchanged_region() {
        let comparison = Documents::new(&[&["a", "b"], &["a", "b"]]).compare(&[]);
        assert_eq!(summary(&comparison), [(vec![0..2, 0..2], UNCHANGED_2)]);
        assert_eq!(rows(&comparison), [vec![Some(0), Some(0)], vec![Some(1), Some(1)]]);
    }

    #[test]
    fn empty_documents_have_no_regions() {
        assert_eq!(Documents::new(&[&[], &[]]).compare(&[]).regions, []);
        assert_eq!(Documents::new(&[&[], &[], &[]]).compare(&[]).regions, []);
    }

    #[test]
    fn two_way_hunk_changes() {
        let comparison = Documents::new(&[&["a", "b", "c", "d"], &["x", "a", "B", "c"]]).compare(&[]);
        let expected = [
            (vec![0..0, 0..1], RegionStatus::Diff(HunkChange::Added)),
            (vec![0..1, 1..2], UNCHANGED_2),
            (vec![1..2, 2..3], RegionStatus::Diff(HunkChange::Modified)),
            (vec![2..3, 3..4], UNCHANGED_2),
            (vec![3..4, 4..4], RegionStatus::Diff(HunkChange::Removed)),
        ];
        assert_eq!(summary(&comparison), expected);
    }

    #[test]
    fn changed_lines_are_paired_by_position() {
        let comparison = Documents::new(&[&["a", "b"], &["x", "y", "z"]]).compare(&[]);
        assert_eq!(rows(&comparison), [vec![Some(0), Some(0)], vec![Some(1), Some(1)], vec![None, Some(2)]]);
    }

    #[test]
    fn a_changed_line_keeps_its_similar_partner_after_an_inserted_one() {
        let documents = Documents::new(&[&["start", "total += value;", "end"], &["start", "log(value);", "total += value * 2;", "end"]]);
        let expected = [vec![Some(0), Some(0)], vec![None, Some(1)], vec![Some(1), Some(2)], vec![Some(2), Some(3)]];
        assert_eq!(rows(&documents.compare(&[])), expected);
        let by_position = ComparisonOptions {
            pair_similar_lines: false,
            ..ComparisonOptions::default()
        };
        let positional = [vec![Some(0), Some(0)], vec![Some(1), Some(1)], vec![None, Some(2)], vec![Some(2), Some(3)]];
        assert_eq!(rows(&documents.compare_with(&[], &by_position).unwrap()), positional);
    }

    #[test]
    fn three_way_rows_keep_a_line_changed_on_one_side_with_its_base() {
        let base: &[&str] = &["f() {", "    x = compute(1);", "}"];
        let changed: &[&str] = &["f() {", "    log();", "    x = compute(2);", "}"];
        let comparison = Documents::new(&[base, changed, base]).compare(&[]);
        assert!(rows(&comparison).contains(&vec![Some(1), Some(2), Some(1)]));
        assert!(rows(&comparison).contains(&vec![None, Some(1), None]));
        assert_eq!(summary(&comparison).len(), 3);
    }

    #[test]
    fn three_way_statuses() {
        let comparison = Documents::new(&[
            &["a", "b", "c", "x", "d", "e", "f", "g"],
            &["A", "b", "c", "x", "D", "e", "F", "g"],
            &["a", "b", "C", "x", "D", "e", "F 2", "g"],
        ])
        .compare(&[]);
        let expected = [
            (vec![0..1, 0..1, 0..1], RegionStatus::Merge(MergeStatus::ChangedInB)),
            (vec![1..2, 1..2, 1..2], UNCHANGED_3),
            (vec![2..3, 2..3, 2..3], RegionStatus::Merge(MergeStatus::ChangedInC)),
            (vec![3..4, 3..4, 3..4], UNCHANGED_3),
            (vec![4..5, 4..5, 4..5], RegionStatus::Merge(MergeStatus::ChangedAlike)),
            (vec![5..6, 5..6, 5..6], UNCHANGED_3),
            (vec![6..7, 6..7, 6..7], RegionStatus::Merge(MergeStatus::Conflict)),
            (vec![7..8, 7..8, 7..8], UNCHANGED_3),
        ];
        assert_eq!(summary(&comparison), expected);
    }

    #[test]
    fn whitespace_conflict() {
        let comparison = Documents::new(&[&["a", "x = 1", "b"], &["a", "x = 2", "b"], &["a", "x  =  2", "b"]]).compare(&[]);
        assert_eq!(comparison.regions[1].status, RegionStatus::Merge(MergeStatus::WhitespaceConflict));
    }

    #[test]
    fn adjacent_non_overlapping_changes_stay_separate() {
        let comparison = Documents::new(&[&["x", "y"], &["X", "y"], &["x", "Y"]]).compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..1, 0..1, 0..1], RegionStatus::Merge(MergeStatus::ChangedInB)),
                (vec![1..2, 1..2, 1..2], RegionStatus::Merge(MergeStatus::ChangedInC)),
            ]
        );
        assert_eq!(rows(&comparison), [vec![Some(0), Some(0), Some(0)], vec![Some(1), Some(1), Some(1)]]);
    }


    #[test]
    fn deleted_block_in_b_and_adjacent_change_in_c_form_separate_regions() {
        let documents = Documents::new(&[
            &["Some big", "block", "of", "text", "Target line(A)"],
            &["Target line(A)"],
            &["Some big", "block", "of", "text", "Target line(C)"],
        ]);
        for algorithm in [DiffAlgorithm::Histogram, DiffAlgorithm::Myers] {
            for pair_similar_lines in [true, false] {
                let options = ComparisonOptions {
                    algorithm,
                    pair_similar_lines,
                    ..ComparisonOptions::default()
                };
                let comparison = documents.compare_with(&[], &options).unwrap();
                assert_eq!(
                    summary(&comparison),
                    [
                        (vec![0..4, 0..0, 0..4], RegionStatus::Merge(MergeStatus::ChangedInB)),
                        (vec![4..5, 0..1, 4..5], RegionStatus::Merge(MergeStatus::ChangedInC)),
                    ],
                    "{algorithm:?}, pair_similar_lines={pair_similar_lines}"
                );
                assert_eq!(
                    rows(&comparison),
                    [
                        vec![Some(0), None, Some(0)],
                        vec![Some(1), None, Some(1)],
                        vec![Some(2), None, Some(2)],
                        vec![Some(3), None, Some(3)],
                        vec![Some(4), Some(0), Some(4)],
                    ],
                    "{algorithm:?}, pair_similar_lines={pair_similar_lines}"
                );
            }
        }
    }


    #[test]
    fn deleted_block_in_c_and_adjacent_change_in_b_form_separate_regions() {
        let documents = Documents::new(&[
            &["Some big", "block", "of", "text", "Target line(A)"],
            &["Some big", "block", "of", "text", "Target line(B)"],
            &["Target line(A)"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..4, 0..4, 0..0], RegionStatus::Merge(MergeStatus::ChangedInC)),
                (vec![4..5, 4..5, 0..1], RegionStatus::Merge(MergeStatus::ChangedInB)),
            ]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![Some(0), Some(0), None],
                vec![Some(1), Some(1), None],
                vec![Some(2), Some(2), None],
                vec![Some(3), Some(3), None],
                vec![Some(4), Some(4), Some(0)],
            ]
        );
    }


    #[test]
    fn cpp_repeated_block_header_stays_aligned_with_indent_heuristic() {
        let documents = Documents::new(&[
            &["void f() {", "    if (cond) {", "        oldWork();", "    }", "    if (cond) {", "        targetA();", "    }", "}"],
            &["void f() {", "    if (cond) {", "        targetA();", "    }", "}"],
            &["void f() {", "    if (cond) {", "        oldWork();", "    }", "    if (cond) {", "        targetC();", "    }", "}"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..1, 0..1, 0..1], UNCHANGED_3),
                (vec![1..4, 1..1, 1..4], RegionStatus::Merge(MergeStatus::ChangedInB)),
                (vec![4..5, 1..2, 4..5], UNCHANGED_3),
                (vec![5..6, 2..3, 5..6], RegionStatus::Merge(MergeStatus::ChangedInC)),
                (vec![6..8, 3..5, 6..8], UNCHANGED_3),
            ]
        );
    }


    #[test]
    fn deleted_block_in_b_stays_aligned_when_b_also_changes_target_line() {
        let documents = Documents::new(&[
            &["Some big", "block", "of", "text", "Target line(A)"],
            &["Target line(B)"],
            &["Some big", "block", "of", "text", "Target line(C)"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..5, 0..1, 0..5], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![Some(0), None, Some(0)],
                vec![Some(1), None, Some(1)],
                vec![Some(2), None, Some(2)],
                vec![Some(3), None, Some(3)],
                vec![Some(4), Some(0), Some(4)],
            ]
        );
    }


    #[test]
    fn shared_block_in_b_and_c_aligns_even_when_target_line_differs_completely() {
        let documents = Documents::new(&[
            &["alpha"],
            &["Some big", "block", "of", "text", "beta"],
            &["Some big", "block", "of", "text", "gamma"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..1, 0..5, 0..5], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![None, Some(0), Some(0)],
                vec![None, Some(1), Some(1)],
                vec![None, Some(2), Some(2)],
                vec![None, Some(3), Some(3)],
                vec![Some(0), Some(4), Some(4)],
            ]
        );
    }


    #[test]
    fn shared_block_in_b_and_c_after_target_line_aligns_cleanly() {
        let documents = Documents::new(&[
            &["alpha"],
            &["beta", "Some big", "block", "of", "text"],
            &["gamma", "Some big", "block", "of", "text"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..1, 0..5, 0..5], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![Some(0), Some(0), Some(0)],
                vec![None, Some(1), Some(1)],
                vec![None, Some(2), Some(2)],
                vec![None, Some(3), Some(3)],
                vec![None, Some(4), Some(4)],
            ]
        );
    }


    #[test]
    fn shared_block_in_b_and_c_with_extra_base_lines_preserves_voids() {
        let documents = Documents::new(&[
            &["alpha", "omega"],
            &["Some big", "block", "of", "text", "beta"],
            &["Some big", "block", "of", "text", "gamma"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..2, 0..5, 0..5], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![None, Some(0), Some(0)],
                vec![None, Some(1), Some(1)],
                vec![None, Some(2), Some(2)],
                vec![None, Some(3), Some(3)],
                vec![Some(0), Some(4), Some(4)],
                vec![Some(1), None, None],
            ]
        );
    }


    #[test]
    fn off_by_one_equal_lines_in_b_and_c_align_inside_conflict() {
        let documents = Documents::new(&[
            &["a", "m", "b"],
            &["x", "shared", "b"],
            &["a", "shared", "y"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..3, 0..3, 0..3], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [
                vec![Some(0), Some(0), Some(0)],
                vec![Some(1), Some(1), Some(1)],
                vec![Some(2), Some(2), Some(2)],
            ]
        );
    }


    #[test]
    fn pure_deletion_touching_pure_insertion_stays_separate() {
        let documents = Documents::new(&[
            &["del1", "del2", "tail"],
            &["tail"],
            &["del1", "del2", "ins", "tail"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..2, 0..0, 0..2], RegionStatus::Merge(MergeStatus::ChangedInB)),
                (vec![2..2, 0..0, 2..3], RegionStatus::Merge(MergeStatus::ChangedInC)),
                (vec![2..3, 0..1, 3..4], UNCHANGED_3),
            ]
        );
    }


    #[test]
    fn modification_touching_pure_insertion_stays_merged() {
        let documents = Documents::new(&[
            &["aaa"],
            &["bbb", "    aaa"],
            &["aaa", "    aaa"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..1, 0..2, 0..2], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(
            rows(&comparison),
            [vec![Some(0), Some(0), Some(0)], vec![None, Some(1), Some(1)]]
        );
    }


    #[test]
    fn lines_added_after_a_line_the_other_side_changed_stay_separate() {
        let base: &[&'static str] = &["{", "    draw(scene, options, cache);", "}"];
        let changed: &[&'static str] = &["{", "    draw(scene, options);", "}"];
        let added: &[&'static str] = &["{", "    draw(scene, options, cache);", "", "    notify(scene);", "}"];
        assert_eq!(
            summary(&Documents::new(&[base, changed, added]).compare(&[])),
            [
                (vec![0..1, 0..1, 0..1], UNCHANGED_3),
                (vec![1..2, 1..2, 1..2], RegionStatus::Merge(MergeStatus::ChangedInB)),
                (vec![2..2, 2..2, 2..4], RegionStatus::Merge(MergeStatus::ChangedInC)),
                (vec![2..3, 2..3, 4..5], UNCHANGED_3),
            ]
        );
        assert_eq!(
            summary(&Documents::new(&[base, added, changed]).compare(&[])),
            [
                (vec![0..1, 0..1, 0..1], UNCHANGED_3),
                (vec![1..2, 1..2, 1..2], RegionStatus::Merge(MergeStatus::ChangedInC)),
                (vec![2..2, 2..4, 2..2], RegionStatus::Merge(MergeStatus::ChangedInB)),
                (vec![2..3, 4..5, 2..3], UNCHANGED_3),
            ]
        );
    }


    #[test]
    fn different_lines_added_by_both_sides_after_a_changed_line_stay_one_conflict() {
        let documents = Documents::new(&[
            &["{", "    draw(scene, options, cache);", "}"],
            &["{", "    draw(scene, options);", "    log(options);", "}"],
            &["{", "    draw(scene, options, cache);", "    notify(scene);", "}"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..1, 0..1, 0..1], UNCHANGED_3),
                (vec![1..2, 1..3, 1..3], RegionStatus::Merge(MergeStatus::Conflict)),
                (vec![2..3, 3..4, 3..4], UNCHANGED_3),
            ]
        );
    }


    #[test]
    fn overlapping_deletion_and_inner_edit_stay_one_conflict() {
        let documents = Documents::new(&[
            &["keep", "line1", "line2", "line3", "end"],
            &["keep", "end"],
            &["keep", "line1", "LINE2", "line3", "end"],
        ]);
        let comparison = documents.compare(&[]);
        assert_eq!(
            summary(&comparison),
            [
                (vec![0..1, 0..1, 0..1], UNCHANGED_3),
                (vec![1..4, 1..1, 1..4], RegionStatus::Merge(MergeStatus::Conflict)),
                (vec![4..5, 1..2, 4..5], UNCHANGED_3),
            ]
        );
    }

    #[test]
    fn equal_insertions_of_b_and_c_share_rows() {
        let comparison = Documents::new(&[&["a"], &["a", "same", "only b"], &["a", "same"]]).compare(&[]);
        assert_eq!(
            summary(&comparison),
            [(vec![0..1, 0..1, 0..1], UNCHANGED_3), (vec![1..1, 1..3, 1..2], RegionStatus::Merge(MergeStatus::Conflict))]
        );
        assert_eq!(rows(&comparison)[1..], [vec![None, Some(1), Some(1)], vec![None, Some(2), None]]);
    }

    // The Foo and Qux example of Manual alignment in ARCHITECTURE.md.
    #[test]
    fn manual_alignments_separate_unrelated_insertions() {
        let documents = Documents::new(&[&["Bar", "Baz"], &["Bar", "Foo", "Baz"], &["Bar", "Qux", "Baz"]]);
        assert_eq!(documents.compare(&[]).regions[1].status, RegionStatus::Merge(MergeStatus::Conflict));
        let alignments = [ManualAlignment::new(vec![1..1, 1..2, 1..1]), ManualAlignment::new(vec![1..1, 2..2, 1..2])];
        let expected = [
            (vec![0..1, 0..1, 0..1], UNCHANGED_3),
            (vec![1..1, 1..2, 1..1], RegionStatus::Merge(MergeStatus::ChangedInB)),
            (vec![1..1, 2..2, 1..2], RegionStatus::Merge(MergeStatus::ChangedInC)),
            (vec![1..2, 2..3, 2..3], UNCHANGED_3),
        ];
        assert_eq!(summary(&documents.compare(&alignments)), expected);
    }

    #[test]
    fn two_way_manual_alignment() {
        let documents = Documents::new(&[&["a", "b", "c"], &["c", "b", "a"]]);
        let alignments = [ManualAlignment::new(vec![0..1, 2..3])];
        let comparison = documents.compare(&alignments);
        assert_eq!(comparison.regions[0].hunks, [0..0, 0..2]);
        assert_eq!(
            comparison.regions[1],
            Region {
                hunks: vec![0..1, 2..3],
                status: UNCHANGED_2,
                rows: vec![Row { lines: vec![Some(0), Some(2)] }]
            }
        );
    }

    #[test]
    fn every_algorithm_gives_valid_results() {
        let documents = Documents::new(&[&["a", "b", "c", "a", "b"], &["b", "a", "c", "b", "a"], &["c", "a", "b"]]);
        for (algorithm, try_hard) in [(DiffAlgorithm::Histogram, false), (DiffAlgorithm::Myers, false), (DiffAlgorithm::Myers, true)] {
            let options = ComparisonOptions {
                algorithm,
                try_hard,
                ..ComparisonOptions::default()
            };
            assert!(documents.compare_with(&[], &options).is_ok(), "{algorithm:?}, try hard {try_hard}");
        }
    }

    #[test]
    fn algorithm_follows_options() {
        let options = |algorithm, try_hard| ComparisonOptions {
            algorithm,
            try_hard,
            ..ComparisonOptions::default()
        };
        assert_eq!(super::algorithm(&options(DiffAlgorithm::Histogram, true)), Algorithm::Histogram);
        assert_eq!(super::algorithm(&options(DiffAlgorithm::Myers, false)), Algorithm::Myers);
        assert_eq!(super::algorithm(&options(DiffAlgorithm::Myers, true)), Algorithm::MyersMinimal);
    }

    #[test]
    fn canceled_comparison_stops() {
        let documents = Documents::new(&[&["a"], &["b"]]);
        let options = ComparisonOptions::default();
        let cancel = AtomicBool::new(true);
        let progress = |_: Progress| {};
        let result = BuiltinEngine.compare(
            &CompareInput {
                sources: documents.sources(),
                alignments: &[],
                options: &options,
            },
            &Job::new(&cancel, &progress),
        );
        assert_eq!(result, Err(EngineError::Canceled));
    }

    #[test]
    fn reports_progress_per_step() {
        let documents = Documents::new(&[&["a"], &["b"], &["c"]]);
        let options = ComparisonOptions::default();
        let cancel = AtomicBool::new(false);
        let reports = Mutex::new(Vec::new());
        let progress = |progress: Progress| reports.lock().unwrap().push(progress.done);
        BuiltinEngine
            .compare(
                &CompareInput {
                    sources: documents.sources(),
                    alignments: &[],
                    options: &options,
                },
                &Job::new(&cancel, &progress),
            )
            .unwrap();
        assert_eq!(reports.into_inner().unwrap(), [1, 2, 3]);
    }

    #[test]
    fn classify_needs_two_or_three_hunks() {
        let lines = ["a"];
        let tokens = [Token(0)];
        let hunk = SourceLines { lines: &lines, tokens: &tokens };
        assert!(matches!(BuiltinEngine.classify(&[hunk]), Err(EngineError::InvalidInput(_))));
        assert_eq!(BuiltinEngine.classify(&[hunk.clone(), hunk]), Ok(UNCHANGED_2));
    }

    fn char_diff(row: &[Option<&str>]) -> Vec<Vec<CharRun>> {
        BuiltinEngine.char_diff(row, &ComparisonOptions::default()).unwrap().runs
    }

    fn run(columns: Range<usize>, same_in: &[bool]) -> CharRun {
        CharRun {
            columns,
            same_in: same_in.to_vec(),
        }
    }

    #[test]
    fn char_diff_runs_cover_each_line() {
        assert_eq!(
            char_diff(&[Some("abcdef"), Some("abcdeg")]),
            [
                vec![run(0..5, &[true, true]), run(5..6, &[true, false])],
                vec![run(0..5, &[true, true]), run(5..6, &[false, true])]
            ]
        );
        assert_eq!(char_diff(&[Some("abc"), Some("abc")]), [vec![run(0..3, &[true, true])], vec![run(0..3, &[true, true])]]);
        assert_eq!(
            char_diff(&[Some("abcdefgh"), Some("abcdXefgh")]),
            [
                vec![run(0..8, &[true, true])],
                vec![run(0..4, &[true, true]), run(4..5, &[false, true]), run(5..9, &[true, true])]
            ]
        );
        assert_eq!(char_diff(&[Some(""), Some("a")]), [vec![], vec![run(0..1, &[false, true])]]);
    }

    #[test]
    fn char_diff_marks_lines_without_a_long_match_as_a_whole() {
        assert_eq!(char_diff(&[Some("abc"), Some("abd")]), [vec![run(0..3, &[true, false])], vec![run(0..3, &[false, true])]]);
    }

    #[test]
    fn char_diff_counts_characters_not_bytes() {
        assert_eq!(
            char_diff(&[Some("äöüßäöü"), Some("äöüßxäöü")])[1],
            [run(0..4, &[true, true]), run(4..5, &[false, true]), run(5..8, &[true, true])]
        );
    }

    #[test]
    fn char_diff_tells_which_documents_share_each_run() {
        let runs = char_diff(&[Some("abcdefg"), Some("xbcdefg"), Some("xbcdefz")]);
        assert_eq!(runs[0], [run(0..1, &[true, false, false]), run(1..6, &[true, true, true]), run(6..7, &[true, true, false])]);
        assert_eq!(runs[1], [run(0..1, &[false, true, true]), run(1..6, &[true, true, true]), run(6..7, &[true, true, false])]);
        assert_eq!(runs[2], [run(0..1, &[false, true, true]), run(1..6, &[true, true, true]), run(6..7, &[false, false, true])]);
    }

    #[test]
    fn char_diff_does_not_match_single_letters_of_renamed_words() {
        let runs = char_diff(&[Some("let total = price * quantity;"), Some("let total = cost * quantity;")]);
        assert_eq!(runs[0], [run(0..12, &[true, true]), run(12..17, &[true, false]), run(17..29, &[true, true])]);
        assert_eq!(runs[1], [run(0..12, &[true, true]), run(12..16, &[false, true]), run(16..28, &[true, true])]);
    }

    #[test]
    fn char_diff_of_three_changed_expressions_does_not_mark_the_space_all_have_after_the_equals_sign() {
        let runs = char_diff(&[
            Some("let total = price * quantity;"),
            Some("let total = cost * quantity;"),
            Some("let total = price * count + tax;"),
        ]);
        assert_eq!(
            runs[0],
            [
                run(0..12, &[true, true, true]),
                run(12..17, &[true, false, true]),
                run(17..20, &[true, true, true]),
                run(20..28, &[true, true, false]),
                run(28..29, &[true, true, true])
            ]
        );
        assert_eq!(
            runs[1],
            [
                run(0..12, &[true, true, true]),
                run(12..16, &[false, true, false]),
                run(16..27, &[true, true, false]),
                run(27..28, &[true, true, true])
            ]
        );
        assert_eq!(
            runs[2],
            [
                run(0..12, &[true, true, true]),
                run(12..20, &[true, false, true]),
                run(20..31, &[false, false, true]),
                run(31..32, &[true, true, true])
            ]
        );
    }

    #[test]
    fn char_diff_diffs_c_against_a_not_a_against_c() {
        let runs = char_diff(&[Some("alpha a"), None, Some("a a")]);
        assert_eq!(
            runs,
            [
                vec![run(0..4, &[true, false, false]), run(4..7, &[true, false, true])],
                vec![],
                vec![run(0..3, &[true, false, true])]
            ]
        );
    }

    #[test]
    fn char_diff_never_matches_voids() {
        assert_eq!(
            char_diff(&[None, Some("ab"), Some("ab")]),
            [vec![], vec![run(0..2, &[false, true, true])], vec![run(0..2, &[false, true, true])]]
        );
        assert_eq!(char_diff(&[Some("ab"), None]), [vec![run(0..2, &[true, false])], vec![]]);
    }

    #[test]
    fn char_diff_marks_long_lines_as_a_whole() {
        let options = ComparisonOptions {
            char_diff_line_limit: 3,
            ..ComparisonOptions::default()
        };
        let runs = BuiltinEngine.char_diff(&[Some("abcd"), Some("abce")], &options).unwrap().runs;
        assert_eq!(runs, [vec![run(0..4, &[true, false])], vec![run(0..4, &[false, true])]]);
    }

    #[test]
    fn capabilities() {
        let capabilities = BuiltinEngine.capabilities();
        assert_eq!(capabilities.id, BUILTIN_ENGINE_ID);
        assert!(capabilities.three_way && capabilities.char_diff && !capabilities.manual_alignment && !capabilities.align_b_with_c);
    }

    const ALPHABET: [&str; 4] = ["a", "b", "c", " c"];

    /// Random documents with random alignments. Every document may hold them in another order than the list.
    fn documents_with_alignments() -> impl Strategy<Value = (Vec<Vec<&'static str>>, Vec<ManualAlignment>)> {
        (2usize..=3, 0usize..4)
            .prop_flat_map(|(documents, count)| {
                vec(vec(select(ALPHABET.to_vec()), 0..15), documents).prop_flat_map(move |lines| {
                    let cuts: Vec<_> = lines.iter().map(|document| vec(0..=document.len(), count * 2)).collect();
                    let orders: Vec<_> = (0..lines.len()).map(|_| Just((0..count).collect::<Vec<usize>>()).prop_shuffle()).collect();
                    (Just(lines), cuts, orders)
                })
            })
            .prop_map(|(lines, mut cuts, orders)| {
                cuts.iter_mut().for_each(|document| document.sort());
                let count = cuts.first().map(|document| document.len() / 2).unwrap_or(0);
                let alignments = (0..count)
                    .map(|index| {
                        let parts = (0..cuts.len()).map(|document| {
                            let part = orders[document][index];
                            cuts[document][part * 2]..cuts[document][part * 2 + 1]
                        });
                        ManualAlignment::new(parts.collect())
                    })
                    .filter(|alignment| alignment.parts.iter().any(|part| !part.is_empty()))
                    .collect();
                (lines, alignments)
            })
    }

    proptest! {
        // Passing run_comparison means the result check accepted it: every line once, in display order, alignments at region boundaries.
        #[test]
        fn results_are_valid_and_statuses_match_hunks((lines, alignments) in documents_with_alignments(), myers in any::<bool>()) {
            let documents: Vec<&[&'static str]> = lines.iter().map(|document| document.as_slice()).collect();
            let documents = Documents::new(&documents);
            let algorithm = if myers { DiffAlgorithm::Myers } else { DiffAlgorithm::Histogram };
            let options = ComparisonOptions { algorithm, ..ComparisonOptions::default() };
            let comparison = documents.compare_with(&alignments, &options);
            prop_assert!(comparison.is_ok(), "{comparison:?}");
            for region in comparison.unwrap().regions {
                let hunks: Vec<Vec<Token>> = region
                    .hunks
                    .iter()
                    .zip(&documents.tokens)
                    .map(|(hunk, tokens)| tokens[hunk.clone()].to_vec())
                    .collect();
                let all_equal = hunks.iter().all(|hunk| *hunk == hunks[0]);
                prop_assert_eq!(all_equal, region.status == UNCHANGED_2 || region.status == UNCHANGED_3);
            }
        }
    }
}
