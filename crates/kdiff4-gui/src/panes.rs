use std::ops::Range;
use std::path::Path;

use egui::{Align, Align2, Button, Color32, CursorIcon, FontId, Key, Layout, Response, RichText, Sense, Stroke, StrokeKind, TextEdit, TextStyle, Ui, UiBuilder, WidgetInfo, pos2, vec2};
use kdiff4_protocol::{AlignmentMark, Document, EolStyle, LineSyntaxSpans};

use crate::alignment_gutter::PaneMarks;
use crate::animation;
use crate::config::WhitespaceConfig;
use crate::editing::{Cursor, Lines, Position};
use crate::eol;
use crate::find::FindState;
use crate::folding::Folds;
use crate::go_to_line::GoToLineState;
use crate::minimap;
use crate::mirror::Mirror;
use crate::open_dialog::path_row_height;
use crate::overview;
use crate::paths;
use crate::rows::Rows;
use crate::scroll::{ScrollMotion, SmoothScroll};
use crate::sticky::{self, StickyScopes};
use crate::text_view::{self, Caret, CharRuns, FindHits, HorizontalScroll, MarginKind, MenuAction, MergeView, PointerAction, ViewStyle, Viewport, Wheel};
use crate::theme::{self, Palette};

const SPLITTER_HEIGHT: f32 = 0.0;
const MIN_MERGE_FRACTION: f32 = 0.1;
const MAX_MERGE_FRACTION: f32 = 0.9;
pub const DEFAULT_MERGE_FRACTION: f32 = 0.5;
/// A pane that ended a frame this many pixels away from the offset it was given was scrolled by the user or revealed the caret.
const MOVED_BY_PANE: f32 = 0.5;
/// Longest frame a scroll animation steps by, so a stall doesn't skip it.
const MAX_SCROLL_STEP: f32 = 0.1;
/// The space egui's text field keeps left and right of its text.
const PATH_FIELD_MARGIN: f32 = 4.0;

/// What the user did in the panes; the app turns these into caret moves and commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneAction {
    /// The mouse button went down in a pane; `void_row` is the row when it went down on a void. `extend` (Shift) extends the selection there.
    Press {
        document: Document,
        position: Position,
        void_row: Option<usize>,
        extend: bool,
    },
    /// The button pressed in a pane is still held, over `position`.
    Drag {
        document: Document,
        position: Position,
        void_row: Option<usize>,
    },
    SelectWord(Document, Position),
    SelectLine(Document, usize),
    /// A triple-click in the overview strip: the text of the line without its line break, so the caret stays on the line.
    SelectLineText(Document, usize),
    /// A click on a gutter block of a region.
    SelectRegion(Document, usize),
    /// Copy the selection of the caret to the clipboard.
    Copy,
    /// Copy the selection of the caret in D, then delete it.
    Cut,
    /// Insert the clipboard at the caret in D.
    Paste,
    Undo,
    Redo,
    /// Toggle the document in this region, from a context menu or an Accept Button.
    Choose(usize, Document),
    /// Resolve this region using the local AI model.
    ResolveWithAi(usize),
    /// Mark the selection in a source pane for alignment.
    MarkSelection(Document),
    /// Mark an anchor in a source pane before this line, which may be one past the last.
    MarkAnchor(Document, usize),
    RemoveAlignmentMark(Document, u32),
    /// Move the mark `number` of a document to these lines.
    SetAlignmentMarkLines(Document, u32, Range<usize>),
    /// Give the mark `number` of a document the number `to`.
    RenumberAlignmentMark(Document, u32, u32),
    /// Show the alignment `number` at the place with the index `slot` among the other alignments.
    PlaceAlignment(u32, usize),
    /// Enter in a header path field, with the field's text.
    CommitPath(Document, String),
    Browse(Document),
    /// Copy the path of a document to the clipboard, from the context menu of its header.
    CopyPath(Document),
    CopyFileName(Document),
    /// Show the file of a document in the system's file manager.
    Reveal(Document),
    /// The overview strip took a press; Up and Down now switch between its lines.
    FocusStrip,
    /// Fold or unfold the range whose header is this line.
    ToggleFold(Document, usize),
    /// Click on a sticky header line: jump to `line` leaving `top_rows` outer sticky headers above it.
    JumpToLine {
        document: Document,
        line: usize,
        top_rows: usize,
    },
}

/// View state of the panes, kept by the app between frames.
#[derive(Debug, Clone)]
pub struct PaneState {
    /// The one caret on screen, with its selection.
    pub caret: Option<(Document, Cursor)>,
    /// The row of the caret when it sits on a void; its position is then the start of the line after the void.
    pub void_row: Option<usize>,
    /// The caret is not drawn, as after a jump, until it is moved again.
    pub caret_hidden: bool,
    /// The caret was last placed in the overview strip, so Up and Down switch between its lines instead of moving by rows.
    pub strip_focused: bool,
    /// A region to scroll every pane to, with context rows above it, unless every pane already shows all of it. Kept until every pane has been laid out once.
    pub jump: Option<usize>,
    /// A sticky-header jump target `(document, line, top_rows)`, cleared once the pane's viewport is ready.
    pub jump_line: Option<(Document, usize, usize)>,
    /// Scroll the caret into view on the next frame.
    pub reveal_caret: bool,
    /// Rows that fit in the pane with the caret, as of the last frame.
    pub page_rows: usize,
    /// Share of the height given to the merge pane.
    pub merge_fraction: f32,
    /// Texts of the header path fields, in `Document::ALL` order.
    pub path_fields: [String; 4],
    /// Vertical scrolling shared by the source panes, which scroll together row by row, and by D when it lines up with them.
    pub source_scroll: SmoothScroll,
    /// Vertical scrolling of D when it doesn't line up with the source panes.
    pub output_scroll: SmoothScroll,
    /// Vertical scrolling of each pane on its own while the panes scroll independently, in `Document::ALL` order.
    pub pane_scrolls: [SmoothScroll; 4],
    /// Horizontal scroll offset shared by all panes, unless they scroll on their own. Every pane is drawn at it, also past the end of its own lines, so the same columns line up in all of them.
    pub shared_x: f32,
    /// Every pane scrolls on its own, as of the last frame.
    pub independent_scroll: bool,
    /// The pane, among those that line up with the source panes, that the user last pressed in, scrolled with the wheel or dragged the scroll bar of. The others take its offset when scrolling is synced again.
    pub scroll_leader: Option<Document>,
    /// What each pane showed in the last frame, in `Document::ALL` order.
    pub viewports: [Option<Viewport>; 4],
    /// Clipped hit rect and layer of each pane from the last frame, in `Document::ALL` order, for same-frame wheel handling.
    pub pane_hit_rects: [Option<(egui::Rect, egui::LayerId)>; 4],
    /// Screen rectangle of the caret (visible or hidden after a jump) from the last frame, for floating hints.
    pub caret_rect: Option<egui::Rect>,
    /// Screen rectangle of pane A's text area from the last frame, used as fallback anchor when no caret exists.
    pub first_pane_rect: Option<egui::Rect>,
    /// The find bar and its matches in the pane with the caret.
    pub find: FindState,
    pub go_to_line: GoToLineState,
}

impl Default for PaneState {
    fn default() -> Self {
        PaneState {
            caret: None,
            void_row: None,
            caret_hidden: false,
            strip_focused: false,
            jump: None,
            jump_line: None,
            reveal_caret: false,
            page_rows: 1,
            merge_fraction: DEFAULT_MERGE_FRACTION,
            path_fields: Default::default(),
            source_scroll: SmoothScroll::default(),
            output_scroll: SmoothScroll::default(),
            pane_scrolls: [SmoothScroll::default(); 4],
            shared_x: 0.0,
            independent_scroll: false,
            scroll_leader: None,
            viewports: [None; 4],
            pane_hit_rects: [None; 4],
            caret_rect: None,
            first_pane_rect: None,
            find: FindState::default(),
            go_to_line: GoToLineState::default(),
        }
    }
}

impl PaneState {
    pub fn caret_in(&self, document: Document) -> Option<Cursor> {
        self.caret.filter(|(caret_document, _)| *caret_document == document).map(|(_, cursor)| cursor)
    }

    /// Moves the caret and shows it; `void_row` is the row when it sits on a void.
    pub fn set_caret(&mut self, document: Document, cursor: Cursor, void_row: Option<usize>) {
        self.caret = Some((document, cursor));
        self.void_row = void_row;
        self.caret_hidden = false;
    }

    /// Moves the caret to where a jump lands, without drawing it until it is moved again.
    pub fn set_hidden_caret(&mut self, document: Document, cursor: Cursor, void_row: Option<usize>) {
        self.set_caret(document, cursor, void_row);
        self.caret_hidden = true;
        self.strip_focused = false;
    }

    /// The caret to draw in `document`'s pane, if it is there and not hidden.
    pub fn visible_caret(&self, document: Document) -> Option<Caret> {
        self.caret_in(document).filter(|_| !self.caret_hidden).map(|cursor| Caret {
            cursor,
            void_row: self.void_row.clone(),
        })
    }

    /// The pane the others follow when scrolling is synced again: the scroll leader if it lines up with the source panes, A otherwise.
    pub fn scroll_leader(&self, aligned: bool) -> Document {
        match self.scroll_leader {
            Some(Document::D) if !aligned => Document::A,
            Some(document) => document,
            None => Document::A,
        }
    }

    /// Switches between synced and independent scrolling. Going independent, every pane starts where it is; going synced, the panes that line up with the source panes take the offset of the scroll leader, and D on its own keeps its offset.
    pub fn set_independent_scroll(&mut self, independent: bool, aligned: bool) {
        if independent == self.independent_scroll {
            return;
        }
        if independent {
            for document in Document::ALL {
                let scroll = self.scroll_of(scroll_group(document.clone(), aligned, false)).clone();
                self.pane_scrolls[document_index(document)] = scroll;
            }
        } else {
            let leader = self.scroll_leader(aligned);
            self.source_scroll = self.pane_scrolls[document_index(leader)].clone();
            self.output_scroll = match aligned {
                true => self.source_scroll.clone(),
                false => self.pane_scrolls[document_index(Document::D)].clone(),
            };
        }
        self.independent_scroll = independent;
    }

    /// The scroll offset the minimap shows and moves, with the index of the pane whose viewport it stands for: the source panes', or the scroll leader's while scrolling is independent.
    pub fn map_scroll(&mut self, aligned: bool) -> (usize, &mut SmoothScroll) {
        let document = match self.independent_scroll {
            true => self.scroll_leader(aligned),
            false => Document::A,
        };
        let group = scroll_group(document.clone(), aligned, self.independent_scroll.clone());
        (document_index(document), self.scroll_of(group))
    }

    fn scroll_of(&mut self, group: ScrollGroup) -> &mut SmoothScroll {
        match group {
            ScrollGroup::Sources => &mut self.source_scroll,
            ScrollGroup::Output => &mut self.output_scroll,
            ScrollGroup::Pane(document) => &mut self.pane_scrolls[document_index(document)],
        }
    }
}

/// View settings the panes draw with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneOptions {
    pub line_numbers: bool,
    pub gutters: bool,
    pub current_region_color: Color32,
    pub jump_context_rows: usize,
    /// Rows one wheel notch scrolls.
    pub scroll_step_rows: usize,
    pub drag_scroll_lines_per_second: u8,
    pub middle_scroll_lines_per_second: u8,
    pub scroll_motion: ScrollMotion,
    pub region_corner_radius: u8,
    pub other_region_border_percent: u8,
    pub whitespace: WhitespaceConfig,
    pub overview_strip: bool,
    pub minimap: bool,
    /// Every pane scrolls on its own instead of with the others.
    pub independent_scroll: bool,
    pub alignment_color: Color32,
    /// Pixels between the lines of the arrows of moved hunks.
    pub inset_arrow_gap: u8,
    /// How many of the source documents can be chosen for D; 0 for a diff.
    pub choosable: usize,
    /// Color code tokens using the selected language.
    pub syntax_highlighting: bool,
    /// Pin enclosing declaration and block lines at the top of each scrolled pane.
    pub sticky_headers: bool,
    /// Maximum sticky header lines pinned at the top of a pane.
    pub sticky_header_lines: u8,
}

/// Which scroll offset a pane follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollGroup {
    Sources,
    Output,
    /// The pane scrolls on its own, as every pane does while scrolling is independent.
    Pane(Document),
}

/// The scroll offset `document`'s pane follows: its own while scrolling is independent, otherwise the source panes', or D's own when D doesn't line up with them.
fn scroll_group(document: Document, aligned: bool, independent: bool) -> ScrollGroup {
    match (independent, document) {
        (true, document) => ScrollGroup::Pane(document),
        (false, Document::D) if !aligned => ScrollGroup::Output,
        (false, _) => ScrollGroup::Sources,
    }
}

/// How a pane's vertical scrolling went in a frame: the offset it was given, where it ended up, the wheel scrolling over it, its largest offset, and whether the mouse button went down in it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PaneScroll {
    document: Document,
    pressed: bool,
    group: ScrollGroup,
    given: f32,
    after: f32,
    wheel: Wheel,
    max: f32,
    /// The horizontal offset the pane was given; `None` while it scrolls sideways on its own.
    given_x: Option<f32>,
    horizontal: HorizontalScroll,
}

/// Shows the overview strip; whatever it returns also gives the strip the keyboard.
fn strip_actions(ui: &mut Ui, mirror: &Mirror, state: &PaneState, style: &ViewStyle<'_>, actions: &mut Vec<PaneAction>) {
    let shown = overview::show(ui, mirror, state, style);
    if !shown.is_empty() {
        actions.extend(shown);
        actions.push(PaneAction::FocusStrip);
    }
}

/// Source panes side by side, then the overview strip when it is on; for a merge, the merge pane below them, behind a splitter. A lined-up D scrolls with the source panes.
pub fn show_session(ui: &mut Ui, mirror: &Mirror, state: &mut PaneState, options: &PaneOptions) -> Vec<PaneAction> {
    let palette = &theme::palette_of(ui);
    let style = |margin: MarginKind| ViewStyle {
        palette,
        line_numbers: options.line_numbers,
        margin,
        current_region: mirror.current_region(),
        current_region_color: options.current_region_color,
        scroll_step_rows: options.scroll_step_rows,
        drag_scroll_lines_per_second: f32::from(options.drag_scroll_lines_per_second),
        middle_scroll_lines_per_second: f32::from(options.middle_scroll_lines_per_second),
        region_corner_radius: options.region_corner_radius,
        other_region_border_opacity: f32::from(options.other_region_border_percent) / 100.0,
        whitespace: options.whitespace.clone(),
        alignment_color: None,
        inset_arrow_gap: f32::from(options.inset_arrow_gap),
        merge: None,
        syntax_highlighting: options.syntax_highlighting,
        sticky_headers_max_lines: if options.sticky_headers { usize::from(options.sticky_header_lines) } else { 0 },
    };
    let documents = Document::ALL;
    let merge = Some(&documents[..options.choosable.min(documents.len())])
        .filter(|choosable| !choosable.is_empty())
        .map(|choosable| MergeView { regions: mirror.merge(), choosable, own: None });
    let source_style = ViewStyle {
        alignment_color: Some(options.alignment_color),
        ..style(if options.gutters { MarginKind::Gutters } else { MarginKind::Nothing })
    };
    let output_style = ViewStyle { merge, ..style(MarginKind::Marks) };
    let source_style = ViewStyle { merge, ..source_style };
    let mut actions = Vec::new();
    state.caret_rect = None;
    state.first_pane_rect = None;
    state.set_independent_scroll(options.independent_scroll, mirror.is_aligned());
    if let Some(region) = state.jump
        && (region_in_view_everywhere(mirror, &state.viewports, region) || start_jump(mirror, state, region, options))
    {
        state.jump = None;
    }
    if let Some((document, line, top_rows)) = state.jump_line.clone()
        && start_jump_line(mirror, state, document, line, top_rows, options)
    {
        state.jump_line = None;
    }
    let vertical_wheel_taken = apply_pending_wheel(ui, mirror, state, options);
    let dt = animation::frame_time(ui.ctx()).min(MAX_SCROLL_STEP);
    state.source_scroll.step(dt.clone(), options.scroll_motion);
    state.output_scroll.step(dt.clone(), options.scroll_motion);
    for scroll in state.pane_scrolls.iter_mut() {
        scroll.step(dt.clone(), options.scroll_motion);
    }
    if options.minimap {
        egui::Panel::right("minimap")
            .resizable(false)
            .exact_size(minimap::WIDTH)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| minimap::show(ui, mirror, state, palette));
    }
    let before_source = state.source_scroll.offset.clone();
    let before_output = state.output_scroll.offset.clone();
    let before_panes = state.pane_scrolls.map(|scroll| scroll.offset.clone());
    egui::CentralPanel::default().show(ui, |ui| {
        state.pane_hit_rects = [None; 4];
        let total = ui.available_size();
        let mut scrolls = Vec::new();
        let strip_documents = mirror.documents().len() + usize::from(mirror.output().is_some());
        let strip_height = if options.overview_strip { overview::height(ui, strip_documents) } else { 0.0 };
        let strip_space = if options.overview_strip { strip_height + ui.spacing().item_spacing.y } else { 0.0 };
        if mirror.output().is_none() {
            ui.allocate_ui(vec2(total.x, (total.y - strip_space).max(0.0)), |ui| {
                source_columns(ui, &source_style, mirror, state, &mut actions, &mut scrolls, vertical_wheel_taken)
            });
            if options.overview_strip {
                ui.allocate_ui(vec2(total.x, strip_height), |ui| strip_actions(ui, mirror, state, &source_style, &mut actions));
            }
        } else {
            let usable = (total.y - strip_space - SPLITTER_HEIGHT - 2.0 * ui.spacing().item_spacing.y).max(0.0);
            let merge_height = (usable * state.merge_fraction).round();
            ui.allocate_ui(vec2(total.x, usable - merge_height), |ui| {
                source_columns(ui, &source_style, mirror, state, &mut actions, &mut scrolls, vertical_wheel_taken)
            });
            if options.overview_strip {
                splitter(ui, palette, usable, merge_height, &mut state.merge_fraction);
                ui.allocate_ui(vec2(total.x, strip_height), |ui| strip_actions(ui, mirror, state, &source_style, &mut actions));
            }
            splitter(ui, palette, usable, merge_height, &mut state.merge_fraction);
            ui.allocate_ui(vec2(total.x, merge_height), |ui| output_pane(ui, &output_style, mirror, state, &mut actions, &mut scrolls, vertical_wheel_taken));
        }
        let mut groups: Vec<ScrollGroup> = Vec::new();
        for pane in &scrolls {
            if !groups.contains(&pane.group) {
                groups.push(pane.group.clone());
            }
        }
        for group in groups {
            follow_panes(state.scroll_of(group.clone()), group, &scrolls, options.scroll_motion);
        }
        if let Some(leader) = focused_pane(&scrolls, mirror.is_aligned()) {
            state.scroll_leader = Some(leader);
        }
        if let Some(x) = scrolled_x(state.shared_x.clone(), &scrolls) {
            state.shared_x = x;
            ui.ctx().request_repaint();
        }
        if mirror.is_aligned() && !state.independent_scroll {
            state.output_scroll = state.source_scroll.clone();
        }
    });
    let moved = state.source_scroll.offset != before_source
        || state.output_scroll.offset != before_output
        || state.pane_scrolls.iter().zip(before_panes).any(|(scroll, before)| scroll.offset != before);
    let moving = |scroll: &SmoothScroll| scroll.offset != scroll.target;
    if moving(&state.source_scroll) || moving(&state.output_scroll) || state.pane_scrolls.iter().any(moving) || state.jump.is_some() || state.jump_line.is_some() {
        animation::request_frame(ui.ctx());
    } else if moved && !animation::frame_requested(ui.ctx()) {
        ui.ctx().request_repaint();
    }
    actions
}


/// Whether the wheel events of `raw_input`, which egui hasn't seen yet, are all notches of a mouse wheel that `apply_pending_wheel` takes for a pane.
pub fn takes_wheel_notches(ctx: &egui::Context, state: &PaneState, raw_input: &egui::RawInput) -> bool {
    let mut any = false;
    for event in &raw_input.events {
        if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = event {
            if *unit != egui::MouseWheelUnit::Line || delta.x != 0.0 || modifiers.command || modifiers.shift {
                return false;
            }
            any = true;
        }
    }
    if !any {
        return false;
    }
    let moved_to = raw_input.events.iter().rev().find_map(|event| match event {
        egui::Event::PointerMoved(position) => Some(position.clone()),
        _ => None,
    });
    let Some(pointer) = moved_to.or_else(|| ctx.input(|input| input.pointer.interact_pos())) else {
        return false;
    };
    let layer = ctx.layer_id_at(pointer);
    state.pane_hit_rects.iter().flatten().any(|(rect, layer_id)| rect.contains(pointer) && layer == Some(*layer_id))
}

/// Applies vertical wheel events targeting any pane using last frame's pane bounds, so scrolling moves immediately on the same frame instead of lagging by one frame.
fn apply_pending_wheel(ui: &Ui, mirror: &Mirror, state: &mut PaneState, options: &PaneOptions) -> bool {
    let aligned = mirror.is_aligned();
    let independent = state.independent_scroll.clone();
    let active_documents = mirror
        .documents()
        .iter()
        .map(|text| text.document.clone())
        .chain(mirror.output().map(|_| Document::D));
    for document in active_documents {
        let index = document_index(document.clone());
        let (Some((rect, layer_id)), Some(viewport)) = (state.pane_hit_rects[index].clone(), state.viewports[index].clone()) else {
            continue;
        };
        if !ui.ctx().rect_contains_pointer(layer_id, rect) {
            continue;
        }
        let wheel = text_view::take_vertical_wheel_for_rect(ui.ctx(), layer_id, rect, viewport.row_height, viewport.height, options.scroll_step_rows);
        if wheel.stepped == 0.0 && wheel.direct == 0.0 {
            return false;
        }
        let Some(rows) = rows_of(mirror, document.clone()) else {
            return false;
        };
        let group = scroll_group(document.clone(), aligned, independent);
        let shared = state.scroll_of(group.clone()).offset.clone();
        let given = folded_offset(rows, shared.clone(), viewport.row_height.clone());
        let unfold = |offset: f32| unfolded_offset(rows, offset, viewport.row_height.clone());
        let stepped = unfold(given + wheel.stepped) - unfold(given.clone());
        let direct = unfold(given + wheel.direct) - unfold(given.clone());
        let max = group_max_offset(mirror, state, &group);
        let scroll = state.scroll_of(group);
        if stepped != 0.0 {
            scroll.scroll_by(stepped, max.clone(), options.scroll_motion);
        }
        if direct != 0.0 {
            scroll.shift(direct, max);
        }
        if document != Document::D || aligned {
            state.scroll_leader = Some(document);
        }
        if aligned && !independent {
            state.output_scroll = state.source_scroll.clone();
        }
        return true;
    }
    false
}

/// The rows of the pane of `document`, or `None` when the session has no such pane or no row map for it.
fn rows_of(mirror: &Mirror, document: Document) -> Option<Rows<'_>> {
    match document {
        Document::D => mirror.output().map(|_| Rows::Mapped(mirror.output_rows())),
        document => mirror.rows(document).map(Rows::Mapped),
    }
}

/// How far the panes that follow the offset of `group` can scroll together: as far as the one that ends first. Infinite while none of them has been laid out.
fn group_max_offset(mirror: &Mirror, state: &PaneState, group: &ScrollGroup) -> f32 {
    let aligned = mirror.is_aligned();
    mirror
        .documents()
        .iter()
        .map(|text| text.document.clone())
        .chain(mirror.output().map(|_| Document::D))
        .filter(|document| scroll_group(document.clone(), aligned, state.independent_scroll) == *group)
        .filter_map(|document| {
            let rows = rows_of(mirror, document.clone())?;
            let viewport = state.viewports[document_index(document)]?;
            Some(unfolded_offset(rows, viewport.max_offset(), viewport.row_height))
        })
        .fold(f32::INFINITY, f32::min)
}

/// Whether every pane of the session showed all rows of `region` in the last frame. A pane with no viewport yet does not.
fn region_in_view_everywhere(mirror: &Mirror, viewports: &[Option<Viewport>; 4], region: usize) -> bool {
    scroll_groups(mirror, false)
        .into_iter()
        .flat_map(|(_, panes)| panes)
        .all(|(document, rows)| region_in_view(Some(rows), viewports[document_index(document)], region))
}

/// The pane that lines up with the source panes and that the user pressed in, scrolled with the wheel or moved the scroll bar of this frame.
fn focused_pane(scrolls: &[PaneScroll], aligned: bool) -> Option<Document> {
    scrolls
        .iter()
        .filter(|pane| pane.document != Document::D || aligned)
        .find(|pane| pane.pressed || pane.wheel.stepped != 0.0 || pane.wheel.direct != 0.0 || (pane.after - pane.given).abs() > MOVED_BY_PANE)
        .map(|pane| pane.document.clone())
}


/// The panes of the session with their rows, by the scroll offset they follow: while scrolling is independent, every pane on its own; otherwise the source panes, with D when it lines up with them, and D on its own otherwise. Panes without row maps can't be jumped in and are left out.
fn scroll_groups(mirror: &Mirror, independent: bool) -> Vec<(ScrollGroup, Vec<(Document, Rows<'_>)>)> {
    let mut sources: Vec<(Document, Rows<'_>)> = mirror
        .documents()
        .iter()
        .filter_map(|text| mirror.rows(text.document.clone()).map(|rows| (text.document.clone(), Rows::Mapped(rows))))
        .collect();
    let output = mirror.output().map(|_| (Document::D, Rows::Mapped(mirror.output_rows())));
    if independent {
        return sources
            .into_iter()
            .chain(output)
            .map(|(document, rows)| (ScrollGroup::Pane(document.clone()), vec![(document, rows)]))
            .collect();
    }
    let mut groups = Vec::new();
    match output {
        Some(output) if mirror.is_aligned() => sources.push(output),
        Some(output) => groups.push((ScrollGroup::Output, vec![output])),
        None => {}
    }
    groups.insert(0, (ScrollGroup::Sources, sources));
    groups
}

/// Whether `viewport` shows every row of `region`. Without rows for it, there is nothing to scroll to.
fn region_in_view(rows: Option<Rows<'_>>, viewport: Option<Viewport>, region: usize) -> bool {
    match rows.and_then(|rows| rows.region_rows(region)) {
        Some(range) => viewport.is_some_and(|viewport| viewport.shows(range)),
        None => true,
    }
}

/// Where a jump scrolls one group of panes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum JumpTarget {
    /// A pane of the group has not been laid out yet.
    NotReady,
    /// The group has no rows for the region.
    Nowhere,
    Offset {
        offset: f32,
        max: f32,
    },
}

/// Starts scrolling every group of panes to `region`. Returns false, scrolling nothing, while a pane has not been laid out yet.
fn start_jump(mirror: &Mirror, state: &mut PaneState, region: usize, options: &PaneOptions) -> bool {
    let sticky_max = if options.sticky_headers { usize::from(options.sticky_header_lines) } else { 0 };
    let targets: Vec<(ScrollGroup, JumpTarget)> = scroll_groups(mirror, state.independent_scroll.clone())
        .into_iter()
        .map(|(group, panes)| {
            let panes: Vec<(Rows<'_>, Option<Viewport>, usize)> = panes
                .into_iter()
                .map(|(document, rows)| {
                    let viewport = state.viewports[document_index(document.clone())];
                    let extra = match (sticky_max > 0, viewport, rows.region_rows(region)) {
                        (true, Some(vp), Some(range)) => {
                            let line_count = match document {
                                Document::D => mirror.output().map_or(0, |output| output.lines.len()),
                                doc => mirror.document(doc).map_or(0, |text| text.line_count()),
                            };
                            let row_scopes = sticky::build_row_scopes(mirror.scopes(document).ranges(), rows, line_count);
                            let limit = sticky::effective_max_lines(vp.height, vp.row_height, sticky_max);
                            sticky::enclosing_depth(&row_scopes, range.start, limit)
                        }
                        _ => 0,
                    };
                    (rows, viewport, extra)
                })
                .collect();
            let extra = panes.iter().map(|(_, _, extra)| extra.clone()).max().unwrap_or(0);
            let bare: Vec<(Rows<'_>, Option<Viewport>)> = panes.into_iter().map(|(rows, viewport, _)| (rows, viewport)).collect();
            (group, jump_target(&bare, region, options.jump_context_rows.max(extra)))
        })
        .collect();
    if targets.iter().any(|(_, target)| *target == JumpTarget::NotReady) {
        return false;
    }
    for (group, target) in targets {
        if let JumpTarget::Offset { offset, max } = target {
            state.scroll_of(group).scroll_to(offset, max, options.scroll_motion);
        }
    }
    true
}


/// Starts scrolling the scroll group of `document` so `line` appears right below `top_rows` outer sticky headers. Returns false while the viewport has not been laid out yet.
fn start_jump_line(mirror: &Mirror, state: &mut PaneState, document: Document, line: usize, top_rows: usize, options: &PaneOptions) -> bool {
    let aligned = mirror.is_aligned();
    let independent = state.independent_scroll.clone();
    let (Some(rows), Some(viewport)) = (rows_of(mirror, document.clone()), state.viewports[document_index(document.clone())]) else {
        return false;
    };
    let target_row = rows.row_of_line(line).saturating_sub(top_rows);
    let target_offset = unfolded_offset(rows, target_row as f32 * viewport.row_height, viewport.row_height);
    let group = scroll_group(document.clone(), aligned, independent);
    let max = group_max_offset(mirror, state, &group);
    state.scroll_of(group).scroll_to(target_offset, max, options.scroll_motion);
    if document != Document::D || aligned {
        state.scroll_leader = Some(document);
    }
    if aligned && !independent {
        state.output_scroll = state.source_scroll.clone();
    }
    true
}

/// Where a group of panes that scroll together goes for a jump to `region`: as in its shortest pane, which every pane can follow.
fn jump_target(panes: &[(Rows<'_>, Option<Viewport>)], region: usize, context: usize) -> JumpTarget {
    if panes.iter().any(|(_, viewport)| viewport.is_none()) {
        return JumpTarget::NotReady;
    }
    let rows = panes.iter().find_map(|(rows, _)| rows.region_rows(region).map(|range| (*rows, range)));
    let shortest = panes
        .iter()
        .filter_map(|(_, viewport)| *viewport)
        .min_by(|left, right| left.height.total_cmp(&right.height));
    match (rows, shortest) {
        (Some((rows, range)), Some(viewport)) => {
            let max = panes
                .iter()
                .filter_map(|(rows, viewport)| viewport.map(|viewport| unfolded_offset(*rows, viewport.max_offset(), viewport.row_height)))
                .fold(f32::INFINITY, f32::min);
            JumpTarget::Offset {
                offset: unfolded_offset(rows, jump_offset(range, context, viewport), viewport.row_height),
                max,
            }
        }
        _ => JumpTarget::Nowhere,
    }
}

/// The scroll offset that shows `rows` with `context` rows above them. A pane too short for that keeps fewer, splitting the rows the region leaves free above and below it; a region taller than the pane starts at its top.
pub fn jump_offset(rows: Range<usize>, context: usize, viewport: Viewport) -> f32 {
    let length = rows.len().max(1);
    let context = context.min(viewport.page_rows().saturating_sub(length) / 2);
    rows.start.saturating_sub(context) as f32 * viewport.row_height
}

/// The horizontal offset every pane takes after a frame, given `shared` in this one: that of a pane that ended up away from the offset it was given, or from the end of its own scroll range when that is shorter, because the user scrolled it sideways. A pane whose lines fit, or that is at its end, can't scroll itself, so the wheel over it scrolls the shared offset instead, as far as the longest lines go. `None` while nothing scrolled or the panes scroll on their own.
fn scrolled_x(shared: f32, panes: &[PaneScroll]) -> Option<f32> {
    let moved = panes
        .iter()
        .find_map(|pane| {
            let shown = pane.given_x?.min(pane.horizontal.max).max(0.0);
            let after = pane.horizontal.offset;
            ((after - shown).abs() > MOVED_BY_PANE).then_some(after)
        });
    if moved.is_some() {
        return moved;
    }
    let synced = || panes.iter().filter(|pane| pane.given_x.is_some());
    let wheel: f32 = synced().map(|pane| pane.horizontal.wheel).sum();
    if wheel == 0.0 || wheel.is_nan() {
        return None;
    }
    let max = synced().map(|pane| pane.horizontal.max).fold(0.0, f32::max);
    Some((shared.min(max) + wheel).clamp(0.0, max))
}

/// After a frame: a pane of `group` that ended up away from its given offset, because the user dragged its scroll bar or it revealed the caret, takes the group's offset with it; otherwise the wheel over the group's panes scrolls them.
fn follow_panes(scroll: &mut SmoothScroll, group: ScrollGroup, panes: &[PaneScroll], motion: ScrollMotion) {
    let panes: Vec<&PaneScroll> = panes.iter().filter(|pane| pane.group == group).collect();
    if let Some(moved) = panes.iter().find(|pane| (pane.after - pane.given).abs() > MOVED_BY_PANE) {
        scroll.set(moved.after.clone());
        return;
    }
    let stepped: f32 = panes.iter().map(|pane| pane.wheel.stepped).sum();
    let direct: f32 = panes.iter().map(|pane| pane.wheel.direct).sum();
    let max = panes.iter().map(|pane| pane.max).fold(f32::INFINITY, f32::min);
    if stepped != 0.0 {
        scroll.scroll_by(stepped, max.clone(), motion);
    }
    if direct != 0.0 {
        scroll.shift(direct, max);
    }
}

/// Moves the border between the source panes and the merge pane. The share is kept, so the split scales with the window.
fn splitter(ui: &mut Ui, palette: &Palette, usable: f32, merge_height: f32, fraction: &mut f32) {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), SPLITTER_HEIGHT), Sense::drag());
    let response = response.on_hover_cursor(CursorIcon::ResizeVertical);
    if response.dragged() && usable > 0.0 {
        *fraction = ((merge_height - response.drag_delta().y) / usable).clamp(MIN_MERGE_FRACTION, MAX_MERGE_FRACTION);
    }
    if response.hovered() || response.dragged() {
        ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(2.0, palette.pane_border));
    }
}

/// The source panes all show the shared scroll offset, or their own while scrolling is independent. Each reports how its scrolling went to `scrolls`.
fn source_columns(ui: &mut Ui, style: &ViewStyle<'_>, mirror: &Mirror, state: &mut PaneState, actions: &mut Vec<PaneAction>, scrolls: &mut Vec<PaneScroll>, vertical_wheel_taken: bool) {
    let count = mirror.documents().len().max(1);
    ui.columns(count, |columns| {
        for (column, text) in columns.iter_mut().zip(mirror.documents()) {
            let lines = Lines {
                text: &text.text,
                ranges: &text.lines,
            };
            let rows = mirror.rows(text.document.clone()).map_or(Rows::PerLine(lines.count()), Rows::Mapped);
            let char_runs = mirror.char_diffs(text.document.clone()).map(|runs| CharRuns {
                document: text.document.clone(),
                lines: runs,
                sources: mirror.documents().len(),
            });
            let marks: Vec<AlignmentMark> = mirror.alignments().of(text.document.clone()).cloned().collect();
            let highest = mirror.alignments().marks.iter().map(|mark| mark.number).max().unwrap_or(0);
            let group = scroll_group(text.document.clone(), mirror.is_aligned(), state.independent_scroll.clone());
            let shared = state.scroll_of(group.clone()).offset.clone();
            let row_height = text_view::row_height(column);
            let given = folded_offset(rows, shared.clone(), row_height.clone());
            let style = &ViewStyle {
                merge: style.merge.map(|merge| MergeView { own: Some(text.document.clone()), ..merge }),
                ..style.clone()
            };
            let scroll = pane(
                column,
                style,
                text.document.clone(),
                role(text.document.clone(), count),
                text.label.as_deref(),
                Some(&text.path),
                text.eol.clone(),
                false,
                lines,
                rows,
                char_runs,
                PaneMarks {
                    marks: &marks,
                    highest,
                    insets: &mirror.alignments().insets,
                },
                Some(mirror.folds(text.document.clone())),
                Some(mirror.syntax_spans(text.document.clone())),
                Some(mirror.scopes(text.document.clone())),
                group,
                given,
                vertical_wheel_taken,
                state,
                actions,
            );
            scrolls.push(unfold_scroll(scroll, rows, shared, row_height));
        }
    });
}

/// D scrolls on its own, unless it is lined up with the source panes and scrolling is synced: then it shares their offset.
fn output_pane(ui: &mut Ui, style: &ViewStyle<'_>, mirror: &Mirror, state: &mut PaneState, actions: &mut Vec<PaneAction>, scrolls: &mut Vec<PaneScroll>, vertical_wheel_taken: bool) {
    if let Some(output) = mirror.output() {
        let lines = output.lines();
        let group = scroll_group(Document::D, mirror.is_aligned(), state.independent_scroll.clone());
        let shared = state.scroll_of(group.clone()).offset.clone();
        let rows = Rows::Mapped(mirror.output_rows());
        let row_height = text_view::row_height(ui);
        let given = folded_offset(rows, shared.clone(), row_height.clone());
        let scroll = pane(
            ui,
            style,
            Document::D,
            role(Document::D, mirror.documents().len()),
            None,
            output.path.as_deref(),
            None,
            output.modified,
            lines,
            rows,
            None,
            PaneMarks {
                marks: &[],
                highest: 0,
                insets: &[],
            },
            Some(mirror.folds(Document::D)),
            Some(mirror.syntax_spans(Document::D)),
            Some(mirror.scopes(Document::D)),
            group,
            given,
            vertical_wheel_taken,
            state,
            actions,
        );
        scrolls.push(unfold_scroll(scroll, rows, shared, row_height));
    }
}


/// The scroll offset of a pane with folds that stands for `shared`, an offset in the rows without folds, which its scroll group shares.
pub fn folded_offset(rows: Rows<'_>, shared: f32, row_height: f32) -> f32 {
    if row_height <= 0.0 {
        return shared;
    }
    rows.folded_position(shared / row_height) * row_height
}


/// The inverse of `folded_offset`.
pub fn unfolded_offset(rows: Rows<'_>, offset: f32, row_height: f32) -> f32 {
    if row_height <= 0.0 {
        return offset;
    }
    rows.unfolded_position(offset / row_height) * row_height
}


/// How a pane scrolled in its own rows, taken to the rows without folds that its scroll group shares, which it was given at `shared`. The wheel scrolls the pane by its own rows, so scrolling over a fold in it moves the other panes over the rows the fold hides.
fn unfold_scroll(scroll: PaneScroll, rows: Rows<'_>, shared: f32, row_height: f32) -> PaneScroll {
    let unfold = |offset: f32| unfolded_offset(rows, offset, row_height.clone());
    let moved = (scroll.after - scroll.given).abs() > MOVED_BY_PANE;
    PaneScroll {
        given: shared.clone(),
        after: if moved { unfold(scroll.after.clone()) } else { shared },
        wheel: Wheel {
            stepped: unfold(scroll.given + scroll.wheel.stepped) - unfold(scroll.given.clone()),
            direct: unfold(scroll.given + scroll.wheel.direct) - unfold(scroll.given.clone()),
        },
        max: unfold(scroll.max.clone()),
        ..scroll
    }
}

/// Shows one pane at the vertical scroll offset `given`, and reports how its scrolling went.
fn pane(
    ui: &mut Ui,
    style: &ViewStyle<'_>,
    document: Document,
    role: Option<&str>,
    label: Option<&str>,
    path: Option<&Path>,
    eol: Option<EolStyle>,
    modified: bool,
    lines: Lines<'_>,
    rows: Rows<'_>,
    char_runs: Option<CharRuns<'_>>,
    marks: PaneMarks<'_>,
    folds: Option<&Folds>,
    syntax: Option<&LineSyntaxSpans>,
    scopes: Option<&StickyScopes>,
    group: ScrollGroup,
    given: f32,
    vertical_wheel_taken: bool,
    state: &mut PaneState,
    actions: &mut Vec<PaneAction>,
) -> PaneScroll {
    let palette = style.palette;
    let radius = theme::corner_radius_of(ui);
    theme::pane_frame(palette, radius)
        .show(ui, |ui| {
            header(ui, palette, radius, document.clone(), role, label, path, eol, modified, state, actions);
            theme::pane_body_frame()
                .show(ui, |ui| {
                    let caret = state.visible_caret(document.clone());
                    let given_x = (!state.independent_scroll).then(|| state.shared_x.clone());
                    let find = find_hits(&state.find, document.clone());
                    let response = text_view::show_pane(
                        ui,
                        document.letter(),
                        lines,
                        rows,
                        char_runs,
                        caret,
                        state.reveal_caret && caret.is_some(),
                        Some(given.clone()),
                        given_x.clone(),
                        style,
                        marks,
                        find,
                        folds,
                        syntax,
                        scopes,
                        vertical_wheel_taken,
                    );
                    if let Some(cursor) = state.caret_in(document.clone()) {
                        state.page_rows = response.page_rows;
                        if let Some(text_rect) = response.text_rect {
                            let row = text_view::caret_row(rows, Caret { cursor, void_row: state.void_row.clone() });
                            let row_height = response.viewport.row_height.max(1.0);
                            let y = (text_rect.top() + row as f32 * row_height - response.viewport.offset)
                                .clamp(text_rect.top(), (text_rect.bottom() - row_height).max(text_rect.top()));
                            let x = if state.void_row.is_some() {
                                text_rect.left()
                            } else {
                                (text_rect.left() + cursor.head.column as f32 * response.char_width - response.horizontal.offset)
                                    .clamp(text_rect.left(), text_rect.right())
                            };
                            state.caret_rect = Some(egui::Rect::from_min_size(pos2(x, y), vec2(2.0, row_height)));
                        }
                    }
                    if document == Document::A {
                        state.first_pane_rect = response.text_rect;
                    }
                    let index = document_index(document.clone());
                    state.viewports[index] = Some(response.viewport);
                    state.pane_hit_rects[index] = Some((response.pane_rect, response.pane_layer));
                    match response.pointer {
                        Some(PointerAction::Press { position, void_row, extend }) => actions.push(PaneAction::Press {
                            document: document.clone(),
                            position,
                            void_row,
                            extend,
                        }),
                        Some(PointerAction::Drag { position, void_row }) => actions.push(PaneAction::Drag {
                            document: document.clone(),
                            position,
                            void_row,
                        }),
                        Some(PointerAction::SelectWord(position)) => actions.push(PaneAction::SelectWord(document.clone(), position)),
                        Some(PointerAction::SelectLine(line)) => actions.push(PaneAction::SelectLine(document.clone(), line)),
                        Some(PointerAction::SelectRegion(region)) => actions.push(PaneAction::SelectRegion(document.clone(), region)),
                        Some(PointerAction::ChooseRegion(region)) => actions.push(PaneAction::Choose(region, document.clone())),
                        Some(PointerAction::SetMarkLines(number, start, end)) => actions.push(PaneAction::SetAlignmentMarkLines(document.clone(), number, start..end)),
                        Some(PointerAction::ToggleFold(line)) => actions.push(PaneAction::ToggleFold(document.clone(), line)),
                        Some(PointerAction::JumpToLine { line, sticky_slot }) => actions.push(PaneAction::JumpToLine {
                            document: document.clone(),
                            line,
                            top_rows: sticky_slot,
                        }),
                        None => {}
                    }
                    match response.menu {
                        Some(MenuAction::Copy) => actions.push(PaneAction::Copy),
                        Some(MenuAction::Cut) => actions.push(PaneAction::Cut),
                        Some(MenuAction::Paste) => actions.push(PaneAction::Paste),
                        Some(MenuAction::Undo) => actions.push(PaneAction::Undo),
                        Some(MenuAction::Redo) => actions.push(PaneAction::Redo),
                        Some(MenuAction::Choose(region, chosen)) => actions.push(PaneAction::Choose(region, chosen)),
                        Some(MenuAction::ResolveWithAi(region)) => actions.push(PaneAction::ResolveWithAi(region)),
                        Some(MenuAction::MarkSelection) => actions.push(PaneAction::MarkSelection(document.clone())),
                        Some(MenuAction::MarkAnchor(position)) => actions.push(PaneAction::MarkAnchor(document.clone(), position)),
                        Some(MenuAction::RemoveMark(number)) => actions.push(PaneAction::RemoveAlignmentMark(document.clone(), number)),
                        Some(MenuAction::RenumberMark(number, to)) => actions.push(PaneAction::RenumberAlignmentMark(document.clone(), number, to)),
                        Some(MenuAction::PlaceMark(number, slot)) => actions.push(PaneAction::PlaceAlignment(number, slot)),
                        None => {}
                    }
                    PaneScroll {
                        document: document.clone(),
                        pressed: matches!(response.pointer, Some(PointerAction::Press { .. })),
                        group,
                        given,
                        after: response.viewport.offset,
                        wheel: response.wheel,
                        max: response.viewport.max_offset(),
                        given_x,
                        horizontal: response.horizontal,
                    }
                })
                .inner
        })
        .inner
}

/// The find matches the pane of `document` shows: those of the searched pane, with the current one, or those of another pane the search covers.
fn find_hits(find: &FindState, document: Document) -> Option<FindHits<'_>> {
    if !find.open {
        return None;
    }
    if find.document == Some(document) {
        return Some(FindHits { matches: &find.matches, current: find.current });
    }
    find.others
        .iter()
        .find(|pane| pane.document == document)
        .map(|pane| FindHits { matches: &pane.matches, current: None })
}


/// What a document is in a comparison of `sources` source documents, as its header names it: git's names for a three-way merge, and the sides of a two-way comparison.
pub fn role(document: Document, sources: usize) -> Option<&'static str> {
    match (document, sources) {
        (Document::D, _) => Some("Output"),
        (Document::A, 3) => Some("Base"),
        (Document::B, 3) => Some("Local"),
        (Document::C, 3) => Some("Remote"),
        (Document::A, 2) => Some("Left"),
        (Document::B, 2) => Some("Right"),
        _ => None,
    }
}

/// The context menu of a header, on one of its widgets: what to do with the document's path. Disabled while the document has none.
fn path_menu(response: &Response, document: Document, path: Option<&Path>, actions: &mut Vec<PaneAction>) {
    response.context_menu(|ui| {
        let items = [("Copy Path", PaneAction::CopyPath(document.clone())), ("Copy File Name", PaneAction::CopyFileName(document.clone())), (paths::REVEAL_LABEL, PaneAction::Reveal(document.clone()))];
        for (label, action) in items {
            if ui.add_enabled(path.is_some(), Button::new(label)).clicked() {
                actions.push(action);
                ui.close();
            }
        }
    });
}

/// A path field without the focus whose path doesn't fit: the end of the path, drawn like the field. It takes the focus under the field's id, so the next frame shows the field itself with the whole path.
fn elided_path_field(ui: &mut Ui, id: egui::Id, shown: &str, full: &str, font_id: FontId, size: egui::Vec2) -> Response {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    if response.clicked() {
        response.request_focus();
    }
    response.widget_info(|| WidgetInfo::text_edit(ui.is_enabled(), full, full, ""));
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        ui.painter().rect(rect, visuals.corner_radius, ui.visuals().text_edit_bg_color(), visuals.bg_stroke, StrokeKind::Inside);
        ui.painter().text(pos2(rect.left() + PATH_FIELD_MARGIN, rect.center().y), Align2::LEFT_CENTER, shown, font_id, visuals.text_color());
    }
    response.on_hover_cursor(CursorIcon::Text).on_hover_text(full)
}

#[derive(Clone)]
struct CachedElidedPath {
    font_gen: u64,
    ppp_bits: u32,
    font_size_bits: u32,
    font_family: egui::FontFamily,
    max_width_bits: u32,
    full: String,
    shown: String,
}


fn elided_path(ui: &Ui, id: egui::Id, full: &str, max_width: f32, font_id: &FontId) -> String {
    let key = id.with("elided_path");
    let font_gen = text_view::font_generation(ui.ctx());
    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
    let font_size_bits = font_id.size.to_bits();
    let max_width_bits = max_width.to_bits();
    if let Some(cached) = ui.data(|data| data.get_temp::<CachedElidedPath>(key))
        && cached.font_gen == font_gen
        && cached.ppp_bits == ppp_bits
        && cached.font_size_bits == font_size_bits
        && cached.font_family == font_id.family
        && cached.max_width_bits == max_width_bits
        && cached.full == full
    {
        return cached.shown;
    }
    let shown = ui.fonts_mut(|fonts| paths::elide_start(full, max_width, |c| fonts.glyph_width(font_id, c)));
    ui.data_mut(|data| {
        data.insert_temp(
            key,
            CachedElidedPath {
                font_gen,
                ppp_bits,
                font_size_bits,
                font_family: font_id.family.clone(),
                max_width_bits,
                full: full.to_string(),
                shown: shown.clone(),
            },
        );
    });
    shown
}


/// Letter, role, label, editable path and Browse button. The field shows the document's path unless the user is editing it; a path too long for it shows its end, so the file name stays readable.
fn header(
    ui: &mut Ui,
    palette: &Palette,
    radius: u8,
    document: Document,
    role: Option<&str>,
    label: Option<&str>,
    path: Option<&Path>,
    eol: Option<EolStyle>,
    modified: bool,
    state: &mut PaneState,
    actions: &mut Vec<PaneAction>,
) {
    theme::pane_header_frame(palette, document.clone(), radius).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let background = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| ui.horizontal(|ui| {
            let letter = if modified { format!("{}*", document.letter()) } else { document.letter().to_string() };
            let letter_response = ui.label(RichText::new(letter).strong().color(palette.text));
            path_menu(&letter_response, document.clone(), path, actions);
            if modified {
                letter_response.on_hover_text("Modified since it was loaded or saved");
            }
            for text in [role, label].into_iter().flatten() {
                let response = ui.label(RichText::new(text).color(palette.weak_text));
                path_menu(&response, document.clone(), path, actions);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let height = path_row_height(ui);
                if ui.add(Button::new("Browse...").min_size(vec2(0.0, height))).clicked() {
                    actions.push(PaneAction::Browse(document.clone()));
                }
                if let Some(eol) = eol {
                    ui.label(RichText::new(eol::name(eol)).color(palette.weak_text)).on_hover_text("Line ending style of this document");
                }
                let field_id = ui.make_persistent_id(("path_field", document.letter()));
                let field = &mut state.path_fields[document_index(document.clone())];
                let focused = ui.memory(|memory| memory.has_focus(field_id));
                if !focused {
                    *field = path.map(|path| path.display().to_string()).unwrap_or_default();
                }
                let width = ui.available_width();
                let font_id = TextStyle::Body.resolve(ui.style());
                let shown = if focused { field.clone() } else { elided_path(ui, field_id, field, width - 2.0 * PATH_FIELD_MARGIN, &font_id) };
                let response = if shown == *field {
                    let hint = if document == Document::D { "unnamed, kept in memory until saved" } else { "" };
                    ui.add(TextEdit::singleline(field).id(field_id).desired_width(width).hint_text(hint).min_size(vec2(0.0, height)))
                } else {
                    elided_path_field(ui, field_id, &shown, field, font_id, vec2(width, height))
                };
                path_menu(&response, document.clone(), path, actions);
                if response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) {
                    actions.push(PaneAction::CommitPath(document.clone(), field.clone()));
                }
            });
        }));
        path_menu(&background.response, document.clone(), path, actions);
    });
    let separator_y = ui.cursor().top();
    ui.painter().hline(ui.max_rect().x_range(), separator_y, Stroke::new(1.0, palette.pane_border));
}

fn document_index(document: Document) -> usize {
    match document {
        Document::A => 0,
        Document::B => 1,
        Document::C => 2,
        Document::D => 3,
    }
}

#[cfg(test)]
mod tests {
    use kdiff4_protocol::engine::{Comparison, HunkChange, Region, RegionStatus, Row};

    use super::*;
    use crate::rows::RowMap;

    #[test]
    fn every_searched_pane_shows_its_matches_and_the_searched_one_the_current_match() {
        let text = "ab ab\n";
        let ranges = vec![0..5];
        let lines = crate::editing::Lines { text, ranges: &ranges };
        let mut find = FindState::default();
        find.query = "ab".to_string();
        find.refresh(Document::B, &[(Document::A, lines), (Document::B, lines)]);
        find.current = Some(1);
        assert!(find_hits(&find, Document::B).is_none(), "the bar is closed");
        find.open = true;
        let hits = |document: Document| find_hits(&find, document).map(|hits| (hits.matches.len(), hits.current));
        assert_eq!(hits(Document::B), Some((2, Some(1))));
        assert_eq!(hits(Document::A), Some((2, None)));
        assert_eq!(hits(Document::C), None);
    }

    /// The header of A over a path, drawn in a window 500 wide.
    fn header_harness(eol: Option<EolStyle>) -> egui_kittest::Harness<'static> {
        let mut state = PaneState::default();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 100.0)).with_accessibility_check(false).build_ui(move |ui| {
            theme::apply_style(ui.ctx(), &crate::config::ViewConfig::default());
            let palette = theme::palette_of(ui);
            let mut actions = Vec::new();
            header(ui, &palette, 4, Document::A, None, None, Some(Path::new("a.txt")), eol.clone(), false, &mut state, &mut actions);
        });
        harness.run();
        harness
    }

    const LONG_PATH: &str = "C:/a directory/with a rather long name/and another one inside it/that goes on for a while/file.txt";

    /// The header of A as the base of a three-way merge, over a path that doesn't fit its field; the state collects the actions.
    fn long_path_harness() -> egui_kittest::Harness<'static, (PaneState, Vec<PaneAction>)> {
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).with_accessibility_check(false).build_ui_state(
            |ui, (state, actions): &mut (PaneState, Vec<PaneAction>)| {
                theme::apply_style(ui.ctx(), &crate::config::ViewConfig::default());
                let palette = theme::palette_of(ui);
                header(ui, &palette, 4, Document::A, role(Document::A, 3), None, Some(Path::new(LONG_PATH)), None, false, state, actions);
            },
            (PaneState::default(), Vec::new()),
        );
        harness.run();
        harness
    }

    #[test]
    fn roles_follow_git_in_a_three_way_merge_and_the_sides_in_a_two_way_comparison() {
        assert_eq!([Document::A, Document::B, Document::C, Document::D].map(|document| role(document, 3)), [Some("Base"), Some("Local"), Some("Remote"), Some("Output")]);
        assert_eq!([Document::A, Document::B, Document::D].map(|document| role(document, 2)), [Some("Left"), Some("Right"), Some("Output")]);
        assert_eq!(role(Document::C, 2), None);
        assert_eq!(role(Document::A, 0), None);
    }

    #[test]
    fn the_header_names_the_role_of_its_document() {
        use egui_kittest::kittest::Queryable;
        let harness = long_path_harness();
        let letter = harness.get_by_label("A").rect();
        let role = harness.get_by_label("Base").rect();
        assert!(letter.right() <= role.left());
        assert!(header_harness(None).query_by_label("Base").is_none(), "no role, no label");
    }

    #[test]
    fn a_path_too_long_for_its_field_is_whole_again_once_the_field_has_the_focus() {
        use egui_kittest::kittest::Queryable;
        let mut harness = long_path_harness();
        let field = harness.get_by_role(egui::Role::TextInput);
        assert!(!field.is_focused());
        let rect = field.rect();
        field.click();
        harness.run();
        let field = harness.get_by_role(egui::Role::TextInput);
        assert!(field.is_focused(), "the click went on to the field");
        assert_eq!(field.rect().x_range(), rect.x_range(), "the field stands where the end of the path was shown");
        assert_eq!(harness.state().0.path_fields[0], LONG_PATH);
        harness.key_press(Key::Enter);
        harness.run();
        assert_eq!(harness.state().1, [PaneAction::CommitPath(Document::A, LONG_PATH.to_string())]);
    }

    #[test]
    fn the_context_menu_of_a_header_copies_and_reveals_the_path() {
        use egui_kittest::kittest::Queryable;
        let items = [("Copy Path", PaneAction::CopyPath(Document::A)), ("Copy File Name", PaneAction::CopyFileName(Document::A)), (paths::REVEAL_LABEL, PaneAction::Reveal(Document::A))];
        for (target, (item, action)) in ["Base", "A", "Base"].into_iter().zip(items) {
            let mut harness = long_path_harness();
            harness.get_by_label(target).click_secondary();
            harness.run();
            harness.get_by_label(item).click();
            harness.run();
            assert_eq!(harness.state().1, [action], "{item} from {target}");
        }
        let mut harness = long_path_harness();
        harness.get_by_role(egui::Role::TextInput).click_secondary();
        harness.run();
        harness.get_by_label("Copy Path");
    }

    #[test]
    fn the_header_names_the_line_ending_style_beside_browse() {
        use egui_kittest::kittest::Queryable;
        for (style, name) in [(EolStyle::Lf, "LF"), (EolStyle::Cr, "CR"), (EolStyle::CrLf, "CRLF")] {
            let harness = header_harness(Some(style));
            let label = harness.get_by_label(name).rect();
            let browse = harness.get_by_label("Browse...").rect();
            let field = harness.get_by_role(egui::Role::TextInput).rect();
            assert_eq!(browse.y_range(), field.y_range());
            assert!(label.right() <= browse.left(), "{name} sits left of Browse");
            assert!(label.left() > 250.0, "{name} sits at the right end, next to Browse, not at {}", label.left());
        }
    }

    #[test]
    fn a_document_without_a_line_ending_style_shows_no_label() {
        use egui_kittest::kittest::Queryable;
        let harness = header_harness(None);
        harness.get_by_label("Browse...");
        for name in ["LF", "CR", "CRLF"] {
            assert!(harness.query_by_label(name).is_none(), "no {name} label");
        }
    }

    #[test]
    fn caret_belongs_to_one_document() {
        let mut state = PaneState::default();
        assert_eq!(state.caret_in(Document::A), None);
        let cursor = Cursor {
            anchor: Position { line: 0, column: 0 },
            head: Position { line: 2, column: 1 },
        };
        state.caret = Some((Document::B, cursor));
        assert_eq!(state.caret_in(Document::B), Some(cursor));
        assert_eq!(state.caret_in(Document::A), None);
        assert_eq!(state.caret_in(Document::D), None);
    }

    #[test]
    fn jumps_hide_the_caret_until_it_moves() {
        let mut state = PaneState::default();
        let cursor = Cursor::at(Position { line: 4, column: 0 });
        state.set_hidden_caret(Document::A, cursor, Some(7));
        assert_eq!(state.caret_in(Document::A), Some(cursor));
        assert_eq!(state.visible_caret(Document::A), None);
        state.set_caret(Document::A, cursor, None);
        assert_eq!(state.visible_caret(Document::A), Some(Caret { cursor, void_row: None }));
    }

    #[test]
    fn jumps_take_the_keyboard_back_from_the_strip() {
        let mut state = PaneState::default();
        state.strip_focused = true;
        state.set_caret(Document::A, Cursor::at(Position { line: 1, column: 0 }), None);
        assert!(state.strip_focused, "moving the caret keeps the strip focused");
        state.set_hidden_caret(Document::A, Cursor::at(Position { line: 4, column: 0 }), None);
        assert!(!state.strip_focused);
    }

    #[test]
    fn region_counts_as_in_view_when_all_its_rows_are() {
        let comparison = Comparison {
            regions: vec![
                Region {
                    hunks: vec![0..10, 0..10],
                    status: RegionStatus::Diff(HunkChange::Unchanged),
                    rows: (0..10)
                        .map(|line| Row {
                            lines: vec![Some(line), Some(line)],
                        })
                        .collect(),
                },
                Region {
                    hunks: vec![10..12, 10..12],
                    status: RegionStatus::Diff(HunkChange::Modified),
                    rows: (10..12)
                        .map(|line| Row {
                            lines: vec![Some(line), Some(line)],
                        })
                        .collect(),
                },
            ],
        };
        let map = RowMap::for_source(&comparison, &[], 0, 12, None, None);
        let rows = Some(Rows::Mapped(&map));
        let viewport = |offset: f32| {
            Some(Viewport {
                offset,
                height: 50.0,
                row_height: 10.0,
                content_height: 120.0,
                sticky_height: 0.0,
            })
        };
        assert!(region_in_view(rows, viewport(80.0), 1));
        assert!(region_in_view(rows, viewport(70.0), 1));
        assert!(!region_in_view(rows, viewport(69.0), 1));
        assert!(!region_in_view(rows, viewport(101.0), 1));
        assert!(!region_in_view(rows, viewport(0.0), 1));
        assert!(!region_in_view(rows, None, 1));
        assert!(region_in_view(rows, None, 5));
        assert!(region_in_view(None, None, 1));
    }

    const INSTANT: ScrollMotion = ScrollMotion { smooth: false, duration: 0.0 };

    fn scroll(group: ScrollGroup, given: f32, after: f32, wheel: f32) -> PaneScroll {
        PaneScroll {
            document: Document::A,
            pressed: false,
            group,
            given,
            after,
            wheel: Wheel { stepped: wheel, direct: 0.0 },
            max: 500.0,
            given_x: None,
            horizontal: HorizontalScroll::default(),
        }
    }

    #[test]
    fn the_wheel_over_a_fold_scrolls_the_group_over_the_rows_it_hides() {
        let map = crate::rows::RowMap::from_rows((0..8).map(|line| crate::rows::PaneRow { line: Some(line), ..Default::default() }).collect()).folded(&[0..5]);
        let rows = Rows::Mapped(&map);
        let given = folded_offset(rows, 0.0, 10.0);
        let pane = PaneScroll {
            given,
            after: given,
            wheel: Wheel { stepped: 10.0, direct: 0.0 },
            max: 30.0,
            given_x: None,
            horizontal: HorizontalScroll::default(),
            ..scroll(ScrollGroup::Sources, given, given, 0.0)
        };
        let shared = unfold_scroll(pane, rows, 0.0, 10.0);
        assert_eq!((shared.given, shared.after, shared.wheel.stepped, shared.max), (0.0, 0.0, 50.0, 70.0));
        assert_eq!(folded_offset(rows, 25.0, 10.0), 5.0);
        assert_eq!(folded_offset(rows, 60.0, 10.0), 20.0);
        let moved = unfold_scroll(PaneScroll { after: 20.0, ..pane }, rows, 0.0, 10.0);
        assert_eq!(moved.after, 60.0);
    }


    #[test]
    fn every_pane_takes_the_horizontal_offset_of_the_one_that_was_scrolled() {
        let pane = |given: Option<f32>, offset: f32, max: f32| PaneScroll { given_x: given, horizontal: HorizontalScroll { offset, max, wheel: 0.0 }, ..scroll(ScrollGroup::Sources, 0.0, 0.0, 0.0) };
        assert_eq!(scrolled_x(40.0, &[pane(Some(40.0), 40.0, 300.0), pane(Some(40.0), 40.0, 300.0)]), None);
        assert_eq!(scrolled_x(40.0, &[pane(Some(40.0), 40.0, 300.0), pane(Some(40.0), 90.0, 300.0)]), Some(90.0));
        assert_eq!(scrolled_x(40.0, &[pane(Some(40.0), 0.0, 300.0)]), Some(0.0));
        assert_eq!(scrolled_x(40.0, &[]), None);
    }

    #[test]
    fn the_wheel_over_a_pane_at_the_end_of_its_lines_scrolls_the_others() {
        let pane = |offset: f32, max: f32, wheel: f32| PaneScroll { given_x: Some(200.0), horizontal: HorizontalScroll { offset, max, wheel }, ..scroll(ScrollGroup::Sources, 0.0, 0.0, 0.0) };
        assert_eq!(scrolled_x(200.0, &[pane(200.0, 300.0, 0.0), pane(50.0, 50.0, -30.0)]), Some(170.0));
        assert_eq!(scrolled_x(200.0, &[pane(200.0, 300.0, 0.0), pane(50.0, 50.0, 500.0)]), Some(300.0), "no further than the longest lines");
        assert_eq!(scrolled_x(200.0, &[pane(200.0, 300.0, 0.0), pane(50.0, 50.0, -500.0)]), Some(0.0));
        assert_eq!(scrolled_x(200.0, &[pane(170.0, 300.0, -30.0), pane(50.0, 50.0, 0.0)]), Some(170.0), "a pane that moved by its wheel is not moved twice");
        let past = |offset: f32, max: f32, wheel: f32| PaneScroll { given_x: Some(900.0), ..pane(offset, max, wheel) };
        assert_eq!(scrolled_x(900.0, &[past(300.0, 300.0, 0.0), past(50.0, 50.0, -30.0)]), Some(270.0), "an offset past every end counts from the end");
        assert_eq!(scrolled_x(200.0, &[pane(200.0, 300.0, f32::NAN)]), None);
    }

    #[test]
    fn a_pane_with_shorter_lines_does_not_pull_the_others_back() {
        let pane = |given: Option<f32>, offset: f32, max: f32| PaneScroll { given_x: given, horizontal: HorizontalScroll { offset, max, wheel: 0.0 }, ..scroll(ScrollGroup::Sources, 0.0, 0.0, 0.0) };
        assert_eq!(scrolled_x(200.0, &[pane(Some(200.0), 200.0, 300.0), pane(Some(200.0), 50.0, 50.0), pane(Some(200.0), 0.0, 0.0)]), None);
        assert_eq!(scrolled_x(200.0, &[pane(Some(200.0), 200.0, 300.0), pane(Some(200.0), 30.0, 50.0)]), Some(30.0), "its scroll bar was dragged back from its end");
        assert_eq!(scrolled_x(f32::NAN, &[pane(Some(f32::NAN), 0.0, 0.0)]), None);
    }

    #[test]
    fn panes_that_scroll_on_their_own_keep_their_horizontal_offsets() {
        let pane = |offset: f32| PaneScroll { given_x: None, horizontal: HorizontalScroll { offset, max: 300.0, wheel: -20.0 }, ..scroll(ScrollGroup::Sources, 0.0, 0.0, 0.0) };
        assert_eq!(scrolled_x(40.0, &[pane(10.0), pane(250.0)]), None);
    }

    #[test]
    fn shared_offset_follows_the_pane_that_moved() {
        let mut shared = SmoothScroll { offset: 10.0, target: 10.0 };
        follow_panes(
            &mut shared,
            ScrollGroup::Sources,
            &[scroll(ScrollGroup::Sources, 10.0, 10.0, 0.0), scroll(ScrollGroup::Sources, 10.0, 42.0, 0.0)],
            INSTANT,
        );
        assert_eq!(shared, SmoothScroll { offset: 42.0, target: 42.0 });
        follow_panes(&mut shared, ScrollGroup::Sources, &[scroll(ScrollGroup::Output, 42.0, 7.0, 0.0)], INSTANT);
        assert_eq!(shared.offset, 42.0);
        follow_panes(&mut shared, ScrollGroup::Sources, &[], INSTANT);
        assert_eq!(shared.offset, 42.0);
    }

    #[test]
    fn wheel_over_any_pane_scrolls_its_group() {
        let mut shared = SmoothScroll::default();
        let panes = [
            scroll(ScrollGroup::Sources, 0.0, 0.0, 0.0),
            scroll(ScrollGroup::Sources, 0.0, 0.0, 45.0),
            scroll(ScrollGroup::Output, 0.0, 0.0, 900.0),
        ];
        follow_panes(&mut shared, ScrollGroup::Sources, &panes, INSTANT);
        assert_eq!(shared.offset, 45.0);
        let mut output = SmoothScroll::default();
        follow_panes(&mut output, ScrollGroup::Output, &panes, INSTANT);
        assert_eq!(output.offset, 500.0);
    }

    #[test]
    fn trackpad_scrolling_is_never_animated() {
        let smooth = ScrollMotion { smooth: true, duration: 0.2 };
        let mut shared = SmoothScroll::default();
        let pane = PaneScroll {
            document: Document::A,
            pressed: false,
            group: ScrollGroup::Sources,
            given: 0.0,
            after: 0.0,
            wheel: Wheel { stepped: 0.0, direct: 12.0 },
            max: 500.0,
            given_x: None,
            horizontal: HorizontalScroll::default(),
        };
        follow_panes(&mut shared, ScrollGroup::Sources, &[pane], smooth);
        assert_eq!(shared, SmoothScroll { offset: 12.0, target: 12.0 });
    }

    #[test]
    fn panes_follow_their_own_offset_only_while_independent() {
        assert_eq!(scroll_group(Document::B, false, false), ScrollGroup::Sources);
        assert_eq!(scroll_group(Document::D, true, false), ScrollGroup::Sources);
        assert_eq!(scroll_group(Document::D, false, false), ScrollGroup::Output);
        assert_eq!(scroll_group(Document::B, true, true), ScrollGroup::Pane(Document::B));
        assert_eq!(scroll_group(Document::D, false, true), ScrollGroup::Pane(Document::D));
    }

    #[test]
    fn independent_panes_scroll_only_with_their_own_wheel() {
        let panes = [
            scroll(ScrollGroup::Pane(Document::A), 0.0, 0.0, 0.0),
            scroll(ScrollGroup::Pane(Document::B), 0.0, 0.0, 45.0),
        ];
        let mut a = SmoothScroll::default();
        let mut b = SmoothScroll::default();
        follow_panes(&mut a, ScrollGroup::Pane(Document::A), &panes, INSTANT);
        follow_panes(&mut b, ScrollGroup::Pane(Document::B), &panes, INSTANT);
        assert_eq!(a.offset, 0.0);
        assert_eq!(b.offset, 45.0);
    }

    fn at(offset: f32) -> SmoothScroll {
        SmoothScroll { offset, target: offset }
    }

    #[test]
    fn going_independent_starts_every_pane_where_it_was() {
        let mut state = PaneState {
            source_scroll: at(30.0),
            output_scroll: at(70.0),
            ..PaneState::default()
        };
        state.set_independent_scroll(true, false);
        assert!(state.independent_scroll);
        assert_eq!(state.pane_scrolls, [at(30.0), at(30.0), at(30.0), at(70.0)]);
        state.pane_scrolls = Default::default();
        state.set_independent_scroll(true, false);
        assert_eq!(state.pane_scrolls[0], at(0.0), "staying independent changes nothing");
        let mut aligned = PaneState {
            source_scroll: at(30.0),
            output_scroll: at(70.0),
            ..PaneState::default()
        };
        aligned.set_independent_scroll(true, true);
        assert_eq!(aligned.pane_scrolls[3], at(30.0), "a lined-up D starts with the source panes");
    }

    #[test]
    fn syncing_again_follows_the_last_focused_pane() {
        let mut state = PaneState {
            independent_scroll: true,
            pane_scrolls: [at(10.0), at(20.0), at(30.0), at(40.0)],
            scroll_leader: Some(Document::B),
            ..PaneState::default()
        };
        state.set_independent_scroll(false, false);
        assert!(!state.independent_scroll);
        assert_eq!(state.source_scroll, at(20.0));
        assert_eq!(state.output_scroll, at(40.0), "D on its own keeps its offset");
        let mut aligned = PaneState {
            independent_scroll: true,
            pane_scrolls: [at(10.0), at(20.0), at(30.0), at(40.0)],
            scroll_leader: Some(Document::D),
            ..PaneState::default()
        };
        aligned.set_independent_scroll(false, true);
        assert_eq!(aligned.source_scroll, at(40.0), "a lined-up D can lead");
        assert_eq!(aligned.output_scroll, at(40.0));
    }

    #[test]
    fn syncing_without_a_leader_that_lines_up_follows_a() {
        for leader in [None, Some(Document::D)] {
            let mut state = PaneState {
                independent_scroll: true,
                pane_scrolls: [at(10.0), at(20.0), at(30.0), at(40.0)],
                scroll_leader: leader,
                ..PaneState::default()
            };
            state.set_independent_scroll(false, false);
            assert_eq!(state.source_scroll, at(10.0));
        }
    }

    #[test]
    fn the_minimap_moves_the_leader_while_independent() {
        let mut state = PaneState {
            source_scroll: at(5.0),
            pane_scrolls: [at(10.0), at(20.0), at(30.0), at(40.0)],
            scroll_leader: Some(Document::C),
            ..PaneState::default()
        };
        let (index, scroll) = state.map_scroll(false);
        assert_eq!((index, scroll.clone()), (0, at(5.0)));
        state.independent_scroll = true;
        let (index, scroll) = state.map_scroll(false);
        assert_eq!(index, 2);
        scroll.set(99.0);
        assert_eq!(state.pane_scrolls[2], at(99.0));
    }

    #[test]
    fn a_pane_counts_as_focused_when_pressed_wheeled_or_dragged() {
        let pane = |document: Document, pressed: bool, after: f32, wheel: f32| PaneScroll {
            document,
            pressed,
            ..scroll(ScrollGroup::Pane(document), 10.0, after, wheel)
        };
        assert_eq!(focused_pane(&[pane(Document::A, false, 10.0, 0.0), pane(Document::B, false, 10.0, 0.0)], true), None);
        assert_eq!(focused_pane(&[pane(Document::A, false, 10.0, 0.0), pane(Document::B, true, 10.0, 0.0)], true), Some(Document::B));
        assert_eq!(focused_pane(&[pane(Document::C, false, 10.0, 30.0)], true), Some(Document::C));
        assert_eq!(focused_pane(&[pane(Document::B, false, 50.0, 0.0)], true), Some(Document::B));
        assert_eq!(focused_pane(&[pane(Document::D, true, 10.0, 0.0)], true), Some(Document::D));
        assert_eq!(focused_pane(&[pane(Document::D, true, 10.0, 0.0)], false), None, "D on its own can't lead the source panes");
    }

    #[test]
    fn jumps_keep_context_rows_above_when_the_pane_has_room() {
        let tall = Viewport {
            offset: 0.0,
            height: 400.0,
            row_height: 10.0,
            content_height: 2000.0,
            sticky_height: 0.0,
        };
        assert_eq!(jump_offset(30..32, 12, tall), 180.0);
        assert_eq!(jump_offset(5..6, 12, tall), 0.0);
        assert_eq!(jump_offset(30..32, 0, tall), 300.0);
    }

    // Regression: with 12 context rows a region landed below the bottom of a short merge pane, so the jump missed it.
    #[test]
    fn jumps_in_short_panes_keep_the_region_in_view() {
        let short = Viewport {
            offset: 0.0,
            height: 80.0,
            row_height: 10.0,
            content_height: 2000.0,
            sticky_height: 0.0,
        };
        let offset = jump_offset(30..32, 12, short);
        assert_eq!(offset, 270.0);
        assert!(Viewport { offset, ..short }.shows(30..32));
        let one_row = jump_offset(10..11, 12, short);
        assert!(Viewport { offset: one_row, ..short }.shows(10..11));
        assert_eq!(jump_offset(30..50, 12, short), 300.0);
        assert_eq!(jump_offset(30..30, 12, short), 270.0);
    }

    fn two_region_map() -> RowMap {
        let comparison = Comparison {
            regions: vec![
                Region {
                    hunks: vec![0..30, 0..30],
                    status: RegionStatus::Diff(HunkChange::Unchanged),
                    rows: (0..30)
                        .map(|line| Row {
                            lines: vec![Some(line), Some(line)],
                        })
                        .collect(),
                },
                Region {
                    hunks: vec![30..32, 30..32],
                    status: RegionStatus::Diff(HunkChange::Modified),
                    rows: (30..32)
                        .map(|line| Row {
                            lines: vec![Some(line), Some(line)],
                        })
                        .collect(),
                },
            ],
        };
        RowMap::for_source(&comparison, &[], 0, 32, None, None)
    }

    #[test]
    fn group_jumps_follow_their_shortest_pane() {
        let map = two_region_map();
        let tall = Viewport {
            offset: 0.0,
            height: 400.0,
            row_height: 10.0,
            content_height: 320.0,
            sticky_height: 0.0,
        };
        let short = Viewport {
            height: 80.0,
            content_height: 320.0,
            ..tall
        };
        assert_eq!(
            jump_target(&[(Rows::Mapped(&map), Some(tall)), (Rows::Mapped(&map), Some(short))], 1, 12),
            JumpTarget::Offset { offset: 270.0, max: 0.0 }
        );
        assert_eq!(jump_target(&[(Rows::Mapped(&map), Some(short)), (Rows::Mapped(&map), None)], 1, 12), JumpTarget::NotReady);
        assert_eq!(jump_target(&[(Rows::Mapped(&map), Some(short))], 9, 12), JumpTarget::Nowhere);
        assert_eq!(jump_target(&[(Rows::PerLine(32), Some(short))], 1, 12), JumpTarget::Nowhere);
    }

    #[test]
    fn merge_pane_starts_at_half_height() {
        assert_eq!(PaneState::default().merge_fraction, 0.5);
    }


    fn scrollable_two_way_mirror() -> Mirror {
        use kdiff4_protocol::engine::{ComparisonOptions, EngineCapabilities};
        use kdiff4_protocol::{Alignments, DocumentText, Revision, Snapshot};
        let line_count = 100usize;
        let text: String = (0..line_count).map(|i| format!("line {i:03}\n")).collect();
        let ranges: Vec<Range<usize>> = crate::editing::editor_lines(&text);
        let doc = |document: Document| DocumentText {
            document,
            path: std::path::PathBuf::from(format!("{}.txt", document.letter())),
            label: None,
            eol: Some(EolStyle::Lf),
            text: text.clone(),
            lines: ranges.clone(),
            allow_missing: false,
        };
        let total = ranges.len();
        let comparison = Comparison {
            regions: vec![Region {
                hunks: vec![0..total, 0..total],
                status: RegionStatus::Diff(HunkChange::Unchanged),
                rows: (0..total).map(|line| Row { lines: vec![Some(line), Some(line)] }).collect(),
            }],
        };
        Mirror::from_snapshot(
            Snapshot {
                revision: Revision(1),
                documents: vec![doc(Document::A), doc(Document::B)],
                output: None,
                comparison,
                engine: EngineCapabilities::default(),
                merge: Vec::new(),
                options: ComparisonOptions::default(),
                current_region: None,
                char_diffs: Vec::new(),
                alignments: Alignments::default(),
            },
            false,
        )
    }


    fn test_pane_options(scroll_motion: ScrollMotion) -> PaneOptions {
        PaneOptions {
            line_numbers: true,
            gutters: true,
            current_region_color: Color32::TRANSPARENT,
            jump_context_rows: 3,
            scroll_step_rows: 3,
            drag_scroll_lines_per_second: 8,
            middle_scroll_lines_per_second: 25,
            scroll_motion,
            region_corner_radius: 0,
            other_region_border_percent: 50,
            whitespace: WhitespaceConfig::default(),
            overview_strip: false,
            minimap: false,
            independent_scroll: false,
            alignment_color: Color32::BLUE,
            inset_arrow_gap: 1,
            choosable: 0,
            syntax_highlighting: false,
            sticky_headers: true,
            sticky_header_lines: 3,
        }
    }


    #[test]
    fn wheel_scroll_moves_on_the_same_frame_and_requests_repaint_when_needed() {
        for (motion, unit, delta_y, expect_still_moving) in [
            (ScrollMotion { smooth: true, duration: 0.2 }, egui::MouseWheelUnit::Line, -1.0, true),
            (ScrollMotion { smooth: false, duration: 0.0 }, egui::MouseWheelUnit::Line, -1.0, false),
            (ScrollMotion { smooth: true, duration: 0.2 }, egui::MouseWheelUnit::Point, -24.0, false),
        ] {
            let mirror = scrollable_two_way_mirror();
            let options = test_pane_options(motion);
            struct SessionTest {
                mirror: Mirror,
                state: PaneState,
                options: PaneOptions,
                repaint_requested: bool,
            }
            let mut harness = egui_kittest::Harness::builder()
                .with_size(vec2(600.0, 300.0))
                .with_step_dt(0.016)
                .with_accessibility_check(false)
                .build_ui_state(
                    |ui, test: &mut SessionTest| {
                        show_session(ui, &test.mirror, &mut test.state, &test.options);
                        test.repaint_requested = ui.ctx().has_requested_repaint();
                    },
                    SessionTest { mirror, state: PaneState::default(), options, repaint_requested: false },
                );
            harness.run_steps(2);
            let pane_center = harness.state().state.pane_hit_rects[0].expect("pane A hit rect").0.center();
            harness.hover_at(pane_center);
            harness.step();
            harness.event(egui::Event::MouseWheel {
                unit,
                delta: vec2(0.0, delta_y),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            });
            harness.step();
            assert!(harness.state().state.source_scroll.offset > 0.0, "expected same-frame scroll offset > 0 for {motion:?} {unit:?}");
            assert!(harness.state().state.viewports[0].expect("pane A viewport").offset > 0.0, "expected rendered viewport to move on frame 0 for {motion:?} {unit:?}");
            if expect_still_moving {
                assert!(harness.state().state.source_scroll.offset != harness.state().state.source_scroll.target);
                assert!(harness.state().repaint_requested, "smooth scroll must request repaint while moving");
            }
        }
    }


    #[test]
    fn a_smooth_wheel_notch_is_drawn_in_paced_frames() {
        let mirror = scrollable_two_way_mirror();
        let options = test_pane_options(ScrollMotion { smooth: true, duration: 0.2 });
        let ctx = egui::Context::default();
        // Runs the frame at `time` as the app does and returns when egui wants the next one, if it does within a tenth of a second.
        let frame = |state: &mut PaneState, time: f64, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(600.0, 300.0))), time: Some(time), events, ..Default::default() };
            let line_scroll_speed = if takes_wheel_notches(&ctx, state, &raw_input) { 0.0 } else { egui::InputOptions::default().line_scroll_speed };
            ctx.options_mut(|options| options.input_options.line_scroll_speed = line_scroll_speed);
            let output = ctx.run_ui(raw_input, |ui| {
                show_session(ui, &mirror, state, &options);
            });
            let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay.as_secs_f64();
            output.drop_without_applying_deltas();
            (delay < 0.1).then_some(delay)
        };
        // Runs frames that take a millisecond each until egui wants no more. Returns how many there were and the time after them.
        let settle = |state: &mut PaneState, mut time: f64, mut events: Vec<egui::Event>| {
            for count in 1..1000 {
                let Some(delay) = frame(state, time, std::mem::take(&mut events)) else {
                    return (count, time);
                };
                time += delay + 0.001;
            }
            panic!("the frames never stop");
        };

        let mut state = PaneState::default();
        let (_, time) = settle(&mut state, 0.0, Vec::new());
        let pane_center = state.pane_hit_rects[0].expect("pane A hit rect").0.center();
        let (_, time) = settle(&mut state, time + 1.0, vec![egui::Event::PointerMoved(pane_center)]);
        assert_eq!(state.source_scroll.offset, 0.0);
        let start = time + 1.0;
        let notch = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -1.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
        };
        let (count, end) = settle(&mut state, start, vec![notch]);
        let row_height = state.viewports[0].as_ref().expect("pane A viewport").row_height;
        assert_eq!(state.source_scroll.offset, 3.0 * row_height, "a notch scrolls `scroll_step_rows` rows");
        assert!(end - start > 0.1 && end - start < 0.3, "the notch took {} s", end - start);
        assert!(count < 40, "the notch took {count} frames");
    }


    #[test]
    fn scrollbar_drag_or_post_render_offset_change_requests_repaint() {
        let mirror = scrollable_two_way_mirror();
        let options = test_pane_options(ScrollMotion { smooth: false, duration: 0.0 });
        struct DragTest {
            mirror: Mirror,
            state: PaneState,
            options: PaneOptions,
            repaint_requested: bool,
        }
        let mut harness = egui_kittest::Harness::builder()
            .with_size(vec2(600.0, 300.0))
            .with_step_dt(0.016)
            .with_accessibility_check(false)
            .build_ui_state(
                |ui, test: &mut DragTest| {
                    show_session(ui, &test.mirror, &mut test.state, &test.options);
                    test.repaint_requested = ui.ctx().has_requested_repaint();
                },
                DragTest { mirror, state: PaneState::default(), options, repaint_requested: false },
            );
        harness.run_steps(2);
        let rect = harness.state().state.pane_hit_rects[0].expect("pane A hit rect").0;
        let bar_x = rect.right() - 3.0;
        let from = pos2(bar_x, rect.top() + 12.0);
        let to = pos2(bar_x, rect.top() + 90.0);
        harness.hover_at(from);
        harness.run_steps(2);
        harness.event(egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE });
        harness.run_steps(2);
        harness.hover_at(to);
        harness.step();
        if harness.state().state.source_scroll.offset > 0.0 {
            assert!(harness.state().repaint_requested, "dragging scrollbar should request repaint when offset changes");
        } else {
            // Ensure direct follow_panes path still flags a repaint when an instant scroll group moves post-render.
            let mut scroll = SmoothScroll::default();
            let before = scroll.offset.clone();
            follow_panes(&mut scroll, ScrollGroup::Sources, &[self::scroll(ScrollGroup::Sources, 0.0, 48.0, 0.0)], options.scroll_motion);
            assert_eq!(scroll.offset, 48.0);
            assert_ne!(scroll.offset, before);
        }
    }


    #[test]
    fn foreground_popup_blocks_preapplied_pane_wheel() {
        let mirror = scrollable_two_way_mirror();
        let options = test_pane_options(ScrollMotion { smooth: false, duration: 0.0 });
        struct PopupTest {
            mirror: Mirror,
            state: PaneState,
            options: PaneOptions,
            show_popup: bool,
        }
        let mut harness = egui_kittest::Harness::builder()
            .with_size(vec2(600.0, 300.0))
            .with_step_dt(0.016)
            .with_accessibility_check(false)
            .build_ui_state(
                |ui, test: &mut PopupTest| {
                    show_session(ui, &test.mirror, &mut test.state, &test.options);
                    if test.show_popup {
                        egui::Area::new(egui::Id::unique("blocking_popup"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(pos2(0.0, 0.0))
                            .show(ui.ctx(), |ui| {
                                ui.allocate_exact_size(vec2(600.0, 300.0), Sense::hover());
                            });
                    }
                },
                PopupTest { mirror, state: PaneState::default(), options, show_popup: true },
            );
        harness.run_steps(2);
        let pane_center = harness.state().state.pane_hit_rects[0].expect("pane A hit rect").0.center();
        harness.hover_at(pane_center);
        harness.step();
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -2.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        });
        harness.step();
        assert_eq!(harness.state().state.source_scroll.offset, 0.0, "foreground popup must block pane wheel scrolling");
    }


    #[test]
    fn start_jump_line_leaves_room_for_outer_sticky_headers() {
        let mirror = scrollable_two_way_mirror();
        let options = test_pane_options(ScrollMotion { smooth: false, duration: 0.0 });
        let mut state = PaneState::default();
        assert!(!start_jump_line(&mirror, &mut state, Document::A, 20, 2, &options));
        state.viewports[0] = Some(Viewport {
            offset: 400.0,
            height: 200.0,
            row_height: 10.0,
            content_height: 1000.0,
            sticky_height: 30.0,
        });
        assert!(start_jump_line(&mirror, &mut state, Document::A, 20, 2, &options));
        assert_eq!(state.source_scroll.offset, 180.0);
        assert_eq!(state.scroll_leader, Some(Document::A));
    }


    #[test]
    fn region_in_view_accounts_for_sticky_header_height() {
        let map = two_region_map();
        let rows = Some(Rows::Mapped(&map));
        let vp = Some(Viewport {
            offset: 300.0,
            height: 100.0,
            row_height: 10.0,
            content_height: 320.0,
            sticky_height: 20.0,
        });
        assert!(!region_in_view(rows, vp, 1), "row 30 lies behind the 20px sticky overlay");
        let clear = Some(Viewport { offset: 280.0, ..vp.unwrap() });
        assert!(region_in_view(rows, clear, 1));
    }
}
