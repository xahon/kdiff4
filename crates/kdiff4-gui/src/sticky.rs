//! Sticky headers: the enclosing declaration and block lines pinned over the top of a scrolled pane, with smooth push-up as each scope ends.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use egui::{Pos2, Rect};

use crate::rows::Rows;

static NEXT_SCOPES_ID: AtomicU64 = AtomicU64::new(1);


fn next_scopes_id() -> u64 {
    NEXT_SCOPES_ID.fetch_add(1, Ordering::Relaxed)
}


/// The sticky header scope ranges for one document, with a unique id for O(1) row-scope cache invalidation.
#[derive(Debug, Clone)]
pub struct StickyScopes {
    id: u64,
    ranges: Vec<Range<usize>>,
}


impl Default for StickyScopes {
    fn default() -> Self {
        StickyScopes { id: 0, ranges: Vec::new() }
    }
}


impl PartialEq for StickyScopes {
    fn eq(&self, other: &Self) -> bool {
        self.ranges == other.ranges
    }
}


impl Eq for StickyScopes {}


impl StickyScopes {
    pub fn id(&self) -> u64 {
        self.id.clone()
    }


    pub fn ranges(&self) -> &[Range<usize>] {
        &self.ranges
    }


    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }


    /// Replaces the scope ranges, sorting by start (keeping the longest on duplicate start lines).
    pub fn set_ranges(&mut self, mut ranges: Vec<Range<usize>>) {
        ranges.retain(|range| range.len() >= 2);
        ranges.sort_by_key(|range| (range.start.clone(), std::cmp::Reverse(range.end.clone())));
        let mut kept: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            if kept.last().is_some_and(|last| last.start == range.start) {
                continue;
            }
            kept.push(range);
        }
        self.ranges = kept;
        self.id = next_scopes_id();
    }


    /// Follows an edit replacing lines `first..=old_last` with text ending on `new_last`, keeping unaffected or strictly-inner scopes in sync until `FindScopes` responds.
    pub fn edited(&mut self, first: usize, old_last: usize, new_last: usize) {
        let mut changed = false;
        let next: Vec<Range<usize>> = self
            .ranges
            .iter()
            .filter_map(|scope| {
                let updated = shifted_scope(scope, first.clone(), old_last.clone(), new_last.clone());
                if updated.as_ref() != Some(scope) {
                    changed = true;
                }
                updated
            })
            .collect();
        if changed {
            self.ranges = next;
            self.id = next_scopes_id();
        }
    }
}


fn shifted_scope(scope: &Range<usize>, first: usize, old_last: usize, new_last: usize) -> Option<Range<usize>> {
    if first >= scope.end {
        return Some(scope.clone());
    }
    if old_last < scope.start {
        let shift = |line: usize| (line + new_last).checked_sub(old_last);
        return Some(shift(scope.start.clone())?..shift(scope.end.clone())?);
    }
    let strictly_inside = scope.start < first && old_last + 1 < scope.end;
    let in_header = first == scope.start && old_last == scope.start && new_last == old_last;
    if strictly_inside || in_header {
        let new_end = (scope.end + new_last).checked_sub(old_last)?;
        return (new_end >= scope.start + 2).then(|| scope.start.clone()..new_end);
    }
    None
}


/// One scope mapped into pane row indices: its source header line, its opening row, and its closing row (inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowScope {
    pub line: usize,
    pub start_row: usize,
    pub last_row: usize,
}


/// One sticky header line positioned within the viewport's top overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StickyLine {
    pub line: usize,
    pub start_row: usize,
    pub last_row: usize,
    /// Top Y offset of the drawn row relative to the viewport top (negative while sliding out).
    pub y: f32,
    pub clip_top: f32,
    pub clip_bottom: f32,
}


/// Maps document scope ranges onto visible pane rows, skipping folded headers, inverted inset hunks, and 2-row scopes that never have room to stick.
pub fn build_row_scopes(scopes: &[Range<usize>], rows: Rows<'_>, line_count: usize) -> Vec<RowScope> {
    let mut mapped: Vec<RowScope> = Vec::with_capacity(scopes.len());
    for scope in scopes {
        if scope.end > line_count || scope.len() < 2 || rows.is_line_hidden(scope.start.clone()) {
            continue;
        }
        let start_row = rows.row_of_line(scope.start.clone());
        let last_row = rows.row_of_line(scope.end - 1);
        if last_row > start_row + 1 {
            mapped.push(RowScope {
                line: scope.start.clone(),
                start_row,
                last_row,
            });
        }
    }
    mapped.sort_by_key(|scope| (scope.start_row.clone(), std::cmp::Reverse(scope.last_row.clone())));
    let mut kept: Vec<RowScope> = Vec::with_capacity(mapped.len());
    for scope in mapped {
        if kept.last().is_some_and(|last| last.start_row == scope.start_row) {
            continue;
        }
        kept.push(scope);
    }
    kept
}


/// Limits sticky headers to at most half the visible viewport rows so short panes stay readable.
pub fn effective_max_lines(viewport_height: f32, row_height: f32, max_lines: usize) -> usize {
    if max_lines == 0 || row_height <= 0.0 || viewport_height <= 0.0 {
        return 0;
    }
    let page_rows = (viewport_height / row_height).floor() as usize;
    max_lines.min(page_rows / 2)
}


/// Computes the stacked sticky headers visible at `scroll_y`, outermost first, with smooth push-up when a scope's closing row approaches its slot.
pub fn visible_headers(row_scopes: &[RowScope], scroll_y: f32, viewport_height: f32, row_height: f32, max_lines: usize) -> Vec<StickyLine> {
    let limit = effective_max_lines(viewport_height, row_height, max_lines);
    if limit == 0 || row_scopes.is_empty() {
        return Vec::new();
    }
    let mut pinned: Vec<StickyLine> = Vec::with_capacity(limit);
    let mut slot_top = 0.0f32;
    let mut parent: Option<RowScope> = None;
    let mut search_from = 0usize;
    for _ in 0..limit {
        let mut chosen: Option<(usize, RowScope)> = None;
        for (index, scope) in row_scopes.iter().enumerate().skip(search_from) {
            let start_y = scope.start_row as f32 * row_height;
            if start_y >= scroll_y + slot_top {
                break;
            }
            if let Some(outer) = parent
                && !(scope.start_row > outer.start_row && scope.last_row <= outer.last_row)
            {
                continue;
            }
            let last_y = scope.last_row as f32 * row_height;
            if last_y <= scroll_y + slot_top {
                continue;
            }
            chosen = Some((index, scope.clone()));
            break;
        }
        let Some((index, scope)) = chosen else {
            break;
        };
        let last_y = scope.last_row as f32 * row_height;
        let desired_bottom = slot_top + row_height;
        let clip_bottom = desired_bottom.min(last_y - scroll_y);
        let y = clip_bottom - row_height;
        pinned.push(StickyLine {
            line: scope.line,
            start_row: scope.start_row,
            last_row: scope.last_row,
            y,
            clip_top: slot_top,
            clip_bottom,
        });
        slot_top = clip_bottom;
        parent = Some(scope);
        search_from = index + 1;
        if clip_bottom < desired_bottom {
            break;
        }
    }
    pinned
}


/// Total height in pixels occupied by the sticky header overlay at the top of a viewport.
pub fn overlay_height(headers: &[StickyLine]) -> f32 {
    headers.last().map_or(0.0, |last| last.clip_bottom)
}


/// Number of nested enclosing scopes strictly containing `row`, capped at `max_lines`.
pub fn enclosing_depth(row_scopes: &[RowScope], row: usize, max_lines: usize) -> usize {
    if max_lines == 0 || row_scopes.is_empty() {
        return 0;
    }
    let mut depth = 0usize;
    let mut parent: Option<RowScope> = None;
    for scope in row_scopes {
        if scope.start_row >= row {
            break;
        }
        if let Some(outer) = parent
            && !(scope.start_row > outer.start_row && scope.last_row <= outer.last_row)
        {
            continue;
        }
        if row < scope.last_row {
            depth += 1;
            parent = Some(scope.clone());
            if depth >= max_lines {
                break;
            }
        }
    }
    depth
}


/// Returns the sticky header slot and entry under `pointer`, if `pointer` lies inside the overlay.
pub fn hit_test(headers: &[StickyLine], inner_rect: Rect, pointer: Pos2) -> Option<(usize, StickyLine)> {
    if !inner_rect.contains(pointer) {
        return None;
    }
    let y = pointer.y - inner_rect.top();
    headers
        .iter()
        .enumerate()
        .rev()
        .find(|(_, item)| y >= item.clip_top && y < item.clip_bottom)
        .map(|(slot, item)| (slot, item.clone()))
}


#[cfg(test)]
mod tests {
    use egui::{pos2, vec2};

    use super::*;
    use crate::rows::{PaneRow, RowMap};


    fn sample_rows() -> RowMap {
        RowMap::from_rows(
            (0..60)
                .map(|line| PaneRow {
                    line: Some(line),
                    ..PaneRow::default()
                })
                .collect(),
        )
    }


    #[test]
    fn sticky_scopes_sort_dedup_and_follow_edits() {
        let mut scopes = StickyScopes::default();
        assert_eq!(scopes.id(), 0);
        scopes.set_ranges(vec![10..20, 0..30, 0..40, 5..6, 2..8]);
        let first_id = scopes.id();
        assert!(first_id > 0);
        assert_eq!(scopes.ranges(), [0..40, 2..8, 10..20]);

        // Inserting two lines inside 10..20 expands 0..40 and 10..20, leaves 2..8 unchanged.
        scopes.edited(12, 12, 14);
        assert!(scopes.id() > first_id);
        assert_eq!(scopes.ranges(), [0..42, 2..8, 10..22]);

        // Inserting before 2..8 shifts 2..8 and 10..22 down, expands 0..42.
        scopes.edited(1, 1, 2);
        assert_eq!(scopes.ranges(), [0..43, 3..9, 11..23]);

        // Editing the header line of 3..9 in place keeps it.
        scopes.edited(3, 3, 3);
        assert_eq!(scopes.ranges(), [0..43, 3..9, 11..23]);

        // Deleting across the header of 3..9 drops it, while 0..43 shrinks.
        scopes.edited(2, 4, 2);
        assert_eq!(scopes.ranges(), [0..41, 9..21]);
    }


    #[test]
    fn visible_headers_pin_outermost_first_with_zero_jump_and_depth_cap() {
        let map = sample_rows();
        let row_scopes = build_row_scopes(&[0..40, 5..30, 10..25, 12..20, 14..18], Rows::Mapped(&map), 60);
        assert_eq!(row_scopes.len(), 5);

        // At scroll_y = 0, nothing is above its slot.
        assert!(visible_headers(&row_scopes, 0.0, 200.0, 10.0, 3).is_empty());

        // Scrolled just 1px past line 0: outer scope locks in at slot 0 with zero jump.
        let at_1px = visible_headers(&row_scopes, 1.0, 200.0, 10.0, 3);
        assert_eq!(at_1px.len(), 1);
        assert_eq!((at_1px[0].line, at_1px[0].y, at_1px[0].clip_top, at_1px[0].clip_bottom), (0, 0.0, 0.0, 10.0));

        // Deep inside all 5 scopes with max_lines = 3: shows outermost 3.
        let deep = visible_headers(&row_scopes, 160.0, 200.0, 10.0, 3);
        assert_eq!(deep.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 5, 10]);
        assert_eq!(overlay_height(&deep), 30.0);

        // Short viewport of 45px (4 rows) caps max_lines to page_rows / 2 = 2.
        let short = visible_headers(&row_scopes, 160.0, 45.0, 10.0, 5);
        assert_eq!(short.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 5]);
        assert_eq!(effective_max_lines(15.0, 10.0, 3), 0);
    }


    #[test]
    fn smooth_push_up_and_branch_handoff_follow_last_row() {
        let map = sample_rows();
        // K&R if (5..11) and else (10..16) sharing line 10.
        let row_scopes = build_row_scopes(&[0..30, 5..11, 10..16], Rows::Mapped(&map), 60);
        // At scroll_y = 80: slot 0 is 0..30 (y=0..10), slot 1 is 5..11 whose last_row=10 is at y=100 -> 100 - 80 = 20.
        let before = visible_headers(&row_scopes, 80.0, 200.0, 10.0, 3);
        assert_eq!(before.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 5]);
        assert_eq!(before[1].clip_bottom, 20.0);

        // At scroll_y = 86: last_y - scroll_y = 14 < desired_bottom 20, so slot 1 slides up to height 4.
        let pushing = visible_headers(&row_scopes, 86.0, 200.0, 10.0, 3);
        assert_eq!(pushing.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 5]);
        assert_eq!((pushing[1].y, pushing[1].clip_top, pushing[1].clip_bottom), (4.0, 10.0, 14.0));

        // At scroll_y = 90: slot 1's last_row=10 meets slot_top=10, so if exits cleanly and wait for else to scroll past 10.
        let at_edge = visible_headers(&row_scopes, 90.0, 200.0, 10.0, 3);
        assert_eq!(at_edge.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0]);

        // At scroll_y = 91: else (start_row=10 -> 100 < 91 + 10) takes over slot 1 seamlessly.
        let handed_off = visible_headers(&row_scopes, 91.0, 200.0, 10.0, 3);
        assert_eq!(handed_off.iter().map(|s| s.line).collect::<Vec<_>>(), vec![0, 10]);
        assert_eq!((handed_off[1].y, handed_off[1].clip_top, handed_off[1].clip_bottom), (10.0, 10.0, 20.0));
    }


    #[test]
    fn shared_last_row_in_python_pushes_up_both_scopes() {
        let map = sample_rows();
        let row_scopes = build_row_scopes(&[0..10, 4..10], Rows::Mapped(&map), 60);
        // last_row is 9 (y = 90). At scroll_y = 85, remaining height is 5: slot 0 takes 0..5 and breaks (no inner slot shown below).
        let pushed = visible_headers(&row_scopes, 85.0, 200.0, 10.0, 3);
        assert_eq!(pushed.len(), 1);
        assert_eq!((pushed[0].line, pushed[0].y, pushed[0].clip_top, pushed[0].clip_bottom), (0, -5.0, 0.0, 5.0));
    }


    #[test]
    fn voids_folded_scopes_and_hit_testing() {
        // Void rows inserted inside scope 0..3 expand its row span; a 2-row scope stays out.
        let rows = vec![
            PaneRow { line: Some(0), ..PaneRow::default() },
            PaneRow::default(),
            PaneRow { line: Some(1), ..PaneRow::default() },
            PaneRow { line: Some(2), ..PaneRow::default() },
            PaneRow { line: Some(3), ..PaneRow::default() },
            PaneRow { line: Some(4), ..PaneRow::default() },
        ];
        let map = RowMap::from_rows(rows);
        let row_scopes = build_row_scopes(&[0..3, 3..5], Rows::Mapped(&map), 5);
        assert_eq!(row_scopes, vec![RowScope { line: 0, start_row: 0, last_row: 3 }]);

        let folded = map.folded(&[0..3]);
        assert!(build_row_scopes(&[0..3], Rows::Mapped(&folded), 5).is_empty());

        let inner = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 100.0));
        let headers = vec![
            StickyLine { line: 0, start_row: 0, last_row: 20, y: 0.0, clip_top: 0.0, clip_bottom: 10.0 },
            StickyLine { line: 5, start_row: 5, last_row: 15, y: 8.0, clip_top: 10.0, clip_bottom: 18.0 },
        ];
        assert_eq!(hit_test(&headers, inner, pos2(30.0, 25.0)).map(|(slot, h)| (slot, h.line)), Some((0, 0)));
        assert_eq!(hit_test(&headers, inner, pos2(30.0, 34.0)).map(|(slot, h)| (slot, h.line)), Some((1, 5)));
        assert_eq!(hit_test(&headers, inner, pos2(30.0, 39.0)), None);
        assert_eq!(hit_test(&headers, inner, pos2(5.0, 25.0)), None);
    }


    #[test]
    fn enclosing_depth_counts_nested_scopes_up_to_cap() {
        let map = sample_rows();
        let row_scopes = build_row_scopes(&[0..40, 5..30, 10..20, 22..28], Rows::Mapped(&map), 60);
        assert_eq!(enclosing_depth(&row_scopes, 0, 3), 0);
        assert_eq!(enclosing_depth(&row_scopes, 5, 3), 1);
        assert_eq!(enclosing_depth(&row_scopes, 15, 3), 3);
        assert_eq!(enclosing_depth(&row_scopes, 15, 2), 2);
        assert_eq!(enclosing_depth(&row_scopes, 25, 3), 3);
        assert_eq!(enclosing_depth(&row_scopes, 40, 3), 0);
    }
}
