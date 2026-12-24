use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use egui::{Color32, CursorIcon, Id, Rect, Sense, Stroke, StrokeKind, Ui, pos2};
use kdiff4_protocol::Document;
use kdiff4_protocol::engine::{HunkChange, MergeStatus, RegionStatus};

use crate::mirror::Mirror;
use crate::panes::{self, PaneState};
use crate::rows::Rows;
use crate::text_view::Viewport;
use crate::theme::Palette;

/// Width of the map, in pixels.
pub const WIDTH: f32 = 28.0;
/// Space between the map's border and its blocks.
const INSET: f32 = 3.0;
/// Shortest block drawn, so a one-line difference in a long file stays visible.
const MIN_BLOCK_HEIGHT: f32 = 2.0;
/// Share of the caret color the viewport rectangle is filled with.
const VIEWPORT_FILL_SHARE: f32 = 0.2;

/// What a block of the map stands for, which picks its color.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Source(Document),
    Edited,
    Conflict,
}

/// A region that differs, as rows of the source panes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MapBlock {
    region: usize,
    rows: Range<usize>,
    kind: Kind,
}

/// The color group of a region that differs: the document it differs in, the conflict red, or the neutral color for what both B and C changed alike and for hand-edited regions.
fn kind_of(status: &RegionStatus) -> Kind {
    match status {
        RegionStatus::Diff(HunkChange::Unchanged) | RegionStatus::Merge(MergeStatus::Unchanged | MergeStatus::ChangedAlike) => Kind::Edited,
        RegionStatus::Diff(_) | RegionStatus::Merge(MergeStatus::ChangedInB) => Kind::Source(Document::B),
        RegionStatus::Merge(MergeStatus::ChangedInC) => Kind::Source(Document::C),
        RegionStatus::Merge(MergeStatus::Conflict | MergeStatus::WhitespaceConflict) => Kind::Conflict,
    }
}

/// The rows of `document`'s pane, with its folds folded.
fn rows_of(mirror: &Mirror, document: Document) -> Option<Rows<'_>> {
    match document {
        Document::D => mirror.output().map(|_| Rows::Mapped(mirror.output_rows())),
        document => mirror.rows(document).map(Rows::Mapped),
    }
}


struct CachedBlocks {
    rows_id: u64,
    rows_len: usize,
    region_count: usize,
    blocks: Arc<Vec<MapBlock>>,
}


fn minimap_blocks_id() -> Id {
    Id::unique("kdiff4_minimap_blocks")
}


fn cached_blocks(ui: &Ui, mirror: &Mirror, rows: Option<Rows<'_>>) -> Arc<Vec<MapBlock>> {
    let Some(rows_id) = rows.and_then(|rows| rows.cache_id()) else {
        return Arc::new(blocks(mirror, rows));
    };
    let rows_len = rows.map_or(0, |rows| rows.len());
    let region_count = mirror.comparison().regions.len();
    let slot: Arc<Mutex<Option<CachedBlocks>>> = ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_insert_with(minimap_blocks_id(), || Arc::new(Mutex::new(None)))
            .clone()
    });
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(cached) = guard.as_ref()
        && cached.rows_id == rows_id
        && cached.rows_len == rows_len
        && cached.region_count == region_count
    {
        return cached.blocks.clone();
    }
    let built = Arc::new(blocks(mirror, rows));
    *guard = Some(CachedBlocks { rows_id, rows_len, region_count, blocks: built.clone() });
    built
}


/// Merges consecutive blocks of the same kind whose projected vertical spans overlap or sit within half a pixel.
fn coalesce_spans(blocks: &[MapBlock], viewport: &Viewport, map_height: f32) -> Vec<(f32, f32, Kind)> {
    let mut spans: Vec<(f32, f32, Kind)> = Vec::new();
    for block in blocks {
        let (top, bottom) = span_of(&block.rows, viewport, map_height);
        let top = top.clamp(0.0, map_height);
        let bottom = bottom.clamp(top, map_height);
        match spans.last_mut() {
            Some((_, last_bottom, last_kind)) if *last_kind == block.kind && top <= *last_bottom + 0.5 => {
                *last_bottom = last_bottom.max(bottom);
            }
            _ => spans.push((top, bottom, block.kind.clone())),
        }
    }
    spans
}


/// The regions that stand out in `rows`, in order.
fn blocks(mirror: &Mirror, rows: Option<Rows<'_>>) -> Vec<MapBlock> {
    let Some(rows) = rows else {
        return Vec::new();
    };
    mirror
        .comparison()
        .regions
        .iter()
        .enumerate()
        .filter_map(|(region, data)| {
            let range = rows.region_rows(region).filter(|range| !range.is_empty())?;
            rows.row(range.start).filter(|row| row.boxed)?;
            Some(MapBlock {
                region,
                rows: range,
                kind: kind_of(&data.status),
            })
        })
        .collect()
}

fn color_of(palette: &Palette, kind: &Kind) -> Color32 {
    match kind {
        Kind::Source(document) => palette.colors(document.clone()).gutter_border,
        Kind::Edited => palette.output.gutter_border,
        Kind::Conflict => palette.red(),
    }
}

/// Where `rows` lie in the map, as distances from its top in pixels, for a map `height` pixels tall that stands for a scroll area of `viewport`.
fn span_of(rows: &Range<usize>, viewport: &Viewport, height: f32) -> (f32, f32) {
    let scale = height / viewport.content_height.max(1.0);
    let top = rows.start as f32 * viewport.row_height * scale;
    let bottom = rows.end as f32 * viewport.row_height * scale;
    (top, bottom.max(top + MIN_BLOCK_HEIGHT))
}

/// The scroll offset that centers the view on the point `y` pixels below the top of a map `height` pixels tall.
fn offset_at(y: f32, height: f32, viewport: &Viewport) -> f32 {
    if height <= 0.0 || !y.is_finite() {
        return viewport.offset;
    }
    let centered = y / height * viewport.content_height - viewport.height / 2.0;
    centered.clamp(0.0, viewport.max_offset())
}

/// The whole document as one narrow column: a block for every region that differs, and a rectangle for what the source panes show. A press or drag in it scrolls the source panes there, like a scroll bar. While the panes scroll independently, it shows and scrolls the scroll leader.
pub fn show(ui: &mut Ui, mirror: &Mirror, state: &mut PaneState, palette: &Palette) {
    let (outer, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, 0.0, palette.pane_bg);
    painter.rect_stroke(outer, 0.0, Stroke::new(1.0, palette.pane_border), StrokeKind::Inside);
    let viewports = state.viewports.clone();
    let (index, scroll) = state.map_scroll(mirror.is_aligned());
    let Some(viewport) = viewports[index].clone() else {
        return;
    };
    let rows = rows_of(mirror, Document::ALL[index].clone());
    let folded = |offset: f32| rows.map_or(offset, |rows| panes::folded_offset(rows, offset, viewport.row_height.clone()));
    let unfolded = |offset: f32| rows.map_or(offset, |rows| panes::unfolded_offset(rows, offset, viewport.row_height.clone()));
    let map = outer.shrink2(egui::vec2(INSET, INSET));
    if map.height() <= 0.0 || viewport.row_height <= 0.0 {
        return;
    }
    if response.is_pointer_button_down_on()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let offset = offset_at(pointer.y - map.top(), map.height(), &viewport);
        scroll.set(unfolded(offset));
    }
    let viewport = Viewport {
        offset: folded(scroll.offset.clone()),
        ..viewport
    };
    let blocks = cached_blocks(ui, mirror, rows);
    for (top, bottom, kind) in coalesce_spans(&blocks, &viewport, map.height()) {
        let rect = Rect::from_min_max(pos2(map.left(), map.top() + top), pos2(map.right(), map.top() + bottom));
        painter.rect_filled(rect, 0.0, color_of(palette, &kind));
    }
    if let Some(current) = mirror.current_region()
        && let Ok(index) = blocks.binary_search_by_key(&current, |block| block.region)
    {
        let (top, bottom) = span_of(&blocks[index].rows, &viewport, map.height());
        let rect = Rect::from_min_max(pos2(map.left(), map.top() + top), pos2(map.right(), (map.top() + bottom).min(map.bottom())));
        painter.rect_stroke(rect.expand(1.0), 0.0, Stroke::new(1.5, palette.text), StrokeKind::Outside);
    }
    let scale = map.height() / viewport.content_height.max(1.0);
    let top = map.top() + viewport.offset * scale;
    let view = Rect::from_min_max(pos2(outer.left() + 1.0, top), pos2(outer.right() - 1.0, (top + viewport.height * scale).min(map.bottom())));
    painter.rect_filled(view, 0.0, palette.caret.gamma_multiply(VIEWPORT_FILL_SHARE));
    painter.rect_stroke(view, 0.0, Stroke::new(1.0, palette.caret), StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWPORT: Viewport = Viewport {
        offset: 0.0,
        height: 100.0,
        row_height: 10.0,
        content_height: 1000.0,
        sticky_height: 0.0,
    };

    #[test]
    fn regions_take_the_color_of_the_document_they_differ_in() {
        assert_eq!(kind_of(&RegionStatus::Diff(HunkChange::Modified)), Kind::Source(Document::B));
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::ChangedInB)), Kind::Source(Document::B));
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::ChangedInC)), Kind::Source(Document::C));
    }

    #[test]
    fn conflicts_are_red_and_alike_changes_and_hand_edits_are_neutral() {
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::Conflict)), Kind::Conflict);
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::WhitespaceConflict)), Kind::Conflict);
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::ChangedAlike)), Kind::Edited);
        assert_eq!(kind_of(&RegionStatus::Merge(MergeStatus::Unchanged)), Kind::Edited);
        assert_eq!(kind_of(&RegionStatus::Diff(HunkChange::Unchanged)), Kind::Edited);
    }

    #[test]
    fn blocks_are_placed_in_proportion_to_their_rows() {
        let (top, bottom) = span_of(&(10..20), &VIEWPORT, 200.0);
        assert_eq!((top, bottom), (20.0, 40.0));
    }

    #[test]
    fn short_blocks_stay_visible() {
        let (top, bottom) = span_of(&(50..51), &VIEWPORT, 100.0);
        assert_eq!((top, bottom), (50.0, 50.0 + MIN_BLOCK_HEIGHT));
    }

    #[test]
    fn pressing_the_map_centers_the_view_there() {
        assert_eq!(offset_at(100.0, 200.0, &VIEWPORT), 450.0);
    }

    #[test]
    fn the_view_stays_inside_the_document() {
        assert_eq!(offset_at(0.0, 200.0, &VIEWPORT), 0.0);
        assert_eq!(offset_at(200.0, 200.0, &VIEWPORT), 900.0);
        assert_eq!(offset_at(500.0, 200.0, &VIEWPORT), 900.0);
        assert_eq!(offset_at(-50.0, 200.0, &VIEWPORT), 0.0);
    }

    #[test]
    fn a_map_without_height_keeps_the_offset() {
        let viewport = Viewport { offset: 123.0, ..VIEWPORT };
        assert_eq!(offset_at(10.0, 0.0, &viewport), 123.0);
        assert_eq!(offset_at(f32::NAN, 100.0, &viewport), 123.0);
    }

    #[test]
    fn coalesce_spans_merges_overlapping_same_kind_and_keeps_distinct_kinds() {
        assert!(coalesce_spans(&[], &VIEWPORT, 100.0).is_empty());
        let block = |region, rows, kind| MapBlock { region, rows, kind };
        let items = vec![
            block(0, 10..11, Kind::Source(Document::B)),
            block(1, 11..12, Kind::Source(Document::B)),
            block(2, 12..13, Kind::Conflict),
            block(3, 50..51, Kind::Source(Document::B)),
            block(4, 98..105, Kind::Source(Document::B)),
        ];
        let spans = coalesce_spans(&items, &VIEWPORT, 100.0);
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0], (10.0, 13.0, Kind::Source(Document::B)));
        assert_eq!(spans[1], (12.0, 14.0, Kind::Conflict));
        assert_eq!(spans[2], (50.0, 52.0, Kind::Source(Document::B)));
        assert_eq!(spans[3], (98.0, 100.0, Kind::Source(Document::B)));
    }
}
