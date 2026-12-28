use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use egui::epaint::text::cursor::CCursor;
use egui::text::{LayoutJob, TextFormat};
use egui::{Align2, Color32, CursorIcon, FontId, Galley, Id, Key, LayerId, Modifiers, Order, Painter, PointerButton, Pos2, Rangef, Rect, ScrollArea, Sense, Shape, Stroke, StrokeKind, TextStyle, Ui, Vec2, pos2, vec2};

use kdiff4_protocol::{AlignmentMark, Document, LineCharRuns, LineSyntaxSpans, RegionMerge, SyntaxSpan};

use crate::alignment_gutter::{self, PaneMarks, Place};
use crate::animation;
use crate::autoscroll::{self, MiddleInput, MiddleScroll};
use crate::char_diff::{self, CharStyle};
use crate::config::WhitespaceConfig;
use crate::editing::{self, Cursor, Lines, Position};
use crate::find::Match;
use crate::folding::{self, Folds};
use crate::mirror;
use crate::rows::{Block, Mark, PaneRow, Rows};
use crate::sticky::{self, RowScope, StickyLine, StickyScopes};
use crate::theme::{DocumentColors, Palette};
use crate::ui_commands::UiCommand;

/// Extra height of a row above the font's line height, so carets and text don't touch the next row.
const ROW_PADDING: f32 = 2.0;
const CARET_WIDTH: f32 = 1.5;
/// Width of the selected line break at the end of a selected line, as a share of the row height.
const SELECTED_LINE_BREAK_WIDTH: f32 = 0.4;
/// Distance between the stripes of a void region.
const HATCH_SPACING: f32 = 8.0;
/// Space on each side of a line number and of D's line origin.
const MARGIN_PADDING: f32 = 4.0;
/// Space between a gutter block and the column's edges. The column is one row height wide, so with the block's top and bottom inset by this too, a one-row block is a square.
const GUTTER_INSET: f32 = 1.0;
const ACTIVE_GUTTER_STROKE: f32 = 2.0;
const FIND_MATCH_COLOR: Color32 = Color32::from_rgba_premultiplied(120, 90, 0, 120);
const FIND_CURRENT_COLOR: Color32 = Color32::from_rgba_premultiplied(200, 100, 0, 200);
/// Space between the margin and the text.
const TEXT_GAP: f32 = 4.0;
pub const CONFLICT_MARKER: &str = "<Merge Conflict>";
const CHAR_DIFF_BACKGROUND_ALPHA: u8 = 80;
const REGION_BORDER_WIDTH: f32 = 1.0;
/// Whitespace markers are drawn in the weak text color at this opacity, so they stay behind the text.
const WHITESPACE_OPACITY: f32 = 0.6;
/// The fold column is this share of a row height wide, and its buttons this share of a row height high.
const FOLD_COLUMN_SHARE: f32 = 0.9;
/// Longest frame an autoscroll moves by, so a stall doesn't make it jump.
const MAX_AUTOSCROLL_STEP: f32 = 0.1;
const MIDDLE_CURSOR_RADIUS: f32 = 13.0;
const FOLD_BUTTON_SHARE: f32 = 0.55;
pub const FOLD_ELLIPSIS: &str = "...";
/// Space between a folded header's text and its Fold Ellipsis, and around the dots inside the ellipsis' frame, in characters.
const FOLD_ELLIPSIS_GAP: f32 = 0.5;
const FOLD_ELLIPSIS_PADDING: f32 = 0.25;
/// Maximum number of shaped row galleys kept per pane cache before evicting the least recently used half.
const MAX_GALLEY_CACHE_ENTRIES: usize = 1024;


/// Bumps the font generation counter stored in egui context data so cached row galleys rebuild after monospace font family changes.
pub fn invalidate_font_cache(ctx: &egui::Context) {
    let id = font_generation_id();
    ctx.data_mut(|data| {
        let next = data.get_temp::<u64>(id).unwrap_or(0).wrapping_add(1);
        data.insert_temp(id, next);
    });
}


fn font_generation_id() -> Id {
    Id::unique("kdiff4_font_generation")
}


pub(crate) fn font_generation(ctx: &egui::Context) -> u64 {
    ctx.data(|data| data.get_temp::<u64>(font_generation_id()).unwrap_or(0))
}


struct MarginGlyphs {
    digits: [Arc<Galley>; 10],
    marks: [Arc<Galley>; 4],
    char_width: f32,
    uniform_digits: bool,
}


impl MarginGlyphs {
    fn mark(&self, mark: Mark) -> Arc<Galley> {
        let index = match mark {
            Mark::Source(Document::A) => 0,
            Mark::Source(Document::B) => 1,
            Mark::Source(Document::C) => 2,
            Mark::Source(Document::D) | Mark::Modified | Mark::Ai => 3,
        };
        self.marks[index].clone()
    }
}


#[derive(PartialEq, Eq)]
struct MarginGlyphsKey {
    font_gen: u64,
    pixels_per_point_bits: u32,
    font_size_bits: u32,
    font_family: egui::FontFamily,
    weak_text: Color32,
    text: Color32,
}


struct MarginGlyphsEntry {
    key: MarginGlyphsKey,
    glyphs: Arc<MarginGlyphs>,
}


fn margin_glyphs_id() -> Id {
    Id::unique("kdiff4_margin_glyphs")
}


fn cached_margin_glyphs(ui: &Ui, font_id: &FontId, palette: &Palette) -> Arc<MarginGlyphs> {
    let slot: Arc<Mutex<Option<MarginGlyphsEntry>>> = ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_insert_with(margin_glyphs_id(), || Arc::new(Mutex::new(None)))
            .clone()
    });
    let key = MarginGlyphsKey {
        font_gen: font_generation(ui.ctx()),
        pixels_per_point_bits: ui.ctx().pixels_per_point().to_bits(),
        font_size_bits: font_id.size.to_bits(),
        font_family: font_id.family.clone(),
        weak_text: palette.weak_text.clone(),
        text: palette.text.clone(),
    };
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = guard.as_ref()
        && entry.key == key
    {
        return entry.glyphs.clone();
    }
    let painter = ui.painter();
    let digits: [Arc<Galley>; 10] = std::array::from_fn(|digit| {
        painter.layout_no_wrap(digit.to_string(), font_id.clone(), palette.weak_text.clone())
    });
    let marks = [
        painter.layout_no_wrap("A".to_string(), font_id.clone(), palette.text.clone()),
        painter.layout_no_wrap("B".to_string(), font_id.clone(), palette.text.clone()),
        painter.layout_no_wrap("C".to_string(), font_id.clone(), palette.text.clone()),
        painter.layout_no_wrap("M".to_string(), font_id.clone(), palette.text.clone()),
    ];
    let char_width = digits[0].size().x;
    let uniform_digits = digits.iter().all(|galley| (galley.size().x - char_width).abs() < 0.01);
    let glyphs = Arc::new(MarginGlyphs { digits, marks, char_width, uniform_digits });
    *guard = Some(MarginGlyphsEntry { key, glyphs: glyphs.clone() });
    glyphs
}


/// Cached width of one monospace `'0'` digit cell for `font_id`.
pub(crate) fn char_width(ui: &Ui, font_id: &FontId, palette: &Palette) -> f32 {
    cached_margin_glyphs(ui, font_id, palette).char_width
}


struct CachedGalley {
    galley: Arc<Galley>,
    last_used: u64,
}


#[derive(Default)]
struct RowGalleyCache {
    tick: u64,
    entries: HashMap<u64, CachedGalley>,
    #[cfg(test)]
    misses: usize,
}


impl RowGalleyCache {
    fn get_or_insert(
        &mut self,
        ui: &Ui,
        font_gen: u64,
        pixels_per_point_bits: u32,
        text: &str,
        segments: &[(Range<usize>, CharStyle)],
        syntax: &[SyntaxSpan],
        font_id: &FontId,
        palette: &Palette,
    ) -> Arc<Galley> {
        let key = row_galley_key(font_gen, pixels_per_point_bits, text, segments, syntax, font_id, palette);
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick.clone();
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.galley.job.text == text
        {
            entry.last_used = tick;
            return entry.galley.clone();
        }
        #[cfg(test)]
        {
            self.misses += 1;
        }
        let galley = layout_styled(ui, text, segments, syntax, font_id, palette);
        self.entries.insert(key, CachedGalley { galley: galley.clone(), last_used: tick });
        if self.entries.len() > MAX_GALLEY_CACHE_ENTRIES {
            let mut ticks: Vec<u64> = self.entries.values().map(|entry| entry.last_used.clone()).collect();
            ticks.sort_unstable();
            let cutoff = ticks[ticks.len() / 2].clone();
            self.entries.retain(|_, entry| entry.last_used >= cutoff);
        }
        galley
    }
}


fn row_galley_key(
    font_gen: u64,
    pixels_per_point_bits: u32,
    text: &str,
    segments: &[(Range<usize>, CharStyle)],
    syntax: &[SyntaxSpan],
    font_id: &FontId,
    palette: &Palette,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    font_gen.hash(&mut hasher);
    pixels_per_point_bits.hash(&mut hasher);
    font_id.size.to_bits().hash(&mut hasher);
    font_id.family.hash(&mut hasher);
    palette.pane_text.hash(&mut hasher);
    palette.red().hash(&mut hasher);
    text.hash(&mut hasher);
    segments.len().hash(&mut hasher);
    for (columns, style) in segments {
        columns.start.hash(&mut hasher);
        columns.end.hash(&mut hasher);
        style.hash(&mut hasher);
    }
    syntax.len().hash(&mut hasher);
    if !syntax.is_empty() {
        palette.syntax.comment.hash(&mut hasher);
        palette.syntax.keyword.hash(&mut hasher);
        palette.syntax.ty.hash(&mut hasher);
        palette.syntax.function.hash(&mut hasher);
        palette.syntax.string.hash(&mut hasher);
        palette.syntax.number.hash(&mut hasher);
        palette.syntax.constant.hash(&mut hasher);
        palette.syntax.attribute.hash(&mut hasher);
        palette.syntax.property.hash(&mut hasher);
        for span in syntax {
            span.range.start.hash(&mut hasher);
            span.range.end.hash(&mut hasher);
            span.kind.hash(&mut hasher);
        }
    }
    hasher.finish()
}


fn pane_galley_cache(ui: &Ui, id_salt: &str) -> Arc<Mutex<RowGalleyCache>> {
    let cache_id = ui.make_persistent_id((id_salt, "galley_cache"));
    ui.data_mut(|data| {
        data.get_temp_mut_or_insert_with(cache_id, || Arc::new(Mutex::new(RowGalleyCache::default())))
            .clone()
    })
}


#[derive(Default)]
struct AlignmentGeometry {
    places: Vec<Place>,
    arrows: Vec<alignment_gutter::Arrow>,
    lanes: Vec<usize>,
    depths: Vec<usize>,
}


struct AlignmentGeometryEntry {
    rows_id: Option<u64>,
    rows_len: usize,
    line_count: usize,
    has_arrows: bool,
    marks: Vec<AlignmentMark>,
    geometry: Arc<AlignmentGeometry>,
}


fn cached_alignment_geometry(ui: &Ui, id_salt: &str, marks: &[AlignmentMark], rows: Rows<'_>, line_count: usize, has_arrows: bool) -> Arc<AlignmentGeometry> {
    if marks.is_empty() {
        return Arc::new(AlignmentGeometry::default());
    }
    let cache_id = ui.make_persistent_id((id_salt, "alignment_geometry"));
    let slot: Arc<Mutex<Option<AlignmentGeometryEntry>>> = ui.data_mut(|data| {
        data.get_temp_mut_or_insert_with(cache_id, || Arc::new(Mutex::new(None)))
            .clone()
    });
    let rows_id = rows.cache_id();
    let rows_len = rows.len();
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = guard.as_ref()
        && entry.rows_id == rows_id
        && entry.rows_len == rows_len
        && entry.line_count == line_count
        && entry.has_arrows == has_arrows
        && entry.marks.as_slice() == marks
    {
        return entry.geometry.clone();
    }
    let places: Vec<Place> = marks.iter().map(|mark| alignment_gutter::place(mark, rows, line_count)).collect();
    let arrows: Vec<alignment_gutter::Arrow> = if has_arrows {
        marks.iter().filter_map(|mark| alignment_gutter::arrow(mark, marks, &places)).collect()
    } else {
        Vec::new()
    };
    let lanes = alignment_gutter::assign_lanes(&arrows);
    let depths = alignment_gutter::depths(marks);
    let geometry = Arc::new(AlignmentGeometry { places, arrows, lanes, depths });
    *guard = Some(AlignmentGeometryEntry {
        rows_id,
        rows_len,
        line_count,
        has_arrows,
        marks: marks.to_vec(),
        geometry: geometry.clone(),
    });
    geometry
}

/// What a pane shows left of its text, after the line numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginKind {
    Nothing,
    /// A bordered block per changed region, in the pane's document color.
    Gutters,
    /// D's gutter: a block per run of lines from one origin, colored and labeled with it: A, B, C, or M for a hand edit.
    Marks,
}

/// How a view draws: colors, its margin, the region boxes and the current region.
#[derive(Debug, Clone, Copy)]
pub struct ViewStyle<'a> {
    pub palette: &'a Palette,
    pub line_numbers: bool,
    pub margin: MarginKind,
    pub current_region: Option<usize>,
    pub current_region_color: Color32,
    /// Rows one wheel notch scrolls.
    pub scroll_step_rows: usize,
    /// Lines per second a selection drag scrolls with the pointer just past the view's edge.
    pub drag_scroll_lines_per_second: f32,
    /// Lines per second middle-button scrolling goes at its reference distance.
    pub middle_scroll_lines_per_second: f32,
    pub region_corner_radius: u8,
    /// Opacity of the borders of the regions other than the current one, from 0 to 1.
    pub other_region_border_opacity: f32,
    pub whitespace: WhitespaceConfig,
    /// The color of the alignment marks and of the arrows of moved hunks. Only source panes have an alignment column; D and views without one have `None`.
    pub alignment_color: Option<Color32>,
    /// Pixels between the lines of the arrows of moved hunks.
    pub inset_arrow_gap: f32,
    /// What the merge lets this pane offer; `None` for a diff.
    pub merge: Option<MergeView<'a>>,
    /// Color code tokens using the selected language's syntax spans.
    pub syntax_highlighting: bool,
    /// Maximum sticky header lines pinned at the top of a scrolled view; 0 disables them.
    pub sticky_headers_max_lines: usize,
}

/// What a merge lets a pane offer: choosing documents for a region, from the context menu and from the Accept Button of its gutter blocks, and, in D, editing from the context menu.
#[derive(Debug, Clone, Copy)]
pub struct MergeView<'a> {
    /// The merge state of every region, which tells what is chosen.
    pub regions: &'a [RegionMerge],
    /// The documents that can be chosen, in order.
    pub choosable: &'a [Document],
    /// The document of this source pane, which its Accept Buttons choose; `None` in D.
    pub own: Option<Document>,
}

impl MergeView<'_> {
    fn chosen(&self, region: usize) -> &[Document] {
        self.regions.get(region).map_or(&[], mirror::chosen)
    }
}

/// The character-level diff of a source pane's lines; `sources` is how many source documents the rows have.
#[derive(Debug, Clone, Copy)]
pub struct CharRuns<'a> {
    pub document: Document,
    pub lines: &'a LineCharRuns,
    pub sources: usize,
}

/// The matches of the find bar in a pane, sorted by position, and the one the user is at.
#[derive(Debug, Clone, Copy)]
pub struct FindHits<'a> {
    pub matches: &'a [Match],
    pub current: Option<usize>,
}

/// A whitespace character the panes can mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whitespace {
    Space,
    Tab,
    LineFeed,
    CarriageReturn,
    /// Non-breaking and other Unicode spaces.
    Other,
}

impl Whitespace {
    pub fn of(character: char) -> Option<Whitespace> {
        match character {
            ' ' => Some(Whitespace::Space),
            '\t' => Some(Whitespace::Tab),
            '\n' => Some(Whitespace::LineFeed),
            '\r' => Some(Whitespace::CarriageReturn),
            other if other.is_whitespace() => Some(Whitespace::Other),
            _ => None,
        }
    }

    pub fn is_shown(&self, config: &WhitespaceConfig) -> bool {
        config.render
            && match self {
                Whitespace::Space => config.spaces,
                Whitespace::Tab => config.tabs,
                Whitespace::LineFeed => config.line_feeds,
                Whitespace::CarriageReturn => config.carriage_returns,
                Whitespace::Other => config.other,
            }
    }
}


/// Up to two line-ending whitespace markers (e.g. CR+LF) stored inline without heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terminators {
    items: [Whitespace; 2],
    len: u8,
}


impl Default for Terminators {
    fn default() -> Self {
        Terminators { items: [Whitespace::LineFeed; 2], len: 0 }
    }
}


impl Terminators {
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn as_slice(&self) -> &[Whitespace] {
        &self.items[..self.len()]
    }

    fn push(&mut self, whitespace: Whitespace) {
        if usize::from(self.len) < self.items.len() {
            self.items[usize::from(self.len)] = whitespace;
            self.len += 1;
        }
    }
}


impl std::ops::Deref for Terminators {
    type Target = [Whitespace];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}


impl<const N: usize> PartialEq<[Whitespace; N]> for Terminators {
    fn eq(&self, other: &[Whitespace; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// The caret and selection, in lines, and the void row the caret sits on, if it is in a void.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caret {
    pub cursor: Cursor,
    pub void_row: Option<usize>,
}

/// What the mouse did in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerAction {
    /// The primary button went down here; on a void, `void_row` is the row. `extend` is Shift held: extend the selection instead of starting a new one.
    Press { position: Position, void_row: Option<usize>, extend: bool },
    /// The button pressed in this view is still held, now over this position: drag-select up to it.
    Drag { position: Position, void_row: Option<usize> },
    /// A double-click here: select the word.
    SelectWord(Position),
    /// A triple-click on this line: select it.
    SelectLine(usize),
    /// A click on a gutter block of this region: make it current.
    SelectRegion(usize),
    /// A click on the Accept Button of a gutter block of this region: toggle the pane's document in it.
    ChooseRegion(usize),
    /// A drag of an edge or anchor of the alignment column ended: the mark with this number now takes the lines from the second to the third (an empty range for an anchor).
    SetMarkLines(u32, usize, usize),
    /// A click on the fold button of the range whose header is this line, or on its Fold Ellipsis: fold or unfold it.
    ToggleFold(usize),
    /// A click on a sticky header line: jump to `line` with `sticky_slot` outer headers kept above it.
    JumpToLine { line: usize, sticky_slot: usize },
}

/// The edge or anchor of the alignment column the user holds with the primary button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarkDrag {
    number: u32,
    grip: alignment_gutter::Grip,
}

/// What the user picked from the context menu of a source pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// Copy the selection of the caret to the clipboard.
    Copy,
    /// Copy the selection of the caret in D, then delete it.
    Cut,
    /// Insert the clipboard at the caret in D.
    Paste,
    Undo,
    Redo,
    /// Toggle the document in this region.
    Choose(usize, Document),
    /// Resolve this region using the local AI model.
    ResolveWithAi(usize),
    /// Mark the selection of the caret for alignment.
    MarkSelection,
    /// Mark an anchor before this line, one past the last for the end of the text.
    MarkAnchor(usize),
    RemoveMark(u32),
    /// Give the mark with the first number the second.
    RenumberMark(u32, u32),
    /// Show the alignment with the first number at the place with the second index among the other alignments.
    PlaceMark(u32, usize),
}

/// Where the context menu was opened: the positions an anchor can go to, whether that is on a void row, and the marks of the alignment column under the pointer, as indices into the pane marks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuTarget {
    before: usize,
    after: usize,
    on_void: bool,
    marks: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewResponse {
    pub pointer: Option<PointerAction>,
    pub menu: Option<MenuAction>,
    /// How many whole rows fit in the view: the step of PageUp and PageDown.
    pub page_rows: usize,
    pub viewport: Viewport,
    /// The wheel scrolling over the view this frame; the caller scrolls the view, so panes that scroll together move as one.
    pub wheel: Wheel,
    pub horizontal: HorizontalScroll,
    /// Screen rectangle of the text area right of the margin, for positioning cursor-anchored overlays.
    pub text_rect: Option<Rect>,
    /// Width of one monospace character cell in this view.
    pub char_width: f32,
    /// Clipped screen rectangle of this view, used to pre-consume vertical wheel input on the next frame.
    pub pane_rect: Rect,
    /// Layer containing this view, so foreground popups block wheel pre-consumption.
    pub pane_layer: LayerId,
}


impl Default for ViewResponse {
    fn default() -> Self {
        ViewResponse {
            pointer: None,
            menu: None,
            page_rows: 0,
            viewport: Viewport::default(),
            wheel: Wheel::default(),
            horizontal: HorizontalScroll::default(),
            text_rect: None,
            char_width: 0.0,
            pane_rect: Rect::NOTHING,
            pane_layer: LayerId::background(),
        }
    }
}

/// Where a view ended a frame sideways, and how far its longest line lets it go.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HorizontalScroll {
    pub offset: f32,
    pub max: f32,
    /// Pixels the wheel over the view asked to scroll right this frame, negative for left. The view scrolled by them itself as far as its lines go; the caller needs them when it stood at its end already.
    pub wheel: f32,
}

/// Pixels the wheel asked to scroll down in a frame, negative for up: `stepped` by mouse wheel notches, which may scroll smoothly, and `direct` by a trackpad, which follows the fingers at once.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Wheel {
    pub stepped: f32,
    pub direct: f32,
}

/// The rows a view shows after a frame: its vertical scroll offset and height, the height of a row and of all rows, in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Viewport {
    pub offset: f32,
    pub height: f32,
    pub row_height: f32,
    pub content_height: f32,
    /// Height in pixels currently covered by sticky headers at the top of the viewport.
    pub sticky_height: f32,
}

impl Viewport {
    /// Whether every row of `rows` is fully visible below any sticky header overlay. Rows that are empty count as visible when the place they would be is.
    pub fn shows(&self, rows: Range<usize>) -> bool {
        const TOLERANCE: f32 = 0.5;
        let top = rows.start as f32 * self.row_height;
        let bottom = rows.end.max(rows.start) as f32 * self.row_height;
        top + TOLERANCE >= self.offset + self.sticky_height && bottom <= self.offset + self.height + TOLERANCE
    }

    /// The largest vertical scroll offset.
    pub fn max_offset(&self) -> f32 {
        (self.content_height - self.height).max(0.0)
    }

    /// How many whole rows fit in the view, at least one.
    pub fn page_rows(&self) -> usize {
        if self.row_height > 0.0 {
            ((self.height / self.row_height).floor() as usize).max(1)
        } else {
            1
        }
    }
}

/// Widths of the left margin's parts. The margin stays in place when the text scrolls sideways.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Margin {
    /// The arrows of moved hunks, left of the line numbers.
    arrows: f32,
    numbers: f32,
    /// The fold buttons, right of the line numbers.
    fold: f32,
    /// The marks of manual alignments, between the fold buttons and the gutter.
    alignment: f32,
    column: f32,
}

impl Margin {
    fn total(&self) -> f32 {
        self.arrows + self.numbers + self.fold + self.alignment + self.column + TEXT_GAP
    }

    /// Where the fold column starts, from the left edge of the view.
    fn fold_left(&self) -> f32 {
        self.arrows + self.numbers
    }

    /// Where the alignment column starts, from the left edge of the view.
    fn alignment_left(&self) -> f32 {
        self.arrows + self.numbers + self.fold
    }

    /// Where the gutter starts, from the left edge of the view.
    fn gutter_left(&self) -> f32 {
        self.arrows + self.numbers + self.fold + self.alignment
    }
}

/// Draws `rows` of `lines` in a scroll area, laying out only the visible rows: text with its char diff from `char_runs`, or hatching for a void, behind a margin of line numbers and gutters, with a bordered box around each region that differs and the current region's background. `caret` is drawn if it is in this view; `reveal_caret` scrolls it into view. `offset` forces the vertical scroll offset and `offset_x` the horizontal one, so several views can scroll together; the view still scrolls sideways itself, and reports where it ended. Vertical wheel scrolling is not applied but reported, for the caller to scroll with. With `folds`, a fold column right of the line numbers has a button for each fold range, shown while the pointer is over the margin and always for a fold, and a folded header row ends in the Fold Ellipsis.
#[cfg(test)]
pub fn show(
    ui: &mut Ui,
    id_salt: &str,
    lines: Lines<'_>,
    rows: Rows<'_>,
    char_runs: Option<CharRuns<'_>>,
    caret: Option<Caret>,
    reveal_caret: bool,
    offset: Option<f32>,
    offset_x: Option<f32>,
    style: &ViewStyle<'_>,
    marks: PaneMarks<'_>,
    find: Option<FindHits<'_>>,
    folds: Option<&Folds>,
    syntax: Option<&LineSyntaxSpans>,
    scopes: Option<&StickyScopes>,
) -> ViewResponse {
    show_pane(ui, id_salt, lines, rows, char_runs, caret, reveal_caret, offset, offset_x, style, marks, find, folds, syntax, scopes, false)
}


/// Like [`show`], skipping vertical wheel extraction when the caller already applied this frame's vertical wheel events before rendering.
pub fn show_pane(
    ui: &mut Ui,
    id_salt: &str,
    lines: Lines<'_>,
    rows: Rows<'_>,
    char_runs: Option<CharRuns<'_>>,
    caret: Option<Caret>,
    reveal_caret: bool,
    offset: Option<f32>,
    offset_x: Option<f32>,
    style: &ViewStyle<'_>,
    marks: PaneMarks<'_>,
    find: Option<FindHits<'_>>,
    folds: Option<&Folds>,
    syntax: Option<&LineSyntaxSpans>,
    scopes: Option<&StickyScopes>,
    vertical_wheel_taken: bool,
) -> ViewResponse {
    let palette = style.palette;
    let font_id = TextStyle::Monospace.resolve(ui.style());
    let row_height = row_height(ui);
    let viewport_height = ui.available_height();
    let page_rows = ((viewport_height / row_height).floor() as usize).max(1);
    let caret = caret.map(|caret| Caret {
        cursor: editing::clamp_cursor(lines, caret.cursor),
        void_row: caret.void_row.filter(|row| rows.row(*row).is_some_and(|pane_row| pane_row.line.is_none())),
    });
    let margin_glyphs = cached_margin_glyphs(ui, &font_id, palette);
    let char_width = margin_glyphs.char_width;
    let alignment_geometry = cached_alignment_geometry(ui, id_salt, marks.marks, rows, lines.count(), style.alignment_color.is_some());
    let places = &alignment_geometry.places;
    let arrows = &alignment_geometry.arrows;
    let lanes = &alignment_geometry.lanes;
    let depths = &alignment_geometry.depths;
    let base_margin = margin_widths(style, lines.count(), char_width, row_height, lanes.iter().max().map_or(0, |lane| lane + 1));
    let bar_width = base_margin.alignment;
    let margin = Margin {
        alignment: alignment_gutter::column_width(bar_width, depths),
        fold: if folds.is_some() { (row_height * FOLD_COLUMN_SHARE).round() } else { 0.0 },
        ..base_margin
    };
    let galley_cache = pane_galley_cache(ui, id_salt);
    let font_gen = font_generation(ui.ctx());
    let pixels_per_point_bits = ui.ctx().pixels_per_point().to_bits();
    let ellipsis_width = (FOLD_ELLIPSIS.chars().count() as f32 + 2.0 * FOLD_ELLIPSIS_PADDING) * char_width;
    let margin_hovered = ui
        .input(|input| input.pointer.hover_pos())
        .is_some_and(|pointer| ui.max_rect().contains(pointer) && pointer.x < ui.max_rect().left() + margin.total());

    let mut area = ScrollArea::both().id_salt(id_salt).auto_shrink(false);
    let current = offset.unwrap_or_else(|| {
        egui::scroll_area::State::load(ui.ctx(), ui.make_persistent_id(id_salt))
            .map(|state| state.clamped_offset().y)
            .unwrap_or(0.0)
    });
    let row_scopes = cached_row_scopes(ui, id_salt, scopes, rows, lines.count(), style.sticky_headers_max_lines);
    let revealed = caret
        .filter(|_| reveal_caret)
        .and_then(|caret| {
            let row = caret_row(rows, caret);
            let sticky_height = sticky::overlay_height(&sticky::visible_headers(&row_scopes, current.clone(), viewport_height.clone(), row_height.clone(), style.sticky_headers_max_lines));
            let outer_depth = sticky::enclosing_depth(&row_scopes, row.clone(), sticky::effective_max_lines(viewport_height.clone(), row_height.clone(), style.sticky_headers_max_lines));
            reveal_offset_with_sticky(row, row_height, viewport_height, current, sticky_height, outer_depth)
        });
    if let Some(target) = revealed.or(offset) {
        area = area.vertical_scroll_offset(target);
    }
    let horizontal_id = ui.make_persistent_id((id_salt, "autoscroll_x"));
    let autoscrolled_x = ui.data_mut(|data| data.remove_temp::<f32>(horizontal_id));
    if let Some(x) = autoscrolled_x.or(offset_x) {
        area = area.horizontal_scroll_offset(x);
    }
    let pane_rect = ui.clip_rect().intersect(ui.available_rect_before_wrap());
    let pane_layer = ui.layer_id();
    let mut wheel = if vertical_wheel_taken {
        clear_vertical_scroll_delta_for_rect(ui.ctx(), pane_layer, pane_rect);
        Wheel::default()
    } else {
        take_vertical_wheel_for_rect(ui.ctx(), pane_layer, pane_rect, row_height, viewport_height, style.scroll_step_rows)
    };
    let wheel_x = match ui.ctx().rect_contains_pointer(pane_layer, pane_rect) {
        true => -ui.input(|input| input.smooth_scroll_delta.x),
        false => 0.0,
    };
    // One target for the whole visible pane, so empty space, the margin and the space right of a line take the mouse too. It goes in before the scroll area, so the scroll bars floating over the text are on top of it and can be grabbed.
    let response = ui.interact(ui.available_rect_before_wrap(), ui.make_persistent_id((id_salt, "pointer")), Sense::click_and_drag());
    let drag_id = ui.make_persistent_id((id_salt, "mark_drag"));
    let mark_drag = ui.data(|data| data.get_temp::<Option<MarkDrag>>(drag_id)).flatten();
    let hover_position = ui.input(|input| input.pointer.hover_pos());

    struct VisibleRow {
        row: usize,
        pane_row: PaneRow,
        rect: Rect,
        text_rect: Rect,
        segments: Vec<(Range<usize>, CharStyle)>,
        galley: Option<Arc<Galley>>,
        terminator: Terminators,
        text_width: f32,
        closing: Option<(usize, Range<usize>)>,
        caret_on_void: bool,
    }

    let output = ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.spacing_mut().scroll.fade.strength = 0.0;
        area.show_rows(ui, row_height, rows.len(), |ui, visible| {
            let viewport = ui.clip_rect();
            let text_clip = Rect::from_min_max(pos2(viewport.left() + margin.total(), viewport.top()), viewport.max);
            let mut boxes = Vec::new();
            let mut previous_region = None;
            let mut visible_rows = Vec::with_capacity(visible.len());
            let mut sticky_lines = Vec::new();
            let mut sticky_galleys = Vec::new();
            let mut sticky_text_left = viewport.left() + margin.total();
            {
                let mut galleys = galley_cache.lock().unwrap_or_else(PoisonError::into_inner);
                for row in visible {
                    let pane_row = rows.row(row).unwrap_or_default();
                    let segments = pane_row
                        .line
                        .zip(char_runs)
                        .map(|(line, runs)| char_diff::segments(runs.document.clone(), runs.lines.line(line), runs.sources.clone()))
                        .unwrap_or_default();
                    let line_syntax = pane_row
                        .line
                        .filter(|_| style.syntax_highlighting)
                        .and_then(|line| syntax.map(|spans| spans.line(line)))
                        .unwrap_or(&[]);
                    let galley = pane_row
                        .line
                        .map(|line| galleys.get_or_insert(ui, font_gen, pixels_per_point_bits, lines.line(line), &segments, line_syntax, &font_id, palette));
                    let terminator = pane_row.line.map(|line| shown_terminator(lines, line, &style.whitespace)).unwrap_or_default();
                    let text_width = galley.as_ref().map_or(0.0, |galley| galley.size().x) + terminator.len() as f32 * char_width;
                    let closing = pane_row.line.filter(|_| pane_row.folded).and_then(|line| shown_closing(folds, lines, line));
                    let closing_width = closing.as_ref().map_or(0.0, |(_, token)| (FOLD_ELLIPSIS_GAP + token.len() as f32) * char_width);
                    let ellipsis_space = if pane_row.folded { FOLD_ELLIPSIS_GAP * char_width + ellipsis_width + closing_width } else { 0.0 };
                    let width = (margin.total() + text_width + ellipsis_space + CARET_WIDTH * 2.0).max(ui.available_width());
                    let (rect, _) = ui.allocate_exact_size(vec2(width, row_height), Sense::hover());
                    let text_rect = Rect::from_min_max(pos2(rect.left() + margin.total(), rect.top()), pos2(rect.right().max(viewport.right()), rect.bottom()));
                    if let Some(region) = pane_row.region
                        && pane_row.region != previous_region
                        && let Some(region_rect) = rows
                            .region_rows(region)
                            .and_then(|range| region_box(range, row, rect.top(), row_height, viewport.x_range()))
                    {
                        if pane_row.region == style.current_region {
                            ui.painter().rect_filled(region_rect, style.region_corner_radius, style.current_region_color);
                        }
                        if pane_row.boxed {
                            boxes.push((region_rect, pane_row.region == style.current_region));
                        }
                    }
                    previous_region = pane_row.region;
                    let caret_on_void = caret.and_then(|caret| caret.void_row) == Some(row);
                    visible_rows.push(VisibleRow { row, pane_row, rect, text_rect, segments, galley, terminator, text_width, closing, caret_on_void });
                }
                if !row_scopes.is_empty() && style.sticky_headers_max_lines > 0 {
                    let actual_scroll_y = visible_rows
                        .first()
                        .map_or(current.clone(), |item| (item.row as f32 * row_height - (item.rect.top() - viewport.top())).max(0.0));
                    if let Some(first) = visible_rows.first() {
                        sticky_text_left = first.text_rect.left();
                    }
                    sticky_lines = sticky::visible_headers(&row_scopes, actual_scroll_y, viewport.height(), row_height, style.sticky_headers_max_lines);
                    sticky_galleys.reserve(sticky_lines.len());
                    for item in &sticky_lines {
                        let line_syntax = if style.syntax_highlighting {
                            syntax.map(|spans| spans.line(item.line)).unwrap_or(&[])
                        } else {
                            &[]
                        };
                        let galley = galleys.get_or_insert(ui, font_gen, pixels_per_point_bits, lines.line(item.line), &[], line_syntax, &font_id, palette);
                        sticky_galleys.push(galley);
                    }
                }
            }

            // Pass 1: margins, fold buttons, alignment gutter, and a single full-height divider on `viewport` clip rect.
            let margin_painter = ui.painter();
            if let (Some(first), Some(last)) = (visible_rows.first(), visible_rows.last())
                && margin.gutter_left() + margin.column > 0.0
            {
                let x = viewport.left() + margin.gutter_left() + margin.column + TEXT_GAP / 2.0;
                margin_painter.vline(x, Rangef::new(first.rect.top(), last.rect.bottom()), Stroke::new(1.0, palette.void_hatch));
            }
            for item in &visible_rows {
                paint_margin_row(margin_painter, rows, item.row, &item.pane_row, viewport.left(), item.rect, margin, style, &font_id, &margin_glyphs);
                if (item.pane_row.folded || margin_hovered)
                    && let (Some(folds), Some(line)) = (folds, item.pane_row.line)
                    && folds.range_at(line).is_some()
                {
                    paint_fold_button(margin_painter, viewport.left() + margin.fold_left(), margin.fold, item.rect, item.pane_row.folded, palette);
                }
                if let Some(color) = style.alignment_color {
                    alignment_gutter::paint_arrows(margin_painter, arrows, lanes, item.row, rows.len(), item.rect, viewport.left(), margin.arrows, style.inset_arrow_gap, color);
                    alignment_gutter::paint_row(
                        margin_painter,
                        marks.marks,
                        places,
                        depths,
                        item.row,
                        rows.len(),
                        item.rect,
                        viewport.left() + margin.alignment_left(),
                        bar_width,
                        color,
                        palette,
                        &font_id,
                    );
                }
            }

            // Pass 2: all row contents on `text_clip` so `clip_rect` stays constant across every row.
            let text_painter = ui.painter().with_clip_rect(text_clip);
            let mut pending_void: Option<(Rect, Option<Document>)> = None;
            let mut pending_void_carets: Vec<(f32, Rect)> = Vec::new();
            let flush_void = |pending: &mut Option<(Rect, Option<Document>)>, carets: &mut Vec<(f32, Rect)>| {
                if let Some((void_rect, source)) = pending.take() {
                    paint_void(&text_painter, void_rect, palette, source);
                }
                for (x, caret_rect) in carets.drain(..) {
                    paint_caret(&text_painter, x, caret_rect, palette);
                }
            };
            for item in visible_rows {
                let (Some(line), Some(galley)) = (item.pane_row.line, item.galley) else {
                    if item.pane_row.conflict_marker {
                        flush_void(&mut pending_void, &mut pending_void_carets);
                        text_painter.text(
                            pos2(item.text_rect.left(), item.text_rect.center().y),
                            Align2::LEFT_CENTER,
                            CONFLICT_MARKER,
                            font_id.clone(),
                            palette.red(),
                        );
                        if item.caret_on_void {
                            paint_caret(&text_painter, item.text_rect.left() + CARET_WIDTH / 2.0, item.rect, palette);
                        }
                    } else {
                        let source = item.pane_row.void_source.or(char_runs.map(|runs| runs.document.clone()));
                        match &mut pending_void {
                            Some((pending_rect, pending_source))
                                if *pending_source == source
                                    && (pending_rect.bottom() - item.text_rect.top()).abs() <= 0.5
                                    && (pending_rect.left() - item.text_rect.left()).abs() <= 0.5 =>
                            {
                                pending_rect.max.x = pending_rect.max.x.max(item.text_rect.max.x);
                                pending_rect.max.y = item.text_rect.max.y;
                            }
                            _ => {
                                flush_void(&mut pending_void, &mut pending_void_carets);
                                pending_void = Some((item.text_rect, source));
                            }
                        }
                        if item.caret_on_void {
                            pending_void_carets.push((item.text_rect.left() + CARET_WIDTH / 2.0, item.rect));
                        }
                    }
                    continue;
                };
                flush_void(&mut pending_void, &mut pending_void_carets);
                let text_origin = item.text_rect.min + vec2(0.0, (row_height - galley.size().y) / 2.0);
                paint_char_backgrounds(&text_painter, &item.segments, &galley, text_origin.x, item.rect, palette);
                if let Some(find) = find {
                    paint_find(&text_painter, find, line, &galley, text_origin.x, item.rect);
                }
                if let Some(caret) = caret {
                    paint_selection(&text_painter, lines, line, item.text_rect, &galley, caret.cursor, row_height, palette);
                }
                let closing_left = text_origin.x + item.text_width + (2.0 * FOLD_ELLIPSIS_GAP) * char_width + ellipsis_width;
                let caret_x = caret.filter(|caret| caret.void_row.is_none()).and_then(|caret| {
                    let head = caret.cursor.head;
                    match &item.closing {
                        _ if head.line == line => Some(text_origin.x + galley.pos_from_cursor(CCursor::new(head.column)).min.x),
                        Some((last, token)) if head.line == *last && token.start <= head.column && head.column <= token.end => Some(closing_left + (head.column - token.start) as f32 * char_width),
                        _ => None,
                    }
                });
                paint_whitespace(&text_painter, lines.line(line), &item.terminator, &galley, text_origin.x, item.rect, char_width, style);
                if item.pane_row.folded {
                    let left = text_origin.x + item.text_width + FOLD_ELLIPSIS_GAP * char_width;
                    paint_fold_ellipsis(&text_painter, left, ellipsis_width, item.rect, &font_id, palette);
                }
                if let Some((last, token)) = &item.closing {
                    let text: String = lines.line(*last).chars().skip(token.start.clone()).take(token.len()).collect();
                    text_painter.text(pos2(closing_left, item.rect.center().y), Align2::LEFT_CENTER, text, font_id.clone(), palette.pane_text);
                }
                text_painter.galley(text_origin, galley, palette.pane_text);
                if let Some(x) = caret_x {
                    paint_caret(&text_painter, x, item.rect, palette);
                }
            }
            flush_void(&mut pending_void, &mut pending_void_carets);

            // Pass 3: region box borders on `viewport` clip rect.
            for (region_rect, current) in boxes {
                let color = if current {
                    palette.region_border
                } else {
                    palette.region_border.gamma_multiply(style.other_region_border_opacity)
                };
                ui.painter()
                    .rect_stroke(region_rect, style.region_corner_radius, Stroke::new(REGION_BORDER_WIDTH, color), StrokeKind::Inside);
            }
            if !sticky_lines.is_empty() {
                let hovered_slot = hover_position
                    .filter(|_| response.hovered() && mark_drag.is_none())
                    .and_then(|pointer| sticky::hit_test(&sticky_lines, viewport, pointer))
                    .map(|(slot, _)| slot);
                paint_sticky_headers(ui, &sticky_lines, &sticky_galleys, hovered_slot, viewport, text_clip, sticky_text_left, margin, row_height, &font_id, &margin_glyphs, palette);
            }
        })
    });
    let output = output.inner;

    let held = response.is_pointer_button_down_on() && ui.input(|input| input.pointer.primary_down());
    let scroll = output.state.clamped_offset();
    let middle_id = ui.make_persistent_id((id_salt, "middle_scroll"));
    let previous_middle = ui.data(|data| data.get_temp::<Option<MiddleScroll>>(middle_id)).flatten();
    let middle_input = ui.input_mut(|input| MiddleInput {
        pointer: input.pointer.latest_pos(),
        middle_pressed_here: response.hovered() && input.pointer.button_pressed(PointerButton::Middle),
        middle_pressed: input.pointer.button_pressed(PointerButton::Middle),
        middle_released: input.pointer.button_released(PointerButton::Middle),
        other_pressed: input.pointer.button_pressed(PointerButton::Primary) || input.pointer.button_pressed(PointerButton::Secondary),
        escape: previous_middle.is_some() && input.consume_key(Modifiers::NONE, Key::Escape),
    });
    let middle = MiddleScroll::next(previous_middle, middle_input);
    ui.data_mut(|data| data.insert_temp(middle_id, middle));
    // The press that ends middle-button scrolling only ends it.
    let press_ended_middle = previous_middle.is_some() && middle_input.other_pressed;
    let post_sticky = sticky::visible_headers(&row_scopes, scroll.y, output.inner_rect.height(), row_height, style.sticky_headers_max_lines);
    let sticky_height = sticky::overlay_height(&post_sticky);
    let sticky_hit = |pointer: Pos2| sticky::hit_test(&post_sticky, output.inner_rect, pointer);
    let gutter_at = |pointer: Pos2| {
        if sticky_hit(pointer).is_some() {
            return None;
        }
        gutter_region(
            rows,
            margin,
            style.margin,
            pointer.x - output.inner_rect.min.x,
            pointer.y - output.inner_rect.min.y + scroll.y,
            row_height,
        )
    };
    let ellipsis_left = |line: usize| layout(ui, lines, line, &font_id, palette).size().x + shown_terminator(lines, line, &style.whitespace).len() as f32 * char_width + FOLD_ELLIPSIS_GAP * char_width;
    let fold_at = |pointer: Pos2| -> Option<usize> {
        if sticky_hit(pointer).is_some() {
            return None;
        }
        let folds = folds?;
        let x = pointer.x - output.inner_rect.min.x;
        let row = row_at(pointer.y - output.inner_rect.min.y + scroll.y, row_height, rows.len())?;
        let pane_row = rows.row(row)?;
        let line = pane_row.line?;
        folds.range_at(line)?;
        if x >= margin.fold_left() && x < margin.alignment_left() {
            return Some(line);
        }
        if !pane_row.folded {
            return None;
        }
        let text_x = x - margin.total() + scroll.x;
        let left = ellipsis_left(line);
        (text_x >= left && text_x < left + ellipsis_width).then_some(line)
    };
    let alignment_hits = |pointer: Pos2| -> Vec<usize> {
        if sticky_hit(pointer).is_some() {
            return Vec::new();
        }
        let x = pointer.x - output.inner_rect.min.x;
        if style.alignment_color.is_none() || x < margin.alignment_left() || x >= margin.gutter_left() {
            return Vec::new();
        }
        alignment_gutter::hits(places, depths, row_height, bar_width, x - margin.alignment_left(), pointer.y - output.inner_rect.min.y + scroll.y)
    };
    let grab_at = |pointer: Pos2| -> Option<(usize, alignment_gutter::Grip)> {
        if sticky_hit(pointer).is_some() {
            return None;
        }
        let x = pointer.x - output.inner_rect.min.x;
        if style.alignment_color.is_none() || x < margin.alignment_left() || x >= margin.gutter_left() {
            return None;
        }
        alignment_gutter::grab(places, depths, row_height, bar_width, x - margin.alignment_left(), pointer.y - output.inner_rect.min.y + scroll.y)
    };
    let hovered_marks = hover_position.filter(|_| response.hovered()).map(alignment_hits).unwrap_or_default();
    if !hovered_marks.is_empty() {
        let text = hovered_marks
            .iter()
            .filter_map(|index| marks.marks.get(*index))
            .map(alignment_gutter::describe)
            .collect::<Vec<_>>()
            .join("\n");
        response.clone().on_hover_text(text);
    }
    let mut menu = None;
    let target_id = ui.make_persistent_id((id_salt, "menu_target"));
    if style.alignment_color.is_some() {
        if response.secondary_clicked()
            && let Some(pointer) = ui.input(|input| input.pointer.interact_pos())
        {
            if sticky_hit(pointer).is_some() {
                ui.data_mut(|data| data.insert_temp(target_id, None::<MenuTarget>));
            } else {
                let row = row_at(pointer.y - output.inner_rect.min.y + scroll.y, row_height, rows.len());
                let count = lines.count();
                let (before, after, on_void) = match row.and_then(|row| rows.row(row).map(|pane_row| (row, pane_row))) {
                    Some((_, PaneRow { line: Some(line), folded, .. })) => {
                        let fold_end = folds.filter(|_| folded).and_then(|folds| folds.folded().iter().find(|fold| fold.start == line).map(|fold| fold.end.clone()));
                        (line, fold_end.unwrap_or(line + 1).min(count), false)
                    }
                    Some((row, _)) => {
                        let at = rows.line_at_or_after(row).unwrap_or(count);
                        (at, at, true)
                    }
                    None => (count, count, false),
                };
                ui.data_mut(|data| {
                    data.insert_temp(
                        target_id,
                        MenuTarget {
                            before,
                            after,
                            on_void,
                            marks: alignment_hits(pointer),
                        },
                    )
                });
            }
        }
    }
    let region_id = ui.make_persistent_id((id_salt, "menu_region"));
    if style.merge.is_some()
        && response.secondary_clicked()
        && let Some(pointer) = ui.input(|input| input.pointer.interact_pos())
    {
        let region = if sticky_hit(pointer).is_some() {
            None
        } else {
            row_at(pointer.y - output.inner_rect.min.y + scroll.y, row_height, rows.len())
                .and_then(|row| rows.row(row))
                .filter(|pane_row| pane_row.block.is_some())
                .and_then(|pane_row| pane_row.region)
        };
        ui.data_mut(|data| data.insert_temp(region_id, region));
    }
    let can_copy = caret.is_some_and(|caret| caret.cursor.has_selection());
    let can_mark_selection = caret.is_some_and(|caret| caret.void_row.is_none());
    let editable = style.merge.is_some_and(|merge| merge.own.is_none());
    response.context_menu(|ui| {
        if editable && ui.add_enabled(can_copy, egui::Button::new("Cut")).clicked() {
            menu = Some(MenuAction::Cut);
        }
        if ui.add_enabled(can_copy, egui::Button::new("Copy")).clicked() {
            menu = Some(MenuAction::Copy);
        }
        if editable {
            menu = show_edit_menu(ui, caret.is_some()).or(menu);
        }
        if let Some(merge) = style.merge {
            ui.separator();
            let region = ui.data(|data| data.get_temp::<Option<usize>>(region_id)).flatten();
            menu = show_choose_menu(ui, merge, region).or(menu);
        }
        let target = ui.data(|data| data.get_temp::<MenuTarget>(target_id)).filter(|_| style.alignment_color.is_some());
        if let Some(target) = target {
            ui.separator();
            menu = show_menu(ui, &target, marks, can_mark_selection).or(menu);
        }
    });
    if response.hovered() && ui.input(|input| input.pointer.primary_pressed()) {
        let grabbed = hover_position.and_then(grab_at).and_then(|(index, grip)| marks.marks.get(index).map(|mark| MarkDrag { number: mark.number, grip }));
        if let Some(grabbed) = grabbed {
            ui.data_mut(|data| data.insert_temp(drag_id, Some(grabbed)));
        }
    }
    let mark_drag = ui.data(|data| data.get_temp::<Option<MarkDrag>>(drag_id)).flatten();
    let mut resized = None;
    if let Some(active) = mark_drag {
        let index = marks.marks.iter().position(|mark| mark.number == active.number);
        let released = ui.input(|input| input.pointer.primary_released());
        let canceled = ui.input(|input| input.key_pressed(Key::Escape));
        let target = index.zip(ui.input(|input| input.pointer.latest_pos())).and_then(|(index, pointer)| {
            let content_y = pointer.y - output.inner_rect.min.y + scroll.y;
            alignment_gutter::dragged_lines(&marks.marks[index], active.grip, rows, lines.count(), row_height, content_y).map(|dragged| (index, dragged))
        });
        let ended = released || canceled || target.is_none();
        match (index, target) {
            (Some(index), Some((_, dragged))) if released && dragged != marks.marks[index].lines => resized = Some((active.number, dragged.start, dragged.end)),
            (Some(_), Some((index, dragged))) if !released && !canceled => {
                let place = alignment_gutter::place(&AlignmentMark { lines: dragged, ..marks.marks[index].clone() }, rows, lines.count());
                let top = output.inner_rect.min.y - scroll.y;
                let left = output.inner_rect.min.x + margin.alignment_left();
                let color = style.alignment_color.unwrap_or(palette.text);
                alignment_gutter::paint_drag(&ui.painter_at(output.inner_rect), &place, depths[index], top, row_height, left, bar_width, color);
                ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
                animation::request_frame(ui.ctx());
            }
            _ => {}
        }
        if ended {
            ui.data_mut(|data| data.insert_temp(drag_id, None::<MarkDrag>));
        }
    }
    let accept = style.merge.and_then(|merge| merge.own.filter(|own| style.margin == MarginKind::Gutters && merge.choosable.contains(own)).map(|own| (merge, own)));
    let unoccluded_top = (output.inner_rect.top() + sticky_height).min(output.inner_rect.bottom());
    let unoccluded_rect = Rect::from_min_max(pos2(output.inner_rect.left(), unoccluded_top), output.inner_rect.max);
    let first_visible = if row_height > 0.0 { ((scroll.y + sticky_height) / row_height).floor() as usize } else { 0 };
    let accept_at = |pointer: Pos2| {
        if sticky_hit(pointer).is_some() {
            return None;
        }
        accept?;
        accept_region(rows, margin, style.margin, pointer.x - output.inner_rect.min.x, pointer.y - output.inner_rect.min.y + scroll.y, row_height, first_visible)
    };
    if let Some((merge, own)) = accept {
        let hovered = hover_position.filter(|_| response.hovered() && mark_drag.is_none()).and_then(gutter_at);
        let left = output.inner_rect.min.x + margin.gutter_left();
        if unoccluded_rect.is_positive() {
            paint_accept_buttons(&ui.painter_at(unoccluded_rect), rows, merge, own, hovered, first_visible, pos2(left, output.inner_rect.min.y - scroll.y), vec2(margin.column, row_height), (output.inner_rect.height() - sticky_height).max(0.0), palette.text);
        }
        if let Some(region) = hover_position.filter(|_| response.hovered() && mark_drag.is_none()).and_then(accept_at) {
            let text = if merge.chosen(region).contains(&own) {
                format!("Remove {} from this region of D", own.letter())
            } else {
                format!("Choose {} for this region", own.letter())
            };
            response.clone().on_hover_text(text);
        }
    }
    if mark_drag.is_none() && response.hovered() && hover_position.and_then(sticky_hit).is_some() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    } else if mark_drag.is_none() && response.hovered() && hover_position.and_then(grab_at).is_some() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
    } else if mark_drag.is_none() && response.hovered() && (hover_position.and_then(gutter_at).is_some() || hover_position.and_then(fold_at).is_some()) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    } else if mark_drag.is_none() && (response.hovered() || held) {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }
    let hit = |pointer: Pos2| {
        let text_x = (pointer.x - output.inner_rect.min.x - margin.total()).max(0.0) + scroll.x;
        let content_y = pointer.y - output.inner_rect.min.y + scroll.y;
        let closing = row_at(content_y, row_height, rows.len())
            .and_then(|row| rows.row(row))
            .filter(|pane_row| pane_row.folded)
            .and_then(|pane_row| pane_row.line)
            .and_then(|line| shown_closing(folds, lines, line).map(|(last, token)| (ellipsis_left(line) + ellipsis_width + FOLD_ELLIPSIS_GAP * char_width, last, token)));
        if let Some((left, last, token)) = closing
            && text_x >= left - char_width / 2.0
        {
            let column = token.start + ((text_x - left) / char_width).round().max(0.0) as usize;
            return (Position { line: last, column: column.min(token.end) }, None);
        }
        position_at(ui, lines, rows, &font_id, palette, row_height, text_x, content_y)
    };
    let pressed = response.hovered() && !press_ended_middle && ui.input(|input| input.pointer.primary_pressed());
    let pointer_position = ui.input(|input| input.pointer.interact_pos());
    // A press on a gutter or sticky header handles that click; the rest of that click and drag must not select text.
    let gutter_press_id = ui.make_persistent_id((id_salt, "gutter_press"));
    let sticky_pressed = pointer_position.filter(|_| pressed && mark_drag.is_none()).and_then(sticky_hit);
    let gutter_region_pressed = pointer_position.filter(|_| pressed).and_then(gutter_at);
    let accept_pressed = pointer_position.filter(|_| pressed && mark_drag.is_none()).and_then(accept_at);
    let fold_pressed = pointer_position.filter(|_| pressed && mark_drag.is_none()).and_then(fold_at);
    if pressed {
        ui.data_mut(|data| data.insert_temp(gutter_press_id, sticky_pressed.is_some() || gutter_region_pressed.is_some() || fold_pressed.is_some()));
    }
    if press_ended_middle {
        ui.data_mut(|data| data.insert_temp(gutter_press_id, true));
    }
    let in_gutter_press = ui.data(|data| data.get_temp::<bool>(gutter_press_id)).unwrap_or(false);
    let text_rect = Rect::from_min_max(pos2(output.inner_rect.left() + margin.total(), output.inner_rect.top()), output.inner_rect.max);
    let drag_text_rect = Rect::from_min_max(pos2(text_rect.left(), unoccluded_top), text_rect.max);
    let autoscroll = match (middle, middle_input.pointer) {
        (Some(middle), Some(pointer)) => {
            let velocity = middle.velocity(pointer, row_height, style.middle_scroll_lines_per_second);
            paint_middle_scroll(ui, middle.origin, pointer, velocity, palette);
            ui.ctx().set_cursor_icon(CursorIcon::None);
            animation::request_frame(ui.ctx());
            velocity
        }
        _ => match pointer_position {
            Some(pointer) if held && mark_drag.is_none() && !in_gutter_press => autoscroll::drag_velocity_2d(pointer, drag_text_rect, row_height, style.drag_scroll_lines_per_second),
            _ => Vec2::ZERO,
        },
    };
    if autoscroll != Vec2::ZERO {
        let dt = animation::frame_time(ui.ctx()).min(MAX_AUTOSCROLL_STEP);
        wheel.direct += autoscroll.y * dt;
        if autoscroll.x != 0.0 {
            let max_x = (output.content_size.x - output.inner_rect.width()).max(0.0);
            ui.data_mut(|data| data.insert_temp(horizontal_id, autoscroll::advance(scroll.x.clone(), autoscroll.x.clone(), dt, max_x)));
        }
        animation::request_frame(ui.ctx());
    }
    let pointer = match pointer_position {
        _ if mark_drag.is_some() => resized.map(|(number, start, end)| PointerAction::SetMarkLines(number, start, end)),
        _ if sticky_pressed.is_some() => sticky_pressed.map(|(sticky_slot, item)| PointerAction::JumpToLine { line: item.line, sticky_slot }),
        _ if accept_pressed.is_some() => accept_pressed.map(PointerAction::ChooseRegion),
        _ if gutter_region_pressed.is_some() => gutter_region_pressed.map(PointerAction::SelectRegion),
        _ if fold_pressed.is_some() => fold_pressed.map(PointerAction::ToggleFold),
        _ if in_gutter_press => None,
        Some(pointer) if response.triple_clicked() => Some(PointerAction::SelectLine(hit(pointer).0.line)),
        Some(pointer) if response.double_clicked() => Some(PointerAction::SelectWord(hit(pointer).0)),
        Some(pointer) if pressed => {
            let (position, void_row) = hit(pointer);
            Some(PointerAction::Press {
                position,
                void_row,
                extend: ui.input(|input| input.modifiers.shift),
            })
        }
        Some(pointer) if held => {
            let content_y = fully_visible_content_y(pointer.y - output.inner_rect.min.y + scroll.y, scroll.y + sticky_height, (output.inner_rect.height() - sticky_height).max(0.0), row_height);
            let x = pointer.x.min(output.inner_rect.right() - 1.0);
            let (position, void_row) = hit(pos2(x, output.inner_rect.min.y + content_y - scroll.y));
            Some(PointerAction::Drag { position, void_row })
        }
        _ => None,
    };
    let viewport = Viewport {
        offset: scroll.y,
        height: output.inner_rect.height(),
        row_height,
        content_height: output.content_size.y,
        sticky_height,
    };
    ViewResponse {
        pointer,
        menu,
        page_rows,
        viewport,
        wheel,
        horizontal: HorizontalScroll { offset: scroll.x, max: (output.content_size.x - output.inner_rect.width()).max(0.0), wheel: wheel_x },
        text_rect: Some(text_rect),
        char_width,
        pane_rect,
        pane_layer,
    }
}

/// The editing part of D's context menu, below Cut and Copy: Paste, which needs the caret in D, then Undo and Redo.
fn show_edit_menu(ui: &mut Ui, has_caret: bool) -> Option<MenuAction> {
    let mut action = None;
    if ui
        .add_enabled(has_caret, egui::Button::new("Paste"))
        .on_disabled_hover_text("Put the caret in D first")
        .clicked()
    {
        action = Some(MenuAction::Paste);
    }
    ui.separator();
    if ui.button("Undo").clicked() {
        action = Some(MenuAction::Undo);
    }
    if ui.button("Redo").clicked() {
        action = Some(MenuAction::Redo);
    }
    action
}

/// The merge part of the context menu: one item per document that can be chosen, checked when it is chosen in `region`, the region that differs under the pointer.
fn show_choose_menu(ui: &mut Ui, merge: MergeView<'_>, region: Option<usize>) -> Option<MenuAction> {
    let chosen = region.map_or(&[][..], |region| merge.chosen(region));
    let mut action = None;
    for document in merge.choosable {
        let mut checked = chosen.contains(document);
        let clicked = ui
            .add_enabled(region.is_some(), egui::Checkbox::new(&mut checked, UiCommand::ChooseHere(document.clone()).info().label))
            .on_disabled_hover_text("Open the menu on a region that differs")
            .clicked();
        if clicked && let Some(region) = region {
            action = Some(MenuAction::Choose(region, document.clone()));
            ui.close();
        }
    }
    let ai_info = UiCommand::ResolveWithAi.info();
    let ai_button = egui::Button::new(ai_info.label.as_str()).shortcut_text(crate::ui_commands::shortcut_text(ui.ctx(), &ai_info.shortcuts));
    if ui
        .add_enabled(region.is_some(), ai_button)
        .on_disabled_hover_text("Open the menu on a region that differs")
        .clicked()
        && let Some(region) = region
    {
        action = Some(MenuAction::ResolveWithAi(region));
        ui.close();
    }
    action
}

/// The alignment part of the context menu of a source pane: for each mark under the pointer its number and removal, then marking the selection and anchors.
fn show_menu(ui: &mut Ui, target: &MenuTarget, marks: PaneMarks<'_>, can_mark_selection: bool) -> Option<MenuAction> {
    let mut action = None;
    for mark in target.marks.iter().filter_map(|index| marks.marks.get(*index)) {
        let title = if mark.is_anchor() {
            format!("Anchor {}", mark.number)
        } else {
            format!("Alignment {}", mark.number)
        };
        ui.menu_button(title, |ui| {
            ui.menu_button("Change Number", |ui| {
                for (to, swaps) in alignment_gutter::renumber_choices(marks.marks, marks.highest, mark.number) {
                    let label = if swaps { format!("{to} (swap)") } else { to.to_string() };
                    if ui.button(label).clicked() {
                        action = Some(MenuAction::RenumberMark(mark.number, to));
                    }
                }
            });
            if ui.button("Remove").clicked() {
                action = Some(MenuAction::RemoveMark(mark.number));
            }
            if let Some(choice) = marks.insets.iter().find(|choice| choice.number == mark.number).filter(|choice| choice.options.len() > 1) {
                ui.menu_button("Show Elsewhere", |ui| {
                    for option in choice.options.iter().enumerate().filter(|(index, _)| *index != choice.current).map(|(_, option)| option) {
                        if ui.button(alignment_gutter::option_label(option)).clicked() {
                            action = Some(MenuAction::PlaceMark(mark.number, option.slot));
                        }
                    }
                });
            }
        });
    }
    if !target.marks.is_empty() {
        ui.separator();
    }
    if ui
        .add_enabled(can_mark_selection, egui::Button::new("Mark Selected Lines for Alignment"))
        .on_disabled_hover_text("Select lines in this pane first")
        .clicked()
    {
        action = Some(MenuAction::MarkSelection);
    }
    let before_label = if target.on_void {
        "Mark Alignment Anchor Here"
    } else {
        "Mark Alignment Anchor Before This Line"
    };
    if ui.button(before_label).clicked() {
        action = Some(MenuAction::MarkAnchor(target.before));
    }
    if !target.on_void && ui.button("Mark Alignment Anchor After This Line").clicked() {
        action = Some(MenuAction::MarkAnchor(target.after));
    }
    action
}

/// The height of a row of text in the panes: the monospace font's line height plus padding.
pub fn row_height(ui: &Ui) -> f32 {
    let font_id = TextStyle::Monospace.resolve(ui.style());
    ui.fonts_mut(|fonts| fonts.row_height(&font_id)) + ROW_PADDING
}

/// The vertical wheel scrolling over `rect` on `layer_id` this frame, taken from egui so its scroll area doesn't apply it too. A line of a mouse wheel scrolls `step_rows` rows; trackpads scroll by their pixels. With Ctrl (zoom) or Shift (sideways) held, egui keeps the wheel.
pub fn take_vertical_wheel_for_rect(ctx: &egui::Context, layer_id: LayerId, rect: Rect, row_height: f32, page_height: f32, step_rows: usize) -> Wheel {
    if !ctx.rect_contains_pointer(layer_id, rect) {
        return Wheel::default();
    }
    ctx.input_mut(|input| {
        let mut wheel = Wheel::default();
        for event in &input.events {
            if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = event
                && !modifiers.command
                && !modifiers.shift
            {
                let pixels = wheel_pixels(unit.clone(), -delta.y, row_height, page_height, step_rows);
                match unit {
                    egui::MouseWheelUnit::Point => wheel.direct += pixels,
                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => wheel.stepped += pixels,
                }
            }
        }
        if !input.modifiers.command && !input.modifiers.shift {
            input.smooth_scroll_delta.y = 0.0;
        }
        wheel
    })
}


/// Zeroes egui's smoothed vertical scroll delta when the pointer is over `rect` on `layer_id` without Ctrl/Shift, so leftover wheel smoothing never double-scrolls the `ScrollArea`.
pub fn clear_vertical_scroll_delta_for_rect(ctx: &egui::Context, layer_id: LayerId, rect: Rect) {
    if !ctx.rect_contains_pointer(layer_id, rect) {
        return;
    }
    ctx.input_mut(|input| {
        if !input.modifiers.command && !input.modifiers.shift {
            input.smooth_scroll_delta.y = 0.0;
        }
    });
}

/// Pixels to scroll down for `lines` wheel units down.
pub fn wheel_pixels(unit: egui::MouseWheelUnit, lines: f32, row_height: f32, page_height: f32, step_rows: usize) -> f32 {
    match unit {
        egui::MouseWheelUnit::Point => lines,
        egui::MouseWheelUnit::Line => lines * step_rows.max(1) as f32 * row_height,
        egui::MouseWheelUnit::Page => lines * page_height,
    }
}

/// `arrow_lanes` is how many lanes the arrows of moved hunks need.
fn margin_widths(style: &ViewStyle<'_>, line_count: usize, char_width: f32, row_height: f32, arrow_lanes: usize) -> Margin {
    let numbers = if style.line_numbers {
        digits(line_count) as f32 * char_width + MARGIN_PADDING * 2.0
    } else {
        0.0
    };
    let column = match style.margin {
        MarginKind::Nothing => 0.0,
        MarginKind::Gutters => row_height,
        MarginKind::Marks => row_height.max(char_width + MARGIN_PADDING * 2.0),
    };
    let alignment = style.alignment_color.map_or(0.0, |_| row_height.max(char_width * 2.0 + MARGIN_PADDING));
    let arrows = alignment_gutter::arrows_width(arrow_lanes, style.inset_arrow_gap);
    Margin {
        arrows,
        numbers,
        fold: 0.0,
        alignment,
        column,
    }
}


/// A small square in the fold column, `left` to `left + width`, centered on the row: a minus to fold, or a plus on a folded header to unfold.
fn paint_fold_button(painter: &Painter, left: f32, width: f32, rect: Rect, folded: bool, palette: &Palette) {
    let size = rect.height() * FOLD_BUTTON_SHARE;
    let square = Rect::from_center_size(pos2(left + width / 2.0, rect.center().y), vec2(size, size));
    let color = if folded { palette.fold_ellipsis } else { palette.weak_text };
    let stroke = Stroke::new(1.0, color);
    painter.rect_stroke(square, 1.0, stroke, StrokeKind::Inside);
    let arm = size * 0.3;
    painter.hline(square.center().x - arm..=square.center().x + arm, square.center().y, stroke);
    if folded {
        painter.vline(square.center().x, square.center().y - arm..=square.center().y + arm, stroke);
    }
}


/// The last line of the fold whose header is `line`, and the columns of the closing token it shows after its Fold Ellipsis.
fn shown_closing(folds: Option<&Folds>, lines: Lines<'_>, line: usize) -> Option<(usize, Range<usize>)> {
    let last = folds?.folded().iter().find(|fold| fold.start == line)?.end.checked_sub(1)?;
    folding::closing_token(lines.line(last)).map(|token| (last, token))
}


/// The Fold Ellipsis of a folded header row: the dots in a light frame, `width` wide from `left`.
fn paint_fold_ellipsis(painter: &Painter, left: f32, width: f32, rect: Rect, font_id: &FontId, palette: &Palette) {
    let frame = Rect::from_min_max(pos2(left, rect.top() + 2.0), pos2(left + width, rect.bottom() - 2.0));
    painter.rect_filled(frame, 2.0, palette.fold_ellipsis.gamma_multiply(0.15));
    painter.rect_stroke(frame, 2.0, Stroke::new(1.0, palette.fold_ellipsis.gamma_multiply(0.6)), StrokeKind::Inside);
    painter.text(frame.center(), Align2::CENTER_CENTER, FOLD_ELLIPSIS, font_id.clone(), palette.fold_ellipsis);
}

/// The region of the gutter block under a point, given in pixels from the view's left edge and from the top of its content.
fn gutter_region(rows: Rows<'_>, margin: Margin, kind: MarginKind, x: f32, content_y: f32, row_height: f32) -> Option<usize> {
    let left = margin.gutter_left();
    if kind == MarginKind::Nothing || x < left || x >= left + margin.column || content_y < 0.0 {
        return None;
    }
    let row = row_at(content_y, row_height, rows.len())?;
    let pane_row = rows.row(row)?;
    pane_row.block?;
    pane_row.region
}

/// The region whose Accept Button is under a point, given like for `gutter_region`. The button is on the first row of a gutter block, or on the first row the view shows of a block that starts above it.
fn accept_region(rows: Rows<'_>, margin: Margin, kind: MarginKind, x: f32, content_y: f32, row_height: f32, first_visible: usize) -> Option<usize> {
    let region = gutter_region(rows, margin, kind, x, content_y, row_height)?;
    let row = row_at(content_y, row_height, rows.len())?;
    (row == first_visible || rows.block_edges(row).0).then_some(region)
}

/// The Accept Buttons of the gutter blocks the view shows, each a cell of `cell` size in the column that starts at `origin`, the top left of row 0: a check mark where `own` is chosen for the block's region, and an arrow toward D on the block of the `hovered` region.
fn paint_accept_buttons(painter: &Painter, rows: Rows<'_>, merge: MergeView<'_>, own: Document, hovered: Option<usize>, first_visible: usize, origin: Pos2, cell: Vec2, height: f32, color: Color32) {
    if cell.y <= 0.0 {
        return;
    }
    let shown = (height / cell.y).ceil() as usize + 1;
    let stroke = Stroke::new(1.5, color);
    let unit = cell.min_elem() / 5.0;
    for row in first_visible..(first_visible + shown).min(rows.len()) {
        if row != first_visible && !rows.block_edges(row).0 {
            continue;
        }
        let region = rows.row(row).filter(|pane_row| pane_row.block.is_some()).and_then(|pane_row| pane_row.region);
        let center = Rect::from_min_size(origin + vec2(0.0, row as f32 * cell.y), cell).center();
        match region {
            Some(region) if merge.chosen(region).contains(&own) => {
                painter.add(Shape::line(vec![center + vec2(-unit, 0.0), center + vec2(-unit * 0.25, unit * 0.8), center + vec2(unit, -unit * 0.8)], stroke));
            }
            Some(region) if hovered == Some(region) => {
                painter.line_segment([center + vec2(0.0, -unit), center + vec2(0.0, unit)], stroke);
                painter.add(Shape::line(vec![center + vec2(-unit * 0.8, unit * 0.2), center + vec2(0.0, unit), center + vec2(unit * 0.8, unit * 0.2)], stroke));
            }
            _ => {}
        }
    }
}

/// Decimal digits of the largest line number, at least one.
pub fn digits(line_count: usize) -> usize {
    line_count.max(1).to_string().len()
}

/// Paints a right-aligned line number at `(right_x, center_y)` using cached single-digit galleys when digit advances are uniform.
fn paint_line_number(painter: &Painter, right_x: f32, center_y: f32, number: usize, glyphs: &MarginGlyphs, font_id: &FontId, color: Color32) {
    if !glyphs.uniform_digits {
        painter.text(pos2(right_x, center_y), Align2::RIGHT_CENTER, number.to_string(), font_id.clone(), color);
        return;
    }
    let mut digits = [0u8; 20];
    let mut count = 0usize;
    let mut value = number;
    loop {
        digits[count] = (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let mut x = right_x;
    for &digit in &digits[..count] {
        let galley = &glyphs.digits[usize::from(digit)];
        x -= galley.size().x;
        painter.galley(pos2(x, center_y - galley.size().y / 2.0), galley.clone(), color.clone());
    }
}


/// The line number, then the gutter block, labeled with its origin in D, drawn at the left edge of the view whatever the sideways scroll. The vertical divider is painted once per pane by the caller so shapes stay batched.
fn paint_margin_row(painter: &Painter, rows: Rows<'_>, row: usize, pane_row: &PaneRow, left: f32, rect: Rect, margin: Margin, style: &ViewStyle<'_>, font_id: &FontId, glyphs: &MarginGlyphs) {
    let palette = style.palette;
    if margin.numbers > 0.0
        && let Some(line) = pane_row.line
    {
        paint_line_number(
            painter,
            left + margin.fold_left() - MARGIN_PADDING,
            rect.center().y,
            line + 1,
            glyphs,
            font_id,
            palette.weak_text.clone(),
        );
    }
    let column_left = left + margin.gutter_left();
    if style.margin != MarginKind::Nothing
        && let Some(block) = pane_row.block
    {
        let (first, last) = rows.block_edges(row);
        let active = pane_row.region.is_some() && pane_row.region == style.current_region;
        let (fill, border) = gutter_colors(palette, block, pane_row.origin);
        paint_gutter_block(painter, column_left, margin.column, rect, first, last, fill, border, active);
        if style.margin == MarginKind::Marks
            && let Some(origin) = pane_row.origin
        {
            if origin == Mark::Ai {
                let cell = Rect::from_min_max(pos2(column_left + GUTTER_INSET, rect.top() + GUTTER_INSET), pos2(column_left + margin.column - GUTTER_INSET, rect.bottom() - GUTTER_INSET));
                paint_ai_stars(painter, cell, palette.ai.gutter_border);
            } else {
                let galley = glyphs.mark(origin);
                let pos = pos2(column_left + (margin.column - galley.size().x) / 2.0, rect.center().y - galley.size().y / 2.0);
                painter.galley(pos, galley, palette.text.clone());
            }
        }
    }
}

/// The fill and border colors of `block`: a block marked by the char-diff rules, in a source pane, takes the colors of its style; otherwise the border is its origin's, and the fill the row's `line_origin` in D, or the block's origin.
fn gutter_colors<'a>(palette: &'a Palette, block: Block, line_origin: Option<Mark>) -> (&'a DocumentColors, &'a DocumentColors) {
    match block.style {
        Some(style) => (palette.style_colors(style), palette.style_colors(style)),
        None => (origin_colors(palette, line_origin.or(block.origin)), origin_colors(palette, block.origin)),
    }
}

/// The colors of a source document; AI-resolved lines take `ai`; hand-edited lines of D, and blocks or lines with no known origin, take D's.
fn origin_colors(palette: &Palette, origin: Option<Mark>) -> &DocumentColors {
    match origin {
        Some(Mark::Source(document)) => palette.colors(document),
        Some(Mark::Ai) => &palette.ai,
        Some(Mark::Modified) | None => &palette.output,
    }
}


/// Draws three 4-pointed diamond stars inside `rect` using triangle fans so concave star tips render sharply at every DPI.
pub(crate) fn paint_ai_stars(painter: &Painter, rect: Rect, color: Color32) {
    let center = rect.center();
    let size = rect.width().min(rect.height()) * 0.85;
    if size <= 1.0 {
        return;
    }
    let stars = [
        (vec2(-0.16 * size, 0.08 * size), 0.34 * size),
        (vec2(0.24 * size, -0.24 * size), 0.19 * size),
        (vec2(0.28 * size, 0.20 * size), 0.13 * size),
    ];
    let mut mesh = egui::Mesh::default();
    for (offset, outer) in stars {
        let sc = center + offset;
        let inner = outer * 0.28;
        let center_idx = mesh.vertices.len() as u32;
        mesh.colored_vertex(sc, color);
        for i in 0..8u32 {
            let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
            let radius = if i % 2 == 0 { outer } else { inner };
            let point = sc + vec2(angle.cos() * radius, angle.sin() * radius);
            mesh.colored_vertex(point, color);
        }
        for i in 0..8u32 {
            mesh.add_triangle(center_idx, center_idx + 1 + i, center_idx + 1 + ((i + 1) % 8));
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// One row's slice of a gutter block: the sides on every row, the top on its first row and the bottom on its last, so the block reads as one bordered whole. The row is filled with `fill`'s colors, the border drawn with `border`'s. Blocks of the current region are filled stronger, with a thicker border.
pub(crate) fn paint_gutter_block(
    painter: &Painter,
    column_left: f32,
    column_width: f32,
    rect: Rect,
    first: bool,
    last: bool,
    fill: &DocumentColors,
    border: &DocumentColors,
    active: bool,
) {
    let left = column_left + GUTTER_INSET;
    let right = column_left + column_width - GUTTER_INSET;
    let top = if first { rect.top() + GUTTER_INSET } else { rect.top() };
    let bottom = if last { rect.bottom() - GUTTER_INSET } else { rect.bottom() };
    let block = Rect::from_min_max(pos2(left, top), pos2(right, bottom));
    painter.rect_filled(block, 0.0, if active { fill.gutter_active } else { fill.header });
    let stroke = Stroke::new(if active { ACTIVE_GUTTER_STROKE } else { 1.0 }, border.gutter_border);
    painter.vline(left, block.y_range(), stroke);
    painter.vline(right, block.y_range(), stroke);
    if first {
        painter.hline(block.x_range(), top, stroke);
    }
    if last {
        painter.hline(block.x_range(), bottom, stroke);
    }
}

#[cfg(test)]
pub fn mark_letter(mark: Mark) -> &'static str {
    match mark {
        Mark::Source(document) => document.letter(),
        Mark::Modified => "M",
        Mark::Ai => "✦",
    }
}

pub fn paint_caret(painter: &Painter, x: f32, rect: Rect, palette: &Palette) {
    painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(CARET_WIDTH, palette.caret));
}

/// The box of a region spanning `rows`, as wide as `x_range`, given that its row `row` starts at `row_top`. `None` when the region has no rows.
fn region_box(rows: Range<usize>, row: usize, row_top: f32, row_height: f32, x_range: Rangef) -> Option<Rect> {
    if !rows.contains(&row) {
        return None;
    }
    let top = row_top - (row - rows.start) as f32 * row_height;
    let bottom = row_top + (rows.end - row) as f32 * row_height;
    Some(Rect::from_x_y_ranges(x_range, Rangef::new(top, bottom)))
}

/// Diagonal stripes anchored to the screen, analytically clipped to `rect.intersect(painter.clip_rect())` so no extra clip rect splits the draw batch.
pub fn paint_void(painter: &Painter, rect: Rect, palette: &Palette, document: Option<Document>) {
    let clipped = rect.intersect(painter.clip_rect());
    if !clipped.is_positive() {
        return;
    }
    let stroke = Stroke::new(1.0, palette.void_hatch_of(document));
    let first = ((clipped.left() + clipped.top()) / HATCH_SPACING).floor() as i64;
    let last = ((clipped.right() + clipped.bottom()) / HATCH_SPACING).ceil() as i64;
    for stripe in first..=last {
        let sum = stripe as f32 * HATCH_SPACING;
        let x0 = clipped.left().max(sum - clipped.bottom());
        let x1 = clipped.right().min(sum - clipped.top());
        if x0 < x1 {
            painter.line_segment([pos2(x0, sum - x0), pos2(x1, sum - x1)], stroke);
        }
    }
}

fn layout(ui: &Ui, lines: Lines<'_>, row: usize, font_id: &FontId, palette: &Palette) -> std::sync::Arc<Galley> {
    ui.painter().layout_no_wrap(lines.line(row).to_string(), font_id.clone(), palette.pane_text)
}

/// The characters ending `line` that the whitespace settings mark: none, a line feed, a carriage return, or both.
pub fn shown_terminator(lines: Lines<'_>, line: usize, config: &WhitespaceConfig) -> Terminators {
    let mut terminators = Terminators::default();
    if !config.render {
        return terminators;
    }
    for character in lines.terminator(line).chars() {
        if let Some(whitespace) = Whitespace::of(character)
            && whitespace.is_shown(config)
        {
            terminators.push(whitespace);
        }
    }
    terminators
}

/// Marks the shown whitespace inside `text`, laid out as `galley` from `left`, and then `terminator` in cells of `char_width` after the text, skipping glyphs outside `painter.clip_rect()`.
pub fn paint_whitespace(painter: &Painter, text: &str, terminator: &[Whitespace], galley: &Galley, left: f32, rect: Rect, char_width: f32, style: &ViewStyle<'_>) {
    if !style.whitespace.render {
        return;
    }
    let color = style.palette.weak_text.gamma_multiply(WHITESPACE_OPACITY);
    let clip_x = painter.clip_rect().x_range();
    if galley.rows.len() == 1 {
        let row = &galley.rows[0];
        let row_left = left + row.pos.x;
        let glyphs = &row.glyphs;
        let start = glyphs.partition_point(|glyph| row_left + glyph.pos.x + glyph.advance_width < clip_x.min);
        for glyph in &glyphs[start..] {
            let cell_left = row_left + glyph.pos.x;
            if cell_left > clip_x.max {
                break;
            }
            if let Some(whitespace) = Whitespace::of(glyph.chr).filter(|whitespace| whitespace.is_shown(&style.whitespace)) {
                let cell = Rect::from_min_max(pos2(cell_left, rect.top()), pos2(cell_left + glyph.advance_width, rect.bottom()));
                paint_whitespace_mark(painter, whitespace, cell, color);
            }
        }
    } else {
        let x_of = |column: usize| left + galley.pos_from_cursor(CCursor::new(column)).min.x;
        for (column, character) in text.chars().enumerate() {
            let whitespace = match Whitespace::of(character) {
                Some(whitespace) if whitespace.is_shown(&style.whitespace) => whitespace,
                _ => continue,
            };
            let cell_left = x_of(column);
            if cell_left > clip_x.max {
                break;
            }
            let cell_right = x_of(column + 1);
            if cell_right < clip_x.min {
                continue;
            }
            let cell = Rect::from_min_max(pos2(cell_left, rect.top()), pos2(cell_right, rect.bottom()));
            paint_whitespace_mark(painter, whitespace, cell, color);
        }
    }
    let end = left + galley.size().x;
    for (index, whitespace) in terminator.iter().enumerate() {
        let cell_left = end + index as f32 * char_width;
        if cell_left + char_width < clip_x.min || cell_left > clip_x.max {
            continue;
        }
        let cell = Rect::from_min_max(pos2(cell_left, rect.top()), pos2(cell_left + char_width, rect.bottom()));
        paint_whitespace_mark(painter, whitespace.clone(), cell, color);
    }
}

/// Drawn as shapes, not glyphs, so every font shows them: a dot for a space, arrows for tabs and line ends, a ring for other spaces.
fn paint_whitespace_mark(painter: &Painter, whitespace: Whitespace, cell: Rect, color: Color32) {
    let stroke = Stroke::new(1.0, color);
    let center = cell.center();
    let size = cell.width().min(cell.height());
    match whitespace {
        Whitespace::Space => {
            painter.circle_filled(center, (size * 0.1).max(1.0), color);
        }
        Whitespace::Other => {
            painter.circle_stroke(center, (size * 0.2).max(1.5), stroke);
        }
        Whitespace::Tab => {
            let inset = (cell.width() * 0.15).min(size * 0.3);
            painter.arrow(pos2(cell.left() + inset, center.y), vec2((cell.width() - inset * 2.0).max(1.0), 0.0), stroke);
        }
        Whitespace::LineFeed => painter.arrow(pos2(center.x, center.y - size * 0.35), vec2(0.0, size * 0.7), stroke),
        Whitespace::CarriageReturn => painter.arrow(pos2(center.x + size * 0.35, center.y), vec2(-size * 0.7, 0.0), stroke),
    }
}

/// Lays out `text` with its syntax `spans` and char-diff `segments` (in columns). Red char-diff text takes precedence over syntax colors; over a document's char-diff background, syntax colors are blended toward `pane_text` to keep strong contrast.
pub fn layout_styled(ui: &Ui, text: &str, segments: &[(Range<usize>, CharStyle)], syntax: &[SyntaxSpan], font_id: &FontId, palette: &Palette) -> std::sync::Arc<Galley> {
    let mut job = LayoutJob::default();
    for (bytes, color) in styled_byte_ranges(text, segments, syntax, palette) {
        job.append(&text[bytes], 0.0, TextFormat::simple(font_id.clone(), color));
    }
    ui.painter().layout_job(job)
}

/// `text` cut into byte ranges with their foreground color: syntax colors on plain text, contrast-boosted syntax colors over document char-diff fills, and `palette.red()` on red char-diff segments.
fn styled_byte_ranges(text: &str, segments: &[(Range<usize>, CharStyle)], syntax: &[SyntaxSpan], palette: &Palette) -> Vec<(Range<usize>, Color32)> {
    if syntax.is_empty() {
        return colored_byte_ranges(text, segments, palette.pane_text, palette.red());
    }
    if text.is_empty() {
        return vec![(0..0, palette.pane_text)];
    }
    let offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).chain(std::iter::once(text.len())).collect();
    let byte = |column: usize| offsets.get(column).cloned().unwrap_or(text.len());
    let char_spans: Vec<(Range<usize>, CharStyle)> = segments
        .iter()
        .filter_map(|(columns, style)| {
            let start = byte(columns.start.clone());
            let end = byte(columns.end.clone()).max(start);
            (end > start).then_some((start..end, style.clone()))
        })
        .collect();
    let syntax_spans: Vec<&SyntaxSpan> = syntax
        .iter()
        .filter(|span| span.range.start < span.range.end && span.range.end <= text.len() && text.is_char_boundary(span.range.start) && text.is_char_boundary(span.range.end))
        .collect();
    let mut points: Vec<usize> = Vec::with_capacity(2 + char_spans.len() * 2 + syntax_spans.len() * 2);
    points.push(0);
    points.push(text.len());
    for (range, _) in &char_spans {
        points.push(range.start.clone());
        points.push(range.end.clone());
    }
    for span in &syntax_spans {
        points.push(span.range.start.clone());
        points.push(span.range.end.clone());
    }
    points.sort_unstable();
    points.dedup();
    let mut ranges: Vec<(Range<usize>, Color32)> = Vec::new();
    for pair in points.windows(2) {
        let (start, end) = (pair[0].clone(), pair[1].clone());
        if start >= end {
            continue;
        }
        let char_style = char_spans
            .iter()
            .find(|(range, _)| range.start <= start && range.end >= end)
            .map(|(_, style)| style.clone());
        let syntax_kind = syntax_spans
            .iter()
            .find(|span| span.range.start <= start && span.range.end >= end)
            .map(|span| span.kind);
        let color = match (char_style, syntax_kind) {
            (Some(CharStyle::Red), _) => palette.red(),
            (Some(CharStyle::Document(_)), Some(kind)) => palette.syntax_on_diff_color(kind),
            (Some(CharStyle::Document(_)), None) => palette.pane_text,
            (None, Some(kind)) => palette.syntax_color(kind),
            (None, None) => palette.pane_text,
        };
        match ranges.last_mut() {
            Some((last_range, last_color)) if last_range.end == start && *last_color == color => last_range.end = end,
            _ => ranges.push((start..end, color)),
        }
    }
    ranges
}

/// `text` cut into byte ranges at the edges of `segments`, each with its color: `red` for a red segment, otherwise `plain`, as between segments. Columns past the text's end are ignored.
fn colored_byte_ranges(text: &str, segments: &[(Range<usize>, CharStyle)], plain: Color32, red: Color32) -> Vec<(Range<usize>, Color32)> {
    let offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).chain(std::iter::once(text.len())).collect();
    let byte = |column: usize| offsets.get(column).cloned().unwrap_or(text.len());
    let mut ranges = Vec::new();
    let mut at = 0;
    for (columns, char_style) in segments {
        let start = byte(columns.start.clone()).max(at);
        let end = byte(columns.end.clone()).max(start);
        if start > at {
            ranges.push((at..start, plain.clone()));
        }
        if end > start {
            ranges.push((start..end, if *char_style == CharStyle::Red { red.clone() } else { plain.clone() }));
        }
        at = end;
    }
    if at < text.len() || ranges.is_empty() {
        ranges.push((at..text.len(), plain));
    }
    ranges
}

/// The background of a char-diff segment: red at partial alpha, or the stronger fill of the document the characters differ from.
fn char_background(style: &CharStyle, palette: &Palette) -> Color32 {
    match style {
        CharStyle::Red => palette.red().gamma_multiply_u8(CHAR_DIFF_BACKGROUND_ALPHA),
        CharStyle::Document(_) => palette.style_colors(style.clone()).gutter_active.clone(),
    }
}

/// Fills the background of each char-diff segment, over the full height of the row `rect`; the text starts at `text_left`.
pub fn paint_char_backgrounds(painter: &Painter, segments: &[(Range<usize>, CharStyle)], galley: &Galley, text_left: f32, rect: Rect, palette: &Palette) {
    let clip_x = painter.clip_rect().x_range();
    for (columns, char_style) in segments {
        if columns.is_empty() {
            continue;
        }
        let left = text_left + galley.pos_from_cursor(CCursor::new(columns.start.clone())).min.x;
        let right = text_left + galley.pos_from_cursor(CCursor::new(columns.end.clone())).min.x;
        if right <= left || right < clip_x.min || left > clip_x.max {
            continue;
        }
        let left = left.max(clip_x.min);
        let right = right.min(clip_x.max);
        if right <= left {
            continue;
        }
        painter.rect_filled(
            Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom())),
            0.0,
            char_background(char_style, palette),
        );
    }
}

/// Fills the matches of the find bar in `line`, the current one stronger.
fn paint_find(painter: &Painter, find: FindHits<'_>, line: usize, galley: &Galley, text_left: f32, rect: Rect) {
    let first = find.matches.partition_point(|found| found.line < line);
    for (index, found) in find.matches.iter().enumerate().skip(first).take_while(|(_, found)| found.line == line) {
        let left = text_left + galley.pos_from_cursor(CCursor::new(found.start)).min.x;
        let right = text_left + galley.pos_from_cursor(CCursor::new(found.end)).min.x;
        let color = if find.current == Some(index) { FIND_CURRENT_COLOR } else { FIND_MATCH_COLOR };
        painter.rect_filled(Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom())), 0.0, color);
    }
}


/// The row the caret is drawn on.
pub fn caret_row(rows: Rows<'_>, caret: Caret) -> usize {
    caret.void_row.unwrap_or_else(|| rows.row_of_line(caret.cursor.head.line))
}

/// The text position at `x`, `y` pixels from the top left of the text, and the row if it is a void. Below the last row it is the end of the text; right of a line's text, the end of that line; on a void, the start of the next line.
fn position_at(ui: &Ui, lines: Lines<'_>, rows: Rows<'_>, font_id: &FontId, palette: &Palette, row_height: f32, x: f32, y: f32) -> (Position, Option<usize>) {
    let last_line = lines.count().saturating_sub(1);
    let end = Position {
        line: last_line,
        column: lines.line_chars(last_line),
    };
    let Some(row) = row_at(y, row_height, rows.len()) else {
        return (end, None);
    };
    match rows.row(row).and_then(|pane_row| pane_row.line) {
        Some(line) => {
            let galley = layout(ui, lines, line, font_id, palette);
            let column = galley.cursor_from_pos(vec2(x, galley.size().y / 2.0)).index.0;
            (Position { line, column }, None)
        }
        None => rows.caret_at_row(row, 0, end),
    }
}

/// Highlights the selected part of `line`, drawn in `rect`. A selection that continues past the line also covers a little space for the line break.
pub fn paint_selection(painter: &Painter, lines: Lines<'_>, line: usize, rect: Rect, galley: &Galley, cursor: Cursor, row_height: f32, palette: &Palette) {
    if !cursor.has_selection() {
        return;
    }
    let (start, end) = cursor.range();
    if line < start.line || line > end.line {
        return;
    }
    let from = if line == start.line { start.column } else { 0 };
    let to = if line == end.line { end.column } else { lines.line_chars(line) };
    let left = rect.left() + galley.pos_from_cursor(CCursor::new(from)).min.x;
    let mut right = rect.left() + galley.pos_from_cursor(CCursor::new(to)).min.x;
    if line < end.line {
        right += row_height * SELECTED_LINE_BREAK_WIDTH;
    }
    painter.rect_filled(Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom())), 0.0, palette.selection);
}

/// The row at `content_y` pixels from the top of the text, or `None` below the last row.
pub fn row_at(content_y: f32, row_height: f32, line_count: usize) -> Option<usize> {
    if row_height <= 0.0 || content_y < 0.0 {
        return (line_count > 0).then_some(0);
    }
    let row = (content_y / row_height).floor() as usize;
    (row < line_count).then_some(row)
}

/// `content_y`, a point in a view's content, moved into the rows a viewport scrolled to `scroll` and `height` high shows in full, so a selection dragged past an edge stops at the last row in view and doesn't scroll by itself. A viewport too small for a whole row keeps the point inside it.
pub fn fully_visible_content_y(content_y: f32, scroll: f32, height: f32, row_height: f32) -> f32 {
    if !content_y.is_finite() || !(height > 0.0) {
        return content_y;
    }
    let (top, bottom) = match row_height > 0.0 {
        true => ((scroll / row_height).ceil() * row_height, ((scroll + height) / row_height).floor() * row_height - 1.0),
        false => (scroll.clone(), scroll + height - 1.0),
    };
    if bottom < top {
        return content_y.clamp(scroll.clone(), scroll + (height - 1.0).max(0.0));
    }
    content_y.clamp(top, bottom)
}


/// Middle-button scrolling's cursor, drawn over everything since egui has none like it: a circle with an arrow each way, the arrows the view is scrolling toward stronger, and a dot where the button went down.
fn paint_middle_scroll(ui: &Ui, origin: Pos2, pointer: Pos2, velocity: Vec2, palette: &Palette) {
    let painter = ui.ctx().layer_painter(LayerId::new(Order::Tooltip, egui::Id::unique("middle_scroll_cursor")));
    let ink = palette.pane_text;
    let faint = ink.gamma_multiply(0.35);
    painter.circle_filled(origin, 2.5, faint);
    painter.circle(pointer, MIDDLE_CURSOR_RADIUS, palette.pane_bg.gamma_multiply(0.85), Stroke::new(1.5, ink));
    let arrows = [(vec2(0.0, -1.0), velocity.y < 0.0), (vec2(0.0, 1.0), velocity.y > 0.0), (vec2(-1.0, 0.0), velocity.x < 0.0), (vec2(1.0, 0.0), velocity.x > 0.0)];
    let idle = velocity == Vec2::ZERO;
    for (direction, active) in arrows {
        let tip = pointer + direction * (MIDDLE_CURSOR_RADIUS - 3.0);
        let base = pointer + direction * (MIDDLE_CURSOR_RADIUS - 8.0);
        let side = direction.rot90() * 4.0;
        let color = if active || idle { ink } else { faint };
        painter.add(Shape::convex_polygon(vec![tip, base + side, base - side], color, Stroke::NONE));
    }
    painter.circle_filled(pointer, 1.5, ink);
}


struct RowScopesCacheEntry {
    rows_id: Option<u64>,
    rows_len: usize,
    line_count: usize,
    scopes_id: u64,
    row_scopes: Arc<Vec<RowScope>>,
}


fn cached_row_scopes(ui: &Ui, id_salt: &str, scopes: Option<&StickyScopes>, rows: Rows<'_>, line_count: usize, max_lines: usize) -> Arc<Vec<RowScope>> {
    let Some(scopes) = scopes.filter(|scopes| !scopes.is_empty() && max_lines > 0) else {
        return Arc::new(Vec::new());
    };
    let Some(rows_id) = rows.cache_id() else {
        return Arc::new(sticky::build_row_scopes(scopes.ranges(), rows, line_count));
    };
    let cache_id = ui.make_persistent_id((id_salt, "row_scopes"));
    let slot: Arc<Mutex<Option<RowScopesCacheEntry>>> = ui.data_mut(|data| {
        data.get_temp_mut_or_insert_with(cache_id, || Arc::new(Mutex::new(None)))
            .clone()
    });
    let rows_len = rows.len();
    let scopes_id = scopes.id();
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = guard.as_ref()
        && entry.rows_id == Some(rows_id)
        && entry.rows_len == rows_len
        && entry.line_count == line_count
        && entry.scopes_id == scopes_id
    {
        return entry.row_scopes.clone();
    }
    let row_scopes = Arc::new(sticky::build_row_scopes(scopes.ranges(), rows, line_count));
    *guard = Some(RowScopesCacheEntry {
        rows_id: Some(rows_id),
        rows_len,
        line_count,
        scopes_id,
        row_scopes: row_scopes.clone(),
    });
    row_scopes
}


/// Paints the sticky header overlay rows with real line numbers, syntax-highlighted text, hover tint, bottom separator, and a subtle drop shadow.
#[allow(clippy::too_many_arguments)]
fn paint_sticky_headers(
    ui: &Ui,
    headers: &[StickyLine],
    galleys: &[Arc<Galley>],
    hovered_slot: Option<usize>,
    viewport: Rect,
    text_clip: Rect,
    text_left: f32,
    margin: Margin,
    row_height: f32,
    font_id: &FontId,
    margin_glyphs: &MarginGlyphs,
    palette: &Palette,
) {
    let divider_x = (margin.gutter_left() + margin.column > 0.0).then_some(viewport.left() + margin.gutter_left() + margin.column + TEXT_GAP / 2.0);
    for (slot, (item, galley)) in headers.iter().zip(galleys.iter()).enumerate() {
        let clip_top = viewport.top() + item.clip_top;
        let clip_bottom = (viewport.top() + item.clip_bottom).min(viewport.bottom());
        let row_clip = Rect::from_min_max(pos2(viewport.left(), clip_top), pos2(viewport.right(), clip_bottom));
        if !row_clip.is_positive() {
            continue;
        }
        let row_rect = Rect::from_min_size(pos2(viewport.left(), viewport.top() + item.y), vec2(viewport.width(), row_height));
        let bg = if hovered_slot == Some(slot) { palette.window_bg } else { palette.pane_bg };
        let row_painter = ui.painter().with_clip_rect(row_clip);
        row_painter.rect_filled(row_clip, 0.0, bg);
        if let Some(x) = divider_x {
            row_painter.vline(x, row_clip.y_range(), Stroke::new(1.0, palette.void_hatch));
        }
        if margin.numbers > 0.0 {
            paint_line_number(
                &row_painter,
                viewport.left() + margin.fold_left() - MARGIN_PADDING,
                row_rect.center().y,
                item.line + 1,
                margin_glyphs,
                font_id,
                palette.weak_text.clone(),
            );
        }
        let sticky_text_clip = text_clip.intersect(row_clip);
        if sticky_text_clip.is_positive() {
            let text_painter = ui.painter().with_clip_rect(sticky_text_clip);
            let origin = pos2(text_left, row_rect.top() + (row_height - galley.size().y) / 2.0);
            text_painter.galley(origin, galley.clone(), palette.pane_text);
        }
    }
    let bottom_y = (viewport.top() + sticky::overlay_height(headers)).min(viewport.bottom());
    let border_painter = ui.painter().with_clip_rect(viewport);
    border_painter.hline(viewport.x_range(), bottom_y, Stroke::new(1.0, palette.pane_border.gamma_multiply(0.8)));
    let shadow_alphas: [u8; 3] = if ui.visuals().dark_mode { [55, 30, 12] } else { [22, 12, 5] };
    for (offset, alpha) in shadow_alphas.into_iter().enumerate() {
        let y = bottom_y + (offset + 1) as f32;
        if y <= viewport.bottom() {
            border_painter.hline(viewport.x_range(), y, Stroke::new(1.0, Color32::from_black_alpha(alpha)));
        }
    }
}


/// The scroll offset that brings `line` fully into a viewport scrolled to `current`, or `None` if it is already visible.
#[cfg(test)]
pub fn reveal_offset(line: usize, row_height: f32, viewport_height: f32, current: f32) -> Option<f32> {
    reveal_offset_with_sticky(line, row_height, viewport_height, current, 0.0, 0)
}


/// Like [`reveal_offset`], keeping `line` clear of `sticky_height` pixels at the top of the viewport and leaving room for `outer_depth` enclosing sticky headers when scrolling upward.
pub fn reveal_offset_with_sticky(line: usize, row_height: f32, viewport_height: f32, current: f32, sticky_height: f32, outer_depth: usize) -> Option<f32> {
    let top = line as f32 * row_height;
    let bottom = top + row_height;
    if top < current + sticky_height {
        Some(line.saturating_sub(outer_depth) as f32 * row_height)
    } else if bottom > current + viewport_height {
        Some((bottom - viewport_height).max(0.0))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::{NodeT, Queryable};
    use kdiff4_protocol::AlignmentMark;

    use crate::alignment_gutter::PaneMarks;
    use crate::rows::{Block, RowMap};
    use crate::theme::{DARK, LIGHT};

    const PLAIN: Color32 = Color32::BLACK;
    const FROM_B: CharStyle = CharStyle::Document(kdiff4_protocol::Document::B);

    #[test]
    fn unmarked_text_is_one_plain_range() {
        assert_eq!(colored_byte_ranges("abc", &[], PLAIN, Color32::RED), [(0..3, PLAIN)]);
        assert_eq!(colored_byte_ranges("", &[], PLAIN, Color32::RED), [(0..0, PLAIN)]);
    }

    #[test]
    fn red_segments_color_their_bytes_and_document_segments_keep_the_plain_color() {
        let segments = [(1..2, CharStyle::Red), (2..4, FROM_B)];
        assert_eq!(
            colored_byte_ranges("abcde", &segments, PLAIN, Color32::RED),
            [(0..1, PLAIN), (1..2, Color32::RED), (2..4, PLAIN), (4..5, PLAIN)]
        );
    }

    #[test]
    fn segment_columns_are_characters() {
        assert_eq!(
            colored_byte_ranges("äöü", &[(1..2, CharStyle::Red)], PLAIN, Color32::RED),
            [(0..2, PLAIN), (2..4, Color32::RED), (4..6, PLAIN)]
        );
    }

    #[test]
    fn segments_past_the_end_are_cut_off() {
        assert_eq!(
            colored_byte_ranges("ab", &[(1..9, CharStyle::Red), (9..12, FROM_B)], PLAIN, Color32::RED),
            [(0..1, PLAIN), (1..2, Color32::RED)]
        );
    }

    #[test]
    fn red_backgrounds_are_translucent_and_document_backgrounds_are_the_stronger_document_fill() {
        for palette in [&LIGHT, &DARK] {
            assert_eq!(char_background(&CharStyle::Red, palette), palette.red().gamma_multiply_u8(CHAR_DIFF_BACKGROUND_ALPHA));
        }
        for (palette, document) in [
            (&LIGHT, kdiff4_protocol::Document::A),
            (&LIGHT, kdiff4_protocol::Document::B),
            (&LIGHT, kdiff4_protocol::Document::C),
            (&DARK, kdiff4_protocol::Document::B),
        ] {
            assert_eq!(char_background(&CharStyle::Document(document), palette), palette.colors(document).gutter_active);
        }
    }

    #[test]
    fn click_height_maps_to_row() {
        assert_eq!(row_at(0.0, 10.0, 3), Some(0));
        assert_eq!(row_at(9.9, 10.0, 3), Some(0));
        assert_eq!(row_at(10.0, 10.0, 3), Some(1));
        assert_eq!(row_at(29.0, 10.0, 3), Some(2));
    }

    #[test]
    fn click_below_last_row_has_no_row() {
        assert_eq!(row_at(30.0, 10.0, 3), None);
        assert_eq!(row_at(500.0, 10.0, 3), None);
        assert_eq!(row_at(0.0, 10.0, 0), None);
    }

    #[test]
    fn click_above_text_is_first_row() {
        assert_eq!(row_at(-3.0, 10.0, 3), Some(0));
        assert_eq!(row_at(-3.0, 10.0, 0), None);
    }

    #[test]
    fn visible_line_needs_no_scrolling() {
        assert_eq!(reveal_offset(3, 10.0, 100.0, 0.0), None);
        assert_eq!(reveal_offset(9, 10.0, 100.0, 0.0), None);
    }

    #[test]
    fn line_above_view_scrolls_up_to_it() {
        assert_eq!(reveal_offset(2, 10.0, 100.0, 50.0), Some(20.0));
    }

    #[test]
    fn line_below_view_scrolls_down_until_it_fits() {
        assert_eq!(reveal_offset(10, 10.0, 100.0, 0.0), Some(10.0));
        assert_eq!(reveal_offset(0, 10.0, 5.0, 0.0), Some(5.0));
    }

    #[test]
    fn wheel_lines_scroll_by_the_step() {
        assert_eq!(wheel_pixels(egui::MouseWheelUnit::Line, 1.0, 10.0, 200.0, 3), 30.0);
        assert_eq!(wheel_pixels(egui::MouseWheelUnit::Line, -2.0, 10.0, 200.0, 1), -20.0);
        assert_eq!(wheel_pixels(egui::MouseWheelUnit::Line, 1.0, 10.0, 200.0, 0), 10.0);
        assert_eq!(wheel_pixels(egui::MouseWheelUnit::Point, 7.5, 10.0, 200.0, 3), 7.5);
        assert_eq!(wheel_pixels(egui::MouseWheelUnit::Page, -1.0, 10.0, 200.0, 3), -200.0);
    }

    #[test]
    fn viewport_knows_its_pages_and_scroll_range() {
        let viewport = Viewport {
            offset: 0.0,
            height: 55.0,
            row_height: 10.0,
            content_height: 300.0,
            sticky_height: 0.0,
        };
        assert_eq!(viewport.page_rows(), 5);
        assert_eq!(viewport.max_offset(), 245.0);
        assert_eq!(Viewport { content_height: 20.0, ..viewport }.max_offset(), 0.0);
        assert_eq!(Viewport { row_height: 0.0, ..viewport }.page_rows(), 1);
    }

    #[test]
    fn viewport_shows_rows_that_fit_entirely() {
        let viewport = Viewport {
            offset: 100.0,
            height: 50.0,
            row_height: 10.0,
            content_height: 1000.0,
            sticky_height: 0.0,
        };
        assert!(viewport.shows(10..15));
        assert!(viewport.shows(12..13));
        assert!(!viewport.shows(9..12));
        assert!(!viewport.shows(14..16));
        assert!(!viewport.shows(0..30));
        assert!(viewport.shows(15..15));
        assert!(!viewport.shows(16..16));
        assert!(Viewport { offset: 100.2, ..viewport }.shows(10..15));
    }

    #[test]
    fn region_boxes_span_all_rows_of_the_region() {
        let x_range = Rangef::new(0.0, 200.0);
        let rect = region_box(4..7, 5, 50.0, 10.0, x_range).unwrap();
        assert_eq!(rect, Rect::from_min_max(pos2(0.0, 40.0), pos2(200.0, 70.0)));
        assert_eq!(region_box(4..7, 4, 40.0, 10.0, x_range), Some(rect));
        assert_eq!(region_box(3..3, 3, 0.0, 10.0, x_range), None);
        assert_eq!(region_box(3..5, 7, 0.0, 10.0, x_range), None);
    }

    fn style(line_numbers: bool, margin: MarginKind) -> ViewStyle<'static> {
        ViewStyle {
            palette: &LIGHT,
            line_numbers,
            margin,
            current_region: None,
            current_region_color: Color32::TRANSPARENT,
            scroll_step_rows: 3,
            drag_scroll_lines_per_second: 8.0,
            middle_scroll_lines_per_second: 25.0,
            region_corner_radius: 0,
            other_region_border_opacity: 1.0,
            whitespace: WhitespaceConfig::default(),
            alignment_color: None,
            inset_arrow_gap: 1.0,
            merge: None,
            syntax_highlighting: true,
            sticky_headers_max_lines: 0,
        }
    }

    #[test]
    fn styled_byte_ranges_layer_syntax_and_char_diffs_with_red_winning() {
        let line = "fn add(x: i32)";
        let syntax = vec![
            SyntaxSpan { range: 0..2, kind: kdiff4_protocol::SyntaxKind::Keyword },
            SyntaxSpan { range: 3..6, kind: kdiff4_protocol::SyntaxKind::Function },
            SyntaxSpan { range: 10..13, kind: kdiff4_protocol::SyntaxKind::Type },
        ];
        let segments = vec![(0..6, CharStyle::Document(Document::B)), (10..13, CharStyle::Red)];
        let ranges = styled_byte_ranges(line, &segments, &syntax, &LIGHT);
        assert_eq!(
            ranges,
            vec![
                (0..2, LIGHT.syntax_on_diff_color(kdiff4_protocol::SyntaxKind::Keyword)),
                (2..3, LIGHT.pane_text),
                (3..6, LIGHT.syntax_on_diff_color(kdiff4_protocol::SyntaxKind::Function)),
                (6..10, LIGHT.pane_text),
                (10..13, LIGHT.red()),
                (13..14, LIGHT.pane_text),
            ]
        );
    }


    #[test]
    fn margin_fits_the_largest_line_number() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(12345), 5);
        let numbers = margin_widths(&style(true, MarginKind::Nothing), 120, 7.0, 16.0, 0);
        assert_eq!(
            numbers,
            Margin {
                arrows: 0.0,
                numbers: 3.0 * 7.0 + MARGIN_PADDING * 2.0,
                fold: 0.0,
                alignment: 0.0,
                column: 0.0
            }
        );
        assert_eq!(margin_widths(&style(false, MarginKind::Nothing), 1, 7.0, 16.0, 0).total(), TEXT_GAP);
    }

    #[test]
    fn gutter_columns_are_one_row_wide() {
        assert_eq!(
            margin_widths(&style(false, MarginKind::Gutters), 120, 7.0, 16.0, 0),
            Margin {
                arrows: 0.0,
                numbers: 0.0,
                fold: 0.0,
                alignment: 0.0,
                column: 16.0
            }
        );
        assert_eq!(margin_widths(&style(false, MarginKind::Marks), 1, 7.0, 16.0, 0).column, 16.0);
        assert_eq!(margin_widths(&style(false, MarginKind::Marks), 1, 20.0, 16.0, 0).column, 20.0 + MARGIN_PADDING * 2.0);
    }

    #[test]
    fn the_alignment_column_sits_between_the_numbers_and_the_gutter() {
        let aligned = ViewStyle {
            alignment_color: Some(Color32::BLUE),
            ..style(true, MarginKind::Gutters)
        };
        let margin = margin_widths(&aligned, 120, 7.0, 16.0, 0);
        assert_eq!(
            margin,
            Margin {
                arrows: 0.0,
                numbers: 3.0 * 7.0 + MARGIN_PADDING * 2.0,
                fold: 0.0,
                alignment: 18.0,
                column: 16.0
            }
        );
        assert_eq!(
            margin_widths(
                &ViewStyle {
                    alignment_color: Some(Color32::BLUE),
                    ..style(false, MarginKind::Nothing)
                },
                1,
                12.0,
                16.0,
                0
            )
            .alignment,
            12.0 * 2.0 + MARGIN_PADDING
        );
        assert_eq!(margin.total(), margin.numbers + 18.0 + 16.0 + TEXT_GAP);
        let block = Some(Block {
            index: 0,
            origin: None,
            style: None,
        });
        let map = RowMap::from_rows(vec![PaneRow {
            line: Some(0),
            region: Some(0),
            block,
            ..PaneRow::default()
        }]);
        let rows = Rows::Mapped(&map);
        let gutter_left = margin.numbers + margin.alignment;
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, gutter_left + 1.0, 5.0, 16.0), Some(0));
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, gutter_left - 1.0, 5.0, 16.0), None, "the alignment column");
    }

    /// A source pane in a test harness with one mark of B over lines 1 and 2, and what its frames did: the menu action it returned and where its first row and the columns are.
    struct MenuTest {
        marks: Vec<AlignmentMark>,
        insets: Vec<kdiff4_protocol::InsetChoice>,
        highest: u32,
        alignment_color: Option<Color32>,
        caret: Option<Caret>,
        menu: Option<MenuAction>,
        resized: Option<PointerAction>,
        origin: Pos2,
        row_height: f32,
        margin: Margin,
    }

    fn menu_harness(alignment_color: Option<Color32>, caret: Option<Caret>) -> egui_kittest::Harness<'static, MenuTest> {
        let marks = vec![AlignmentMark {
            document: Document::B,
            number: 1,
            lines: 1..3,
            status: kdiff4_protocol::MarkStatus::Pending,
            replaced_by: None,
            heuristic: false,
        }];
        let test = MenuTest {
            marks,
            insets: Vec::new(),
            highest: 1,
            alignment_color,
            caret,
            menu: None,
            resized: None,
            origin: Pos2::ZERO,
            row_height: 0.0,
            margin: Margin {
                arrows: 0.0,
                numbers: 0.0,
                fold: 0.0,
                alignment: 0.0,
                column: 0.0,
            },
        };
        let mut harness = egui_kittest::Harness::builder().with_size(vec2(400.0, 200.0)).with_step_dt(0.01).build_ui_state(
            |ui, test: &mut MenuTest| {
                let text = "a\nb\nc\nd\n";
                let ranges = editing::editor_lines(text);
                let lines = Lines { text, ranges: &ranges };
                let style = ViewStyle {
                    alignment_color: test.alignment_color,
                    ..style(true, MarginKind::Gutters)
                };
                test.origin = ui.max_rect().min;
                test.row_height = row_height(ui);
                let font_id = TextStyle::Monospace.resolve(ui.style());
                let char_width = ui.painter().layout_no_wrap("0".to_string(), font_id, PLAIN).size().x;
                test.margin = margin_widths(&style, lines.count(), char_width, test.row_height, 0);
                let marks = PaneMarks {
                    marks: &test.marks,
                    highest: test.highest,
                    insets: &test.insets,
                };
                let response = show(ui, "pane", lines, Rows::PerLine(lines.count()), None, test.caret, false, None, None, &style, marks, None, None, None, None);
                if response.menu.is_some() {
                    test.menu = response.menu;
                }
                if response.pointer.is_some() {
                    test.resized = response.pointer;
                }
            },
            test,
        );
        harness.run_steps(4);
        harness
    }

    /// A view of four lines whose first three are folded, the third closing them with `};`, with where its Fold Ellipsis, fold button and closing token are and what the pointer did.
    struct FoldTest {
        pointer: Option<PointerAction>,
        ellipsis: Pos2,
        button: Pos2,
        text: Pos2,
        closing: Pos2,
    }

    fn fold_harness() -> egui_kittest::Harness<'static, FoldTest> {
        let test = FoldTest {
            pointer: None,
            ellipsis: Pos2::ZERO,
            button: Pos2::ZERO,
            text: Pos2::ZERO,
            closing: Pos2::ZERO,
        };
        let mut harness = egui_kittest::Harness::builder().with_size(vec2(400.0, 200.0)).with_step_dt(0.01).build_ui_state(
            |ui, test: &mut FoldTest| {
                let text = "ab\nc\n};\ne\n";
                let ranges = editing::editor_lines(text);
                let lines = Lines { text, ranges: &ranges };
                let rows = crate::rows::RowMap::from_rows((0..5).map(|line| PaneRow { line: Some(line), ..PaneRow::default() }).collect()).folded(&[0..3]);
                let mut folds = Folds::default();
                folds.set_ranges(vec![0..3]);
                folds.fold(0..3);
                let style = style(true, MarginKind::Gutters);
                let origin = ui.max_rect().min;
                let row_height = row_height(ui);
                let font_id = TextStyle::Monospace.resolve(ui.style());
                let char_width = ui.painter().layout_no_wrap("0".to_string(), font_id, PLAIN).size().x;
                let margin = Margin {
                    fold: (row_height * FOLD_COLUMN_SHARE).round(),
                    ..margin_widths(&style, lines.count(), char_width, row_height, 0)
                };
                let middle = origin.y + row_height / 2.0;
                let ellipsis_width = (FOLD_ELLIPSIS.chars().count() as f32 + 2.0 * FOLD_ELLIPSIS_PADDING) * char_width;
                test.ellipsis = pos2(origin.x + margin.total() + (2.0 + FOLD_ELLIPSIS_GAP) * char_width + ellipsis_width / 2.0, middle);
                test.button = pos2(origin.x + margin.fold_left() + margin.fold / 2.0, middle);
                test.text = pos2(origin.x + margin.total() + char_width / 2.0, middle);
                let header_width = (2 + shown_terminator(lines, 0, &style.whitespace).len()) as f32;
                test.closing = pos2(origin.x + margin.total() + (header_width + 2.0 * FOLD_ELLIPSIS_GAP + 1.1) * char_width + ellipsis_width, middle);
                let marks = PaneMarks {
                    marks: &[],
                    highest: 0,
                    insets: &[],
                };
                let response = show(ui, "pane", lines, Rows::Mapped(&rows), None, None, false, None, None, &style, marks, None, Some(&folds), None, None);
                if response.pointer.is_some() {
                    test.pointer = response.pointer;
                }
            },
            test,
        );
        harness.run_steps(4);
        harness
    }

    fn click<State>(harness: &mut egui_kittest::Harness<'_, State>, pos: Pos2) {
        harness.hover_at(pos);
        harness.run_steps(2);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(1);
        }
        harness.run_steps(2);
    }

    #[test]
    fn a_click_on_the_fold_ellipsis_or_the_fold_button_toggles_the_fold() {
        let mut harness = fold_harness();
        let ellipsis = harness.state().ellipsis;
        click(&mut harness, ellipsis);
        assert_eq!(harness.state().pointer, Some(PointerAction::ToggleFold(0)));
        let mut harness = fold_harness();
        let button = harness.state().button;
        click(&mut harness, button);
        assert_eq!(harness.state().pointer, Some(PointerAction::ToggleFold(0)));
    }

    #[test]
    fn a_click_on_the_text_of_a_folded_header_puts_the_caret_there() {
        let mut harness = fold_harness();
        let text = harness.state().text;
        click(&mut harness, text);
        assert!(matches!(harness.state().pointer, Some(PointerAction::Press { position: Position { line: 0, .. }, .. })));
    }


    #[test]
    fn a_click_on_the_closing_token_after_the_fold_ellipsis_puts_the_caret_in_it() {
        let mut harness = fold_harness();
        let closing = harness.state().closing;
        click(&mut harness, closing);
        assert!(matches!(harness.state().pointer, Some(PointerAction::Press { position: Position { line: 2, column: 1 }, .. })));
    }

    fn right_click<State>(harness: &mut egui_kittest::Harness<'_, State>, pos: Pos2) {
        harness.hover_at(pos);
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(4);
    }

    /// A point on the text of the row `row`.
    fn on_text(test: &MenuTest, row: usize) -> Pos2 {
        pos2(test.origin.x + test.margin.total() + 20.0, test.origin.y + (row as f32 + 0.5) * test.row_height)
    }

    /// A point in the alignment column on the row `row`.
    fn on_alignment_column(test: &MenuTest, row: usize) -> Pos2 {
        pos2(
            test.origin.x + test.margin.numbers + test.margin.alignment / 2.0,
            test.origin.y + (row as f32 + 0.5) * test.row_height,
        )
    }

    /// Presses the primary button at `from`, moves to `to` and releases it there.
    fn drag(harness: &mut egui_kittest::Harness<'_, MenuTest>, from: Pos2, to: Pos2) {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        harness.hover_at(from);
        harness.run_steps(2);
        harness.event(button(from, true));
        harness.run_steps(2);
        harness.hover_at(to);
        harness.run_steps(2);
        harness.event(button(to, false));
        harness.run_steps(4);
    }

    /// A point in the alignment column on the edge above the row `row`, a pixel into it.
    fn on_alignment_edge(test: &MenuTest, row: usize, inside: f32) -> Pos2 {
        pos2(test.origin.x + test.margin.numbers + test.margin.alignment / 2.0, test.origin.y + row as f32 * test.row_height + inside)
    }

    #[test]
    fn dragging_the_bottom_edge_of_a_mark_stretches_it_without_selecting_text() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let test = harness.state();
        let (from, to) = (on_alignment_edge(test, 3, -1.0), on_alignment_edge(test, 4, 1.0));
        drag(&mut harness, from, to);
        assert_eq!(harness.state().resized, Some(PointerAction::SetMarkLines(1, 1, 4)));
    }

    #[test]
    fn dragging_the_top_edge_of_a_mark_up_stretches_it_and_a_click_changes_nothing() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let test = harness.state();
        let (from, to) = (on_alignment_edge(test, 1, 1.0), on_alignment_edge(test, 0, 1.0));
        drag(&mut harness, from, to);
        assert_eq!(harness.state().resized, Some(PointerAction::SetMarkLines(1, 0, 3)));
        harness.state_mut().resized = None;
        drag(&mut harness, from, from);
        assert_eq!(harness.state().resized, None);
    }

    #[test]
    fn the_middle_of_a_mark_does_not_start_a_resize() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let from = on_alignment_column(harness.state(), 1);
        let to = on_alignment_column(harness.state(), 3);
        drag(&mut harness, from, to);
        assert!(!matches!(harness.state().resized, Some(PointerAction::SetMarkLines(..))));
    }

    fn caret_on(line: usize) -> Option<Caret> {
        Some(Caret {
            cursor: Cursor::at(Position { line, column: 0 }),
            void_row: None,
        })
    }

    fn selection(from: usize, to: usize) -> Option<Caret> {
        Some(Caret {
            cursor: Cursor {
                anchor: Position { line: from, column: 0 },
                head: Position { line: to, column: 0 },
            },
            void_row: None,
        })
    }


    #[test]
    fn holding_the_secondary_button_does_not_drag_the_selection() {
        let mut harness = menu_harness(Some(Color32::BLUE), selection(0, 3));
        let pos = on_text(harness.state(), 1);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        harness.hover_at(pos);
        harness.run_steps(2);
        harness.event(button(true));
        harness.run_steps(4);
        harness.event(button(false));
        harness.run_steps(4);
        assert_eq!(harness.state().resized, None);
    }


    #[test]
    fn a_dragged_point_stays_in_the_fully_visible_rows() {
        assert_eq!(fully_visible_content_y(50.0, 0.0, 100.0, 20.0), 50.0);
        assert_eq!(fully_visible_content_y(150.0, 0.0, 110.0, 20.0), 99.0);
        assert_eq!(fully_visible_content_y(-30.0, 5.0, 100.0, 20.0), 20.0);
        assert_eq!(fully_visible_content_y(500.0, 0.0, 10.0, 20.0), 9.0);
        assert!(fully_visible_content_y(f32::NAN, 0.0, 100.0, 20.0).is_nan());
    }


    struct ScrollTest {
        offset: f32,
        actions: Vec<PointerAction>,
        origin: Pos2,
        size: Vec2,
        row_height: f32,
        text_left: f32,
        given_x: Option<f32>,
        horizontal: HorizontalScroll,
    }


    const SCROLL_TEST_SIZE: Vec2 = vec2(400.0, 200.0);


    /// A view of 200 long lines whose vertical offset the test keeps the way the panes do: it follows the scroll bar and adds the wheel.
    fn scroll_harness() -> egui_kittest::Harness<'static, ScrollTest> {
        let text: &'static str = Box::leak((0..200).map(|line| format!("{line:03}{}\n", "x".repeat(300))).collect::<String>().into_boxed_str());
        let test = ScrollTest { offset: 0.0, actions: Vec::new(), origin: Pos2::ZERO, size: Vec2::ZERO, row_height: 0.0, text_left: 0.0, given_x: None, horizontal: HorizontalScroll::default() };
        let mut harness = egui_kittest::Harness::builder().with_size(SCROLL_TEST_SIZE).with_step_dt(0.01).build_ui_state(
            move |ui, test: &mut ScrollTest| {
                let ranges = editing::editor_lines(text);
                let lines = Lines { text, ranges: &ranges };
                let style = style(true, MarginKind::Nothing);
                test.origin = ui.max_rect().min;
                test.size = ui.available_size();
                test.row_height = row_height(ui);
                let font_id = TextStyle::Monospace.resolve(ui.style());
                let char_width = ui.painter().layout_no_wrap("0".to_string(), font_id, PLAIN).size().x;
                test.text_left = test.origin.x + margin_widths(&style, lines.count(), char_width, test.row_height, 0).total();
                let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
                let given = test.offset.clone();
                let response = show(ui, "pane", lines, Rows::PerLine(lines.count()), None, None, false, Some(given), test.given_x.clone(), &style, marks, None, None, None, None);
                test.horizontal = response.horizontal;
                let max = response.viewport.max_offset();
                test.offset = match (response.viewport.offset - given).abs() > 0.5 {
                    true => response.viewport.offset,
                    false => (given + response.wheel.stepped + response.wheel.direct).min(max).max(0.0),
                };
                test.actions.extend(response.pointer);
            },
            test,
        );
        harness.run_steps(2);
        harness
    }


    fn button_event(pos: Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE }
    }

    /// The column a primary click at the left edge of the text lands in.
    fn column_at_text_left(harness: &mut egui_kittest::Harness<'_, ScrollTest>) -> usize {
        let pos = pos2(harness.state().text_left + 1.0, harness.state().origin.y + harness.state().row_height * 2.5);
        harness.state_mut().actions.clear();
        harness.hover_at(pos);
        harness.run_steps(2);
        harness.event(button_event(pos, egui::PointerButton::Primary, true));
        harness.run_steps(2);
        harness.event(button_event(pos, egui::PointerButton::Primary, false));
        harness.run_steps(2);
        match harness.state().actions.first() {
            Some(PointerAction::Press { position, .. }) => position.column,
            other => panic!("expected a press, got {other:?}"),
        }
    }


    fn primary_drag(harness: &mut egui_kittest::Harness<'_, ScrollTest>, from: Pos2, to: Pos2, hold_steps: usize) {
        harness.hover_at(from);
        harness.run_steps(2);
        harness.event(button_event(from, egui::PointerButton::Primary, true));
        harness.run_steps(2);
        harness.hover_at(to);
        harness.run_steps(hold_steps);
        harness.event(button_event(to, egui::PointerButton::Primary, false));
        harness.run_steps(2);
    }


    #[test]
    fn the_horizontal_scroll_bar_can_be_dragged() {
        let mut harness = scroll_harness();
        let (origin, size) = (harness.state().origin, harness.state().size);
        let bar_y = origin.y + size.y - 4.0;
        primary_drag(&mut harness, pos2(origin.x + 40.0, bar_y), pos2(origin.x + 200.0, bar_y), 4);
        assert!(harness.state().actions.is_empty(), "the drag selected text: {:?}", harness.state().actions);
        assert!(column_at_text_left(&mut harness) > 0, "the view did not scroll sideways");
    }


    #[test]
    fn a_given_horizontal_offset_is_shown_and_stops_at_the_end_of_the_longest_line() {
        let mut harness = scroll_harness();
        assert_eq!(harness.state().horizontal.offset, 0.0);
        let max = harness.state().horizontal.max;
        assert!(max > 500.0, "300 characters do not fit: {max}");
        harness.state_mut().given_x = Some(120.0);
        harness.run_steps(2);
        assert_eq!(harness.state().horizontal.offset, 120.0);
        assert!(column_at_text_left(&mut harness) > 0);
        harness.state_mut().given_x = Some(max + 1000.0);
        harness.run_steps(2);
        assert!((harness.state().horizontal.offset - max).abs() < 0.5, "{} is not the end, {max}", harness.state().horizontal.offset);
    }

    #[test]
    fn a_view_given_its_horizontal_offset_still_scrolls_sideways_by_its_bar() {
        let mut harness = scroll_harness();
        harness.state_mut().given_x = Some(0.0);
        harness.run_steps(2);
        let (origin, size) = (harness.state().origin, harness.state().size);
        let bar_y = origin.y + size.y - 4.0;
        harness.hover_at(pos2(origin.x + 40.0, bar_y));
        harness.run_steps(2);
        harness.event(button_event(pos2(origin.x + 40.0, bar_y), egui::PointerButton::Primary, true));
        harness.run_steps(2);
        harness.hover_at(pos2(origin.x + 200.0, bar_y));
        harness.step();
        assert!(harness.state().horizontal.offset > 0.5, "the frame of the drag reports where the bar took the view");
    }

    #[test]
    fn the_horizontal_wheel_over_a_view_is_reported_even_at_the_end_of_its_lines() {
        let mut harness = scroll_harness();
        let max = harness.state().horizontal.max;
        harness.state_mut().given_x = Some(max + 1000.0);
        let over = harness.state().origin + vec2(100.0, 50.0);
        harness.hover_at(over);
        harness.run_steps(2);
        harness.event(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: vec2(40.0, 0.0), modifiers: egui::Modifiers::NONE, phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown });
        harness.step();
        let horizontal = harness.state().horizontal;
        assert!(horizontal.wheel < 0.0, "scrolling the content right is scrolling left: {}", horizontal.wheel);
        assert!((horizontal.offset - max).abs() < 0.5, "the view is still given an offset past its end");
        harness.hover_at(harness.state().origin + vec2(100.0, SCROLL_TEST_SIZE.y + 50.0));
        harness.run_steps(3);
        harness.event(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: vec2(40.0, 0.0), modifiers: egui::Modifiers::NONE, phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown });
        harness.step();
        assert_eq!(harness.state().horizontal.wheel, 0.0, "the wheel away from the view is not its wheel");
    }

    #[test]
    fn the_vertical_scroll_bar_can_be_dragged() {
        let mut harness = scroll_harness();
        let (origin, size) = (harness.state().origin, harness.state().size);
        let bar_x = origin.x + size.x - 4.0;
        primary_drag(&mut harness, pos2(bar_x, origin.y + 10.0), pos2(bar_x, origin.y + 100.0), 4);
        assert!(harness.state().actions.is_empty(), "the drag selected text: {:?}", harness.state().actions);
        assert!(harness.state().offset > 0.0);
    }


    #[test]
    fn a_selection_dragged_past_the_bottom_scrolls_at_a_steady_pace() {
        let mut harness = scroll_harness();
        let (origin, size, row_height) = (harness.state().origin, harness.state().size, harness.state().row_height);
        let from = pos2(origin.x + 100.0, origin.y + row_height * 2.5);
        let below = pos2(origin.x + 100.0, origin.y + size.y + 2.0);
        harness.hover_at(from);
        harness.run_steps(2);
        harness.event(button_event(from, egui::PointerButton::Primary, true));
        harness.run_steps(2);
        harness.hover_at(below);
        harness.run_steps(50);
        let offset = harness.state().offset;
        let rows = offset / row_height;
        assert!(rows > 1.0 && rows < 20.0, "scrolled {rows} rows in half a second");
        let last_visible = ((offset + size.y) / row_height).floor() as usize;
        match harness.state().actions.last() {
            Some(PointerAction::Drag { position, .. }) => assert!(position.line < last_visible, "the selection ran ahead of the view to line {}", position.line),
            other => panic!("expected a drag, got {other:?}"),
        }
        harness.event(button_event(below, egui::PointerButton::Primary, false));
        harness.run_steps(2);
    }


    #[test]
    fn a_middle_click_scrolls_toward_the_pointer_until_the_next_click() {
        let mut harness = scroll_harness();
        let (origin, size) = (harness.state().origin, harness.state().size);
        let center = origin + size / 2.0;
        harness.hover_at(center);
        harness.run_steps(2);
        harness.event(button_event(center, egui::PointerButton::Middle, true));
        harness.run_steps(1);
        harness.event(button_event(center, egui::PointerButton::Middle, false));
        harness.run_steps(1);
        assert_eq!(harness.state().offset, 0.0);
        let below = center + vec2(0.0, 80.0);
        harness.hover_at(below);
        harness.run_steps(30);
        let scrolled = harness.state().offset;
        assert!(scrolled > 0.0, "middle-button scrolling did not scroll");
        harness.event(button_event(below, egui::PointerButton::Primary, true));
        harness.run_steps(1);
        harness.event(button_event(below, egui::PointerButton::Primary, false));
        harness.run_steps(1);
        let stopped = harness.state().offset;
        harness.run_steps(10);
        assert_eq!(harness.state().offset, stopped, "the click did not stop scrolling");
        assert!(harness.state().actions.is_empty(), "the stopping click selected text: {:?}", harness.state().actions);
    }


    #[test]
    fn middle_button_hold_scrolls_until_released() {
        let mut harness = scroll_harness();
        let (origin, size) = (harness.state().origin, harness.state().size);
        let center = origin + size / 2.0;
        harness.hover_at(center);
        harness.run_steps(2);
        harness.event(button_event(center, egui::PointerButton::Middle, true));
        harness.run_steps(1);
        let below = center + vec2(0.0, 60.0);
        harness.hover_at(below);
        harness.run_steps(20);
        assert!(harness.state().offset > 0.0);
        harness.event(button_event(below, egui::PointerButton::Middle, false));
        harness.run_steps(1);
        let stopped = harness.state().offset;
        harness.run_steps(10);
        assert_eq!(harness.state().offset, stopped);
    }


    #[test]
    fn the_menu_copies_a_selection_in_every_pane() {
        for alignment_color in [Some(Color32::BLUE), None] {
            let mut harness = menu_harness(alignment_color, selection(0, 2));
            let pos = on_text(harness.state(), 1);
            right_click(&mut harness, pos);
            assert_eq!(harness.query_by_label("Mark Selected Lines for Alignment").is_some(), alignment_color.is_some());
            harness.get_by_label("Copy").click();
            harness.run_steps(4);
            assert_eq!(harness.state().menu, Some(MenuAction::Copy));
        }
    }


    #[test]
    fn copy_needs_a_selection_in_the_pane() {
        for caret in [None, caret_on(1)] {
            let mut harness = menu_harness(None, caret);
            let pos = on_text(harness.state(), 1);
            right_click(&mut harness, pos);
            harness.get_by_label("Copy").click();
            harness.run_steps(4);
            assert_eq!(harness.state().menu, None);
        }
    }


    #[test]
    fn the_text_menu_marks_the_selection_and_anchors_around_the_line() {
        let mut harness = menu_harness(Some(Color32::BLUE), caret_on(1));
        let pos = on_text(harness.state(), 2);
        right_click(&mut harness, pos);
        harness.get_by_label("Mark Alignment Anchor After This Line").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::MarkAnchor(3)));

        harness.state_mut().menu = None;
        right_click(&mut harness, pos);
        harness.get_by_label("Mark Alignment Anchor Before This Line").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::MarkAnchor(2)));

        harness.state_mut().menu = None;
        right_click(&mut harness, pos);
        harness.get_by_label("Mark Selected Lines for Alignment").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::MarkSelection));
    }

    #[test]
    fn anchors_below_the_text_go_to_the_end() {
        let mut harness = menu_harness(Some(Color32::BLUE), caret_on(0));
        let pos = pos2(
            harness.state().origin.x + harness.state().margin.total() + 20.0,
            harness.state().origin.y + 4.5 * harness.state().row_height,
        );
        right_click(&mut harness, pos);
        harness.get_by_label("Mark Alignment Anchor Before This Line").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::MarkAnchor(4)));
    }

    #[test]
    fn a_mark_of_the_alignment_column_can_be_removed_or_renumbered() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let pos = on_alignment_column(harness.state(), 2);
        right_click(&mut harness, pos);
        harness.get_by_label("Alignment 1").click();
        harness.run_steps(4);
        harness.get_by_label("Remove").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::RemoveMark(1)));

        harness.state_mut().menu = None;
        right_click(&mut harness, pos);
        harness.get_by_label("Alignment 1").click();
        harness.run_steps(4);
        harness.get_by_label("Change Number").click();
        harness.run_steps(4);
        harness.get_by_label("2").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::RenumberMark(1, 2)));
    }

    #[test]
    fn an_inset_can_be_shown_at_another_place_from_the_menu() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let option = |slot, above, below, moved: &[Document]| kdiff4_protocol::InsetOption {
            slot,
            above,
            below,
            moved: moved.to_vec(),
        };
        harness.state_mut().insets = vec![kdiff4_protocol::InsetChoice {
            number: 1,
            current: 0,
            options: vec![option(0, None, Some(2), &[Document::A, Document::C]), option(1, Some(2), None, &[Document::B])],
        }];
        let pos = on_alignment_column(harness.state(), 2);
        right_click(&mut harness, pos);
        harness.get_by_label("Alignment 1").click();
        harness.run_steps(4);
        harness.get_by_label("Show Elsewhere").click();
        harness.run_steps(4);
        assert!(harness.query_by_label("Above alignment 2 (moves A and C)").is_none());
        harness.get_by_label("Below alignment 2 (moves B)").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::PlaceMark(1, 1)));
    }

    #[test]
    fn marks_that_cannot_be_shown_elsewhere_have_no_such_menu() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let pos = on_alignment_column(harness.state(), 2);
        right_click(&mut harness, pos);
        harness.get_by_label("Alignment 1").click();
        harness.run_steps(4);
        assert!(harness.query_by_label("Show Elsewhere").is_none());
    }

    #[test]
    fn marking_the_selection_needs_the_caret_in_the_pane() {
        let mut harness = menu_harness(Some(Color32::BLUE), None);
        let pos = on_text(harness.state(), 0);
        right_click(&mut harness, pos);
        assert!(harness.get_by_label("Mark Selected Lines for Alignment").accesskit_node().is_disabled());
        assert!(!harness.get_by_label("Mark Alignment Anchor Before This Line").accesskit_node().is_disabled());
    }

    #[test]
    fn panes_without_an_alignment_column_have_no_alignment_menu() {
        let mut harness = menu_harness(None, caret_on(0));
        assert_eq!(harness.state().margin.alignment, 0.0);
        let pos = on_text(harness.state(), 1);
        right_click(&mut harness, pos);
        assert!(harness.query_by_label("Mark Alignment Anchor Before This Line").is_none());
        assert_eq!(harness.state().menu, None);
    }

    #[test]
    fn clicks_on_gutter_blocks_select_their_region() {
        let block = Some(Block {
            index: 0,
            origin: None,
            style: None,
        });
        let map = RowMap::from_rows(vec![
            PaneRow {
                line: Some(0),
                region: Some(0),
                ..PaneRow::default()
            },
            PaneRow {
                line: Some(1),
                region: Some(1),
                block,
                ..PaneRow::default()
            },
            PaneRow {
                region: Some(1),
                block,
                ..PaneRow::default()
            },
        ]);
        let rows = Rows::Mapped(&map);
        let margin = Margin {
            arrows: 0.0,
            numbers: 20.0,
            fold: 0.0,
            alignment: 0.0,
            column: 16.0,
        };
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, 25.0, 20.0, 16.0), Some(1));
        assert_eq!(gutter_region(rows, margin, MarginKind::Marks, 20.0, 40.0, 16.0), Some(1));
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, 25.0, 5.0, 16.0), None, "a row without a block");
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, 19.0, 20.0, 16.0), None, "the line numbers");
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, 36.0, 20.0, 16.0), None, "the text");
        assert_eq!(gutter_region(rows, margin, MarginKind::Gutters, 25.0, 60.0, 16.0), None, "below the last row");
        assert_eq!(gutter_region(rows, margin, MarginKind::Nothing, 25.0, 20.0, 16.0), None);
    }

    /// Three rows: a plain one of region 0, then a gutter block of two rows of region 1, the second a void.
    fn block_rows() -> RowMap {
        let block = Some(Block {
            index: 0,
            origin: None,
            style: None,
        });
        RowMap::from_rows(vec![
            PaneRow {
                line: Some(0),
                region: Some(0),
                ..PaneRow::default()
            },
            PaneRow {
                line: Some(1),
                region: Some(1),
                block,
                ..PaneRow::default()
            },
            PaneRow {
                region: Some(1),
                block,
                ..PaneRow::default()
            },
        ])
    }

    #[test]
    fn the_accept_button_is_on_the_first_row_of_a_block_or_the_first_row_shown_of_it() {
        let map = block_rows();
        let rows = Rows::Mapped(&map);
        let margin = Margin {
            arrows: 0.0,
            numbers: 20.0,
            fold: 0.0,
            alignment: 0.0,
            column: 16.0,
        };
        assert_eq!(accept_region(rows, margin, MarginKind::Gutters, 25.0, 20.0, 16.0, 0), Some(1), "the first row of the block");
        assert_eq!(accept_region(rows, margin, MarginKind::Gutters, 25.0, 40.0, 16.0, 0), None, "a later row of the block selects the region");
        assert_eq!(accept_region(rows, margin, MarginKind::Gutters, 25.0, 40.0, 16.0, 2), Some(1), "the block starts above the view");
        assert_eq!(accept_region(rows, margin, MarginKind::Gutters, 25.0, 5.0, 16.0, 0), None, "a row without a block");
        assert_eq!(accept_region(rows, margin, MarginKind::Gutters, 40.0, 20.0, 16.0, 0), None, "the text");
    }

    /// What a pane of a merge reported: `own` is its document, `None` for D. Region 1 has B chosen.
    struct MergeTest {
        own: Option<Document>,
        caret: Option<Caret>,
        menu: Option<MenuAction>,
        pointer: Option<PointerAction>,
        origin: Pos2,
        row_height: f32,
        gutter_left: f32,
    }

    fn merge_harness(own: Option<Document>, caret: Option<Caret>) -> egui_kittest::Harness<'static, MergeTest> {
        let test = MergeTest { own, caret, menu: None, pointer: None, origin: Pos2::ZERO, row_height: 0.0, gutter_left: 0.0 };
        let mut harness = egui_kittest::Harness::builder().with_size(vec2(400.0, 300.0)).with_step_dt(0.01).build_ui_state(
            |ui, test: &mut MergeTest| {
                let text = "a\nb\n";
                let ranges = editing::editor_lines(text);
                let lines = Lines { text, ranges: &ranges };
                let unresolved = RegionMerge { choice: kdiff4_protocol::Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 };
                let regions = [unresolved.clone(), RegionMerge { choice: kdiff4_protocol::Choice::Hunks(vec![Document::B]), ..unresolved }];
                let choosable = [Document::A, Document::B];
                let style = ViewStyle {
                    merge: Some(MergeView { regions: &regions, choosable: &choosable, own: test.own }),
                    ..style(true, MarginKind::Gutters)
                };
                test.origin = ui.max_rect().min;
                test.row_height = row_height(ui);
                let font_id = TextStyle::Monospace.resolve(ui.style());
                let char_width = ui.painter().layout_no_wrap("0".to_string(), font_id, PLAIN).size().x;
                test.gutter_left = margin_widths(&style, lines.count(), char_width, test.row_height, 0).gutter_left();
                let map = block_rows();
                let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
                let response = show(ui, "pane", lines, Rows::Mapped(&map), None, test.caret, false, None, None, &style, marks, None, None, None, None);
                test.menu = response.menu.or(test.menu.take());
                test.pointer = response.pointer.or(test.pointer.take());
            },
            test,
        );
        harness.run_steps(4);
        harness
    }

    fn merge_text(test: &MergeTest, row: usize) -> Pos2 {
        test.origin + vec2(300.0, (row as f32 + 0.5) * test.row_height)
    }

    fn merge_gutter(test: &MergeTest, row: usize) -> Pos2 {
        test.origin + vec2(test.gutter_left + test.row_height / 2.0, (row as f32 + 0.5) * test.row_height)
    }

    #[test]
    fn the_menu_of_a_merge_pane_chooses_for_the_region_under_the_pointer() {
        let mut harness = merge_harness(Some(Document::A), None);
        let pos = merge_text(harness.state(), 1);
        right_click(&mut harness, pos);
        assert!(harness.query_by_label("Cut").is_none(), "a source pane is not edited");
        assert!(harness.query_by_label("Paste").is_none());
        assert_eq!(harness.get_by_label("Choose B Here").accesskit_node().toggled(), Some(egui::accesskit::Toggled::True));
        assert_eq!(harness.get_by_label("Choose A Here").accesskit_node().toggled(), Some(egui::accesskit::Toggled::False));
        harness.get_by_label("Choose A Here").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::Choose(1, Document::A)));
    }

    #[test]
    fn choosing_from_the_menu_needs_a_region_that_differs() {
        let mut harness = merge_harness(Some(Document::A), None);
        let pos = merge_text(harness.state(), 0);
        right_click(&mut harness, pos);
        assert!(harness.get_by_label("Choose A Here").accesskit_node().is_disabled());
        assert!(harness.get_by_label("Choose B Here").accesskit_node().is_disabled());
    }

    #[test]
    fn the_menu_of_d_edits_it() {
        let mut harness = merge_harness(None, None);
        let pos = merge_text(harness.state(), 1);
        right_click(&mut harness, pos);
        assert!(harness.get_by_label("Cut").accesskit_node().is_disabled(), "nothing is selected");
        assert!(harness.get_by_label("Paste").accesskit_node().is_disabled(), "the caret is elsewhere");
        harness.get_by_label("Choose A Here");
        harness.get_by_label("Undo").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::Undo));

        let mut harness = merge_harness(None, selection(0, 1));
        let pos = merge_text(harness.state(), 1);
        right_click(&mut harness, pos);
        harness.get_by_label("Paste");
        harness.get_by_label("Cut").click();
        harness.run_steps(4);
        assert_eq!(harness.state().menu, Some(MenuAction::Cut));
    }

    #[test]
    fn the_accept_button_chooses_the_panes_document_and_the_rest_of_the_block_selects_the_region() {
        let mut harness = merge_harness(Some(Document::A), None);
        let button = merge_gutter(harness.state(), 1);
        click(&mut harness, button);
        assert_eq!(harness.state().pointer, Some(PointerAction::ChooseRegion(1)));
        let below = merge_gutter(harness.state(), 2);
        click(&mut harness, below);
        assert_eq!(harness.state().pointer, Some(PointerAction::SelectRegion(1)));

        let mut harness = merge_harness(None, None);
        let button = merge_gutter(harness.state(), 1);
        click(&mut harness, button);
        assert_ne!(harness.state().pointer, Some(PointerAction::ChooseRegion(1)), "D has no Accept Buttons");
    }

    #[test]
    fn origins_take_their_document_colors() {
        let colors = |origin| origin_colors(&LIGHT, origin);
        assert_eq!(colors(Some(Mark::Source(kdiff4_protocol::Document::C))), &LIGHT.sources[2]);
        assert_eq!(colors(Some(Mark::Modified)), &LIGHT.output);
        assert_eq!(colors(Some(Mark::Ai)), &LIGHT.ai);
        assert_eq!(colors(None), &LIGHT.output);
    }

    #[test]
    fn ai_stars_emit_three_diamond_triangle_fans() {
        let ctx = egui::Context::default();
        let mut shapes = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            paint_ai_stars(painter, Rect::from_min_size(pos2(0.0, 0.0), vec2(18.0, 18.0)), LIGHT.ai.gutter_border);
            shapes = ui.ctx().graphics(|graphics| graphics.get(painter.layer_id()).map(|layer| layer.all_entries().cloned().collect::<Vec<_>>()).unwrap_or_default());
        });
        output.textures_delta.clear();
        assert!(
            shapes.iter().any(|entry| matches!(&entry.shape, Shape::Mesh(mesh) if mesh.indices.len() == 3 * 8 * 3)),
            "expected a single mesh containing 3 eight-triangle diamond stars"
        );
    }

    #[test]
    fn marked_gutter_blocks_take_the_colors_of_their_style() {
        use kdiff4_protocol::Document;
        let block = |origin: Document, style| Block {
            index: 0,
            origin: Some(Mark::Source(origin)),
            style,
        };
        let (fill, border) = gutter_colors(&LIGHT, block(Document::A, Some(FROM_B)), None);
        assert_eq!((fill, border), (&LIGHT.sources[1], &LIGHT.sources[1]));
        let (fill, border) = gutter_colors(&LIGHT, block(Document::B, Some(CharStyle::Red)), None);
        assert_eq!((fill, border), (&LIGHT.conflict, &LIGHT.conflict));
        let (fill, border) = gutter_colors(&DARK, block(Document::C, None), None);
        assert_eq!((fill, border), (&DARK.sources[2], &DARK.sources[2]));
    }

    #[test]
    fn output_gutter_blocks_keep_the_origin_colors_of_their_lines() {
        use kdiff4_protocol::Document;
        let block = Block {
            index: 0,
            origin: None,
            style: None,
        };
        let (fill, border) = gutter_colors(&LIGHT, block, Some(Mark::Source(Document::B)));
        assert_eq!((fill, border), (&LIGHT.sources[1], &LIGHT.output));
        let (fill, border) = gutter_colors(&LIGHT, block, None);
        assert_eq!((fill, border), (&LIGHT.output, &LIGHT.output));
    }

    #[test]
    fn marks_read_as_letters() {
        assert_eq!(mark_letter(Mark::Source(kdiff4_protocol::Document::B)), "B");
        assert_eq!(mark_letter(Mark::Modified), "M");
    }

    #[test]
    fn caret_row_prefers_the_void_row() {
        let rows = Rows::PerLine(5);
        let cursor = Cursor::at(Position { line: 3, column: 0 });
        assert_eq!(caret_row(rows, Caret { cursor, void_row: None }), 3);
        assert_eq!(caret_row(rows, Caret { cursor, void_row: Some(1) }), 1);
    }

    #[test]
    fn whitespace_characters_are_classified() {
        assert_eq!(Whitespace::of(' '), Some(Whitespace::Space));
        assert_eq!(Whitespace::of('\t'), Some(Whitespace::Tab));
        assert_eq!(Whitespace::of('\n'), Some(Whitespace::LineFeed));
        assert_eq!(Whitespace::of('\r'), Some(Whitespace::CarriageReturn));
        assert_eq!(Whitespace::of('\u{a0}'), Some(Whitespace::Other));
        assert_eq!(Whitespace::of('\u{3000}'), Some(Whitespace::Other));
        assert_eq!(Whitespace::of('x'), None);
    }

    #[test]
    fn each_kind_follows_its_toggle_and_the_master_switch() {
        let all = WhitespaceConfig::default();
        let kinds = [Whitespace::Space, Whitespace::Tab, Whitespace::LineFeed, Whitespace::CarriageReturn, Whitespace::Other];
        assert!(kinds.iter().all(|kind| kind.is_shown(&all)));
        let off = WhitespaceConfig { render: false, ..all.clone() };
        assert!(kinds.iter().all(|kind| !kind.is_shown(&off)));
        let no_tabs = WhitespaceConfig { tabs: false, ..all.clone() };
        assert!(!Whitespace::Tab.is_shown(&no_tabs));
        assert!(Whitespace::Space.is_shown(&no_tabs));
    }

    #[test]
    fn terminators_are_marked_per_line() {
        let text = "a\r\nb\nc\rd";
        let ranges = [0..1, 3..4, 5..6, 7..8];
        let lines = Lines { text, ranges: &ranges };
        let all = WhitespaceConfig::default();
        assert_eq!(shown_terminator(lines, 0, &all), [Whitespace::CarriageReturn, Whitespace::LineFeed]);
        assert_eq!(shown_terminator(lines, 1, &all), [Whitespace::LineFeed]);
        assert_eq!(shown_terminator(lines, 2, &all), [Whitespace::CarriageReturn]);
        assert_eq!(shown_terminator(lines, 3, &all), []);
        let no_line_feeds = WhitespaceConfig { line_feeds: false, ..all.clone() };
        assert_eq!(shown_terminator(lines, 0, &no_line_feeds), [Whitespace::CarriageReturn]);
        let off = WhitespaceConfig { render: false, ..all };
        assert_eq!(shown_terminator(lines, 0, &off), []);
    }


    #[test]
    fn row_galley_cache_reuses_arc_and_invalidates_on_text_style_font_and_palette_changes() {
        use kdiff4_protocol::SyntaxKind;

        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = TextStyle::Monospace.resolve(ui.style());
            let ppp = ui.ctx().pixels_per_point().to_bits();
            let mut cache = RowGalleyCache::default();
            let syntax = [SyntaxSpan { range: 0..2, kind: SyntaxKind::Keyword }];
            let segs = [(3..6, CharStyle::Red)];

            let g1 = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &segs, &syntax, &font_id, &LIGHT);
            assert_eq!(cache.misses, 1);
            let g2 = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &segs, &syntax, &font_id, &LIGHT);
            assert_eq!(cache.misses, 1, "identical inputs must hit the cached Galley");
            assert!(Arc::ptr_eq(&g1, &g2));

            let g_text = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn bar()", &segs, &syntax, &font_id, &LIGHT);
            assert_eq!(cache.misses, 2, "changed text must miss");
            assert!(!Arc::ptr_eq(&g1, &g_text));

            let g_segs = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &[], &syntax, &font_id, &LIGHT);
            assert_eq!(cache.misses, 3, "changed char-diff segments must miss");
            assert!(!Arc::ptr_eq(&g1, &g_segs));

            let g_syntax = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &segs, &[], &font_id, &LIGHT);
            assert_eq!(cache.misses, 4, "changed syntax spans must miss");
            assert!(!Arc::ptr_eq(&g1, &g_syntax));

            let g_palette = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &segs, &syntax, &font_id, &DARK);
            assert_eq!(cache.misses, 5, "changed palette must miss");
            assert!(!Arc::ptr_eq(&g1, &g_palette));

            invalidate_font_cache(ui.ctx());
            let _ = cache.get_or_insert(ui, font_generation(ui.ctx()), ppp, "fn foo()", &segs, &syntax, &font_id, &LIGHT);
            assert_eq!(cache.misses, 6, "font cache invalidation must miss");
        });
        output.textures_delta.clear();
    }


    #[test]
    fn row_galley_cache_evicts_oldest_entries_beyond_limit() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = TextStyle::Monospace.resolve(ui.style());
            let ppp = ui.ctx().pixels_per_point().to_bits();
            let mut cache = RowGalleyCache::default();
            let total = MAX_GALLEY_CACHE_ENTRIES + 50;
            let mut newest = None;
            for i in 0..total {
                let text = format!("line-{i}");
                newest = Some(cache.get_or_insert(ui, 0, ppp, &text, &[], &[], &font_id, &LIGHT));
            }
            assert!(cache.entries.len() <= MAX_GALLEY_CACHE_ENTRIES, "cache stayed bounded at {}", cache.entries.len());
            let last_text = format!("line-{}", total - 1);
            let misses_before = cache.misses;
            let hit = cache.get_or_insert(ui, 0, ppp, &last_text, &[], &[], &font_id, &LIGHT);
            assert_eq!(cache.misses, misses_before);
            assert!(Arc::ptr_eq(&newest.unwrap(), &hit), "newest entry remained cached after eviction");
        });
        output.textures_delta.clear();
    }


    #[test]
    fn alignment_geometry_cache_reuses_geometry_and_invalidates_on_marks_and_row_map_changes() {
        use crate::rows::RowMap;
        use kdiff4_protocol::{Document, MarkStatus};

        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let rows_a = RowMap::from_rows((0..10).map(|line| PaneRow { line: Some(line), ..PaneRow::default() }).collect());
            let marks = vec![AlignmentMark {
                document: Document::A,
                number: 1,
                lines: 1..4,
                status: MarkStatus::Applied,
                replaced_by: None,
                heuristic: false,
            }];

            let first = cached_alignment_geometry(ui, "pane_a", &marks, Rows::Mapped(&rows_a), 10, true);
            let second = cached_alignment_geometry(ui, "pane_a", &marks, Rows::Mapped(&rows_a), 10, true);
            assert!(Arc::ptr_eq(&first, &second), "unchanged marks and RowMap must hit the cache");

            let folded = rows_a.folded(&[1..4]);
            let after_fold = cached_alignment_geometry(ui, "pane_a", &marks, Rows::Mapped(&folded), 10, true);
            assert!(!Arc::ptr_eq(&first, &after_fold), "folded RowMap must invalidate cached geometry");

            let mut moved_marks = marks.clone();
            moved_marks[0].lines = 2..5;
            let after_move = cached_alignment_geometry(ui, "pane_a", &moved_marks, Rows::Mapped(&rows_a), 10, true);
            assert!(!Arc::ptr_eq(&first, &after_move), "changed marks must invalidate cached geometry");
        });
        output.textures_delta.clear();
    }


    #[test]
    fn rendering_many_rows_and_voids_batches_into_a_few_clipped_primitives() {
        let mut text = String::new();
        let mut map_rows = Vec::new();
        let mut line_index = 0usize;
        for row in 0..60 {
            let is_void = (5..15).contains(&row) || (25..28).contains(&row) || (40..50).contains(&row);
            if is_void {
                map_rows.push(PaneRow {
                    region: Some(row / 10),
                    boxed: true,
                    block: Some(Block { index: row / 10, origin: Some(Mark::Source(Document::A)), style: Some(CharStyle::Red) }),
                    ..PaneRow::default()
                });
            } else {
                text.push_str(&format!("fn row_{row}(x: i32) {{ return x + 1; }}\n"));
                map_rows.push(PaneRow {
                    line: Some(line_index),
                    region: Some(row / 10),
                    boxed: row % 2 == 0,
                    block: (row % 2 == 0).then_some(Block { index: row / 10, origin: Some(Mark::Source(Document::A)), style: None }),
                    folded: row == 2,
                    ..PaneRow::default()
                });
                line_index += 1;
            }
        }
        let ranges = editing::editor_lines(&text);
        let map = RowMap::from_rows(map_rows);
        let mut folds = Folds::default();
        folds.set_ranges(vec![1..4, 10..20]);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 900.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let lines = Lines { text: &text, ranges: &ranges };
            let style = ViewStyle {
                current_region: Some(1),
                current_region_color: Color32::from_rgba_unmultiplied(100, 100, 200, 40),
                alignment_color: Some(Color32::BLUE),
                ..style(true, MarginKind::Gutters)
            };
            let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
            show(ui, "batch_pane", lines, Rows::Mapped(&map), None, None, false, Some(0.0), None, &style, marks, None, Some(&folds), None, None);
        });
        let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
        output.textures_delta.clear();
        assert!(primitives.len() <= 8, "expected <= 8 clipped primitives for one pane, got {}", primitives.len());
    }


    #[test]
    fn paint_void_clips_segments_analytically_without_adding_clip_rects() {
        let ctx = egui::Context::default();
        let clip = Rect::from_min_max(pos2(20.0, 20.0), pos2(120.0, 80.0));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter().with_clip_rect(clip);
            paint_void(&painter, Rect::from_min_max(pos2(0.0, 0.0), pos2(200.0, 50.0)), &LIGHT, Some(Document::B));
            paint_void(&painter, Rect::from_min_max(pos2(30.0, 50.0), pos2(180.0, 120.0)), &LIGHT, Some(Document::B));
            paint_void(&painter, Rect::from_min_max(pos2(300.0, 300.0), pos2(400.0, 400.0)), &LIGHT, Some(Document::B));
        });
        assert!(output.shapes.iter().all(|clipped| clipped.clip_rect == clip));
        for clipped in &output.shapes {
            if let Shape::LineSegment { points, .. } = &clipped.shape {
                for point in points {
                    assert!(
                        point.x >= clip.left() - 0.01 && point.x <= clip.right() + 0.01 && point.y >= clip.top() - 0.01 && point.y <= clip.bottom() + 0.01,
                        "segment endpoint {point:?} escaped clip {clip:?}"
                    );
                }
            }
        }
        let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
        output.textures_delta.clear();
        assert_eq!(primitives.len(), 1);
    }


    #[test]
    fn paint_whitespace_skips_offscreen_glyphs_on_long_lines() {
        let ctx = egui::Context::default();
        let text = " ".repeat(400);
        let clip = Rect::from_min_max(pos2(100.0, 0.0), pos2(200.0, 20.0));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = TextStyle::Monospace.resolve(ui.style());
            let galley = ui.painter().layout_no_wrap(text.clone(), font_id, PLAIN);
            let painter = ui.painter().with_clip_rect(clip);
            let style = style(true, MarginKind::Nothing);
            paint_whitespace(&painter, &text, &[], &galley, 0.0, Rect::from_min_max(pos2(0.0, 0.0), pos2(4000.0, 20.0)), 8.0, &style);
        });
        output.textures_delta.clear();
        assert!(output.shapes.len() < 40, "expected off-screen whitespace to be culled, got {} shapes", output.shapes.len());
        assert!(!output.shapes.is_empty(), "visible whitespace marks should still be emitted");
    }


    #[test]
    fn margin_glyphs_cache_reuses_digits_and_invalidates_on_font_or_palette_change() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = TextStyle::Monospace.resolve(ui.style());
            let g1 = cached_margin_glyphs(ui, &font_id, &LIGHT);
            let g2 = cached_margin_glyphs(ui, &font_id, &LIGHT);
            assert!(Arc::ptr_eq(&g1, &g2));

            let g_dark = cached_margin_glyphs(ui, &font_id, &DARK);
            assert!(!Arc::ptr_eq(&g1, &g_dark));

            invalidate_font_cache(ui.ctx());
            let g_font = cached_margin_glyphs(ui, &font_id, &DARK);
            assert!(!Arc::ptr_eq(&g_dark, &g_font));
        });
        output.textures_delta.clear();
    }


    #[test]
    fn reveal_offset_with_sticky_keeps_caret_below_overlay_and_leaves_outer_headers() {
        assert_eq!(reveal_offset_with_sticky(5, 10.0, 100.0, 50.0, 20.0, 2), Some(30.0));
        assert_eq!(reveal_offset_with_sticky(7, 10.0, 100.0, 50.0, 20.0, 2), None);
        assert_eq!(reveal_offset_with_sticky(15, 10.0, 100.0, 50.0, 20.0, 2), Some(60.0));
        assert_eq!(reveal_offset_with_sticky(1, 10.0, 100.0, 50.0, 20.0, 5), Some(0.0));
    }


    #[test]
    fn viewport_shows_rejects_rows_under_sticky_overlay() {
        let viewport = Viewport {
            offset: 100.0,
            height: 100.0,
            row_height: 10.0,
            content_height: 500.0,
            sticky_height: 20.0,
        };
        assert!(!viewport.shows(10..11));
        assert!(!viewport.shows(11..12));
        assert!(viewport.shows(12..13));
    }


    #[test]
    fn scrolled_pane_paints_sticky_source_lines_and_handles_click_without_hitting_hidden_rows() {
        struct StickyTest {
            scopes: StickyScopes,
            syntax: LineSyntaxSpans,
            max_lines: usize,
            offset: f32,
            action: Option<PointerAction>,
            row_height: f32,
            origin: Pos2,
        }
        let text: String = (0..40)
            .map(|line| match line {
                0 => "struct Outer {\n".to_string(),
                5 => "    fn inner() {\n".to_string(),
                _ => format!("        let v{line} = {line};\n"),
            })
            .collect();
        let ranges = editing::editor_lines(&text);
        let mut scopes = StickyScopes::default();
        scopes.set_ranges(vec![0..40, 5..35]);
        let mut syntax_lines = vec![Vec::new(); 40];
        syntax_lines[0] = vec![SyntaxSpan { range: 0..6, kind: kdiff4_protocol::SyntaxKind::Keyword }];
        let syntax = LineSyntaxSpans { lines: syntax_lines };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(vec2(500.0, 200.0))
            .with_accessibility_check(false)
            .build_ui_state(
                |ui, test: &mut StickyTest| {
                    let lines = Lines { text: &text, ranges: &ranges };
                    let mut st = style(true, MarginKind::Gutters);
                    st.sticky_headers_max_lines = test.max_lines;
                    let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
                    test.origin = ui.cursor().min;
                    test.row_height = row_height(ui);
                    let response = show(ui, "sticky_pane", lines, Rows::PerLine(lines.count()), None, None, false, Some(test.offset), None, &st, marks, None, None, Some(&test.syntax), Some(&test.scopes));
                    test.action = response.pointer.or(test.action.take());
                },
                StickyTest {
                    scopes,
                    syntax,
                    max_lines: 3,
                    offset: 160.0,
                    action: None,
                    row_height: 0.0,
                    origin: Pos2::ZERO,
                },
            );
        harness.run_steps(2);
        let row_h = harness.state().row_height;
        let origin = harness.state().origin;
        // Clicking inside slot 1 (inner fn at line 5) emits JumpToLine { line: 5, sticky_slot: 1 }.
        let target = pos2(origin.x + 80.0, origin.y + row_h * 1.5);
        harness.hover_at(target);
        harness.run_steps(2);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(1);
        }
        assert_eq!(harness.state().action, Some(PointerAction::JumpToLine { line: 5, sticky_slot: 1 }));
    }


    #[test]
    fn sticky_headers_disabled_or_at_top_paint_no_overlay_separator() {
        let text: String = (0..40).map(|line| format!("line {line}\n")).collect();
        let ranges = editing::editor_lines(&text);
        let mut scopes = StickyScopes::default();
        scopes.set_ranges(vec![0..40, 5..35]);
        let texts_for = |offset: f32, max_lines: usize| {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let lines = Lines { text: &text, ranges: &ranges };
                let mut st = style(true, MarginKind::Nothing);
                st.sticky_headers_max_lines = max_lines;
                let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
                show(ui, "sticky_check", lines, Rows::PerLine(lines.count()), None, None, false, Some(offset), None, &st, marks, None, None, None, Some(&scopes));
            });
            output.textures_delta.clear();
            output
                .shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    Shape::Text(text) => Some(text.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(!texts_for(0.0, 3).iter().any(|t| t == "line 0") || texts_for(0.0, 3).iter().filter(|t| *t == "line 0").count() == 1);
        assert!(texts_for(200.0, 3).iter().any(|t| t == "line 0"), "outer sticky line should be painted when scrolled");
        assert!(texts_for(200.0, 3).iter().any(|t| t == "line 5"), "inner sticky line should be painted when scrolled");
        assert!(!texts_for(200.0, 0).iter().any(|t| t == "line 0"), "disabled sticky headers must not paint line 0");
    }


    #[test]
    fn scrolled_pane_paints_no_scroll_edge_fade_gradient() {
        fn has_mesh(shape: &Shape) -> bool {
            match shape {
                Shape::Mesh(_) => true,
                Shape::Vec(shapes) => shapes.iter().any(has_mesh),
                _ => false,
            }
        }
        let text: String = (0..40).map(|line| format!("line {line}\n")).collect();
        let ranges = editing::editor_lines(&text);
        let mut scopes = StickyScopes::default();
        scopes.set_ranges(vec![0..40, 5..35]);
        for max_lines in [3, 0] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::Frame::new().fill(LIGHT.pane_bg).show(ui, |ui| {
                    let lines = Lines { text: &text, ranges: &ranges };
                    let mut st = style(true, MarginKind::Nothing);
                    st.sticky_headers_max_lines = max_lines;
                    let marks = PaneMarks { marks: &[], highest: 0, insets: &[] };
                    show(ui, "no_fade_check", lines, Rows::PerLine(lines.count()), None, None, false, Some(200.0), None, &st, marks, None, None, None, Some(&scopes));
                });
            });
            output.textures_delta.clear();
            assert!(
                !output.shapes.iter().any(|clipped| has_mesh(&clipped.shape)),
                "expected no scroll-edge fade mesh when max_lines={max_lines}"
            );
        }
    }
}
